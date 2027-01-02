// preview.cpp —— 单帧预览:seek → 解码一帧 → 可选 LUT → 缩放 → MJPEG(quality 85)
//
// 契约 §2 nativePreview / §7 要点:
//   * fd 为 Kotlin detachFd() 移交的输入文件(内部 close)
//   * 用 av_seek_frame(AVSEEK_FLAG_BACKWARD) 定位到 atUs 之前的最近关键帧,
//     再解码到"第一帧 pts >= atUs"的那一帧;若一帧都没解出来则返回空 vector(失败)
//   * 可选 filtergraph:buffer → [transpose(autorotate) → format=gbrp → lut3d → blend]
//     → scale → format=yuvj420p → buffersink
//     (n6.1 的 lut3d 只吃 RGB planar,先 format 成 gbrp;8 位预览用 gbrp)
//   * graded=false 或 lut 路径为空时完全不过 LUT
//   * n6.1 mjpegenc.c 只支持 8 位(YUVJ420P/YUVJ422P/YUVJ444P + 非 full-range 变体),
//     统一编码成 yuvj420p
//   * 质量控制见 jpeg_q_from_quality 注释(6.1 里唯一可靠的控制点是 qmin/qmax)
//   * DNG 序列 zip / .mcraw(契约 §10.5):输入是 PK\x03\x04 或 "MOTION "\x03 时 atUs 被当作「帧号」,
//     走 Rust NEON 单帧解码(含 Bayer CFA + LinearRaw + 融合 .cube LUT),不进 avformat;JNI 签名不变(§2)

#include "preview.h"

#include "strspec.h"
#include "transcode.h"
#include "dngzip.h"
#include "pf_filtergraph.h"
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
#include "prf_dng_rs.h"
#endif

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <errno.h>
#include <mutex>
#include <string>
#include <vector>

// RAW 分支的诊断日志(统一出口:native-lib 的 pf_av_log)。
// libavutil/log.h 没有 extern "C" 保护,必须自己包(否则 C++ 符号链接不上)。
extern "C" {
#include <libavutil/log.h>
}

extern "C" {
#include <libavformat/avformat.h>
#include <libavformat/avio.h>
#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/opt.h>
#include <libavutil/avutil.h>
#include <libavutil/mem.h>
#include <libavutil/pixdesc.h>
#include <libavutil/imgutils.h>
#include <libavutil/error.h>
#include <libswscale/swscale.h>
}

#include <unistd.h>

namespace proresforge {
namespace {

// 契约 §2 规定预览 JPEG 质量为 85(0..100 量表)。
const int kPreviewQuality = 85;

// 内存 AVIO 的累计写入上限(N-03):预览正常只有几百 KB(带 LUT/高分辨率也就几 MB);
// 超限说明输入异常(或逻辑 bug),通过返回负值让 avio 置 error,out_pb->error 检查处判失败,
// 防止恶意/损坏输入把内存吃穿。上限取 64 MB,远大于任何合法预览。
const size_t kPreviewMaxBytes = 64u * 1024 * 1024;

// JPEG 质量(0..100,越大越好)→ MPEG 系 qscale(1..31,越小越精细),等价于 ffmpeg CLI 的 -q:v。
// 100→1, 85→5, 50→16, 0→31。
//
// 为什么必须同时给 qmin/qmax:
//   FFmpeg 6.1 的 mjpegenc.c 没有任何 quality/qscale AVOption,质量完全走 MPEG 系
//   mpegvideo_enc.c 路径:quant 表 = 默认矩阵 * s->qscale / 8,而 s->qscale 由
//   update_qscale() 生成并被 av_clip 到 [qmin, qmax]。global_quality / frame->quality
//   只是 lambda(码控估计)的输入,单帧 MJPEG 下不可靠。
//   置 QSCALE flag 时 ff_rate_estimate_qscale 被完全跳过(fixed_qscale),lambda 保持 0,
//   qscale 被 clip 到 qmin==qmax,即精确等于目标 qscale。
int jpeg_q_from_quality(int quality)
{
    int q = quality;
    if (q < 0) q = 0;
    if (q > 100) q = 100;
    const int qs = ((100 - q) * 30) / 100 + 1;
    if (qs < 1) return 1;
    if (qs > 31) return 31;
    return qs;
}

// 转义 filter 选项字符串里的特殊字符(已收敛至 pf_filtergraph.h)

// ---------------------------------------------------------------------------
// 内存 AVIO(mjpeg 输出):顺序追加写,只响应 AVSEEK_SIZE
// ---------------------------------------------------------------------------
struct PreviewMemIoCtx {
    std::vector<uint8_t> *sink = nullptr;
};

int mem_write(void *opaque, PrfAvioWriteBuf buf, int buf_size)
{
    PreviewMemIoCtx *c = static_cast<PreviewMemIoCtx *>(opaque);
    if (buf_size <= 0) return 0;
    // N-03:累计上限(见 kPreviewMaxBytes 注释)。返回负值会让 AVIOContext 置 error。
    if (c->sink->size() + (size_t)buf_size > kPreviewMaxBytes) return AVERROR(EFBIG);
    c->sink->insert(c->sink->end(), buf, buf + buf_size);
    return buf_size;
}

int64_t mem_seek(void *opaque, int64_t offset, int whence)
{
    PreviewMemIoCtx *c = static_cast<PreviewMemIoCtx *>(opaque);
    if (whence == AVSEEK_SIZE) return (int64_t)c->sink->size();
    (void)offset;
    // 单帧 JPEG 只顺序写,不实现真正的 seek
    return AVERROR(ENOSYS);
}

// buffersrc 参数字符串(宽高/像素格式/时基/采样宽高比)
void buffersrc_args(char *dst, size_t n, const AVFrame *f, const AVRational &tb)
{
    AVRational sar = f->sample_aspect_ratio;
    if (sar.num <= 0 || sar.den <= 0) { sar.num = 1; sar.den = 1; }
    std::snprintf(dst, n,
                  "video_size=%dx%d:pix_fmt=%d:time_base=%d/%d:pixel_aspect=%d/%d",
                  f->width, f->height, (int)f->format,
                  tb.num, tb.den, sar.num, sar.den);
}

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
// 按预览长边上限 max_w 计算 Rust 预缩放目标尺寸（不放大：仅当半尺寸仍大于 max_w 时才缩放）。
// 将 12MP 半尺寸 2048x1536 直接在线性域降到 960x720 再过 65³ 3D LUT，LUT 查表量降为 1/4.5。
void compute_preview_target_dims(uint32_t raw_w, uint32_t raw_h, int max_w,
                                 uint32_t &out_w, uint32_t &out_h)
{
    out_w = 0;
    out_h = 0;
    if (max_w <= 0 || raw_w < 4 || raw_h < 4) return;
    const int dec_w = (int)(raw_w / 2 > 2 ? raw_w / 2 : 2);
    const int dec_h = (int)(raw_h / 2 > 2 ? raw_h / 2 : 2);
    if (dec_w <= max_w && dec_h <= max_w) return;
    int dw = dec_w;
    int dh = dec_h;
    if (dw >= dh) {
        dw = max_w;
        dh = (int)((int64_t)dec_h * max_w / dec_w);
    } else {
        dh = max_w;
        dw = (int)((int64_t)dec_w * max_w / dec_h);
    }
    if (dw > 3) dw &= ~1;
    if (dh > 3) dh &= ~1;
    if (dw < 2) dw = 2;
    if (dh < 2) dh = 2;
    out_w = (uint32_t)dw;
    out_h = (uint32_t)dh;
}

// 创建单帧预览用 Rust NEON 会话：当用户启用 .cube 3D LUT 时直接在 Rust NEON
// 内融合执行（与转码主路径同源、零色差、免去单线程 FFmpeg CPU lut3d）；
// 若遇到非 .cube（如 .3dl）或特殊 LUT 则自动退回无 LUT 会话，交由 FFmpeg lut3d 兜底。
PrfRsSession *create_preview_rust_session(int dng_quality, int dng_color,
                                          int clean_dng_map, bool disable_lens_shading,
                                          uint32_t out_w, uint32_t out_h,
                                          bool use_lut, const char *lut_path, double intensity,
                                          bool &sess_has_lut,
                                          char *err_buf, size_t err_cap)
{
    sess_has_lut = false;
    PrfRsConfig rcfg{};
    rcfg.out_w = out_w;
    rcfg.out_h = out_h;
    rcfg.prores_profile = PRF_RS_PRORES_HQ;
    rcfg.dng_quality = dng_quality;
    rcfg.dng_color = dng_color;
    rcfg.dng_map = (clean_dng_map == (int)DngMap::APPLE_LOG)
                       ? PRF_RS_DNGMAP_APPLE_LOG
                       : PRF_RS_DNGMAP_NONE;
    rcfg.threads = 0;
    rcfg.disable_lens_shading = disable_lens_shading ? 1 : 0;

    if (use_lut && lut_path && lut_path[0]) {
        rcfg.lut_path = lut_path;
        rcfg.lut_intensity = (float)intensity;
        if (err_buf && err_cap > 0) err_buf[0] = '\0';
        PrfRsSession *s = prf_rs_session_create(&rcfg, err_buf, err_cap);
        if (s) {
            sess_has_lut = true;
            return s;
        }
        av_log(nullptr, AV_LOG_INFO,
               "preview: Rust LUT 跳过(%s),交由 FFmpeg lut3d 兜底\n",
               (err_buf && err_buf[0]) ? err_buf : "unsupported");
    }

    rcfg.lut_path = nullptr;
    rcfg.lut_intensity = 0.0f;
    if (err_buf && err_cap > 0) err_buf[0] = '\0';
    return prf_rs_session_create(&rcfg, err_buf, err_cap);
}
#endif

} // namespace

std::vector<uint8_t> render_preview_jpeg(int fd, int64_t length, int64_t at_us,
                                        const char *lut_path, double lut_intensity,
                                        bool graded, int max_w,
                                        int dng_quality, int dng_color, int dng_map)
{
    std::vector<uint8_t> result;    // 返回值:空 = 失败

    AVFormatContext *ic = nullptr;
    FdIoCtx *ioctx = nullptr;
    AVIOContext *in_pb = nullptr;
    uint8_t *in_buf = nullptr;
    AVCodecContext *dec = nullptr;
    AVFilterGraph *graph = nullptr;
    AVFilterContext *fsrc = nullptr;
    AVFilterContext *fsink = nullptr;
    AVFrame *recv = nullptr;
    AVFrame *cand = nullptr;
    AVFrame *filt = nullptr;
    AVPacket *pkt = nullptr;
    AVCodecContext *enc = nullptr;
    AVPacket *opkt = nullptr;
    AVIOContext *out_pb = nullptr;
    uint8_t *out_buf = nullptr;
    PreviewMemIoCtx mem;

    if (fd < 0) return result;

    // R10-7:fd 契约 §2 —— native 拥有它,用完 close。正常路径在 cleanup 尾部
    // close;但 mem_write 的 vector::insert 等堆分配可能抛 bad_alloc,
    // 异常跳过 goto cleanup(native-lib.cpp 的 catch 把异常收成「返回 null」,
    // Kotlin 的 MediaProbe 只在 Java 异常时 close —— 这条路 Java 侧看到的是
    // 正常 null,fd 就漏了)。用栈展开保证 close:goto/return 之前 close 过的
    // fd 在这里记 -1,析构只 close 真正还开着的那个(绝不 double-close)。
    // (本地 struct 已抽到 transcode.h 的 proresforge::FdGuard,三处共用。)
    int fd_owned = fd;
    FdGuard fd_releaser{ &fd_owned };

    // ------------------------- 输入 / 解码 -------------------------
    int rot_deg = 0;                // 几何旋转角(zip 源没有容器旋转信息,恒 0)
    AVRational src_tb = { 1, 25 };  // buffersrc 时基(zip 源没有容器时基)

    // DNG 序列 zip / MotionCam .mcraw(契约 §10.5):先探 8 字节魔数。
    // 命中时 atUs 的语义是「帧号」而不是微秒 —— Kotlin 侧传的是 frame index。
    bool zip_src = false;
    bool mcraw_src = false;
    {
        uint8_t magic[8] = { 0, 0, 0, 0, 0, 0, 0, 0 };
        const ssize_t mn = pread64(fd, magic, sizeof(magic), 0);
        if (mn >= 4 && DngZip::is_zip(magic, 4)) zip_src = true;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        else if (mn >= 8 && prf_rs_mcraw_is_magic(magic, 8)) mcraw_src = true;
#endif
    }

    double intensity = lut_intensity;
    if (intensity < 0.0) intensity = 0.0;
    if (intensity > 1.0) intensity = 1.0;
    const bool use_lut = graded && lut_path && lut_path[0] && intensity > 0.0;
    bool rust_applied_lut = false;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    const bool disable_lens_shading = (dng_map & 0x100) != 0;
#endif
    const int clean_dng_map = ((dng_map & 0xFF) == (int)DngMap::APPLE_LOG)
                                  ? (int)DngMap::APPLE_LOG
                                  : (int)DngMap::NONE;

    DngZip dngzip;   // 只有 zip_src 时有效
    if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        const int kPreviewBackscan = 8;
        if (dng_quality < (int)DngQuality::FAST || dng_quality > (int)DngQuality::FINE) {
            dng_quality = (int)DngQuality::FAST;
        }
        if (dng_color < (int)DngColorMode::CAMERA || dng_color > (int)DngColorMode::D65) {
            dng_color = (int)DngColorMode::CAMERA;
        }

        struct McrawPreviewGuard {
            PrfRsMcraw *mc = nullptr;
            PrfRsSession *sess = nullptr;
            ~McrawPreviewGuard() {
                if (sess) prf_rs_session_destroy(sess);
                if (mc) prf_rs_mcraw_close(mc);
            }
        } mg;

        PrfRsMcrawInfo info{};
        char merr[256] = {0};
        mg.mc = prf_rs_mcraw_open_fd(fd, length, &info, merr, sizeof(merr));
        if (!mg.mc || info.nb_frames == 0) {
            av_log(nullptr, AV_LOG_WARNING, "preview: mcraw open 失败:%s\n",
                   merr[0] ? merr : "empty");
            goto cleanup;
        }

        uint32_t rs_out_w = 0, rs_out_h = 0;
        compute_preview_target_dims(info.width, info.height, max_w, rs_out_w, rs_out_h);
        bool sess_has_lut = false;
        mg.sess = create_preview_rust_session(
            dng_quality, dng_color, clean_dng_map, disable_lens_shading,
            rs_out_w, rs_out_h,
            use_lut, lut_path, intensity, sess_has_lut, merr, sizeof(merr));
        if (!mg.sess) {
            av_log(nullptr, AV_LOG_WARNING, "preview: mcraw session 创建失败:%s\n",
                   merr[0] ? merr : "init failed");
            goto cleanup;
        }

        const size_t nframes = (size_t)info.nb_frames;
        size_t idx = (size_t)(at_us < 0 ? 0 : at_us);
        if (idx >= nframes) idx = nframes - 1;
        std::vector<uint8_t> blob;
        cand = av_frame_alloc();
        if (!cand) goto cleanup;

        int w = 0, h = 0;
        bool got = false;
        for (size_t i = idx; i < nframes && i - idx < (size_t)kPreviewBackscan; i++) {
            size_t bsz = 0;
            if (prf_rs_mcraw_frame_blob_size(mg.mc, i, &bsz, merr, sizeof(merr)) != PRF_RS_OK ||
                bsz == 0) {
                av_log(nullptr, AV_LOG_WARNING, "preview: mcraw 第 %zu 帧索引异常:%s\n",
                       i + 1, merr);
                continue;
            }
            blob.resize(bsz);
            size_t written = 0;
            if (prf_rs_mcraw_read_frame_blob_into(mg.mc, i, blob.data(), blob.size(),
                                                  &written, merr, sizeof(merr)) != PRF_RS_OK) {
                av_log(nullptr, AV_LOG_WARNING, "preview: mcraw 第 %zu 帧读取失败:%s\n",
                       i + 1, merr);
                continue;
            }
            PrfRsFrameMeta pmeta{};
            if (prf_rs_probe_mcraw(mg.sess, mg.mc, blob.data(), written,
                                   &pmeta, merr, sizeof(merr)) != PRF_RS_OK) {
                av_log(nullptr, AV_LOG_WARNING, "preview: mcraw 第 %zu 帧探测失败:%s\n",
                       i + 1, merr);
                continue;
            }
            const int pw = (rs_out_w > 0 && rs_out_h > 0)
                               ? (int)rs_out_w
                               : (int)(pmeta.raw_w / 2 > 2 ? pmeta.raw_w / 2 : 2);
            const int ph = (rs_out_w > 0 && rs_out_h > 0)
                               ? (int)rs_out_h
                               : (int)(pmeta.raw_h / 2 > 2 ? pmeta.raw_h / 2 : 2);
            av_frame_unref(cand);
            cand->format = AV_PIX_FMT_GBRP16LE;
            cand->width = pw;
            cand->height = ph;
            if (av_frame_get_buffer(cand, 32) < 0) goto cleanup;

            PrfRsFrameMeta dmeta{};
            if (prf_rs_decode_mcraw_gbrp16(
                    mg.sess, mg.mc, blob.data(), written, 1 /* force_half_size */,
                    cand->data[0], (size_t)cand->linesize[0],
                    cand->data[1], (size_t)cand->linesize[1],
                    cand->data[2], (size_t)cand->linesize[2],
                    &dmeta, merr, sizeof(merr)) != PRF_RS_OK) {
                av_log(nullptr, AV_LOG_WARNING, "preview: mcraw 第 %zu 帧解码失败:%s\n",
                       i + 1, merr);
                continue;
            }
            w = (int)dmeta.out_w;
            h = (int)dmeta.out_h;
            idx = i;
            got = true;
            rust_applied_lut = sess_has_lut;
            break;
        }
        if (!got) {
            av_log(nullptr, AV_LOG_ERROR, "preview: mcraw 目标帧起全部解不开,无预览\n");
            goto cleanup;
        }
        cand->pts = 0;
        cand->sample_aspect_ratio = (AVRational){ 1, 1 };
        blob.clear();
        blob.shrink_to_fit();
        av_log(nullptr, AV_LOG_INFO, "preview: mcraw 帧 %zu/%zu Rust NEON 预览成功(%dx%d, lut=%d)\n",
               idx + 1, nframes, w, h, rust_applied_lut ? 1 : 0);
        goto zip_ready;
#else
        goto cleanup;
#endif
    }

    if (zip_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        // 只解目标帧:全链路走 Rust ZIP64 + Rust NEON 引擎(支持 Bayer CFA 与 LinearRaw，
        // 与转码主路径同源色彩 / Apple Log / 缓存 .cube LUT)；目标帧坏掉时向后最多扫 8 帧。
        const int kPreviewBackscan = 8;
        if (dng_quality < (int)DngQuality::FAST || dng_quality > (int)DngQuality::FINE) {
            dng_quality = (int)DngQuality::FAST;
        }
        if (dng_color < (int)DngColorMode::CAMERA || dng_color > (int)DngColorMode::D65) {
            dng_color = (int)DngColorMode::CAMERA;
        }
        std::string err;
        if (dngzip.open(fd, length, err) != 0) {
            av_log(nullptr, AV_LOG_WARNING, "preview: zip open 失败:%s\n", err.c_str());
            goto cleanup;
        }
        if (dngzip.frame_count() == 0) {
            av_log(nullptr, AV_LOG_WARNING, "preview: zip 里没有 .dng 帧(%s),无预览\n",
                   err.empty() ? "empty" : err.c_str());
            goto cleanup;                     // 非 DNG zip / 空 zip → 空(不可解析)
        }
        size_t idx = (size_t)(at_us < 0 ? 0 : at_us);
        if (idx >= dngzip.frame_count()) idx = dngzip.frame_count() - 1;
        std::vector<uint8_t> buf;
        cand = av_frame_alloc();
        if (!cand) goto cleanup;

        struct DngPreviewRsGuard {
            PrfRsSession *sess = nullptr;
            ~DngPreviewRsGuard() {
                if (sess) prf_rs_session_destroy(sess);
            }
        } dng_rs;
        bool dng_rs_has_lut = false;
        uint32_t rs_out_w = 0, rs_out_h = 0;
        char rerr[256] = {0};

        int w = 0, h = 0;
        bool got = false;
        for (size_t i = idx; i < dngzip.frame_count() && i - idx < (size_t)kPreviewBackscan; i++) {
            std::string derr;
            if (dngzip.read_frame(i, buf, derr) != 0) {
                av_log(nullptr, AV_LOG_WARNING, "preview: 第 %zu 帧解压:%s\n", i + 1,
                       derr.c_str());
                continue;
            }
            uint32_t hdr_w = 0, hdr_h = 0;
            rerr[0] = '\0';
            const int32_t hrc = prf_rs_probe_dng_header(
                buf.data(), buf.size(), &hdr_w, &hdr_h, rerr, sizeof(rerr));
            if (hrc != PRF_RS_OK) {
                av_log(nullptr, AV_LOG_WARNING,
                       "preview: zip 第 %zu 帧 Rust 探测失败(rc=%d: %s)\n",
                       i + 1, hrc, rerr[0] ? rerr : "unsupported/invalid");
                continue;
            }
            if (!dng_rs.sess) {
                compute_preview_target_dims(hdr_w, hdr_h, max_w, rs_out_w, rs_out_h);
                dng_rs.sess = create_preview_rust_session(
                    dng_quality, dng_color, clean_dng_map, false /* disable_lens_shading */,
                    rs_out_w, rs_out_h,
                    use_lut, lut_path, intensity, dng_rs_has_lut, rerr, sizeof(rerr));
                if (!dng_rs.sess) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "preview: zip Rust session 创建失败:%s\n",
                           rerr[0] ? rerr : "init failed");
                    goto cleanup;
                }
            }
            const int pw = (rs_out_w > 0 && rs_out_h > 0)
                               ? (int)rs_out_w
                               : (int)(hdr_w / 2 > 2 ? hdr_w / 2 : 2);
            const int ph = (rs_out_w > 0 && rs_out_h > 0)
                               ? (int)rs_out_h
                               : (int)(hdr_h / 2 > 2 ? hdr_h / 2 : 2);
            av_frame_unref(cand);
            cand->format = AV_PIX_FMT_GBRP16LE;
            cand->width = pw;
            cand->height = ph;
            if (av_frame_get_buffer(cand, 32) < 0) goto cleanup;

            PrfRsFrameMeta dmeta{};
            rerr[0] = '\0';
            const int32_t drc = prf_rs_decode_dng_gbrp16(
                dng_rs.sess, buf.data(), buf.size(), 1 /* force_half_size */,
                cand->data[0], (size_t)cand->linesize[0],
                cand->data[1], (size_t)cand->linesize[1],
                cand->data[2], (size_t)cand->linesize[2],
                &dmeta, rerr, sizeof(rerr));
            if (drc != PRF_RS_OK) {
                av_log(nullptr, AV_LOG_WARNING,
                       "preview: zip 第 %zu 帧 Rust 解码失败(rc=%d: %s)\n",
                       i + 1, drc, rerr[0] ? rerr : "decode failed");
                continue;
            }
            w = (int)dmeta.out_w;
            h = (int)dmeta.out_h;
            idx = i;
            got = true;
            rust_applied_lut = dng_rs_has_lut;
            break;
        }
        if (!got) {
            av_log(nullptr, AV_LOG_ERROR, "preview: 目标帧起全部解不开,无预览\n");
            goto cleanup;
        }
        cand->pts = 0;
        cand->sample_aspect_ratio = (AVRational){ 1, 1 };
        buf.clear();
        buf.shrink_to_fit();
        av_log(nullptr, AV_LOG_INFO, "preview: zip 帧 %zu/%zu Rust NEON 预览成功(%dx%d, lut=%d)\n",
               idx + 1, dngzip.frame_count(), w, h, rust_applied_lut ? 1 : 0);
        goto zip_ready;
#else
        av_log(nullptr, AV_LOG_ERROR,
               "preview: DNG ZIP 需要 Rust 引擎(当前构包未启用 PRF_HAS_RUST_DNG_ENGINE)\n");
        goto cleanup;
#endif
    }

    if (fd_io_open_input(fd, length, &ic, &ioctx, &in_pb, &in_buf) < 0)
        goto cleanup;
    if (avformat_find_stream_info(ic, nullptr) < 0)
        goto cleanup;

    {
        const int vi = av_find_best_stream(ic, AVMEDIA_TYPE_VIDEO, -1, -1, nullptr, 0);
        if (vi < 0) goto cleanup;
        AVStream *vst = ic->streams[vi];

        const AVCodec *codec = avcodec_find_decoder(vst->codecpar->codec_id);
        if (!codec) goto cleanup;
        dec = avcodec_alloc_context3(codec);
        if (!dec) goto cleanup;
        if (avcodec_parameters_to_context(dec, vst->codecpar) < 0) goto cleanup;
        // 预览只解一两帧:帧级线程(FF_THREAD_FRAME)会引入额外帧延迟,但对支持帧内 slice
        // 并行的解码器(如 ProRes 4K)开启 FF_THREAD_SLICE 是零延迟的,可显著压缩首帧解码耗时。
        if ((codec->capabilities & AV_CODEC_CAP_SLICE_THREADS) != 0) {
            dec->thread_type = FF_THREAD_SLICE;
            dec->thread_count = 4;
        } else {
            dec->thread_count = 1;
        }
        if (avcodec_open2(dec, codec, nullptr) < 0) goto cleanup;

        recv = av_frame_alloc();
        cand = av_frame_alloc();
        pkt = av_packet_alloc();
        if (!recv || !cand || !pkt) goto cleanup;

        // seek 到目标时间点(BACKWARD:落在 atUs 之前最近的关键帧上)
        {
            const AVRational utb = { 1, AV_TIME_BASE };   // 微秒时基
            const int64_t target = av_rescale_q(at_us, utb, vst->time_base);
            av_seek_frame(ic, vi, target, AVSEEK_FLAG_BACKWARD);
            // seek 之后必须冲刷解码器:里面还残留着上一段的参考帧/状态,
            // 不 flush 会先吐出 seek 点之前的画面(预览图与目标时间点对不上)。
            avcodec_flush_buffers(dec);
        }

        // 解码到"第一帧 pts >= atUs";一帧都没解出来则失败。
        // N-01:send/receive 分层 —— EAGAIN(解码器输出满)必须先排空再重送同一个
        // packet(不丢包),真错误才丢包继续;flush 包的返回值也分层处理。旧实现
        // 把 EAGAIN 与真错误同路「丢包 continue」,且 flush 不查返回值。
        // R10-1:两种「零进展」必须封顶,否则 JNI 永不返回:
        //   (a) have_packet 为真、send_packet 收 EAGAIN、紧接着 receive 也是
        //       EAGAIN —— 包不丢、flushed 仍为 false,:338 的出口条件不成立;
        //   (b) av_read_frame 已 EOF,flush(send_packet(nullptr))收 EAGAIN,
        //       receive 也 EAGAIN —— :303-305 只对非 EAGAIN 才 break,
        //       下一轮再读一次 EOF,原地打转。
        // 连续零进展满 kDecodeStallLimit 轮就退出循环:手上有帧就用,
        // 没有帧则走下面既有的空预览失败路径。
        const int kDecodeStallLimit = 8;
        int stall = 0;
        {
            const AVRational utb = { 1, AV_TIME_BASE };
            const int64_t want = av_rescale_q(at_us, utb, vst->time_base);
            bool have = false;
            bool have_packet = false;   // pkt 里有一包待送(送成功才清)
            bool flushed = false;       // 已给解码器发过 flush 包
            while (!have) {
                bool progressed = false;    // 本轮是否真收到帧/送出包
                if (!have_packet && !flushed) {
                    const int r = av_read_frame(ic, pkt);
                    if (r < 0) {
                        if (r == AVERROR_EOF) {
                            // EOF:冲刷解码器里可能残留的帧(有些解码器有延迟)
                            const int fr = avcodec_send_packet(dec, nullptr);
                            if (fr >= 0 || fr == AVERROR_EOF) {
                                flushed = true;
                                progressed = true;
                            } else if (fr != AVERROR(EAGAIN)) break;  // flush 被拒:退回已有帧
                            // EAGAIN:先排空,下一轮再发 flush
                        } else {
                            break;                      // 真读错误:退回已拿到的最后一帧
                        }
                    } else if (pkt->stream_index != vi) {
                        av_packet_unref(pkt);
                        progressed = true;              // 跳过别的流:读操作在推进
                    } else {
                        have_packet = true;
                        progressed = true;
                    }
                }
                if (have_packet) {
                    const int sr = avcodec_send_packet(dec, pkt);
                    if (sr >= 0) {
                        av_packet_unref(pkt);
                        have_packet = false;
                        progressed = true;
                    } else if (sr == AVERROR(EAGAIN)) {
                        // 输出满:不丢包,进下面的 receive 排空后重送同一个 packet
                    } else {
                        av_packet_unref(pkt);           // 真错误:丢包继续(原语义)
                        have_packet = false;
                        progressed = true;
                    }
                }
                for (;;) {
                    const int r2 = avcodec_receive_frame(dec, recv);
                    if (r2 < 0) break;                  // EAGAIN / EOF / 错误
                    progressed = true;
                    av_frame_unref(cand);
                    // R10-1:查 av_frame_ref 返回值 —— 失败时 cand 已被 unref
                    // (缓冲释放、字段失效),不能把「空的 cand」当成本轮的候选帧。
                    if (av_frame_ref(cand, recv) < 0) {
                        av_frame_unref(recv);
                        continue;                       // 丢这一帧,继续收后续帧
                    }
                    av_frame_unref(recv);
                    if (cand->width <= 0) continue;
                    const int64_t ts = (cand->best_effort_timestamp != AV_NOPTS_VALUE)
                                           ? cand->best_effort_timestamp : 0;
                    if (ts >= want) { have = true; break; }
                }
                if (flushed && !have_packet) break;     // flush 已发且排空完,收工
                if (!progressed) {
                    if (++stall > kDecodeStallLimit) {
                        av_log(nullptr, AV_LOG_WARNING,
                               "preview: 解码连续 %d 轮零进展(解码器/解复用器同时 EAGAIN),"
                               "退出解码循环\n",
                               stall);
                        break;
                    }
                } else {
                    stall = 0;                          // 有进展:抖动重新计数
                }
            }
            if (cand->width <= 0) goto cleanup;
            // 预览同样要做 autorotate:竖拍素材的 display matrix 若不应用,缩略图就是横的,
            // 与转码(rotate=auto)结果不一致。
            rot_deg = detect_rotation_deg(vst, "auto");
        }
        src_tb = vst->time_base;
    }

zip_ready:
    // ------------------------- 目标尺寸 -------------------------
    {
        // N-07:预览按**长边**缩,max_w 的 Kotlin 语义(PREVIEW_MAX_W)就是
        // 「预览图最大边」。旧代码只比宽度:竖拍素材(宽 ≤ 640、高几千)不触发缩小,
        // 缩放后宽仍是 640、高不变 → mjpeg 4:2:0 顶到 64MB(kPreviewMaxBytes)
        // 上限,被判失败,用户看到「无法解析」。旋转会交换宽高,所以先按「旋转后」
        // 的尺寸去比 max_w(deg 180 不交换,已在调用方体现为不交换)。
        int src_w = cand->width;
        int src_h = cand->height;
        if (rot_deg == 90 || rot_deg == 270) { const int t = src_w; src_w = src_h; src_h = t; }
        int dw = src_w;
        int dh = src_h;
        // 长边超过 max_w 才等比缩小;宽高仍取偶数(mjpeg 8 位 4:2:0 的要求)。
        if (max_w > 0 && (dw > max_w || dh > max_w)) {
            if (dw >= dh) {
                dw = max_w;
                dh = (int)((int64_t)src_h * max_w / src_w);
            } else {
                dh = max_w;
                dw = (int)((int64_t)src_w * max_w / src_h);
            }
        }
        if (dw > 3) dw &= ~1;
        if (dh > 3) dh &= ~1;
        if (dw < 2) dw = 2;
        if (dh < 2) dh = 2;

        // ------------------------- 拼接 filtergraph 描述串 -------------------------
        // [in]/[out] 连到下面手动创建的 buffersrc("in")/buffersink("out");
        // buffer 的参数由 avfilter_graph_create_filter 传入,不进描述串
        // (描述串以裸参数开头会被当成滤镜名解析,报 "No option name near")。
        std::string descr = "[in]";

        // 先做几何旋转(与转码 rotate=auto 同序:rotate → scale → LUT)
        pf_append_rotation(descr, rot_deg);

        // 普通视频（MP4/MOV/MKV/MXF）启用 .cube 3D LUT 时优先走 Rust NEON
        // 原地 YUV LUT（复用全局 LUT 缓存 + 在缩放到预览尺寸后并行执行，跳过 4K CPU lut3d）。
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        struct PreviewRsLutGuard {
            PrfRsLut *lut = nullptr;
            ~PreviewRsLutGuard() {
                if (lut) prf_rs_lut_destroy(lut);
            }
        } video_rs_lut;
        if (!zip_src && !mcraw_src && use_lut && !rust_applied_lut) {
            char lerr[256] = {0};
            video_rs_lut.lut = prf_rs_lut_create(lut_path, (float)intensity, 0, lerr, sizeof(lerr));
            if (video_rs_lut.lut) {
                rust_applied_lut = true;
            } else {
                av_log(nullptr, AV_LOG_INFO,
                       "preview: 普通视频 Rust LUT 跳过(%s),回落 FFmpeg lut3d\n",
                       lerr[0] ? lerr : "unsupported");
            }
        }
#endif

        // 阶段 1:applelog 曲线与 .cube 3D LUT 在 Rust NEON 解码阶段已直接烘焙进
        // gbrp16le（rust_applied_lut=true 时跳过 FFmpeg CPU lut3d，与转码主路径
        // 100% 同源无色差）；仅非 .cube LUT 或 LibRaw 回落时进 lut3d。
        // 注意 JFIF JPEG(yuvj420p)无 BT.2020 矩阵标签,Android BitmapFactory 固定按
        // BT.601 full-range 解码,故预览缩放绝不写 out_color_matrix=bt2020nc。
        const bool is_applelog = (zip_src || mcraw_src) && clean_dng_map == (int)DngMap::APPLE_LOG;

        if (use_lut && !rust_applied_lut) {
            pf_append_lut3d(descr, lut_path, intensity, is_applelog ? nullptr : "gbrp", false);
        }

        {
            // 显式要求 BT.601 full-range + yuv420p:
            //  1) 修正 BT.2020nc (如 Apple Log ProRes MOV) 预览时 swscale 默认保留 bt2020nc
            //     矩阵导致后续 Rust LUT (BT.601) 与 Android BitmapFactory (BT.601 JFIF) 偏色；
            //  2) 消除 deprecated pixel format (yuvj420p) 的 swscaler 刷屏告警。
            char tail[160];
            std::snprintf(tail, sizeof(tail),
                          "scale=%d:%d:flags=lanczos:out_color_matrix=bt601:out_range=full,format=yuv420p",
                          dw, dh);
            descr += tail;
        }
        descr += "[out]";

        // ------------------------- 手工构建 graph -------------------------
        const AVFilter *fbuf = avfilter_get_by_name("buffer");
        const AVFilter *fsnk = avfilter_get_by_name("buffersink");
        if (!fbuf || !fsnk) goto cleanup;

        graph = avfilter_graph_alloc();
        if (!graph) goto cleanup;

        char args[512];
        buffersrc_args(args, sizeof(args), cand, src_tb);
        if (avfilter_graph_create_filter(&fsrc, fbuf, "in", args, nullptr, graph) < 0)
            goto cleanup;
        if (avfilter_graph_create_filter(&fsink, fsnk, "out", nullptr, nullptr, graph) < 0)
            goto cleanup;

        {
            AVFilterInOut *outputs = avfilter_inout_alloc();
            AVFilterInOut *inputs = avfilter_inout_alloc();
            bool ok = (outputs && inputs);
            if (ok) {
                outputs->name = av_strdup("in");
                outputs->filter_ctx = fsrc;
                outputs->pad_idx = 0;
                outputs->next = nullptr;
                inputs->name = av_strdup("out");
                inputs->filter_ctx = fsink;
                inputs->pad_idx = 0;
                inputs->next = nullptr;
                if (avfilter_graph_parse_ptr(graph, descr.c_str(), &inputs, &outputs, nullptr) < 0)
                    ok = false;
            }
            avfilter_inout_free(&inputs);
            avfilter_inout_free(&outputs);
            if (!ok) goto cleanup;
        }

        if (avfilter_graph_config(graph, nullptr) < 0) goto cleanup;

        // 送一帧进滤镜图;单帧预览不 push nullptr(那是 EOF 刷新)
        if (av_buffersrc_add_frame(fsrc, cand) < 0) goto cleanup;

        filt = av_frame_alloc();
        if (!filt) goto cleanup;
        if (av_buffersink_get_frame(fsink, filt) < 0) goto cleanup;

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (video_rs_lut.lut) {
            if (av_frame_make_writable(filt) < 0) goto cleanup;
            char lerr[256] = {0};
            if (prf_rs_lut_apply_yuv(
                    video_rs_lut.lut, PRF_RS_PIXFMT_YUV420P,
                    (uint32_t)filt->width, (uint32_t)filt->height,
                    PRF_RS_CS_BT601, 1 /* full_range YUVJ420P */,
                    filt->data[0], (size_t)filt->linesize[0],
                    filt->data[1], (size_t)filt->linesize[1],
                    filt->data[2], (size_t)filt->linesize[2],
                    lerr, sizeof(lerr)) != PRF_RS_OK) {
                av_log(nullptr, AV_LOG_WARNING,
                       "preview: 普通视频 Rust NEON LUT 失败:%s\n",
                       lerr[0] ? lerr : "apply failed");
                goto cleanup;
            }
            av_log(nullptr, AV_LOG_INFO,
                   "preview: 普通视频 Rust NEON LUT 预览成功(%dx%d)\n",
                   filt->width, filt->height);
        }
#endif
    }

    // ------------------------- mjpeg 编码 -------------------------
    {
        const AVCodec *codec = avcodec_find_encoder(AV_CODEC_ID_MJPEG);
        if (!codec) goto cleanup;
        enc = avcodec_alloc_context3(codec);
        if (!enc) goto cleanup;
        enc->width = filt->width;
        enc->height = filt->height;
        enc->pix_fmt = AV_PIX_FMT_YUV420P;           // 配合 color_range=JPEG + UNOFFICIAL,无弃用告警
        enc->color_range = AVCOL_RANGE_JPEG;
        enc->strict_std_compliance = FF_COMPLIANCE_UNOFFICIAL;
        enc->time_base = AVRational{ 1, 25 };
        enc->framerate = AVRational{ 25, 1 };
        enc->gop_size = 12;                          // 已 intra only,仅避免 init 改写 gop
        const int q = jpeg_q_from_quality(kPreviewQuality);
        enc->qmin = q;
        enc->qmax = q;
        enc->global_quality = q * FF_QP2LAMBDA;
        enc->flags |= AV_CODEC_FLAG_QSCALE;          // 关码控,由 qmin/qmax 定 qscale
        if (avcodec_open2(enc, codec, nullptr) < 0) goto cleanup;

        // 内存 AVIO:avio_alloc_context 内部的 buffer 归调用者(见 fd_io_free_avio 同思路)
        mem.sink = &result;
        const int kBufSize = 32768;
        out_buf = static_cast<uint8_t *>(av_malloc(kBufSize));
        if (!out_buf) goto cleanup;
        out_pb = avio_alloc_context(out_buf, kBufSize, 1, &mem, nullptr, mem_write, mem_seek);
        if (!out_pb) { av_freep(&out_buf); out_buf = nullptr; goto cleanup; }

        filt->pts = 0;                               // mjpeg 不参与 GOP 时间,给个合法值
        filt->color_range = AVCOL_RANGE_JPEG;
        filt->quality = enc->global_quality;
        const int sfr = avcodec_send_frame(enc, filt);
        if (sfr < 0 && sfr != AVERROR(EAGAIN)) goto cleanup;
        // EAGAIN:编码器还没做好准备(理论上 mjpeg 首帧不会 EAGAIN),不去
        // goto cleanup —— 异常路径丢掉的是收包循环之外的全部上下文;
        // 当作「先收包再继续」处理,让同一套收包逻辑判决成/败。
        opkt = av_packet_alloc();
        if (!opkt) goto cleanup;
        // N-02:send/receive/flush 分层。EAGAIN = 先收包再继续(flush 已发但输出
        // 未尽时继续收),EOF = 正常收工,其它 <0 = 真错误 → 整体判失败。旧实现
        // 把 receive 的「EOF/错误」与 flush 的 EAGAIN 混为一谈且 flush 不查返回值,
        // 编码器中途出错时会输出截断的 JPEG 且被判成功。
        // R10-2:flush 自己 EAGAIN 时旧代码 continue 回收包循环,若 receive 也
        // 一直 EAGAIN,则 :511 的 enc_ok=false 永远到不了 —— 死循环。
        // 连续「flush EAGAIN 且没有收到任何包」计一次零进展,
        // 满 kEncFlushStallLimit 轮即按失败收场(:516 result.clear()
        // 丢掉截断的 JPEG)。
        const int kEncFlushStallLimit = 8;
        int flush_stall = 0;
        {
            bool flushed = false;
            bool enc_ok = true;
            while (enc_ok) {
                const int rr = avcodec_receive_packet(enc, opkt);
                if (rr >= 0) {
                    avio_write(out_pb, opkt->data, opkt->size);   // n6.1 avio_write 返回 void
                    av_packet_unref(opkt);
                    flush_stall = 0;                        // 有产出:抖动重新计数
                    continue;
                }
                if (rr == AVERROR(EAGAIN) || rr == AVERROR_EOF) {
                    if (!flushed) {
                        const int fr = avcodec_send_frame(enc, nullptr);   // 刷新
                        if (fr >= 0 || fr == AVERROR_EOF) {
                            flushed = true;
                            flush_stall = 0;
                        } else if (fr != AVERROR(EAGAIN)) {
                            enc_ok = false;               // flush 被拒:真错误
                        } else if (++flush_stall > kEncFlushStallLimit) {
                            enc_ok = false;               // flush 空转封顶(R10-2)
                        }
                        // flush EAGAIN:回循环继续收(输出未尽)
                        continue;
                    }
                    if (rr == AVERROR_EOF) break;         // flush 已发且收尽:正常收工
                    enc_ok = false;                       // flush 后还 EAGAIN:异常,防死循环
                    continue;
                }
                enc_ok = false;                           // 真错误
            }
            if (!enc_ok || !flushed) result.clear();      // 截断/失败 → 空(= 无预览)
        }
        avio_flush(out_pb);
        if (out_pb->error < 0) result.clear();      // 写出失败 → 视为失败
    }

cleanup:
    // ------------------------- 收尾 -------------------------
    if (out_pb) {
        // 释放「当前」buffer(探测/写路径可能已被 libavformat 换掉,见 fd_io_free_avio)
        av_freep(&out_pb->buffer);
        avio_context_free(&out_pb);
        out_buf = nullptr;               // 旧指针已覆盖/已失效,不再单独 free
        out_pb = nullptr;
    } else if (out_buf) {
        av_freep(&out_buf);              // pb 没建起来:buffer 还是当初那块
        out_buf = nullptr;
    }
    if (opkt) av_packet_free(&opkt);
    if (enc) avcodec_free_context(&enc);
    if (filt) av_frame_free(&filt);
    if (graph) avfilter_graph_free(&graph);
    if (cand) av_frame_free(&cand);
    if (recv) av_frame_free(&recv);
    if (pkt) av_packet_free(&pkt);
    if (dec) avcodec_free_context(&dec);
    fd_io_free_input(&ic, &ioctx, &in_pb, &in_buf);
    // 先释放依赖借用 fd 的 Rust DngZip 句柄,再 close(fd_owned)(满足 Rust ABI 契约)。
    dngzip.close();

            // fd 契约 §2:native 拥有,用完 close —— 这里显式 close 并解除守卫,
            // goto/return 之外的异常出口(fd_io_open mem_write / vector::insert
            // 抛 bad_alloc、skip 0xff 0xff 长度过滤、fd_io_open fd 检查)由
            // fd_releaser 的析构兜底(R10-7)。两者互斥,不会 double-close。
            if (fd_owned >= 0) { close(fd_owned); fd_owned = -1; }
            return result;
}

// ===========================================================================
// 常驻 Studio 原生解码会话（.mcraw / DNG ZIP / ProRes & FFmpeg 视频 -> RGBA16F）
// ===========================================================================
namespace {

inline uint16_t studio_f32_to_f16(float v) {
    if (!std::isfinite(v)) return (v > 0.0f) ? 0x7BFFu : 0x0000u;
    if (v < -65504.0f) v = -65504.0f;
    if (v > 65504.0f) v = 65504.0f;
    uint32_t bits = 0;
    std::memcpy(&bits, &v, sizeof(bits));
    const uint16_t sign = static_cast<uint16_t>((bits >> 16) & 0x8000u);
    const int exp = static_cast<int>((bits >> 23) & 0xFFu);
    const uint32_t frac = bits & 0x007FFFFFu;
    if (exp == 0) return sign;
    const int new_exp = exp - 127 + 15;
    if (new_exp >= 31) return static_cast<uint16_t>(sign | 0x7BFFu);
    if (new_exp <= 0) {
        if (new_exp < -10) return sign;
        const uint32_t mant = frac | 0x00800000u;
        const uint32_t shift = static_cast<uint32_t>(14 - new_exp);
        const uint32_t rb = 1u << (shift - 1);
        const uint32_t hm = (mant + rb - 1u + ((mant >> shift) & 1u)) >> shift;
        return static_cast<uint16_t>(sign | static_cast<uint16_t>(hm));
    }
    const uint32_t round = ((frac >> 13) & 1u) + 0x0FFFu;
    const uint32_t rounded = frac + round;
    if (rounded >= 0x00800000u) {
        const uint16_t e = static_cast<uint16_t>(new_exp + 1);
        if (e >= 31) return static_cast<uint16_t>(sign | 0x7BFFu);
        return static_cast<uint16_t>(sign | (e << 10));
    }
    return static_cast<uint16_t>(sign | (static_cast<uint16_t>(new_exp) << 10) |
                                 static_cast<uint16_t>(rounded >> 13));
}

inline const uint16_t *u8_to_f16_lut() {
    static uint16_t lut[256];
    static bool inited = []() {
        for (int i = 0; i < 256; ++i) {
            lut[i] = studio_f32_to_f16(static_cast<float>(i) / 255.0f);
        }
        return true;
    }();
    (void)inited;
    return lut;
}

inline int studio_pix_depth(enum AVPixelFormat fmt) {
    const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(fmt);
    if (!d || d->nb_components <= 0) return 8;
    return d->comp[0].depth;
}

} // namespace

struct StudioSession {
    enum class Kind { kMcraw, kDngZip, kFfmpeg };
    std::mutex mu;
    Kind kind = Kind::kFfmpeg;
    int fd = -1;
    int64_t length = 0;
    int rotation_deg = 0;

    // RAW state (mcraw / dngzip)
    DngZip dngzip;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    PrfRsMcraw *mcraw = nullptr;
    PrfRsMcrawInfo mcraw_info{};
    PrfRsSession *rs_sess = nullptr;
#endif
    std::vector<uint8_t> raw_buf;

    // FFmpeg video state (ProRes / container fallback)
    AVFormatContext *ic = nullptr;
    FdIoCtx *ioctx = nullptr;
    AVIOContext *in_pb = nullptr;
    uint8_t *in_buf = nullptr;
    AVCodecContext *dec = nullptr;
    int vstream = -1;
    AVRational vtb{1, 25};
    AVPacket *pkt = nullptr;
    AVFrame *recv = nullptr;
    AVFrame *cand = nullptr;
    SwsContext *sws = nullptr;
    int sws_src_w = 0, sws_src_h = 0, sws_dst_w = 0, sws_dst_h = 0;
    enum AVPixelFormat sws_src_fmt = AV_PIX_FMT_NONE;
    enum AVPixelFormat sws_dst_fmt = AV_PIX_FMT_NONE;
    std::vector<uint8_t> rgb_tmp;
    int64_t last_pts_us = INT64_MIN;

    ~StudioSession() {
        if (sws) sws_freeContext(sws);
        if (cand) av_frame_free(&cand);
        if (recv) av_frame_free(&recv);
        if (pkt) av_packet_free(&pkt);
        if (dec) avcodec_free_context(&dec);
        fd_io_free_input(&ic, &ioctx, &in_pb, &in_buf);
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (rs_sess) { prf_rs_session_destroy(rs_sess); rs_sess = nullptr; }
        if (mcraw) { prf_rs_mcraw_close(mcraw); mcraw = nullptr; }
#endif
        dngzip.close();
        if (fd >= 0) { close(fd); fd = -1; }
    }
};

StudioSession *studio_open_session(int fd, int64_t length,
                                   int dng_quality, int dng_color,
                                   int dng_map, bool lens_shading) {
    if (fd < 0) return nullptr;
    StudioSession *s = nullptr;
    try {
        s = new StudioSession();
    } catch (...) {
        close(fd);
        return nullptr;
    }
    s->fd = fd;
    s->length = length;

    uint8_t magic[8] = {0};
    const ssize_t mn = pread64(fd, magic, sizeof(magic), 0);

    if (dng_quality < (int)DngQuality::FAST || dng_quality > (int)DngQuality::FINE) {
        dng_quality = (int)DngQuality::BALANCED;
    }
    if (dng_color < (int)DngColorMode::CAMERA || dng_color > (int)DngColorMode::D65) {
        dng_color = (int)DngColorMode::CAMERA;
    }
    const int clean_map = ((dng_map & 0xFF) == (int)DngMap::APPLE_LOG)
                              ? PRF_RS_DNGMAP_APPLE_LOG
                              : PRF_RS_DNGMAP_NONE;

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    if (mn >= 8 && prf_rs_mcraw_is_magic(magic, 8)) {
        char merr[256] = {0};
        s->mcraw = prf_rs_mcraw_open_fd(fd, length, &s->mcraw_info, merr, sizeof(merr));
        if (!s->mcraw || s->mcraw_info.nb_frames == 0) {
            av_log(nullptr, AV_LOG_WARNING, "studio: mcraw open failed: %s\n",
                   merr[0] ? merr : "empty");
            delete s;
            return nullptr;
        }
        PrfRsConfig rcfg{};
        rcfg.prores_profile = PRF_RS_PRORES_HQ;
        rcfg.dng_quality = dng_quality;
        rcfg.dng_color = dng_color;
        rcfg.dng_map = clean_map;
        rcfg.threads = 0;
        rcfg.disable_lens_shading = lens_shading ? 0 : 1;
        s->rs_sess = prf_rs_session_create(&rcfg, merr, sizeof(merr));
        if (!s->rs_sess) {
            av_log(nullptr, AV_LOG_WARNING, "studio: mcraw rs session failed: %s\n", merr);
            delete s;
            return nullptr;
        }
        s->kind = StudioSession::Kind::kMcraw;
        return s;
    }
    if (mn >= 4 && DngZip::is_zip(magic, 4)) {
        std::string zerr;
        if (s->dngzip.open(fd, length, zerr) != 0 || s->dngzip.frame_count() == 0) {
            av_log(nullptr, AV_LOG_WARNING, "studio: dngzip open failed: %s\n", zerr.c_str());
            delete s;
            return nullptr;
        }
        PrfRsConfig rcfg{};
        rcfg.prores_profile = PRF_RS_PRORES_HQ;
        rcfg.dng_quality = dng_quality;
        rcfg.dng_color = dng_color;
        rcfg.dng_map = clean_map;
        rcfg.threads = 0;
        rcfg.disable_lens_shading = 0;
        char rerr[256] = {0};
        s->rs_sess = prf_rs_session_create(&rcfg, rerr, sizeof(rerr));
        if (!s->rs_sess) {
            av_log(nullptr, AV_LOG_WARNING, "studio: dngzip rs session failed: %s\n", rerr);
            delete s;
            return nullptr;
        }
        s->kind = StudioSession::Kind::kDngZip;
        return s;
    }
#endif

    // Standard container / Apple ProRes via persistent FFmpeg decoder
    if (fd_io_open_input(fd, length, &s->ic, &s->ioctx, &s->in_pb, &s->in_buf) < 0 ||
        avformat_find_stream_info(s->ic, nullptr) < 0) {
        delete s;
        return nullptr;
    }
    s->vstream = av_find_best_stream(s->ic, AVMEDIA_TYPE_VIDEO, -1, -1, nullptr, 0);
    if (s->vstream < 0) {
        delete s;
        return nullptr;
    }
    AVStream *vst = s->ic->streams[s->vstream];
    s->vtb = vst->time_base;
    s->rotation_deg = detect_rotation_deg(vst, "auto");

    const AVCodec *codec = avcodec_find_decoder(vst->codecpar->codec_id);
    if (!codec) { delete s; return nullptr; }
    s->dec = avcodec_alloc_context3(codec);
    if (!s->dec || avcodec_parameters_to_context(s->dec, vst->codecpar) < 0) {
        delete s;
        return nullptr;
    }
    if ((codec->capabilities & AV_CODEC_CAP_SLICE_THREADS) != 0) {
        s->dec->thread_type = FF_THREAD_SLICE;
        s->dec->thread_count = 4;
    } else {
        s->dec->thread_count = 2;
    }
    if (avcodec_open2(s->dec, codec, nullptr) < 0) {
        delete s;
        return nullptr;
    }
    s->pkt = av_packet_alloc();
    s->recv = av_frame_alloc();
    s->cand = av_frame_alloc();
    if (!s->pkt || !s->recv || !s->cand) {
        delete s;
        return nullptr;
    }
    s->kind = StudioSession::Kind::kFfmpeg;
    return s;
}

int studio_read_frame_rgba16f(StudioSession *sess, int64_t at_us,
                              int max_w, bool fast_preview,
                              uint8_t *out_rgba16f, size_t out_cap,
                              int out_meta[4]) {
    if (!sess || !out_rgba16f || !out_meta || out_cap < 32) return -EINVAL;
    std::lock_guard<std::mutex> lk(sess->mu);

    const uint32_t req_max_w = (max_w > 0) ? static_cast<uint32_t>(std::min(max_w, 4096)) : 0u;

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    if (sess->kind == StudioSession::Kind::kMcraw) {
        const size_t nframes = static_cast<size_t>(sess->mcraw_info.nb_frames);
        if (nframes == 0) return -EIO;
        size_t idx = 0;
        if (at_us < 0) {
            const uint64_t fidx = static_cast<uint64_t>(-(at_us + 1));
            idx = (fidx >= nframes) ? (nframes - 1) : static_cast<size_t>(fidx);
        } else {
            const double fps = (sess->mcraw_info.fps_num > 0 && sess->mcraw_info.fps_den > 0)
                                   ? (double)sess->mcraw_info.fps_num / (double)sess->mcraw_info.fps_den
                                   : 25.0;
            const long long f = std::llround(((double)at_us / 1000000.0) * fps);
            idx = (f <= 0) ? 0 : ((size_t)f >= nframes ? nframes - 1 : (size_t)f);
        }
        char merr[256] = {0};
        size_t bsz = 0;
        if (prf_rs_mcraw_frame_blob_size(sess->mcraw, idx, &bsz, merr, sizeof(merr)) != PRF_RS_OK ||
            bsz == 0) {
            return -EIO;
        }
        sess->raw_buf.resize(bsz);
        size_t written = 0;
        if (prf_rs_mcraw_read_frame_blob_into(sess->mcraw, idx, sess->raw_buf.data(),
                                              sess->raw_buf.size(), &written, merr,
                                              sizeof(merr)) != PRF_RS_OK) {
            return -EIO;
        }
        PrfRsFrameMeta meta{};
        const int32_t rc = prf_rs_decode_mcraw_rgba16f(
            sess->rs_sess, sess->mcraw, sess->raw_buf.data(), written,
            fast_preview ? 1 : 0, req_max_w, out_rgba16f, out_cap,
            &meta, merr, sizeof(merr));
        if (rc != PRF_RS_OK) {
            return (rc == PRF_RS_NOMEM) ? -ENOMEM : -EIO;
        }
        out_meta[0] = static_cast<int>(meta.out_w);
        out_meta[1] = static_cast<int>(meta.out_h);
        out_meta[2] = 1; // unclipped linear RAW RGBA16F
        out_meta[3] = 0;
        return 0;
    }

    if (sess->kind == StudioSession::Kind::kDngZip) {
        const size_t nframes = sess->dngzip.frame_count();
        if (nframes == 0) return -EIO;
        size_t idx = (at_us <= 0) ? 0 : static_cast<size_t>(at_us);
        if (idx >= nframes) idx = nframes - 1;
        std::string derr;
        if (sess->dngzip.read_frame(idx, sess->raw_buf, derr) != 0) {
            return -EIO;
        }
        PrfRsFrameMeta meta{};
        char rerr[256] = {0};
        const int32_t rc = prf_rs_decode_dng_rgba16f(
            sess->rs_sess, sess->raw_buf.data(), sess->raw_buf.size(),
            fast_preview ? 1 : 0, req_max_w, out_rgba16f, out_cap,
            &meta, rerr, sizeof(rerr));
        if (rc != PRF_RS_OK) {
            return (rc == PRF_RS_NOMEM) ? -ENOMEM : -EIO;
        }
        out_meta[0] = static_cast<int>(meta.out_w);
        out_meta[1] = static_cast<int>(meta.out_h);
        out_meta[2] = 1; // unclipped linear RAW RGBA16F
        out_meta[3] = 0;
        return 0;
    }
#endif

    // FFmpeg video session (Apple ProRes / fallback containers)
    if (!sess->ic || !sess->dec) return -EINVAL;
    const AVRational utb{1, AV_TIME_BASE};
    const int64_t target_us = std::max<int64_t>(0, at_us);
    const bool seq_forward = (sess->last_pts_us != INT64_MIN &&
                              target_us >= sess->last_pts_us &&
                              (target_us - sess->last_pts_us) <= 600000LL);
    if (!seq_forward) {
        const int64_t target_ts = av_rescale_q(target_us, utb, sess->vtb);
        av_seek_frame(sess->ic, sess->vstream, target_ts, AVSEEK_FLAG_BACKWARD);
        avcodec_flush_buffers(sess->dec);
        sess->last_pts_us = INT64_MIN;
    }

    const int64_t want_ts = av_rescale_q(target_us, utb, sess->vtb);
    bool have = false;
    bool have_packet = false;
    bool flushed = false;
    int stall = 0;
    av_frame_unref(sess->cand);

    while (!have) {
        bool progressed = false;
        if (!have_packet && !flushed) {
            const int r = av_read_frame(sess->ic, sess->pkt);
            if (r < 0) {
                if (r == AVERROR_EOF) {
                    const int fr = avcodec_send_packet(sess->dec, nullptr);
                    if (fr >= 0 || fr == AVERROR_EOF) { flushed = true; progressed = true; }
                    else if (fr != AVERROR(EAGAIN)) break;
                } else {
                    break;
                }
            } else if (sess->pkt->stream_index != sess->vstream) {
                av_packet_unref(sess->pkt);
                progressed = true;
            } else {
                have_packet = true;
                progressed = true;
            }
        }
        if (have_packet) {
            const int sr = avcodec_send_packet(sess->dec, sess->pkt);
            if (sr >= 0) {
                av_packet_unref(sess->pkt);
                have_packet = false;
                progressed = true;
            } else if (sr != AVERROR(EAGAIN)) {
                av_packet_unref(sess->pkt);
                have_packet = false;
                progressed = true;
            }
        }
        for (;;) {
            const int r2 = avcodec_receive_frame(sess->dec, sess->recv);
            if (r2 < 0) break;
            progressed = true;
            av_frame_unref(sess->cand);
            if (av_frame_ref(sess->cand, sess->recv) < 0) {
                av_frame_unref(sess->recv);
                continue;
            }
            av_frame_unref(sess->recv);
            if (sess->cand->width <= 0) continue;
            const int64_t ts = (sess->cand->best_effort_timestamp != AV_NOPTS_VALUE)
                                   ? sess->cand->best_effort_timestamp : 0;
            sess->last_pts_us = av_rescale_q(ts, sess->vtb, utb);
            if (ts >= want_ts) { have = true; break; }
        }
        if (flushed && !have_packet) break;
        if (!progressed && ++stall > 8) break;
    }

    if (sess->cand->width <= 0 || sess->cand->height <= 0) return -EIO;

    int dw = sess->cand->width;
    int dh = sess->cand->height;
    const int lim = (req_max_w > 0) ? static_cast<int>(req_max_w) : 0;
    if (lim > 0 && (dw > lim || dh > lim)) {
        if (dw >= dh) {
            dw = lim;
            dh = static_cast<int>((int64_t)sess->cand->height * lim / sess->cand->width);
        } else {
            dh = lim;
            dw = static_cast<int>((int64_t)sess->cand->width * lim / sess->cand->height);
        }
    }
    dw = std::max(2, dw & ~1);
    dh = std::max(2, dh & ~1);

    const size_t need_bytes = static_cast<size_t>(dw) * static_cast<size_t>(dh) * 8u;
    if (out_cap < need_bytes) return -ENOMEM;

    const bool hi_bit = studio_pix_depth((enum AVPixelFormat)sess->cand->format) >= 10;
    const enum AVPixelFormat dst_fmt = hi_bit ? AV_PIX_FMT_RGBA64LE : AV_PIX_FMT_RGBA;
    if (!sess->sws || sess->sws_src_w != sess->cand->width || sess->sws_src_h != sess->cand->height ||
        sess->sws_dst_w != dw || sess->sws_dst_h != dh ||
        sess->sws_src_fmt != (enum AVPixelFormat)sess->cand->format ||
        sess->sws_dst_fmt != dst_fmt) {
        sess->sws = sws_getCachedContext(
            sess->sws,
            sess->cand->width, sess->cand->height, (enum AVPixelFormat)sess->cand->format,
            dw, dh, dst_fmt,
            fast_preview ? SWS_FAST_BILINEAR : SWS_BILINEAR,
            nullptr, nullptr, nullptr);
        if (!sess->sws) return -ENOMEM;
        sess->sws_src_w = sess->cand->width;
        sess->sws_src_h = sess->cand->height;
        sess->sws_dst_w = dw;
        sess->sws_dst_h = dh;
        sess->sws_src_fmt = (enum AVPixelFormat)sess->cand->format;
        sess->sws_dst_fmt = dst_fmt;
    }

    // 对齐输入色彩矩阵与量化范围（如 Apple Log ProRes BT.2020nc / HD BT.709 TV range），
    // 防止 swscale 默认走 BT.601 造成 Studio 监视器偏色或灰阶抬升。
    int sws_cs = SWS_CS_ITU601;
    switch (sess->cand->colorspace) {
        case AVCOL_SPC_BT709:
            sws_cs = SWS_CS_ITU709;
            break;
        case AVCOL_SPC_BT2020_NCL:
        case AVCOL_SPC_BT2020_CL:
            sws_cs = SWS_CS_BT2020;
            break;
        default:
            sws_cs = (sess->cand->width >= 1280 || sess->cand->height >= 720)
                         ? SWS_CS_ITU709
                         : SWS_CS_ITU601;
            break;
    }
    const int src_full_range = (sess->cand->color_range == AVCOL_RANGE_JPEG) ? 1 : 0;
    const int *inv_table = sws_getCoefficients(sws_cs);
    const int *table = sws_getCoefficients(SWS_CS_ITU709);
    if (inv_table && table) {
        sws_setColorspaceDetails(sess->sws, inv_table, src_full_range,
                                 table, 1, 0, 1 << 16, 1 << 16);
    }

    const int tmp_stride = dw * (hi_bit ? 8 : 4);
    sess->rgb_tmp.resize(static_cast<size_t>(tmp_stride) * static_cast<size_t>(dh));
    uint8_t *dst_planes[4] = { sess->rgb_tmp.data(), nullptr, nullptr, nullptr };
    int dst_lines[4] = { tmp_stride, 0, 0, 0 };
    sws_scale(sess->sws, sess->cand->data, sess->cand->linesize, 0, sess->cand->height,
              dst_planes, dst_lines);

    uint16_t *out16 = reinterpret_cast<uint16_t *>(out_rgba16f);
    const size_t total_px = static_cast<size_t>(dw) * static_cast<size_t>(dh);
    constexpr uint16_t kOneF16 = 0x3C00u;
    if (hi_bit) {
        const uint16_t *src16 = reinterpret_cast<const uint16_t *>(sess->rgb_tmp.data());
        constexpr float kInv65535 = 1.0f / 65535.0f;
        for (size_t i = 0; i < total_px; ++i) {
            out16[i * 4 + 0] = studio_f32_to_f16(static_cast<float>(src16[i * 4 + 0]) * kInv65535);
            out16[i * 4 + 1] = studio_f32_to_f16(static_cast<float>(src16[i * 4 + 1]) * kInv65535);
            out16[i * 4 + 2] = studio_f32_to_f16(static_cast<float>(src16[i * 4 + 2]) * kInv65535);
            out16[i * 4 + 3] = kOneF16;
        }
    } else {
        const uint8_t *src8 = sess->rgb_tmp.data();
        const uint16_t *lut = u8_to_f16_lut();
        for (size_t i = 0; i < total_px; ++i) {
            out16[i * 4 + 0] = lut[src8[i * 4 + 0]];
            out16[i * 4 + 1] = lut[src8[i * 4 + 1]];
            out16[i * 4 + 2] = lut[src8[i * 4 + 2]];
            out16[i * 4 + 3] = kOneF16;
        }
    }

    out_meta[0] = dw;
    out_meta[1] = dh;
    out_meta[2] = 0; // display/log-encoded RGB (not raw linear)
    out_meta[3] = sess->rotation_deg;
    return 0;
}

void studio_close_session(StudioSession *sess) {
    delete sess;
}

} // namespace proresforge
