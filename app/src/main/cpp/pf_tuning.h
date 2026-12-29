// pf_tuning.h —— 纯 C++ 参数估算与系统预算工具(header-only,零 FFmpeg/LibRaw 依赖)。
//
// 供 transcode.cpp 与宿主 g++ 单元测试共用:
//   * estimate_reserved_moov_size():MP4/MOV 单遍 faststart 的 moov_size 预留估算
//   * parse_mem_available_bytes() / read_mem_available_bytes() /
//     compute_dng_mem_budget_bytes():按 /proc/meminfo MemAvailable 动态推导 DNG 解码预算
//   * is_faststart_container() / effective_fps()
#ifndef PRORESFORGE_PF_TUNING_H
#define PRORESFORGE_PF_TUNING_H

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>

namespace proresforge {

inline bool is_faststart_container(const char *name) {
    if (!name) return false;
    return std::strcmp(name, "mp4") == 0 ||
           std::strcmp(name, "mov") == 0 ||
           std::strcmp(name, "ipod") == 0 ||
           std::strcmp(name, "m4v") == 0;
}

inline double effective_fps(int fps_num, int fps_den) {
    if (fps_num <= 0) return 0.0;
    if (fps_den > 0) return static_cast<double>(fps_num) / static_cast<double>(fps_den);
    return static_cast<double>(fps_num);
}

/**
 * 估算 MP4/MOV 的 moov_size 预留字节数(FFmpeg 6.1 movenc.c 的 AVOption "moov_size")。
 *
 * 规则:
 *   * total_frames <= 0 且 duration_us <= 0 时返回 0(调用方回退 faststart_move_moov)。
 *   * 同时考虑 total_frames 与 duration_us * out_fps 的较大值,覆盖升帧(如 24→60fps)场景。
 *   * 基础开销 32 KiB + 视频 64 B/帧 + 音频 4096 B/s(仅 has_audio),再乘 2× 安全余量。
 *   * 下限 64 KiB(避免短视频残留过大 free 占位);若估算超过 64 MiB 上限则直接返回 0
 *     回退 faststart_move_moov,绝不向下钳制导致 av_write_trailer 报 reserved_moov_size too small。
 */
inline int64_t estimate_reserved_moov_size(int64_t total_frames, int64_t duration_us,
                                           int fps_num, int fps_den, bool has_audio) {
    constexpr double kKiB = 1024.0;
    constexpr int64_t kMinBytes = 64LL * 1024LL;
    constexpr int64_t kMaxBytes = 64LL * 1024LL * 1024LL;

    if (total_frames <= 0 && duration_us <= 0) return 0;

    double fps = effective_fps(fps_num, fps_den);
    if (fps < 1.0) fps = 30.0;

    const double frames_by_count = (total_frames > 0) ? static_cast<double>(total_frames) : 0.0;
    const double sec_by_dur = (duration_us > 0) ? (static_cast<double>(duration_us) / 1e6) : 0.0;
    const double frames_by_dur = (sec_by_dur > 0.0) ? std::ceil(sec_by_dur * fps) : 0.0;
    const double est_frames = std::max(frames_by_count, frames_by_dur);
    const double est_sec = std::max(sec_by_dur, frames_by_count / fps);

    // 防止异常值造成 double → int64 溢出;超出上限直接返回 0 回退平移 faststart
    const double raw_bytes = 32.0 * kKiB + est_frames * 64.0 + (has_audio ? est_sec * 4096.0 : 0.0);
    const double safe_bytes = raw_bytes * 2.0;
    if (!std::isfinite(safe_bytes) || !(safe_bytes > 0.0)) return 0;
    if (safe_bytes > static_cast<double>(kMaxBytes)) return 0;
    const int64_t rounded = static_cast<int64_t>(std::ceil(safe_bytes));
    return std::clamp<int64_t>(rounded, kMinBytes, kMaxBytes);
}

/**
 * 解析 /proc/meminfo 文本里的 MemAvailable(单位 kB → 字节)。
 * 不存在或格式非法时返回 0。
 */
inline int64_t parse_mem_available_bytes(const char *meminfo_text) {
    if (!meminfo_text) return 0;
    const char *p = meminfo_text;
    while (*p != '\0') {
        if (std::strncmp(p, "MemAvailable:", 13) == 0) {
            const char *val = p + 13;
            while (*val == ' ' || *val == '\t') ++val;
            char *end = nullptr;
            long long kb = std::strtoll(val, &end, 10);
            if (end == val || kb <= 0) return 0;
            // 防溢出:1 EiB 远超真实设备内存
            constexpr long long kMaxKb = (1LL << 40);
            if (kb > kMaxKb) kb = kMaxKb;
            return static_cast<int64_t>(kb) * 1024LL;
        }
        while (*p != '\0' && *p != '\n') ++p;
        if (*p == '\n') ++p;
    }
    return 0;
}

/** 从 /proc/meminfo 读取系统当前可用内存(字节);失败返回 0。 */
inline int64_t read_mem_available_bytes() {
    std::FILE *fp = std::fopen("/proc/meminfo", "r");
    if (!fp) return 0;
    char buf[4096];
    const size_t n = std::fread(buf, 1, sizeof(buf) - 1, fp);
    std::fclose(fp);
    buf[n] = '\0';
    return parse_mem_available_bytes(buf);
}

/**
 * DNG 并行解码池预算(字节):
 *   * 拿不到 MemAvailable(<=0)时回退默认 1 GiB(原硬编码口径);
 *   * 否则取 MemAvailable 的 35%,夹取在 [384 MiB, 1.5 GiB],兼顾 4GB 机型与 16GB 旗舰。
 */
inline int64_t compute_dng_mem_budget_bytes(int64_t mem_available_bytes) {
    constexpr int64_t kMiB = 1024LL * 1024LL;
    constexpr int64_t kFallback = 1024LL * kMiB;
    constexpr int64_t kMinBudget = 384LL * kMiB;
    constexpr int64_t kMaxBudget = 1536LL * kMiB;
    if (mem_available_bytes <= 0) return kFallback;
    const int64_t target = static_cast<int64_t>(static_cast<double>(mem_available_bytes) * 0.35);
    return std::clamp<int64_t>(target, kMinBudget, kMaxBudget);
}

} // namespace proresforge

#endif // PRORESFORGE_PF_TUNING_H
