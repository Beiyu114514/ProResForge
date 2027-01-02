// dngzip.h —— Header-only DNG 序列类型定义、Apple Log 16-bit 契约查表与 Rust ZIP64 薄包装。
//
// 所有 ZIP64 容器解析（pread64 / EOCD / ZIP64 extra / 自然序排序 / STORE + 纯 Rust RFC 1951
// DEFLATE + IEEE CRC-32）以及 Bayer CFA / LinearRaw 单帧解码均已迁入 Rust 静态引擎
// `crates/prf-dng-engine` (`prf_dng_rs.h`)，不再依赖 `dngzip.cpp`、LibRaw 或外部 zlib。

#ifndef PRORESFORGE_DNGZIP_H
#define PRORESFORGE_DNGZIP_H

#include <algorithm>
#include <array>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
#include "prf_dng_rs.h"
#endif

namespace proresforge {

/** dngq 画质档(dngzip.h 与 transcode.cpp/preview.cpp 共用)。 */
enum class DngQuality : int {
    FAST = 0,     // 2x2 binning 半尺寸，最快
    BALANCED = 1, // 5x5 Malvar-He-Cutler 全尺寸，默认
    FINE = 2      // 5x5 Malvar-He-Cutler 精细档
};

/** dngcolor 白平衡档。 */
enum class DngColorMode : int {
    CAMERA = 0, // 相机/机身 WB (AsShotNeutral / AsShotWhiteXY)，默认
    AUTO = 1,   // 灰世界自动 WB
    D65 = 2     // 固定日光 (增益全 1)
};

/** DNG 线性色彩映射(契约 §3)。默认 NONE 保持既有 sRGB 线性输出。 */
enum class DngMap : int {
    NONE = 0,
    APPLE_LOG = 1,
};

/**
 * 16-bit Apple Log OETF 预计算查表(128 KiB, R/G/B 共用)。
 * 常数来自 docs/INTERFACES.md §10.4 (Apple 白皮书 2023-09)，不可改动。
 * C++11 magic static 初始化，天然无锁线程安全。
 * 锚点: 0→9861, 655→13665, 11796→31999, 65535→45518。
 */
inline const std::array<uint16_t, 65536> &apple_log_lut16() {
    static const std::array<uint16_t, 65536> kLut = [] {
        std::array<uint16_t, 65536> t{};
        constexpr double kR0 = -0.05641088;
        constexpr double kRt = 0.01;
        constexpr double kC = 47.28711236;
        constexpr double kBeta = 0.00964052;
        constexpr double kGamma = 0.08550479;
        constexpr double kDelta = 0.69336945;
        for (uint32_t x = 0; x < 65536; ++x) {
            const double r = static_cast<double>(x) / 65535.0;
            const double p = (r >= kRt)
                ? (kGamma * std::log2(r + kBeta) + kDelta)
                : (kC * (r - kR0) * (r - kR0));
            const long long v = std::llround(p * 65535.0);
            t[x] = static_cast<uint16_t>(std::clamp<long long>(v, 0, 65535));
        }
        return t;
    }();
    return kLut;
}

/**
 * 面向 `native-lib.cpp` / `preview.cpp` / `transcode.cpp` 的 header-only RAII 包装，
 * 底层完全委托给 Rust `prf_rs_dngzip_*` (借用 fd，不接管 close，多线程 pread64 并发安全)。
 */
class DngZip {
public:
    DngZip() = default;
    ~DngZip() { close_handle(); }

    DngZip(const DngZip &) = delete;
    DngZip &operator=(const DngZip &) = delete;

    static bool is_zip(const uint8_t *head, size_t n) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        return prf_rs_dngzip_is_magic(head, n) != 0;
#else
        return head && n >= 4 &&
               head[0] == 0x50 && head[1] == 0x4b && head[2] == 0x03 && head[3] == 0x04;
#endif
    }

    int open(int fd, int64_t len, std::string &err) {
        close_handle();
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        char rerr[512] = {0};
        PrfRsDngZipInfo info{};
        m_handle = prf_rs_dngzip_open_fd(fd, len, &info, rerr, sizeof(rerr));
        if (!m_handle) {
            err = rerr[0] ? rerr : "zip: open failed";
            return -1;
        }
        m_frame_count = static_cast<size_t>(info.frame_count);
        m_has_audio = (info.has_audio != 0);
        m_used_fallback = (info.used_fallback != 0);
        if (m_frame_count == 0 && rerr[0]) {
            err = rerr;
        }
        return 0;
#else
        (void)fd;
        (void)len;
        err = "dngzip requires Rust engine (PRF_HAS_RUST_DNG_ENGINE=1)";
        return -1;
#endif
    }

    size_t frame_count() const { return m_frame_count; }
    bool has_audio() const { return m_has_audio; }
    bool used_fallback() const { return m_used_fallback; }
    /** 显式释放底层 Rust ZIP 句柄；必须在关闭借用的 fd 之前调用以满足 Rust ABI 契约。 */
    void close() { close_handle(); }

    int read_frame(size_t i, std::vector<uint8_t> &out, std::string &err) const {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (!m_handle) {
            err = "zip: not opened";
            return -1;
        }
        size_t sz = 0;
        char rerr[512] = {0};
        if (prf_rs_dngzip_frame_size(m_handle, i, &sz, rerr, sizeof(rerr)) != PRF_RS_OK) {
            err = rerr[0] ? rerr : "zip frame size query failed";
            return -1;
        }
        out.resize(sz);
        size_t written = 0;
        if (prf_rs_dngzip_read_frame_into(m_handle, i, out.data(), out.size(),
                                          &written, rerr, sizeof(rerr)) != PRF_RS_OK) {
            err = rerr[0] ? rerr : "zip frame read failed";
            return -1;
        }
        out.resize(written);
        return 0;
#else
        (void)i;
        (void)out;
        err = "dngzip requires Rust engine (PRF_HAS_RUST_DNG_ENGINE=1)";
        return -1;
#endif
    }

    int read_audio(std::vector<uint8_t> &out, std::string &err) const {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (!m_handle || !m_has_audio) {
            err = "zip: no audio.wav";
            return -1;
        }
        size_t sz = 0;
        char rerr[512] = {0};
        if (prf_rs_dngzip_audio_size(m_handle, &sz, rerr, sizeof(rerr)) != PRF_RS_OK) {
            err = rerr[0] ? rerr : "zip audio size query failed";
            return -1;
        }
        out.resize(sz);
        size_t written = 0;
        if (prf_rs_dngzip_read_audio_into(m_handle, out.data(), out.size(),
                                          &written, rerr, sizeof(rerr)) != PRF_RS_OK) {
            err = rerr[0] ? rerr : "zip audio read failed";
            return -1;
        }
        out.resize(written);
        return 0;
#else
        (void)out;
        err = "dngzip requires Rust engine (PRF_HAS_RUST_DNG_ENGINE=1)";
        return -1;
#endif
    }

private:
    void close_handle() {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (m_handle) {
            prf_rs_dngzip_close(m_handle);
            m_handle = nullptr;
        }
#endif
        m_frame_count = 0;
        m_has_audio = false;
        m_used_fallback = false;
    }

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    PrfRsDngZip *m_handle = nullptr;
#endif
    size_t m_frame_count = 0;
    bool m_has_audio = false;
    bool m_used_fallback = false;
};

} // namespace proresforge

#endif // PRORESFORGE_DNGZIP_H
