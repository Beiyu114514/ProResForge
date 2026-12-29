// gpu_pipeline.h —— 阶段 3 M3.4 Vulkan Compute + HwSurfaceEncoder 接入契约与回退决策
// (header-only，纯 C++17，零未验证的 Vulkan 原始结构体偏移或硬链接依赖)。
//
// 默认门控:
//   * PRF_ENABLE_GPU_ZERO_COPY 默认为 0（对齐仓库 PRF_AVFRAME_POOL 发布纪律：
//     真机 Vulkan/NDK soak 通过前绝不改变现有稳定管线默认行为）。
//   * 任何前置条件不满足（API<26、缺 color_fused_spv.h、ProRes/VP9、非 .cube LUT、
//     10-bit 且 API<33、Vulkan 后端未就绪、HwSurfaceEncoder/EGL attach 失败）
//     一律在写出任何容器字节前安全回退到现有 FFmpeg/CPU 管线并记录清晰原因。
#ifndef PRORESFORGE_GPU_PIPELINE_H
#define PRORESFORGE_GPU_PIPELINE_H

#include "gpu_caps.h"
#include "hw_encoder_abi.h"
#include "pf_color_ref.h"

#include <algorithm>
#include <cctype>
#include <cmath>
#include <cstdint>
#include <string>

#ifndef PRF_ENABLE_GPU_ZERO_COPY
#define PRF_ENABLE_GPU_ZERO_COPY 0
#endif

namespace proresforge {

/** 编译期检查离线生成的 SPIR-V 头文件是否已入库。 */
inline constexpr bool has_compiled_color_fused_spv() {
#if defined(__has_include)
#if __has_include("shaders/color_fused_spv.h")
    return true;
#else
    return false;
#endif
#else
    return false;
#endif
}

/** 仅允许 .cube（大小写不敏感）3D LUT 进入 GPU shader 路径；.3dl 等回退 FFmpeg lut3d。 */
inline bool hw_is_cube_lut_path(const std::string &path) {
    if (path.size() < 5) return false;
    std::string tail = path.substr(path.size() - 5);
    std::transform(tail.begin(), tail.end(), tail.begin(),
                   [](unsigned char c) { return static_cast<char>(std::tolower(c)); });
    return tail == ".cube";
}

/** 与契约 §3.2 一致的 MediaCodec 目标码率估算（供 transcode.cpp 与 HwSurfaceEncoder 共用）。 */
inline int64_t hw_estimate_bitrate(int64_t src_bps, int crf, int w, int h, int fps) {
    if (src_bps <= 0) {
        src_bps = static_cast<int64_t>(static_cast<double>(w) * h *
                                       static_cast<double>(fps > 0 ? fps : 25) * 0.5);
        if (src_bps <= 0) src_bps = 20000000;
    }
    double f;
    if (crf <= 18) f = 0.35;
    else if (crf <= 23) f = 0.35 + static_cast<double>(crf - 18) * (0.18 - 0.35) / 5.0;
    else if (crf <= 28) f = 0.18 + static_cast<double>(crf - 23) * (0.10 - 0.18) / 5.0;
    else f = 0.10;
    double bps = static_cast<double>(src_bps) * f;
    if (bps < 200000.0) bps = 200000.0;
    if (bps > 80000000.0) bps = 80000000.0;
    return static_cast<int64_t>(bps);
}

/** 按输入色彩属性映射 MediaCodec Surface 色彩空间，避免 Apple Log/HDR 误用 BT.709 RGB→YUV 矩阵。 */
inline HwColorSpace hw_resolve_color_space(bool is_applelog,
                                           const std::string &cspace,
                                           const std::string &ctrc) {
    if (is_applelog) return HwColorSpace::kBt2020Unspecified;
    if (ctrc == "smpte2084") return HwColorSpace::kBt2020Pq;
    if (ctrc == "arib-std-b67") return HwColorSpace::kBt2020Hlg;
    if (cspace == "bt2020nc" || cspace == "bt2020c") return HwColorSpace::kBt2020Unspecified;
    return HwColorSpace::kBt709Sdr;
}

/** 根据转码规格构造 HwEncoderConfig（Apple Log 走 BT.2020 矩阵 + 未指定 transfer）。 */
inline HwEncoderConfig hw_build_encoder_config(HwVideoCodec codec, int out_w, int out_h,
                                               int fps_num, int fps_den, int64_t src_bps,
                                               const std::string &rc, int crf, int64_t bitrate,
                                               int gop_seconds, bool ten_bit,
                                               HwColorSpace color_space = HwColorSpace::kBt709Sdr) {
    HwEncoderConfig cfg;
    cfg.codec = codec;
    cfg.width = out_w;
    cfg.height = out_h;
    cfg.fps_num = fps_num;
    cfg.fps_den = fps_den;
    const float eff_fps = hw_effective_fps(fps_num, fps_den);
    const int gop_fps = std::max(1, static_cast<int>(std::llround(eff_fps)));
    cfg.bitrate_bps = (rc == "bitrate" && bitrate > 0)
                          ? bitrate
                          : hw_estimate_bitrate(src_bps, crf, out_w, out_h, gop_fps);
    cfg.bitrate_mode = kBitrateModeVbr;
    cfg.i_frame_interval_s = gop_seconds > 0 ? static_cast<float>(gop_seconds) : 2.0f;
    cfg.ten_bit = ten_bit;
    cfg.color_space = color_space;
    return cfg;
}

struct GpuPathRequest {
    bool opt_in = (PRF_ENABLE_GPU_ZERO_COPY != 0);
    bool has_spv = has_compiled_color_fused_spv();
    bool is_h264_or_hevc = false;
    bool ten_bit = false;
    bool has_lut = false;
    bool lut_is_cube_3d = true;
    int width = 0;
    int height = 0;
};

struct GpuPathDecision {
    bool enabled = false;
    const char *reason = "";
};

/** 启动前零拷贝路径准入判定（所有拒绝分支均返回稳定可读原因，绝不静默降级）。 */
inline GpuPathDecision decide_gpu_hw_path(const GpuCaps &caps, const GpuPathRequest &req) {
    if (!req.opt_in) {
        return {false, "PRF_ENABLE_GPU_ZERO_COPY=0 (opt-in disabled)"};
    }
    if (!req.has_spv) {
        return {false, "missing compiled shaders/color_fused_spv.h"};
    }
    if (!req.is_h264_or_hevc) {
        return {false, "codec not supported by HwSurfaceEncoder (use FFmpeg encoder)"};
    }
    if (req.has_lut && !req.lut_is_cube_3d) {
        return {false, "LUT is not a .cube 3D LUT (use FFmpeg lut3d)"};
    }
    if (req.width <= 0 || req.height <= 0 || (req.width & 1) != 0 || (req.height & 1) != 0) {
        return {false, "dimensions must be positive even"};
    }
    if (!caps.vulkan_zero_copy_ready()) {
        return {false, "device lacks API 26+/Vulkan 1.1/AHB/eglPresentationTimeANDROID"};
    }
    if (req.ten_bit && caps.android_api < 33) {
        return {false, "10-bit Surface requires Android API 33+ (refusing silent 8-bit downgrade)"};
    }
    return {true, "ready"};
}

/**
 * M3.4 预留 Vulkan Compute 后端初始化接缝：
 * 当前仓库尚未入库 color_fused_spv.h 且本容器无 NDK <vulkan/vulkan.h> 与真机 GPU，
 * 故在未接入真实 Vulkan Dispatch 编译前始终显式返回 false，触发 transcode.cpp 回退到
 * 现有 FFmpeg/CPU 管线 —— 绝不伪造成功或手写未经编译校验的 Vulkan 结构体偏移。
 */
inline bool try_init_vulkan_color_backend(const GpuCaps &caps, const GpuPathRequest &req,
                                          const CubeLut3D * /*lut*/, std::string &err) {
    const GpuPathDecision d = decide_gpu_hw_path(caps, req);
    if (!d.enabled) {
        err = d.reason;
        return false;
    }
    err = "Vulkan compute dispatch backend awaits NDK <vulkan/vulkan.h> + color_fused_spv.h bring-up (M3.5)";
    return false;
}

} // namespace proresforge

#endif // PRORESFORGE_GPU_PIPELINE_H
