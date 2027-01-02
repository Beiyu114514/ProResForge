// pf_color_ref.h —— 阶段 3 M3.2 GPU color_fused.comp 的纯 C++17 CPU 参考实现
// (header-only，零 FFmpeg / Vulkan 依赖)。
//
// 用途:
//   * 宿主一致性门禁（scripts/test-gpu-parity.sh）：对照 dngzip.h::apple_log_lut16()
//     与 sample-luts/*.cube，验证 shader 数学、四面体插值、旋转 UV 与强度混合完全等价；
//   * 真机 M3.2 回归：把 Vulkan Compute 回读结果与本参考实现逐像素比对 PSNR (>= 55 dB)。
#ifndef PRORESFORGE_PF_COLOR_REF_H
#define PRORESFORGE_PF_COLOR_REF_H

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <limits>
#include <sstream>
#include <string>
#include <vector>

namespace proresforge {

struct Rgb3f {
    float r = 0.0f;
    float g = 0.0f;
    float b = 0.0f;
};

struct Uv2f {
    float u = 0.0f;
    float v = 0.0f;
};

struct CubeLut3D {
    int size = 0;
    Rgb3f domain_min{0.0f, 0.0f, 0.0f};
    Rgb3f domain_max{1.0f, 1.0f, 1.0f};
    std::vector<Rgb3f> entries; // R 变化最快: idx = r + g*N + b*N*N
};

inline Uv2f ref_rotate_uv(Uv2f uv, int deg) {
    if (deg == 90)  return {uv.v, 1.0f - uv.u};
    if (deg == 270) return {1.0f - uv.v, uv.u};
    if (deg == 180) return {1.0f - uv.u, 1.0f - uv.v};
    return uv;
}

// 与 color_fused.comp::appleLogOetf 完全一致的 float32 计算
inline float ref_apple_log_oetf_f32(float r) {
    constexpr float kR0 = -0.05641088f;
    constexpr float kRt = 0.01f;
    constexpr float kC = 47.28711236f;
    constexpr float kBeta = 0.00964052f;
    constexpr float kGamma = 0.08550479f;
    constexpr float kDelta = 0.69336945f;
    const float p = (r >= kRt)
        ? (kGamma * std::log2(std::max(r + kBeta, 1e-6f)) + kDelta)
        : (kC * (r - kR0) * (r - kR0));
    return std::clamp(p, 0.0f, 1.0f);
}

inline Rgb3f ref_apple_log_oetf(Rgb3f rgb) {
    return {
        ref_apple_log_oetf_f32(rgb.r),
        ref_apple_log_oetf_f32(rgb.g),
        ref_apple_log_oetf_f32(rgb.b),
    };
}

inline Rgb3f ref_rgb_add(Rgb3f a, Rgb3f b) { return {a.r + b.r, a.g + b.g, a.b + b.b}; }
inline Rgb3f ref_rgb_sub(Rgb3f a, Rgb3f b) { return {a.r - b.r, a.g - b.g, a.b - b.b}; }
inline Rgb3f ref_rgb_scale(Rgb3f a, float s) { return {a.r * s, a.g * s, a.b * s}; }
inline Rgb3f ref_rgb_mix(Rgb3f a, Rgb3f b, float t) {
    return {
        a.r + (b.r - a.r) * t,
        a.g + (b.g - a.g) * t,
        a.b + (b.b - a.b) * t,
    };
}

/** 解析 .cube 3D LUT 文本（拒绝 LUT_1D_SIZE；支持 DOMAIN_MIN / DOMAIN_MAX）。 */
inline bool parse_cube_lut_text(const std::string &text, CubeLut3D &out, std::string &err) {
    out = CubeLut3D{};
    std::istringstream iss(text);
    std::string line;
    while (std::getline(iss, line)) {
        // 去掉 UTF-8 BOM / 首尾空白
        if (line.size() >= 3 &&
            static_cast<unsigned char>(line[0]) == 0xEF &&
            static_cast<unsigned char>(line[1]) == 0xBB &&
            static_cast<unsigned char>(line[2]) == 0xBF) {
            line.erase(0, 3);
        }
        const size_t b = line.find_first_not_of(" \t\r\n");
        if (b == std::string::npos) continue;
        const size_t e = line.find_last_not_of(" \t\r\n");
        std::string s = line.substr(b, e - b + 1);
        if (s.empty() || s[0] == '#') continue;

        std::istringstream ls(s);
        std::string tok;
        ls >> tok;
        if (tok == "TITLE") continue;
        if (tok == "LUT_1D_SIZE") {
            err = "不支持 1D LUT";
            return false;
        }
        if (tok == "LUT_3D_SIZE") {
            if (out.size != 0) {
                err = "重复的 LUT_3D_SIZE";
                return false;
            }
            int n = 0;
            std::string extra;
            if (!(ls >> n) || (ls >> extra) || n < 2 || n > 256) {
                err = "非法 LUT_3D_SIZE";
                return false;
            }
            const size_t total = static_cast<size_t>(n) * static_cast<size_t>(n) * static_cast<size_t>(n);
            if (text.size() < total * 6u - 1u) {
                err = "LUT 输入过短，无法容纳声明的 LUT_3D_SIZE";
                return false;
            }
            out.size = n;
            continue;
        }
        if (tok == "DOMAIN_MIN") {
            std::string extra;
            if (!(ls >> out.domain_min.r >> out.domain_min.g >> out.domain_min.b) ||
                (ls >> extra) ||
                !std::isfinite(out.domain_min.r) ||
                !std::isfinite(out.domain_min.g) ||
                !std::isfinite(out.domain_min.b)) {
                err = "非法 DOMAIN_MIN";
                return false;
            }
            continue;
        }
        if (tok == "DOMAIN_MAX") {
            std::string extra;
            if (!(ls >> out.domain_max.r >> out.domain_max.g >> out.domain_max.b) ||
                (ls >> extra) ||
                !std::isfinite(out.domain_max.r) ||
                !std::isfinite(out.domain_max.g) ||
                !std::isfinite(out.domain_max.b)) {
                err = "非法 DOMAIN_MAX";
                return false;
            }
            continue;
        }
        char *end = nullptr;
        const float r = std::strtof(tok.c_str(), &end);
        float g = 0.0f, bl = 0.0f;
        std::string extra;
        if (end == tok.c_str() || *end != '\0' || !(ls >> g >> bl) || (ls >> extra) ||
            !std::isfinite(r) || !std::isfinite(g) || !std::isfinite(bl)) {
            err = "无法解析 LUT 数据行: " + s;
            return false;
        }
        out.entries.push_back({r, g, bl});
    }
    if (out.size < 2) {
        err = "缺少 LUT_3D_SIZE";
        return false;
    }
    const size_t expect = static_cast<size_t>(out.size) *
                          static_cast<size_t>(out.size) *
                          static_cast<size_t>(out.size);
    if (out.entries.size() != expect) {
        err = "LUT 数据行数不符";
        return false;
    }
    return true;
}

// 与 color_fused.comp::lut3dTetrahedral 完全一致
inline Rgb3f ref_lut3d_tetrahedral(Rgb3f rgb, const CubeLut3D &lut) {
    const int N = lut.size;
    const float sx = std::max(lut.domain_max.r - lut.domain_min.r, 1e-6f);
    const float sy = std::max(lut.domain_max.g - lut.domain_min.g, 1e-6f);
    const float sz = std::max(lut.domain_max.b - lut.domain_min.b, 1e-6f);

    const float nx = std::clamp((rgb.r - lut.domain_min.r) / sx, 0.0f, 1.0f);
    const float ny = std::clamp((rgb.g - lut.domain_min.g) / sy, 0.0f, 1.0f);
    const float nz = std::clamp((rgb.b - lut.domain_min.b) / sz, 0.0f, 1.0f);

    const float fx_all = nx * static_cast<float>(N - 1);
    const float fy_all = ny * static_cast<float>(N - 1);
    const float fz_all = nz * static_cast<float>(N - 1);

    const int i0x = std::clamp(static_cast<int>(std::floor(fx_all)), 0, N - 2);
    const int i0y = std::clamp(static_cast<int>(std::floor(fy_all)), 0, N - 2);
    const int i0z = std::clamp(static_cast<int>(std::floor(fz_all)), 0, N - 2);

    const float fr = fx_all - static_cast<float>(i0x);
    const float fg = fy_all - static_cast<float>(i0y);
    const float fb = fz_all - static_cast<float>(i0z);

    const int s1 = N;
    const int s2 = N * N;
    const int base = i0x + i0y * s1 + i0z * s2;

    const Rgb3f c000 = lut.entries[base];
    const Rgb3f c100 = lut.entries[base + 1];
    const Rgb3f c010 = lut.entries[base + s1];
    const Rgb3f c110 = lut.entries[base + 1 + s1];
    const Rgb3f c001 = lut.entries[base + s2];
    const Rgb3f c101 = lut.entries[base + 1 + s2];
    const Rgb3f c011 = lut.entries[base + s1 + s2];
    const Rgb3f c111 = lut.entries[base + 1 + s1 + s2];

    if (fr >= fg) {
        if (fg >= fb) {
            return ref_rgb_add(c000, ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c100, c000), fr),
                   ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c110, c100), fg),
                               ref_rgb_scale(ref_rgb_sub(c111, c110), fb))));
        }
        if (fr >= fb) {
            return ref_rgb_add(c000, ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c100, c000), fr),
                   ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c101, c100), fb),
                               ref_rgb_scale(ref_rgb_sub(c111, c101), fg))));
        }
        return ref_rgb_add(c000, ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c001, c000), fb),
               ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c101, c001), fr),
                           ref_rgb_scale(ref_rgb_sub(c111, c101), fg))));
    } else {
        if (fb >= fg) {
            return ref_rgb_add(c000, ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c001, c000), fb),
                   ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c011, c001), fg),
                               ref_rgb_scale(ref_rgb_sub(c111, c011), fr))));
        }
        if (fb >= fr) {
            return ref_rgb_add(c000, ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c010, c000), fg),
                   ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c011, c010), fb),
                               ref_rgb_scale(ref_rgb_sub(c111, c011), fr))));
        }
        return ref_rgb_add(c000, ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c010, c000), fg),
               ref_rgb_add(ref_rgb_scale(ref_rgb_sub(c110, c010), fr),
                           ref_rgb_scale(ref_rgb_sub(c111, c110), fb))));
    }
}

inline Rgb3f ref_eval_color_fused_pixel(Rgb3f rgb, bool apply_apple_log,
                                        const CubeLut3D *lut, float lut_intensity) {
    if (apply_apple_log) rgb = ref_apple_log_oetf(rgb);
    if (lut && lut->size > 1 && lut_intensity > 0.0f) {
        const Rgb3f graded = ref_lut3d_tetrahedral(rgb, *lut);
        rgb = ref_rgb_mix(rgb, graded, std::clamp(lut_intensity, 0.0f, 1.0f));
    }
    return {
        std::clamp(rgb.r, 0.0f, 1.0f),
        std::clamp(rgb.g, 0.0f, 1.0f),
        std::clamp(rgb.b, 0.0f, 1.0f),
    };
}

/** 计算两份 16-bit RGB 缓冲的 PSNR（dB）；完全一致返回 +inf。 */
inline double compute_psnr_16bit_db(const uint16_t *a, const uint16_t *b, size_t count) {
    if (!a || !b || count == 0) return 0.0;
    double mse = 0.0;
    for (size_t i = 0; i < count; ++i) {
        const double d = static_cast<double>(a[i]) - static_cast<double>(b[i]);
        mse += d * d;
    }
    mse /= static_cast<double>(count);
    if (mse <= 0.0) return std::numeric_limits<double>::infinity();
    return 10.0 * std::log10((65535.0 * 65535.0) / mse);
}

} // namespace proresforge

#endif // PRORESFORGE_PF_COLOR_REF_H
