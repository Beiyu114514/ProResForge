// transcode_raw.cpp —— 由 transcode.cpp 按职责拆出的编译单元(内部声明见 transcode_internal.h)

#include "transcode_internal.h"

namespace proresforge {

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
// AVColorSpace -> Rust 引擎色彩空间枚举(普通视频 NEON LUT / ProRes 直出共用)。
int32_t resolve_rs_color_space(enum AVColorSpace cs)
{
    switch (cs) {
        case AVCOL_SPC_BT2020_NCL:
        case AVCOL_SPC_BT2020_CL:
            return PRF_RS_CS_BT2020;
        case AVCOL_SPC_BT470BG:
        case AVCOL_SPC_SMPTE170M:
            return PRF_RS_CS_BT601;
        default:
            return PRF_RS_CS_BT709;
    }
}

int mcraw_read_frame_blob(const PrfRsMcraw *mc, size_t idx,
                                 std::vector<uint8_t> &out, std::string &err)
{
    size_t sz = 0;
    char merr[256] = {0};
    if (prf_rs_mcraw_frame_blob_size(mc, idx, &sz, merr, sizeof(merr)) != PRF_RS_OK || sz == 0) {
        err = merr[0] ? merr : "mcraw frame blob size failed";
        return -1;
    }
    out.resize(sz);
    size_t written = 0;
    if (prf_rs_mcraw_read_frame_blob_into(mc, idx, out.data(), out.size(),
                                          &written, merr, sizeof(merr)) != PRF_RS_OK) {
        err = merr[0] ? merr : "mcraw frame blob read failed";
        return -1;
    }
    out.resize(written);
    return 0;
}

int dng_decode_to_gbrp16_frame_rs(PrfRsSession *sess,
                                         const uint8_t *dng_bytes, size_t dng_len,
                                         DngQuality dngq, AVFrame *avf,
                                         int &out_w, int &out_h, std::string &err,
                                         std::atomic<int64_t> *pool_hits,
                                         std::atomic<int64_t> *pool_misses)
{
    char derr[256] = {0};
    PrfRsFrameMeta pmeta{};
    if (prf_rs_probe_dng(sess, dng_bytes, dng_len, &pmeta, derr, sizeof(derr)) != PRF_RS_OK) {
        err = derr[0] ? derr : "dng probe failed";
        return -1;
    }
    const int dw = (dngq == DngQuality::FAST)
                       ? (int)std::max<uint32_t>(2, pmeta.raw_w / 2)
                       : (int)pmeta.raw_w;
    const int dh = (dngq == DngQuality::FAST)
                       ? (int)std::max<uint32_t>(2, pmeta.raw_h / 2)
                       : (int)pmeta.raw_h;
    if (avf->buf[0] && av_frame_is_writable(avf) &&
        avf->format == AV_PIX_FMT_GBRP16LE && avf->width == dw && avf->height == dh) {
        if (pool_hits) pool_hits->fetch_add(1, std::memory_order_relaxed);
    } else {
        av_frame_unref(avf);
        avf->format = AV_PIX_FMT_GBRP16LE;
        avf->width = dw;
        avf->height = dh;
        if (av_frame_get_buffer(avf, 32) < 0) {
            err = "dng: av_frame_get_buffer failed";
            return -1;
        }
        if (pool_misses) pool_misses->fetch_add(1, std::memory_order_relaxed);
    }
    PrfRsFrameMeta dmeta{};
    if (prf_rs_decode_dng_gbrp16(
            sess, dng_bytes, dng_len, 0,
            avf->data[0], (size_t)avf->linesize[0],
            avf->data[1], (size_t)avf->linesize[1],
            avf->data[2], (size_t)avf->linesize[2],
            &dmeta, derr, sizeof(derr)) != PRF_RS_OK) {
        err = derr[0] ? derr : "dng gbrp16 decode failed";
        return -1;
    }
    out_w = (int)dmeta.out_w;
    out_h = (int)dmeta.out_h;
    return 0;
}

int mcraw_decode_to_gbrp16_frame(PrfRsSession *sess, const PrfRsMcraw *mc,
                                        const uint8_t *blob, size_t blob_len,
                                        DngQuality dngq, AVFrame *avf,
                                        int &out_w, int &out_h, std::string &err,
                                        std::atomic<int64_t> *pool_hits,
                                        std::atomic<int64_t> *pool_misses)
{
    char merr[256] = {0};
    PrfRsFrameMeta pmeta{};
    if (prf_rs_probe_mcraw(sess, mc, blob, blob_len, &pmeta, merr, sizeof(merr)) != PRF_RS_OK) {
        err = merr[0] ? merr : "mcraw probe failed";
        return -1;
    }
    const int dw = (dngq == DngQuality::FAST)
                       ? (int)std::max<uint32_t>(2, pmeta.raw_w / 2)
                       : (int)pmeta.raw_w;
    const int dh = (dngq == DngQuality::FAST)
                       ? (int)std::max<uint32_t>(2, pmeta.raw_h / 2)
                       : (int)pmeta.raw_h;
    if (avf->buf[0] && av_frame_is_writable(avf) &&
        avf->format == AV_PIX_FMT_GBRP16LE && avf->width == dw && avf->height == dh) {
        if (pool_hits) pool_hits->fetch_add(1, std::memory_order_relaxed);
    } else {
        av_frame_unref(avf);
        avf->format = AV_PIX_FMT_GBRP16LE;
        avf->width = dw;
        avf->height = dh;
        if (av_frame_get_buffer(avf, 32) < 0) {
            err = "mcraw: av_frame_get_buffer failed";
            return -1;
        }
        if (pool_misses) pool_misses->fetch_add(1, std::memory_order_relaxed);
    }
    PrfRsFrameMeta dmeta{};
    if (prf_rs_decode_mcraw_gbrp16(
            sess, mc, blob, blob_len, 0,
            avf->data[0], (size_t)avf->linesize[0],
            avf->data[1], (size_t)avf->linesize[1],
            avf->data[2], (size_t)avf->linesize[2],
            &dmeta, merr, sizeof(merr)) != PRF_RS_OK) {
        err = merr[0] ? merr : "mcraw gbrp16 decode failed";
        return -1;
    }
    out_w = (int)dmeta.out_w;
    out_h = (int)dmeta.out_h;
    return 0;
}

bool map_rust_prores_profile(const std::string &profile,
                                    enum AVPixelFormat want_fmt,
                                    int32_t &rs_profile,
                                    int &av_profile)
{
    // Rust 条带融合引擎处理 ProRes 422(Proxy/LT/Standard/HQ) 与 ProRes 4444(ap4h 无 Alpha);
    // 仅带 Alpha 通道的 yuva444p10le 或 4444 XQ 回退 FFmpeg prores_ks。
    if (want_fmt == AV_PIX_FMT_YUVA444P10LE) {
        return false;
    }
    if (profile == "4444" || profile == "4" ||
        (profile.empty() && want_fmt == AV_PIX_FMT_YUV444P10LE)) {
        rs_profile = PRF_RS_PRORES_4444;
        av_profile = 4;
        return true;
    }
    if (profile.empty() || profile == "hq" || profile == "3") {
        rs_profile = PRF_RS_PRORES_HQ;
        av_profile = 3;
        return true;
    }
    if (profile == "standard" || profile == "2") {
        rs_profile = PRF_RS_PRORES_STANDARD;
        av_profile = 2;
        return true;
    }
    if (profile == "lt" || profile == "1") {
        rs_profile = PRF_RS_PRORES_LT;
        av_profile = 1;
        return true;
    }
    if (profile == "proxy" || profile == "0") {
        rs_profile = PRF_RS_PRORES_PROXY;
        av_profile = 0;
        return true;
    }
    return false;
}

bool map_rust_pix_fmt(enum AVPixelFormat fmt, int32_t &out_rs_fmt)
{
    switch (fmt) {
        case AV_PIX_FMT_YUV420P:     out_rs_fmt = PRF_RS_PIXFMT_YUV420P; return true;
        case AV_PIX_FMT_NV12:        out_rs_fmt = PRF_RS_PIXFMT_NV12; return true;
        case AV_PIX_FMT_YUV420P10LE: out_rs_fmt = PRF_RS_PIXFMT_YUV420P10LE; return true;
        case AV_PIX_FMT_YUV422P10LE: out_rs_fmt = PRF_RS_PIXFMT_YUV422P10LE; return true;
        case AV_PIX_FMT_YUV444P10LE: out_rs_fmt = PRF_RS_PIXFMT_YUV444P10LE; return true;
        default: return false;
    }
}
#endif

} // namespace proresforge
