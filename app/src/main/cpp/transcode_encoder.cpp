// transcode_encoder.cpp —— 由 transcode.cpp 按职责拆出的编译单元(内部声明见 transcode_internal.h)

#include "transcode_internal.h"

namespace proresforge {

// ---------------------------------------------------------------------------
// 编码器选择(契约 §3.2 fallback chain)
// ---------------------------------------------------------------------------
const Family kFamilies[] = {
    {"h264", {"h264_mediacodec", "libx264", nullptr}, "mp4"},
    {"hevc", {"hevc_mediacodec", "libx265", nullptr}, "mp4"},
    {"vp9", {"libvpx-vp9", nullptr}, "webm"},
    {"prores", {"prores_ks", nullptr}, "mov"},
};

std::string lower(const std::string &s)
{
    std::string o;
    o.reserve(s.size());
    for (size_t i = 0; i < s.size(); i++) o += (char)tolower((unsigned char)s[i]);
    return o;
}

// 契约 vcodec 常见写法归一到上面四个家族;nullptr = 未知
const Family *family_of(const std::string &vcodec)
{
    std::string v = lower(vcodec);
    if (v == "h264" || v == "h.264" || v == "avc" || v == "libx264" || v == "x264" ||
        v == "h264_mediacodec")
        return &kFamilies[0];
    if (v == "hevc" || v == "h.265" || v == "h265" || v == "libx265" || v == "x265" ||
        v == "hevc_mediacodec")
        return &kFamilies[1];
    if (v == "vp9" || v == "libvpx-vp9" || v == "libvpx") return &kFamilies[2];
    if (v == "prores" || v == "prores_ks" || v == "proresks") return &kFamilies[3];
    return nullptr;
}

// 用户显式写了某个编码器名时,把它排到链首(尊重显式选择)
std::vector<std::string> build_chain(const Family *f, const std::string &vcodec)
{
    std::vector<std::string> chain;
    std::string v = lower(vcodec);
    for (int i = 0; f->chain[i]; i++) {
        std::string n(f->chain[i]);
        if (n == v && (chain.empty() || chain[0] != v)) chain.insert(chain.begin(), v);
        else chain.push_back(n);
    }
    if (chain.empty()) chain.push_back(f->chain[0]);
    return chain;
}

bool codec_supports(const AVCodec *c, enum AVPixelFormat f)
{
    if (!c->pix_fmts) return true; // 未声明则信任
    for (const enum AVPixelFormat *p = c->pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == f) return true;
    }
    return false;
}

enum AVPixelFormat codec_best_fmt(const AVCodec *c)
{
    static const enum AVPixelFormat pri[] = {
        AV_PIX_FMT_YUV420P,     AV_PIX_FMT_YUV420P10LE, AV_PIX_FMT_YUV422P,
        AV_PIX_FMT_YUV422P10LE, AV_PIX_FMT_YUV444P10LE, AV_PIX_FMT_NV12,
        AV_PIX_FMT_YUVJ420P,
    };
    if (!c->pix_fmts) return AV_PIX_FMT_YUV420P;
    for (size_t i = 0; i < sizeof(pri) / sizeof(pri[0]); i++) {
        if (codec_supports(c, pri[i])) return pri[i];
    }
    return AV_PIX_FMT_NONE;
}

// 依 fallback chain 找编码器,实际像素格式写回 *fmt
const AVCodec *pick_video_encoder(const std::vector<std::string> &chain,
                                  enum AVPixelFormat want, enum AVPixelFormat *fmt)
{
    *fmt = AV_PIX_FMT_NONE;
    // 第一轮:优先满足请求的 pixfmt
    for (size_t i = 0; i < chain.size(); i++) {
        const AVCodec *c = avcodec_find_encoder_by_name(chain[i].c_str());
        if (!c) continue;
        if (want != AV_PIX_FMT_NONE && codec_supports(c, want)) {
            *fmt = want;
            return c;
        }
    }
    // 第二轮:允许降到该编码器支持的格式(保证出片)
    for (size_t i = 0; i < chain.size(); i++) {
        const AVCodec *c = avcodec_find_encoder_by_name(chain[i].c_str());
        if (!c) continue;
        enum AVPixelFormat f = codec_best_fmt(c);
        if (f != AV_PIX_FMT_NONE) {
            *fmt = f;
            return c;
        }
    }
    return nullptr;
}

// crf → mediacodec 目标码率(契约 §3.2:18→0.35 / 23→0.18 / 28→0.10 线性插值)
int64_t estimate_mc_bitrate(int64_t src_bps, int crf, int w, int h, int fps)
{
    return hw_estimate_bitrate(src_bps, crf, w, h, fps);
}

bool container_takes_audio(const AVOutputFormat *ofmt, enum AVCodecID id)
{
    if (!ofmt) return false;
    return avformat_query_codec(ofmt, id, FF_COMPLIANCE_NORMAL) == 1;
}

} // namespace proresforge
