// hw_encoder_abi.h —— 阶段 3 M3.3 HwSurfaceEncoder 纯 C++17 契约、ABI 常量与输出组装状态机
// (header-only，零 Android NDK / FFmpeg / Vulkan 编译期依赖，可直接在宿主单测)。
//
// 常量数值已逐项核对 Android NDK <media/NdkMediaCodec.h> / <media/NdkMediaFormat.h> /
// android.media.MediaFormat / MediaCodecInfo.CodecProfileLevel 及 Khronos egl.h。
#ifndef PRORESFORGE_HW_ENCODER_ABI_H
#define PRORESFORGE_HW_ENCODER_ABI_H

#include <algorithm>
#include <cerrno>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <functional>
#include <limits>
#include <string>
#include <vector>

namespace proresforge {

enum class HwVideoCodec {
    kAvc = 0,
    kHevc = 1,
};

enum class HwColorSpace {
    kBt709Sdr = 0,
    kBt2020Pq = 1,
    kBt2020Hlg = 2,
    kBt2020Unspecified = 3, ///< BT.2020 矩阵 + 未指定 transfer（如 Apple Log）
};

// MediaCodec / MediaFormat 稳定整数与字符串常量（不依赖编译期 NDK API level）
constexpr int32_t kColorFormatSurface = 0x7f000789;
constexpr int32_t kBitrateModeCq = 0;
constexpr int32_t kBitrateModeVbr = 1;
constexpr int32_t kBitrateModeCbr = 2;

constexpr int32_t kAvcProfileHigh = 8;
constexpr int32_t kHevcProfileMain = 1;
constexpr int32_t kHevcProfileMain10 = 2;

constexpr int32_t kColorStandardBt709 = 1;
constexpr int32_t kColorStandardBt2020 = 6;
constexpr int32_t kColorTransferLinear = 1;
constexpr int32_t kColorTransferSdr = 3;
constexpr int32_t kColorTransferSt2084 = 6;
constexpr int32_t kColorTransferHlg = 7;
constexpr int32_t kColorRangeFull = 1;
constexpr int32_t kColorRangeLimited = 2;

constexpr uint32_t kMediaCodecConfigureFlagEncode = 1;
constexpr uint32_t kBufferFlagKeyFrame = 1;
constexpr uint32_t kBufferFlagCodecConfig = 2;
constexpr uint32_t kBufferFlagEndOfStream = 4;
constexpr uint32_t kBufferFlagPartialFrame = 8;

constexpr int64_t kInfoTryAgainLater = -1;
constexpr int64_t kInfoOutputFormatChanged = -2;
constexpr int64_t kInfoOutputBuffersChanged = -3;

// MediaFormat key 字面量（NdkMediaFormat.h）
constexpr const char *kKeyMime = "mime";
constexpr const char *kKeyWidth = "width";
constexpr const char *kKeyHeight = "height";
constexpr const char *kKeyColorFormat = "color-format";
constexpr const char *kKeyBitRate = "bitrate";
constexpr const char *kKeyBitrateMode = "bitrate-mode";
constexpr const char *kKeyFrameRate = "frame-rate";
constexpr const char *kKeyIFrameInterval = "i-frame-interval";
constexpr const char *kKeyProfile = "profile";
constexpr const char *kKeyColorStandard = "color-standard";
constexpr const char *kKeyColorTransfer = "color-transfer";
constexpr const char *kKeyColorRange = "color-range";
constexpr const char *kKeyCsd0 = "csd-0";
constexpr const char *kKeyCsd1 = "csd-1";

// 与 <media/NdkMediaCodec.h> AMediaCodecBufferInfo 字段布局逐项一致
struct AMediaCodecBufferInfoAbi {
    int32_t offset = 0;
    int32_t size = 0;
    int64_t presentationTimeUs = 0;
    uint32_t flags = 0;
};

static_assert(offsetof(AMediaCodecBufferInfoAbi, offset) == 0, "offset mismatch");
static_assert(offsetof(AMediaCodecBufferInfoAbi, size) == 4, "size mismatch");
static_assert(offsetof(AMediaCodecBufferInfoAbi, presentationTimeUs) == 8, "pts mismatch");
static_assert(offsetof(AMediaCodecBufferInfoAbi, flags) == 16, "flags mismatch");

// Khronos EGL / EGL_ANDROID_recordable 稳定常量
constexpr int32_t kEglTrue = 1;
constexpr int32_t kEglRedSize = 0x3024;
constexpr int32_t kEglGreenSize = 0x3023;
constexpr int32_t kEglBlueSize = 0x3022;
constexpr int32_t kEglAlphaSize = 0x3021;
constexpr int32_t kEglSurfaceType = 0x3033;
constexpr int32_t kEglWindowBit = 0x0004;
constexpr int32_t kEglRenderableType = 0x3040;
constexpr int32_t kEglOpenglEs2Bit = 0x0004;
constexpr int32_t kEglOpenglEs3Bit = 0x0040;
constexpr int32_t kEglContextClientVersion = 0x3098;
constexpr int32_t kEglRecordableAndroid = 0x3142;
constexpr int32_t kEglNone = 0x3038;

// 编码器启动配置
struct HwEncoderConfig {
    HwVideoCodec codec = HwVideoCodec::kAvc;
    int width = 0;
    int height = 0;
    int fps_num = 30;
    int fps_den = 1;
    int64_t bitrate_bps = 0;          ///< 目标码率（bps），<=0 时校验拒绝
    int bitrate_mode = kBitrateModeVbr;
    float i_frame_interval_s = 2.0f;  ///< 关键帧间隔（秒），0=全 I 帧，>0 正常 GOP
    bool ten_bit = false;             ///< 仅 kHevc + API 33+ 尝试 Main10 Surface
    HwColorSpace color_space = HwColorSpace::kBt709Sdr;
    std::string codec_name;           ///< 非空则按名创建（createCodecByName）
    int64_t dequeue_timeout_us = 10000; ///< drain 轮询超时（10ms，保证取消响应）
    int64_t eos_stall_limit_us = 5000000; ///< EOS 后连续无输出上限（5s，防厂商挂死）
};

struct HwEncodedPacket {
    std::vector<uint8_t> data; ///< Annex-B 负载（含 start code）
    int64_t pts_us = 0;        ///< 单调递增微秒时间戳
    bool key_frame = false;
    uint32_t raw_flags = 0;
};

struct HwEncoderCallbacks {
    /// 参数集（Annex-B SPS/PPS 或 VPS/SPS/PPS）就绪时调用一次；返回 <0 中止 drain。
    std::function<int(const std::vector<uint8_t> &extradata_annexb)> on_config_data;
    /// 每个非配置视频包调用一次；返回 <0 中止 drain。
    std::function<int(const HwEncodedPacket &pkt)> on_packet;
    /// 可选日志回调（level: 0=debug, 1=info, 2=warn, 3=error）。
    std::function<void(int level, const char *msg)> on_log;
};

struct HwEncoderStats {
    uint64_t packets_out = 0;
    uint64_t keyframes_out = 0;
    uint64_t bytes_out = 0;
    uint64_t config_events = 0;
    uint64_t partial_chunks = 0;
    uint64_t pts_clamped = 0;
    size_t extradata_bytes = 0;
    bool eos_seen = false;
    bool failed = false;
    std::string actual_codec_name;
    std::string drain_error;
};

inline const char *hw_mime_type(HwVideoCodec codec) {
    return codec == HwVideoCodec::kHevc ? "video/hevc" : "video/avc";
}

inline float hw_effective_fps(int fps_num, int fps_den) {
    if (fps_num <= 0 || fps_den <= 0) return 0.0f;
    return static_cast<float>(static_cast<double>(fps_num) / static_cast<double>(fps_den));
}

inline int32_t hw_clamp_bitrate_i32(int64_t bps) {
    constexpr int64_t kMinBps = 100000LL;
    constexpr int64_t kMaxBps = 200000000LL;
    if (bps < kMinBps) return static_cast<int32_t>(kMinBps);
    if (bps > kMaxBps) return static_cast<int32_t>(kMaxBps);
    return static_cast<int32_t>(bps);
}

inline int32_t hw_profile_for_config(HwVideoCodec codec, bool ten_bit) {
    if (codec == HwVideoCodec::kHevc) {
        return ten_bit ? kHevcProfileMain10 : kHevcProfileMain;
    }
    return ten_bit ? 0 : kAvcProfileHigh;
}

inline void hw_color_aspects(HwColorSpace cs, int32_t &std_out, int32_t &trc_out, int32_t &range_out) {
    range_out = kColorRangeLimited;
    switch (cs) {
        case HwColorSpace::kBt2020Pq:
            std_out = kColorStandardBt2020;
            trc_out = kColorTransferSt2084;
            break;
        case HwColorSpace::kBt2020Hlg:
            std_out = kColorStandardBt2020;
            trc_out = kColorTransferHlg;
            break;
        case HwColorSpace::kBt2020Unspecified:
            std_out = kColorStandardBt2020;
            trc_out = 0; // 不设置 transfer，避免向 MediaCodec 声明错误曲线
            break;
        case HwColorSpace::kBt709Sdr:
        default:
            std_out = kColorStandardBt709;
            trc_out = kColorTransferSdr;
            break;
    }
}

inline bool hw_validate_config(const HwEncoderConfig &cfg, std::string &err) {
    if (cfg.width <= 0 || cfg.height <= 0 || (cfg.width & 1) != 0 || (cfg.height & 1) != 0) {
        err = "编码尺寸必须为正偶数";
        return false;
    }
    if (hw_effective_fps(cfg.fps_num, cfg.fps_den) <= 0.0f) {
        err = "编码帧率必须为正数";
        return false;
    }
    if (cfg.bitrate_bps <= 0) {
        err = "目标码率必须 > 0";
        return false;
    }
    if (cfg.bitrate_mode != kBitrateModeCq &&
        cfg.bitrate_mode != kBitrateModeVbr &&
        cfg.bitrate_mode != kBitrateModeCbr) {
        err = "非法 bitrate_mode";
        return false;
    }
    if (cfg.ten_bit && cfg.codec != HwVideoCodec::kHevc) {
        err = "10-bit Surface 仅支持 HEVC";
        return false;
    }
    if (!std::isfinite(cfg.i_frame_interval_s) || cfg.i_frame_interval_s < 0.0f) {
        err = "非法 i_frame_interval_s";
        return false;
    }
    if (cfg.dequeue_timeout_us < 1000 || cfg.eos_stall_limit_us < 100000) {
        err = "超时配置过小";
        return false;
    }
    return true;
}

/** 将微秒 PTS 无溢出换算为容器流 time_base (tb_num / tb_den)。 */
inline int64_t hw_pts_us_to_stream_ts(int64_t pts_us, int tb_num, int tb_den) {
    if (tb_num <= 0 || tb_den <= 0) return pts_us;
#if defined(__SIZEOF_INT128__)
    const __int128 num = static_cast<__int128>(pts_us) * static_cast<__int128>(tb_den);
    const __int128 den = static_cast<__int128>(1000000LL) * static_cast<__int128>(tb_num);
    if (num >= 0) return static_cast<int64_t>((num + den / 2) / den);
    return static_cast<int64_t>((num - den / 2) / den);
#else
    const long double v = static_cast<long double>(pts_us) *
                          (static_cast<long double>(tb_den) /
                           (1000000.0L * static_cast<long double>(tb_num)));
    return static_cast<int64_t>(std::llround(v));
#endif
}

struct AnnexBNal {
    size_t start_offset = 0;  ///< start code 首字节位置
    size_t payload_offset = 0; ///< NAL header 首字节位置
    size_t payload_size = 0;   ///< NAL payload 长度（不含 start code）
    size_t start_code_len = 0; ///< 3 或 4
    uint8_t header = 0;        ///< NAL 第一个字节
};

inline bool hw_starts_with_start_code(const uint8_t *data, size_t size, size_t &sc_len) {
    if (!data) return false;
    if (size >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1) {
        sc_len = 4;
        return true;
    }
    if (size >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1) {
        sc_len = 3;
        return true;
    }
    return false;
}

/** 扫描 Annex-B 码流中的全部 NAL 单元（兼容 3/4 字节 start code，绝不越界）。 */
inline std::vector<AnnexBNal> hw_split_annexb_nals(const uint8_t *data, size_t size) {
    std::vector<AnnexBNal> nals;
    if (!data || size < 4) return nals;

    size_t i = 0;
    auto find_sc = [&](size_t from, size_t &out_pos, size_t &out_len) -> bool {
        size_t p = from;
        while (p + 3 <= size) {
            if (data[p] == 0 && data[p + 1] == 0) {
                if (data[p + 2] == 1) {
                    if (p > from && data[p - 1] == 0) {
                        out_pos = p - 1;
                        out_len = 4;
                    } else {
                        out_pos = p;
                        out_len = 3;
                    }
                    return true;
                }
                if (p + 3 < size && data[p + 2] == 0 && data[p + 3] == 1) {
                    out_pos = p;
                    out_len = 4;
                    return true;
                }
            }
            ++p;
        }
        return false;
    };

    size_t sc_pos = 0, sc_len = 0;
    if (!find_sc(0, sc_pos, sc_len)) return nals;

    while (true) {
        const size_t payload = sc_pos + sc_len;
        if (payload >= size) break;

        size_t next_pos = size;
        size_t next_len = 0;
        const bool has_next = find_sc(payload, next_pos, next_len);
        size_t end = has_next ? next_pos : size;
        // 去掉紧贴下一个 3 字节 start code 之前的多余零字节填充? 仅保留实际 NAL 字节
        if (end > payload) {
            AnnexBNal nal;
            nal.start_offset = sc_pos;
            nal.payload_offset = payload;
            nal.payload_size = end - payload;
            nal.start_code_len = sc_len;
            nal.header = data[payload];
            nals.push_back(nal);
        }
        if (!has_next) break;
        i = next_pos;
        sc_pos = i;
        sc_len = next_len;
    }
    return nals;
}

inline bool hw_nal_is_param_set(HwVideoCodec codec, uint8_t nal_header) {
    if (codec == HwVideoCodec::kHevc) {
        const uint8_t t = (nal_header >> 1) & 0x3F;
        return t == 32 || t == 33 || t == 34; // VPS / SPS / PPS
    }
    const uint8_t t = nal_header & 0x1F;
    return t == 7 || t == 8; // SPS / PPS
}

inline void hw_append_annexb_chunk(std::vector<uint8_t> &dst, const uint8_t *src, size_t n) {
    if (!src || n == 0) return;
    size_t sc_len = 0;
    if (!hw_starts_with_start_code(src, n, sc_len)) {
        static constexpr uint8_t kStartCode4[4] = {0, 0, 0, 1};
        dst.insert(dst.end(), kStartCode4, kStartCode4 + 4);
    }
    dst.insert(dst.end(), src, src + n);
}

inline std::vector<uint8_t> hw_merge_csd_annexb(const uint8_t *csd0, size_t n0,
                                                const uint8_t *csd1, size_t n1) {
    std::vector<uint8_t> out;
    out.reserve(n0 + n1 + 8);
    hw_append_annexb_chunk(out, csd0, n0);
    hw_append_annexb_chunk(out, csd1, n1);
    return out;
}

/** 从 Annex-B 缓冲中抽取出 VPS/SPS/PPS（统一以 4 字节 start code 打包）。 */
inline std::vector<uint8_t> hw_extract_param_sets_annexb(HwVideoCodec codec,
                                                         const uint8_t *data, size_t size) {
    static constexpr uint8_t kStartCode4[4] = {0, 0, 0, 1};
    std::vector<uint8_t> out;
    const auto nals = hw_split_annexb_nals(data, size);
    for (const auto &nal : nals) {
        if (hw_nal_is_param_set(codec, nal.header)) {
            out.insert(out.end(), kStartCode4, kStartCode4 + 4);
            out.insert(out.end(),
                       data + nal.payload_offset,
                       data + nal.payload_offset + nal.payload_size);
        }
    }
    return out;
}

/**
 * 纯状态机：处理 AMediaCodec 输出流中的全部厂商兼容边界：
 *   1) INFO_OUTPUT_FORMAT_CHANGED 提供的 csd-0 / csd-1；
 *   2) BUFFER_FLAG_CODEC_CONFIG 独立（或拆分多次）下发的 SPS/PPS/VPS；
 *   3) 缺失以上两者时，从首个关键帧内嵌参数集兜底提取 extradata；
 *   4) BUFFER_FLAG_PARTIAL_FRAME 分片拼接；
 *   5) 负值或非单调 presentationTimeUs 钳制。
 *
 * 所有回调返回 <0 会立即中止并记录到 stats.drain_error。
 */
class HwOutputAssembler {
public:
    HwOutputAssembler(HwVideoCodec codec, HwEncoderCallbacks cbs)
        : codec_(codec), cbs_(std::move(cbs)) {}

    /** @return 0 成功；<0 回调或内部错误。 */
    int on_format_changed(const uint8_t *csd0, size_t n0, const uint8_t *csd1, size_t n1) {
        if (config_sent_) return 0;
        std::vector<uint8_t> merged = hw_merge_csd_annexb(csd0, n0, csd1, n1);
        if (merged.empty()) return 0;
        return emit_config(std::move(merged));
    }

    /** @return 0 成功；1 收到 EOS；<0 回调或内部错误。 */
    int on_output_buffer(const uint8_t *data, size_t size,
                         int64_t pts_us, uint32_t flags) {
        const bool is_eos = (flags & kBufferFlagEndOfStream) != 0;
        const bool is_cfg = (flags & kBufferFlagCodecConfig) != 0;
        const bool is_key = (flags & kBufferFlagKeyFrame) != 0;
        const bool is_partial = (flags & kBufferFlagPartialFrame) != 0;

        if (is_cfg && data && size > 0) {
            // 部分老厂商会在同一缓冲里同时置 CODEC_CONFIG | KEY_FRAME 并内嵌 [SPS][PPS][IDR]；
            // 仅当不含非参数集 NAL（纯配置包）时直接返回，否则放行给常规帧路径避免丢首帧。
            bool has_vcl = false;
            if (is_key) {
                const auto nals = hw_split_annexb_nals(data, size);
                for (const auto &n : nals) {
                    if (!hw_nal_is_param_set(codec_, n.header)) {
                        has_vcl = true;
                        break;
                    }
                }
            }
            if (!has_vcl) {
                hw_append_annexb_chunk(pending_cfg_, data, size);
                // H.264 常见厂商把 SPS、PPS 拆成两个 CODEC_CONFIG 包发；
                // 仅在包含完整集合（H.264 有 SPS+PPS，或 HEVC 有 VPS+SPS+PPS）时立即发射，
                // 否则暂存等待后续包或首帧到达时再一起发射。
                if (!config_sent_ && has_complete_param_sets(pending_cfg_)) {
                    const int rc = emit_config(pending_cfg_);
                    if (rc < 0) return rc;
                }
                if (is_eos) {
                    stats_.eos_seen = true;
                    return 1;
                }
                return 0;
            }
            std::vector<uint8_t> extracted = hw_extract_param_sets_annexb(codec_, data, size);
            if (!extracted.empty()) {
                hw_append_annexb_chunk(pending_cfg_, extracted.data(), extracted.size());
            }
        }

        bool flush_partial_only = false;
        if (data && size > 0 && is_partial) {
            if (size > kMaxPartialBytes - partial_buf_.size()) {
                stats_.failed = true;
                stats_.drain_error = "PARTIAL_FRAME 缓冲超限";
                return -ENOMEM;
            }
            partial_buf_.insert(partial_buf_.end(), data, data + size);
            partial_flags_ |= flags;
            if (!have_partial_pts_) {
                partial_pts_us_ = pts_us;
                have_partial_pts_ = true;
            }
            ++stats_.partial_chunks;
            if (!is_eos) return 0;
            // 部分编码器会在最后一个 PARTIAL_FRAME 分片同时置 END_OF_STREAM：
            // 立即冲刷已拼接帧，再按 EOS 结束。
            flush_partial_only = true;
        } else if ((!data || size == 0) && is_eos && !partial_buf_.empty()) {
            // 先前已收到 PARTIAL_FRAME，随后以空 EOS 收尾：冲刷挂起分片而非静默丢帧。
            flush_partial_only = true;
        }

        if ((data && size > 0 && !is_partial) || flush_partial_only) {
            std::vector<uint8_t> payload;
            uint32_t pkt_flags = flags;
            int64_t pkt_pts = pts_us;
            if (flush_partial_only) {
                payload = std::move(partial_buf_);
                partial_buf_.clear();
                pkt_flags |= partial_flags_;
                if (have_partial_pts_) pkt_pts = partial_pts_us_;
                partial_flags_ = 0;
                have_partial_pts_ = false;
            } else if (!partial_buf_.empty()) {
                if (size > kMaxPartialBytes - partial_buf_.size()) {
                    stats_.failed = true;
                    stats_.drain_error = "PARTIAL_FRAME 缓冲超限";
                    return -ENOMEM;
                }
                partial_buf_.insert(partial_buf_.end(), data, data + size);
                payload = std::move(partial_buf_);
                partial_buf_.clear();
                pkt_flags |= partial_flags_;
                if (have_partial_pts_) pkt_pts = partial_pts_us_;
                partial_flags_ = 0;
                have_partial_pts_ = false;
            } else {
                payload.assign(data, data + size);
            }

            // 若尚未下发参数集：优先冲刷暂存的 CODEC_CONFIG；仍空则从关键帧内提取
            if (!config_sent_) {
                if (!pending_cfg_.empty()) {
                    const int rc = emit_config(pending_cfg_);
                    if (rc < 0) return rc;
                } else if ((pkt_flags & kBufferFlagKeyFrame) != 0 || is_key) {
                    std::vector<uint8_t> extracted =
                        hw_extract_param_sets_annexb(codec_, payload.data(), payload.size());
                    if (!extracted.empty()) {
                        const int rc = emit_config(std::move(extracted));
                        if (rc < 0) return rc;
                    }
                }
            }

            int64_t mono_pts = pkt_pts < 0 ? 0 : pkt_pts;
            if (have_last_pts_ && mono_pts <= last_pts_us_) {
                mono_pts = last_pts_us_ + 1;
                ++stats_.pts_clamped;
            } else if (pkt_pts < 0) {
                ++stats_.pts_clamped;
            }
            have_last_pts_ = true;
            last_pts_us_ = mono_pts;

            HwEncodedPacket pkt;
            pkt.data = std::move(payload);
            pkt.pts_us = mono_pts;
            pkt.key_frame = (pkt_flags & kBufferFlagKeyFrame) != 0;
            pkt.raw_flags = pkt_flags;

            ++stats_.packets_out;
            if (pkt.key_frame) ++stats_.keyframes_out;
            stats_.bytes_out += pkt.data.size();

            if (cbs_.on_packet) {
                const int rc = cbs_.on_packet(pkt);
                if (rc < 0) {
                    stats_.failed = true;
                    stats_.drain_error = "on_packet 回调失败";
                    return rc;
                }
            }
        }

        if (is_eos) {
            if (!config_sent_ && !pending_cfg_.empty()) {
                const int rc = emit_config(pending_cfg_);
                if (rc < 0) return rc;
            }
            stats_.eos_seen = true;
            return 1;
        }
        return 0;
    }

    const HwEncoderStats &stats() const { return stats_; }
    HwEncoderStats &mutable_stats() { return stats_; }
    bool config_sent() const { return config_sent_; }

private:
    bool has_complete_param_sets(const std::vector<uint8_t> &buf) const {
        const auto nals = hw_split_annexb_nals(buf.data(), buf.size());
        if (codec_ == HwVideoCodec::kHevc) {
            bool vps = false, sps = false, pps = false;
            for (const auto &n : nals) {
                const uint8_t t = (n.header >> 1) & 0x3F;
                if (t == 32) vps = true;
                else if (t == 33) sps = true;
                else if (t == 34) pps = true;
            }
            return vps && sps && pps;
        }
        bool sps = false, pps = false;
        for (const auto &n : nals) {
            const uint8_t t = n.header & 0x1F;
            if (t == 7) sps = true;
            else if (t == 8) pps = true;
        }
        return sps && pps;
    }

    int emit_config(std::vector<uint8_t> cfg) {
        if (config_sent_ || cfg.empty()) return 0;
        config_sent_ = true;
        ++stats_.config_events;
        stats_.extradata_bytes = cfg.size();
        if (cbs_.on_config_data) {
            const int rc = cbs_.on_config_data(cfg);
            if (rc < 0) {
                stats_.failed = true;
                stats_.drain_error = "on_config_data 回调失败";
                return rc;
            }
        }
        pending_cfg_.clear();
        return 0;
    }

    static constexpr size_t kMaxPartialBytes = 64u * 1024u * 1024u;

    HwVideoCodec codec_;
    HwEncoderCallbacks cbs_;
    HwEncoderStats stats_;
    std::vector<uint8_t> pending_cfg_;
    std::vector<uint8_t> partial_buf_;
    uint32_t partial_flags_ = 0;
    int64_t partial_pts_us_ = 0;
    bool have_partial_pts_ = false;
    bool config_sent_ = false;
    bool have_last_pts_ = false;
    int64_t last_pts_us_ = 0;
};

} // namespace proresforge

#endif // PRORESFORGE_HW_ENCODER_ABI_H
