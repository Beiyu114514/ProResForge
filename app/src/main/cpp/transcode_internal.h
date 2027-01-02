// transcode_internal.h
//
// transcode 模块内部契约(仅 app/src/main/cpp 内部使用,不进 JNI/Java 契约):
// run_transcode 的辅助子系统按职责拆分为多个编译单元,共享这里的类型与声明:
//
//   transcode.cpp           取消状态 + 小工具 + DNG 并行定参 + run_transcode 主流程
//   transcode_io.cpp        fd / 内存 AVIOContext(pread/pwrite,SAF 零拷贝)
//   transcode_faststart.cpp MP4/MOV moov 前置重写与搬移
//   transcode_encoder.cpp   编码器家族 / fallback chain / 码率估算 / 封装兼容性
//   transcode_filter.cpp    视频 filtergraph 描述串 + HDR→SDR Hable + FilmFx 帧处理
//   transcode_pipe.cpp      视频管线上下文(解码→滤镜→编码→写盘)
//   transcode_audio.cpp     音频管线(AAC 重采样/滤镜编码/多轨)
//   transcode_raw.cpp       Rust 条带融合引擎的 RAW / mcraw / ProRes / LUT 辅助
//
// 所有声明位于 namespace proresforge 内;跨单元函数不得再加 static/匿名命名空间。
#ifndef PRORESFORGE_TRANSCODE_INTERNAL_H
#define PRORESFORGE_TRANSCODE_INTERNAL_H

#include "transcode.h"
#include "dngzip.h"
#include "dngframeq.h"
#include "pf_tuning.h"
#include "pf_filtergraph.h"
#include "pf_color_ref.h"
#include "pf_encpump.h"
#include "gpu_caps.h"
#include "gpu_pipeline.h"
#include "hw_encoder.h"
#include "hw_mux_bridge.h"
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
#include "prf_dng_rs.h"
#endif

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cmath>
#include <string>
#include <vector>
#include <utility>
#include <limits>
#include <thread>
#include <mutex>
#include <new>

#include <unistd.h>
#include <errno.h>
#if defined(__ANDROID__)
#include <sched.h>
#endif

extern "C" {
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersrc.h>
#include <libavfilter/buffersink.h>
#include <libavutil/opt.h>
#include <libavutil/avutil.h>
#include <libavutil/mem.h>
#include <libavutil/imgutils.h>
#include <libavutil/display.h>
#include <libavutil/channel_layout.h>
#include <libavutil/audio_fifo.h>
#include <libavutil/error.h>
#include <libavutil/pixdesc.h>
#include <libavcodec/bsf.h>
#include <libswresample/swresample.h>
}

namespace proresforge {

// ---------------------------------------------------------------------------
// 小工具(inline,各编译单元共享)
// ---------------------------------------------------------------------------
inline int round_down_even(int v) { return v & ~1; }

inline int pix_depth(enum AVPixelFormat f)
{
    const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(f);
    return d ? d->comp[0].depth : 8;
}

// 进度上报:frames 由调用方传入(Pipe::frames),这里不持有计数状态
struct Reporter {
    const TranscodeParams *p = nullptr;
    int64_t total = -1;

    void operator()(int pct, const char *stage, int64_t frames) const
    {
        if (p && p->on_progress) p->on_progress(pct, stage, frames, total, p->user);
    }
};

// ---------------------------------------------------------------------------
// transcode_faststart.cpp
// ---------------------------------------------------------------------------
// faststart 失败点(P1-03 可观测性):point = 阶段内的具体步骤;
// err != 0 = 相关 errno(IO 类失败点),0 = 不适用(参数/结构/自检类)。
struct FaststartFail {
    const char *point = "unknown";
    int err = 0;
};

// 把顶层 moov 挪到 ftyp 之后;失败/异常返回 false,调用方保持原文件即可。
bool faststart_move_moov(FdIoCtx *oc, FaststartFail *fail = nullptr);

// 输出 fd 的当前文件长度(真实字节数);失败返回 -1。
int64_t out_fd_len(int fd);

// ---------------------------------------------------------------------------
// transcode_encoder.cpp(契约 §3.2 fallback chain)
// ---------------------------------------------------------------------------
struct Family {
    const char *name;      // 契约 vcodec 值
    const char *chain[4];  // avcodec_find_encoder_by_name 顺序,nullptr 结尾
    const char *container; // 输出容器名
};

extern const Family kFamilies[4];

const Family *family_of(const std::string &vcodec);
std::vector<std::string> build_chain(const Family *f, const std::string &vcodec);
bool codec_supports(const AVCodec *c, enum AVPixelFormat f);
enum AVPixelFormat codec_best_fmt(const AVCodec *c);
const AVCodec *pick_video_encoder(const std::vector<std::string> &chain,
                                  enum AVPixelFormat want, enum AVPixelFormat *fmt);
int64_t estimate_mc_bitrate(int64_t src_bps, int crf, int w, int h, int fps);
bool container_takes_audio(const AVOutputFormat *ofmt, enum AVCodecID id);

// ---------------------------------------------------------------------------
// transcode_filter.cpp(契约 §7 / Studio Hable / FilmFx)
// ---------------------------------------------------------------------------
std::string build_descr(const proresforge::Spec &spec, int fps_num, int fps_den,
                        enum AVPixelFormat out_fmt, int rotation,
                        bool need_scale, int out_w, int out_h,
                        bool skip_lut = false,
                        const PfEditSpec *edit = nullptr,
                        int pre_straighten_w = 0,
                        int pre_straighten_h = 0);

bool pf_supports_yuv_post_fx(int fmt);
void pf_apply_tonemap_hable_frame(AVFrame *f, HdrTransferRef trc);
void pf_apply_fx_frame(AVFrame *f, const PfFx &fx, uint32_t frame_idx);

// ---------------------------------------------------------------------------
// transcode_pipe.cpp — 管线上下文(解码→filter→编码→写盘)
// ---------------------------------------------------------------------------
struct Pipe {
    AVFormatContext *oc = nullptr;
    AVFormatContext *ic = nullptr;
    AVCodecContext *dec = nullptr;
    AVCodecContext *enc = nullptr;
    AVFilterGraph *g = nullptr;
    AVFilterContext *fsrc = nullptr;
    AVFilterContext *fsink = nullptr;
    AVRational sink_tb{0, 1};
    AVRational enc_tb{1, 25};
    AVStream *vost = nullptr;
    AVFrame *dframe = nullptr;
    AVFrame *sframe = nullptr;
    AVPacket *pkt = nullptr; // 视频编码输出
    int64_t last_pts = AV_NOPTS_VALUE; // 编码器 time_base 下上一帧 pts(见 encode_out 注释)
    int64_t synth_pts = 0;   // 源缺 pts 时的合成帧号
    int64_t frames = 0;
    int64_t total = -1;
    int64_t duration_us = 0;
    int fps_num = 25;
    int fps_den = 1;
    bool trim_active = false;
    int64_t trim_start_us = 0;
    int64_t trim_end_us = 0;
    bool trim_done = false;
    bool tonemap_active = false;
    HdrTransferRef src_hdr_trc = HdrTransferRef::kNone;
    PfFx fx;
    AVRational src_vtb{1, 25};
    Reporter rep;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    PrfRsLut *rs_lut = nullptr;
    int32_t rs_lut_pix_fmt = PRF_RS_PIXFMT_YUV420P;
    int32_t rs_lut_default_cs = PRF_RS_CS_BT709;
    PrfRsSession *rs_prores_sess = nullptr;
    int32_t rs_prores_pix_fmt = PRF_RS_PIXFMT_YUV422P10LE;
    uint8_t rs_prores_cprim = 2;
    uint8_t rs_prores_ctrc = 2;
    uint8_t rs_prores_cspace = 2;
#endif
};

int encode_out(Pipe *p);
int drain_graph(Pipe *p);
int push_frame(Pipe *p, AVFrame *f, bool keep);
int push_decoded(Pipe *p);
int pump_decoder(Pipe *p);

// ---------------------------------------------------------------------------
// transcode_audio.cpp — 音频(aac 路径与多轨)
// ---------------------------------------------------------------------------
struct APipe {
    AVFormatContext *oc = nullptr;
    AVCodecContext *dec = nullptr;
    AVCodecContext *enc = nullptr;
    SwrContext *swr = nullptr;
    AVAudioFifo *afifo = nullptr; // 重采样样本缓冲:AAC 只收整帧,靠它攒样本
    AVStream *ost = nullptr;
    AVStream *ist = nullptr;
    AVFrame *fin = nullptr;
    AVFrame *fout = nullptr;
    AVPacket *pkt = nullptr;
    int64_t last_out_pts = 0;
    bool pts_init = false;
    bool trim_active = false;
    int64_t trim_start_us = 0;
    int64_t trim_end_us = 0;
    bool trim_done = false;
    AVFilterGraph *afg = nullptr;
    AVFilterContext *afsrc = nullptr;
    AVFilterContext *afsink = nullptr;
    AVFrame *ffilt = nullptr;
};

struct ExtraAudioTrack {
    int ist_idx = -1;
    AVStream *ist = nullptr;
    AVStream *ost = nullptr;
    AVBSFContext *bsf = nullptr;
    bool copy = false;
    bool aac = false;
    APipe ap;
};

void extra_audio_track_free(ExtraAudioTrack &t);
int aac_init_audio_filter(APipe *a, const std::string &af_descr);
int aac_emit_fifo(APipe *a, bool allow_partial);
int aac_encode_frame(APipe *a, AVFrame *f);
int aac_flush_resample(APipe *a);
int aac_drain_audio_filter(APipe *a, bool allow_partial);
int pump_audio_dec(APipe *a);

// ---------------------------------------------------------------------------
// transcode_raw.cpp — Rust 条带融合引擎辅助
// ---------------------------------------------------------------------------
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
struct PrfRsGuard {
    PrfRsSession *sess = nullptr;
    ~PrfRsGuard() { reset(); }
    void reset() {
        if (sess) {
            prf_rs_session_destroy(sess);
            sess = nullptr;
        }
    }
};

struct PrfRsMcrawGuard {
    PrfRsMcraw *mc = nullptr;
    ~PrfRsMcrawGuard() { reset(); }
    void reset() {
        if (mc) {
            prf_rs_mcraw_close(mc);
            mc = nullptr;
        }
    }
};

struct PrfRsLutGuard {
    PrfRsLut *lut = nullptr;
    ~PrfRsLutGuard() { reset(); }
    void reset() {
        if (lut) {
            prf_rs_lut_destroy(lut);
            lut = nullptr;
        }
    }
};

int32_t resolve_rs_color_space(enum AVColorSpace cs);
int mcraw_read_frame_blob(const PrfRsMcraw *mc, size_t idx,
                          std::vector<uint8_t> &out, std::string &err);
int dng_decode_to_gbrp16_frame_rs(PrfRsSession *sess,
                                  const uint8_t *dng_bytes, size_t dng_len,
                                  DngQuality dngq, AVFrame *avf,
                                  int &out_w, int &out_h, std::string &err,
                                  std::atomic<int64_t> *pool_hits,
                                  std::atomic<int64_t> *pool_misses);
int mcraw_decode_to_gbrp16_frame(PrfRsSession *sess, const PrfRsMcraw *mc,
                                 const uint8_t *blob, size_t blob_len,
                                 DngQuality dngq, AVFrame *avf,
                                 int &out_w, int &out_h, std::string &err,
                                 std::atomic<int64_t> *pool_hits,
                                 std::atomic<int64_t> *pool_misses);
bool map_rust_prores_profile(const std::string &profile,
                             enum AVPixelFormat want_fmt,
                             int32_t &rs_profile,
                             int &av_profile);
bool map_rust_pix_fmt(enum AVPixelFormat fmt, int32_t &out_rs_fmt);
#endif

// ---------------------------------------------------------------------------
// transcode.cpp — DNG 并行解码定参(dngthreads/dngdepth)
// ---------------------------------------------------------------------------
struct DngParallel {
    int nthreads = 1;
    int depth = 2;
    int64_t mem_avail_bytes = 0;
    int64_t budget_bytes = 0;
};

DngParallel dng_parallel_params(int spec_threads, int spec_depth, int w, int h);

// 阶段 1 统一单池帧载体(DNG zip / mcraw 直写 AV_PIX_FMT_GBRP16LE AVFrame)
struct DngAvFrame {
    std::vector<uint8_t> raw;   ///< zip 里读出的原始 DNG 字节(压缩态,容量跨轮复用)
    AVFrame *avf = nullptr;     ///< gbrp16le 帧缓冲(由 av_frame_free 回收)
    int w = 0;
    int h = 0;

    DngAvFrame() = default;
    ~DngAvFrame() { if (avf) av_frame_free(&avf); }

    DngAvFrame(const DngAvFrame &) = delete;
    DngAvFrame &operator=(const DngAvFrame &) = delete;

    DngAvFrame(DngAvFrame &&o) noexcept
        : raw(std::move(o.raw)), avf(o.avf), w(o.w), h(o.h) {
        o.avf = nullptr;
        o.w = 0;
        o.h = 0;
    }

    DngAvFrame &operator=(DngAvFrame &&o) noexcept {
        if (this != &o) {
            raw = std::move(o.raw);
            if (avf) av_frame_free(&avf);
            avf = o.avf;
            o.avf = nullptr;
            w = o.w;
            h = o.h;
            o.w = 0;
            o.h = 0;
        }
        return *this;
    }

    friend void swap(DngAvFrame &a, DngAvFrame &b) noexcept {
        a.raw.swap(b.raw);
        std::swap(a.avf, b.avf);
        std::swap(a.w, b.w);
        std::swap(a.h, b.h);
    }
};

} // namespace proresforge

#endif // PRORESFORGE_TRANSCODE_INTERNAL_H
