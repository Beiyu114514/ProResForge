// hw_mux_bridge.h —— 阶段 3 M3.4 HwSurfaceEncoder ↔ AVFormatContext 线程安全复用桥
// (header-only，纯 C++17，零 FFmpeg / NDK 编译期依赖，可直接在宿主多线程单测)。
//
// 解决两个核心并发与容器正确性问题:
//   1) HwSurfaceEncoder 的后台 drain 线程与主线程音频泵绝不能并发调用
//      av_interleaved_write_frame() —— 所有写包操作统一由 mux_mu_ 串行化。
//   2) MP4/MOV muxer 必须在 avformat_write_header() 前拿到 avcC/hvcC extradata，
//      因此首段视频包与音频包在 on_config_data() 到来前暂存于有界队列，
//      待 set_extradata() + write_header() 成功后按序冲刷。
#ifndef PRORESFORGE_HW_MUX_BRIDGE_H
#define PRORESFORGE_HW_MUX_BRIDGE_H

#include "hw_encoder_abi.h"

#include <cerrno>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <mutex>
#include <string>
#include <vector>

namespace proresforge {

struct HwMuxOps {
    /// 将 Annex-B extradata 写入输出视频流 codecpar->extradata；返回 0 成功，<0 失败。
    std::function<int(const std::vector<uint8_t> &extradata_annexb)> set_extradata;
    /// 调用 avformat_write_header（含 moov_size / write_colr）；严格至多执行一次。
    std::function<int()> write_header;
    /// 将已组装视频包写入容器（调用方已持有 mux_mu_）；返回 0 成功，<0 失败。
    std::function<int(const HwEncodedPacket &pkt)> write_video_packet;
};

struct HwMuxBridgeLimits {
    size_t max_pending_packets = 256;
    size_t max_pending_bytes = 64u * 1024u * 1024u;
};

class HwMuxBridge {
public:
    explicit HwMuxBridge(HwMuxOps ops, HwMuxBridgeLimits limits = {})
        : ops_(std::move(ops)), limits_(limits) {}

    HwMuxBridge(const HwMuxBridge &) = delete;
    HwMuxBridge &operator=(const HwMuxBridge &) = delete;

    /** 由 HwSurfaceEncoder::Callbacks::on_config_data 调用。 */
    int on_config_data(const std::vector<uint8_t> &extradata_annexb) {
        std::lock_guard<std::mutex> lk(mu_);
        if (error_ < 0) return error_;
        if (header_written_) return 0;
        if (extradata_annexb.empty()) {
            return latch_error(-EINVAL, "extradata 为空");
        }
        if (ops_.set_extradata) {
            const int rc = ops_.set_extradata(extradata_annexb);
            if (rc < 0) return latch_error(rc, "set_extradata 失败");
        }
        if (ops_.write_header) {
            const int rc = ops_.write_header();
            if (rc < 0) return latch_error(rc, "write_header 失败");
        }
        header_written_ = true;

        // 冲刷等待 header 期间缓存的视频包
        for (const auto &vp : pending_video_) {
            const int rc = write_video_locked(vp);
            if (rc < 0) return rc;
        }
        pending_video_.clear();
        pending_bytes_ = 0;

        // 冲刷等待 header 期间缓存的音频写动作
        for (auto &afn : pending_audio_) {
            if (!afn) continue;
            const int rc = afn();
            if (rc < 0) return latch_error(rc, "audio flush 写入失败");
            ++audio_packets_written_;
        }
        pending_audio_.clear();
        return 0;
    }

    /** 由 HwSurfaceEncoder::Callbacks::on_packet 调用。 */
    int on_video_packet(const HwEncodedPacket &pkt) {
        std::lock_guard<std::mutex> lk(mu_);
        if (error_ < 0) return error_;
        if (!header_written_) {
            if (pending_video_.size() >= limits_.max_pending_packets ||
                pkt.data.size() > limits_.max_pending_bytes - pending_bytes_) {
                return latch_error(-EIO, "等待编码参数集期间视频包缓冲超限");
            }
            pending_bytes_ += pkt.data.size();
            pending_video_.push_back(pkt);
            return 0;
        }
        return write_video_locked(pkt);
    }

    /**
     * 主线程提交一帧/一包音频写入操作：
     *   * 若 header 已写好，在 mux_mu_ 保护下立即执行 write_fn()；
     *   * 若 header 尚未写好，入队等待 on_config_data() 冲刷。
     * 注意：若入队，write_fn 必须在延迟执行时仍持有有效的自有资源（如克隆后的 AVPacket）。
     */
    int submit_audio_write(std::function<int()> write_fn) {
        if (!write_fn) return 0;
        std::lock_guard<std::mutex> lk(mu_);
        if (error_ < 0) return error_;
        if (!header_written_) {
            if (pending_audio_.size() >= limits_.max_pending_packets) {
                return latch_error(-EIO, "等待编码参数集期间音频包缓冲超限");
            }
            pending_audio_.push_back(std::move(write_fn));
            return 0;
        }
        const int rc = write_fn();
        if (rc < 0) return latch_error(rc, "audio 写入失败");
        ++audio_packets_written_;
        return 0;
    }

    /**
     * 写 trailer 前确认 header 已真正写出（防止无 SPS/PPS/VPS 时误调 av_write_trailer）。
     * 若尚未写 header 或曾发生过写入错误，返回 <0。
     */
    int finalize_before_trailer() {
        std::lock_guard<std::mutex> lk(mu_);
        if (error_ < 0) return error_;
        if (!header_written_) {
            return latch_error(-EINVAL, "EOS 前未收到视频参数集，无法写出合法容器头");
        }
        return 0;
    }

    bool header_written() const {
        std::lock_guard<std::mutex> lk(mu_);
        return header_written_;
    }

    bool failed() const {
        std::lock_guard<std::mutex> lk(mu_);
        return error_ < 0;
    }

    int last_error() const {
        std::lock_guard<std::mutex> lk(mu_);
        return error_;
    }

    std::string last_error_msg() const {
        std::lock_guard<std::mutex> lk(mu_);
        return error_msg_;
    }

    uint64_t video_packets_written() const {
        std::lock_guard<std::mutex> lk(mu_);
        return video_packets_written_;
    }

    uint64_t audio_packets_written() const {
        std::lock_guard<std::mutex> lk(mu_);
        return audio_packets_written_;
    }

private:
    int write_video_locked(const HwEncodedPacket &pkt) {
        if (ops_.write_video_packet) {
            const int rc = ops_.write_video_packet(pkt);
            if (rc < 0) return latch_error(rc, "video 写入失败");
        }
        ++video_packets_written_;
        return 0;
    }

    int latch_error(int rc, const char *msg) {
        if (error_ >= 0) {
            error_ = rc < 0 ? rc : -EIO;
            error_msg_ = msg ? msg : "mux bridge error";
        }
        return error_;
    }

    HwMuxOps ops_;
    HwMuxBridgeLimits limits_;
    mutable std::mutex mu_;
    bool header_written_ = false;
    int error_ = 0;
    std::string error_msg_;
    size_t pending_bytes_ = 0;
    std::vector<HwEncodedPacket> pending_video_;
    std::vector<std::function<int()>> pending_audio_;
    uint64_t video_packets_written_ = 0;
    uint64_t audio_packets_written_ = 0;
};

} // namespace proresforge

#endif // PRORESFORGE_HW_MUX_BRIDGE_H
