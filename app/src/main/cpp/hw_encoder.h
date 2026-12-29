// hw_encoder.h —— 阶段 3 M3.3 AMediaCodec InputSurface 硬件编码器与 EGL 精确 PTS 桥
//
// 设计约束（兼容 minSdk = 24）:
//   * 零静态链接 libmediandk.so / libandroid.so / libEGL.so；全部经 dlopen/dlsym 加载，
//     API 24-25 设备在 System.loadLibrary("ffmpeg-transcode") 时绝不崩溃，
//     仅在调用 start() 时返回 false 并附清晰错误原因，供调用方回退 FFmpeg 软编。
//   * 输出排空（drain）在独立后台线程运行，避免主线程 eglSwapBuffers 与 BufferQueue 互锁。
//   * 通过 HwOutputAssembler 统一处理 csd-0/1、CODEC_CONFIG、首帧参数集兜底、
//     PARTIAL_FRAME 分片拼接与非单调 PTS 钳制；不直接耦合 AVFormatContext。
#ifndef PRORESFORGE_HW_ENCODER_H
#define PRORESFORGE_HW_ENCODER_H

#include "hw_encoder_abi.h"

#include <atomic>
#include <cstdint>
#include <mutex>
#include <string>
#include <thread>

namespace proresforge {

/** 离线精确 PTS 的 EGL 窗口桥（dlopen libEGL.so，通过 eglPresentationTimeANDROID 打时间戳）。 */
class EglWindowBridge {
public:
    EglWindowBridge() = default;
    ~EglWindowBridge();

    EglWindowBridge(const EglWindowBridge &) = delete;
    EglWindowBridge &operator=(const EglWindowBridge &) = delete;

    /**
     * 将 ANativeWindow（来自 HwSurfaceEncoder::input_window()）绑定到离屏 recordable EGLSurface。
     * ten_bit=true 时仅尝试 10/10/10/2 配置，不静默降级到 8-bit。
     */
    bool attach(void *native_window, bool ten_bit, std::string &err);
    bool make_current(std::string &err);
    bool swap_with_pts_ns(int64_t pts_ns, std::string &err);
    void release();
    bool attached() const { return attached_; }

private:
    struct Impl;
    Impl *impl_ = nullptr;
    bool attached_ = false;
};

/** 基于 AMediaCodec InputSurface 的硬件视频编码器（独立 drain 线程 + 取消/EOS 保护）。 */
class HwSurfaceEncoder {
public:
    HwSurfaceEncoder() = default;
    ~HwSurfaceEncoder();

    HwSurfaceEncoder(const HwSurfaceEncoder &) = delete;
    HwSurfaceEncoder &operator=(const HwSurfaceEncoder &) = delete;

    /**
     * 启动硬件编码器并创建输入 Surface（ANativeWindow*）与后台 drain 线程。
     * 若设备 API < 26、缺符号或编码器拒绝该分辨率/10-bit 配置，返回 false 且不抛异常。
     */
    bool start(const HwEncoderConfig &cfg, HwEncoderCallbacks cbs, std::string &err);

    /** 返回 ANativeWindow*（供 EglWindowBridge::attach 使用）；未启动返回 nullptr。 */
    void *input_window() const;

    /** 发送输入 EOS（等价于 Surface 侧结束推帧）；可重复调用（幂等）。 */
    bool signal_end_of_stream(std::string &err);

    /**
     * 结束编码并回收所有原生资源（幂等，析构会自动调用 finish(true, ...)）。
     * cancel=false 时会先发 EOS 并等待 drain 线程排空（受 eos_stall_limit_us 保护）。
     */
    bool finish(bool cancel, std::string &err);

    bool running() const { return started_.load(std::memory_order_acquire); }
    HwEncoderStats stats() const;

private:
    void drain_loop();

    struct Runtime;
    Runtime *rt_ = nullptr;
    HwEncoderConfig cfg_{};
    HwEncoderCallbacks cbs_{};
    std::thread drain_thread_;
    std::atomic<bool> started_{false};
    std::atomic<bool> cancel_{false};
    std::atomic<bool> eos_signaled_{false};
    std::mutex eos_mu_;
    mutable std::mutex stats_mu_;
    HwEncoderStats stats_{};
};

} // namespace proresforge

#endif // PRORESFORGE_HW_ENCODER_H
