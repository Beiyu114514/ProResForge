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
        if (out.size >= 2) {
            const size_t expect = static_cast<size_t>(out.size) *
                                  static_cast<size_t>(out.size) *
                                  static_cast<size_t>(out.size);
            if (out.entries.empty()) out.entries.reserve(expect);
            if (out.entries.size() >= expect) {
                err = "LUT 数据行数超过 LUT_3D_SIZE";
                return false;
            }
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

// ===========================================================================
// 一级调色参考实现（与 Rust crates/prf-dng-engine/src/grade.rs 和
// StudioGlRenderer.kt GLES 3.0 Fragment Shader 逐公式 100% 对齐）
// ===========================================================================

enum class GradeInputSpaceRef : int {
    kWorkingOnly = 0,
    kSrgbGamma   = 1,
    kAppleLog    = 2,
};

struct WheelRef {
    float r = 0.0f;
    float g = 0.0f;
    float b = 0.0f;
    float y = 0.0f;

    bool is_identity() const {
        return std::fabs(r) <= 1e-5f && std::fabs(g) <= 1e-5f &&
               std::fabs(b) <= 1e-5f && std::fabs(y) <= 1e-5f;
    }
};

struct ToneCurveRef {
    std::vector<std::pair<float, float>> points = {{0.0f, 0.0f}, {1.0f, 1.0f}};

    bool is_identity() const {
        return points.size() == 2 &&
               std::fabs(points[0].first) <= 1e-4f &&
               std::fabs(points[0].second) <= 1e-4f &&
               std::fabs(points[1].first - 1.0f) <= 1e-4f &&
               std::fabs(points[1].second - 1.0f) <= 1e-4f;
    }

    std::vector<float> sample_table_256() const {
        std::vector<float> lut(256, 0.0f);
        if (is_identity() || points.size() < 2) {
            for (size_t i = 0; i < 256; ++i) lut[i] = static_cast<float>(i) / 255.0f;
            return lut;
        }
        const size_t n = points.size();
        std::vector<float> deltas(n - 1, 0.0f);
        for (size_t i = 0; i < n - 1; ++i) {
            const float dx = std::max(points[i + 1].first - points[i].first, 1e-6f);
            deltas[i] = (points[i + 1].second - points[i].second) / dx;
        }
        std::vector<float> m(n, 0.0f);
        m[0] = deltas[0];
        m[n - 1] = deltas[n - 2];
        for (size_t i = 1; i < n - 1; ++i) {
            m[i] = (deltas[i - 1] * deltas[i] <= 0.0f) ? 0.0f : 0.5f * (deltas[i - 1] + deltas[i]);
        }
        for (size_t i = 0; i < n - 1; ++i) {
            if (std::fabs(deltas[i]) < 1e-6f) {
                m[i] = 0.0f;
                m[i + 1] = 0.0f;
            } else {
                const float a = m[i] / deltas[i];
                const float b = m[i + 1] / deltas[i];
                const float s2 = a * a + b * b;
                if (s2 > 9.0f) {
                    const float tau = 3.0f / std::sqrt(s2);
                    m[i] = tau * a * deltas[i];
                    m[i + 1] = tau * b * deltas[i];
                }
            }
        }
        size_t seg = 0;
        for (size_t i = 0; i < 256; ++i) {
            const float x = static_cast<float>(i) / 255.0f;
            if (x <= points[0].first) { lut[i] = std::clamp(points[0].second, 0.0f, 1.0f); continue; }
            if (x >= points[n - 1].first) { lut[i] = std::clamp(points[n - 1].second, 0.0f, 1.0f); continue; }
            while (seg + 1 < n - 1 && x > points[seg + 1].first) ++seg;
            const float h = std::max(points[seg + 1].first - points[seg].first, 1e-6f);
            const float t = std::clamp((x - points[seg].first) / h, 0.0f, 1.0f);
            const float t2 = t * t;
            const float t3 = t2 * t;
            const float y = (2.0f * t3 - 3.0f * t2 + 1.0f) * points[seg].second +
                            (t3 - 2.0f * t2 + t) * h * m[seg] +
                            (-2.0f * t3 + 3.0f * t2) * points[seg + 1].second +
                            (t3 - t2) * h * m[seg + 1];
            lut[i] = std::clamp(y, 0.0f, 1.0f);
        }
        return lut;
    }
};

struct PrimaryGradeRef {
    float exposure_ev = 0.0f;
    float temperature = 0.0f;
    float tint        = 0.0f;
    float contrast    = 0.0f;
    float pivot       = 0.435f;
    float highlights  = 0.0f;
    float shadows     = 0.0f;
    float whites      = 0.0f;
    float blacks      = 0.0f;
    float saturation  = 0.0f;
    float vibrance    = 0.0f;
    WheelRef lift;
    WheelRef gamma;
    WheelRef gain;
    ToneCurveRef curve_master;
    ToneCurveRef curve_r;
    ToneCurveRef curve_g;
    ToneCurveRef curve_b;

    bool has_linear_pre() const {
        return std::fabs(exposure_ev) > 1e-6f ||
               std::fabs(temperature) > 1e-6f ||
               std::fabs(tint) > 1e-6f;
    }
    bool has_wheels() const {
        return !lift.is_identity() || !gamma.is_identity() || !gain.is_identity();
    }
    bool has_curves() const {
        return !curve_master.is_identity() || !curve_r.is_identity() ||
               !curve_g.is_identity() || !curve_b.is_identity();
    }
    bool has_primary() const {
        return std::fabs(contrast) > 1e-6f ||
               std::fabs(highlights) > 1e-6f ||
               std::fabs(shadows) > 1e-6f ||
               std::fabs(whites) > 1e-6f ||
               std::fabs(blacks) > 1e-6f ||
               std::fabs(saturation) > 1e-6f ||
               std::fabs(vibrance) > 1e-6f ||
               has_wheels() ||
               has_curves();
    }
    bool is_identity() const { return !has_linear_pre() && !has_primary(); }
};

inline bool ref_parse_curve_points(const std::string &raw, ToneCurveRef &out) {
    out = ToneCurveRef{};
    if (raw.empty()) return true;
    std::vector<std::pair<float, float>> pts;
    size_t pos = 0;
    while (pos <= raw.size()) {
        const size_t comma = raw.find(',', pos);
        const std::string tok = (comma == std::string::npos) ? raw.substr(pos) : raw.substr(pos, comma - pos);
        const size_t colon = tok.find(':');
        if (colon == std::string::npos) return false;
        const std::string xs = tok.substr(0, colon);
        const std::string ys = tok.substr(colon + 1);
        char *ex = nullptr, *ey = nullptr;
        const float x = std::strtof(xs.c_str(), &ex);
        const float y = std::strtof(ys.c_str(), &ey);
        if (ex == xs.c_str() || *ex != '\0' || ey == ys.c_str() || *ey != '\0' ||
            !std::isfinite(x) || !std::isfinite(y)) return false;
        const float xc = std::clamp(x, 0.0f, 1.0f);
        const float yc = std::clamp(y, 0.0f, 1.0f);
        if (!pts.empty() && xc <= pts.back().first + 1e-4f) return false;
        pts.push_back({xc, yc});
        if (comma == std::string::npos) break;
        pos = comma + 1;
    }
    if (pts.size() < 2 || pts.size() > 8) return false;
    out.points = std::move(pts);
    return true;
}

inline bool ref_parse_grade_spec(const std::string &spec, PrimaryGradeRef &out) {
    out = PrimaryGradeRef{};
    const size_t first = spec.find_first_not_of(" \t\r\n");
    if (first == std::string::npos) return true;
    const size_t last = spec.find_last_not_of(" \t\r\n");
    std::string s = spec.substr(first, last - first + 1);

    std::vector<std::string> sections;
    {
        size_t pos = 0;
        while (true) {
            const size_t semi = s.find(';', pos);
            if (semi == std::string::npos) {
                sections.push_back(s.substr(pos));
                break;
            }
            sections.push_back(s.substr(pos, semi - pos));
            pos = semi + 1;
        }
    }

    const std::string &head = sections[0];
    std::vector<std::string> parts;
    size_t pos = 0;
    while (true) {
        const size_t comma = head.find(',', pos);
        if (comma == std::string::npos) {
            parts.push_back(head.substr(pos));
            break;
        }
        parts.push_back(head.substr(pos, comma - pos));
        pos = comma + 1;
    }
    const bool is_v1 = (!parts.empty() && parts[0] == "v1");
    const bool is_v2 = (!parts.empty() && parts[0] == "v2");
    if ((!is_v1 && !is_v2) || (is_v1 && parts.size() != 12) || (is_v2 && parts.size() != 24)) {
        return false;
    }
    if (is_v1 && sections.size() > 1) return false;
    const int nvals = is_v2 ? 23 : 11;
    float v[23] = {};
    for (int i = 0; i < nvals; ++i) {
        char *end = nullptr;
        const float x = std::strtof(parts[i + 1].c_str(), &end);
        if (end == parts[i + 1].c_str() || *end != '\0' || !std::isfinite(x)) return false;
        v[i] = x;
    }
    out.exposure_ev = std::clamp(v[0], -4.0f, 4.0f);
    out.temperature = std::clamp(v[1], -100.0f, 100.0f);
    out.tint        = std::clamp(v[2], -100.0f, 100.0f);
    out.contrast    = std::clamp(v[3], -100.0f, 100.0f);
    out.pivot       = std::clamp(v[4], 0.10f, 0.90f);
    out.highlights  = std::clamp(v[5], -100.0f, 100.0f);
    out.shadows     = std::clamp(v[6], -100.0f, 100.0f);
    out.whites      = std::clamp(v[7], -100.0f, 100.0f);
    out.blacks      = std::clamp(v[8], -100.0f, 100.0f);
    out.saturation  = std::clamp(v[9], -100.0f, 100.0f);
    out.vibrance    = std::clamp(v[10], -100.0f, 100.0f);
    if (is_v2) {
        out.lift  = {std::clamp(v[11], -1.0f, 1.0f), std::clamp(v[12], -1.0f, 1.0f), std::clamp(v[13], -1.0f, 1.0f), std::clamp(v[14], -1.0f, 1.0f)};
        out.gamma = {std::clamp(v[15], -1.0f, 1.0f), std::clamp(v[16], -1.0f, 1.0f), std::clamp(v[17], -1.0f, 1.0f), std::clamp(v[18], -1.0f, 1.0f)};
        out.gain  = {std::clamp(v[19], -1.0f, 1.0f), std::clamp(v[20], -1.0f, 1.0f), std::clamp(v[21], -1.0f, 1.0f), std::clamp(v[22], -1.0f, 1.0f)};
        for (size_t si = 1; si < sections.size(); ++si) {
            const std::string &sec = sections[si];
            if (sec.empty()) continue;
            const size_t eq = sec.find('=');
            if (eq == std::string::npos) return false;
            const std::string key = sec.substr(0, eq);
            const std::string val = sec.substr(eq + 1);
            ToneCurveRef curve;
            if (!ref_parse_curve_points(val, curve)) return false;
            if (key == "L") out.curve_master = std::move(curve);
            else if (key == "R") out.curve_r = std::move(curve);
            else if (key == "G") out.curve_g = std::move(curve);
            else if (key == "B") out.curve_b = std::move(curve);
            else return false;
        }
    }
    return true;
}

inline float ref_sample_lut256(const std::vector<float> &lut, float x) {
    const float f = std::clamp(x, 0.0f, 1.0f) * 255.0f;
    const size_t i0 = std::min<size_t>(254u, static_cast<size_t>(std::floor(f)));
    const float t = f - static_cast<float>(i0);
    return std::clamp(lut[i0] + (lut[i0 + 1] - lut[i0]) * t, 0.0f, 1.0f);
}

inline float ref_inverse_apple_log_f32(float p) {
    constexpr float kR0 = -0.05641088f;
    constexpr float kRt = 0.01f;
    constexpr float kC = 47.28711236f;
    constexpr float kBeta = 0.00964052f;
    constexpr float kGamma = 0.08550479f;
    constexpr float kDelta = 0.69336945f;
    constexpr float kPt = kC * (kRt - kR0) * (kRt - kR0);
    const float pc = std::clamp(p, 0.0f, 1.0f);
    if (pc >= kPt) {
        return std::exp2((pc - kDelta) / kGamma) - kBeta;
    }
    return std::sqrt(std::max(pc, 0.0f) / kC) + kR0;
}

inline Rgb3f ref_linear_pre_scales(const PrimaryGradeRef &g) {
    if (!g.has_linear_pre()) return {1.0f, 1.0f, 1.0f};
    const float ev_mul = std::exp2(std::clamp(g.exposure_ev, -4.0f, 4.0f));
    const float t = std::clamp(g.temperature, -100.0f, 100.0f) * 0.01f;
    const float n = std::clamp(g.tint, -100.0f, 100.0f) * 0.01f;
    if (std::fabs(t) <= 1e-6f && std::fabs(n) <= 1e-6f) {
        return {ev_mul, ev_mul, ev_mul};
    }
    const float gr = std::exp2(0.35f * t + 0.15f * n);
    const float gg = std::exp2(-0.20f * n);
    const float gb = std::exp2(-0.35f * t + 0.15f * n);
    const float luma = std::max(0.2126f * gr + 0.7152f * gg + 0.0722f * gb, 1e-6f);
    return {ev_mul * (gr / luma), ev_mul * (gg / luma), ev_mul * (gb / luma)};
}

inline float ref_smoothstep(float e0, float e1, float x) {
    const float t = std::clamp((x - e0) / (e1 - e0), 0.0f, 1.0f);
    return t * t * (3.0f - 2.0f * t);
}

inline float ref_contrast_curve(float x, float pv, float k) {
    if (x <= pv) {
        const float u = std::clamp(x / pv, 0.0f, 1.0f);
        return pv * std::pow(u, k);
    }
    const float inv_p = 1.0f - pv;
    const float u = std::clamp((1.0f - x) / inv_p, 0.0f, 1.0f);
    return 1.0f - inv_p * std::pow(u, k);
}

inline Rgb3f ref_apply_primary_grade(Rgb3f rgb, const PrimaryGradeRef &gr) {
    float r = std::clamp(rgb.r, 0.0f, 1.0f);
    float g = std::clamp(rgb.g, 0.0f, 1.0f);
    float b = std::clamp(rgb.b, 0.0f, 1.0f);
    if (!gr.has_primary()) return {r, g, b};

    const float bl = std::clamp(gr.blacks, -100.0f, 100.0f) * 0.01f;
    const float wh = std::clamp(gr.whites, -100.0f, 100.0f) * 0.01f;
    if (std::fabs(bl) > 1e-6f || std::fabs(wh) > 1e-6f) {
        const float black_pt = -bl * 0.12f;
        const float white_pt = 1.0f - wh * 0.18f;
        const float inv_span = 1.0f / std::max(white_pt - black_pt, 0.25f);
        r = std::clamp((r - black_pt) * inv_span, 0.0f, 1.0f);
        g = std::clamp((g - black_pt) * inv_span, 0.0f, 1.0f);
        b = std::clamp((b - black_pt) * inv_span, 0.0f, 1.0f);
    }

    const float ct = std::clamp(gr.contrast, -100.0f, 100.0f) * 0.01f;
    if (std::fabs(ct) > 1e-6f) {
        const float pv = std::clamp(gr.pivot, 0.10f, 0.90f);
        const float k = std::exp2(ct * 1.2f);
        r = ref_contrast_curve(r, pv, k);
        g = ref_contrast_curve(g, pv, k);
        b = ref_contrast_curve(b, pv, k);
    }

    const float hi = std::clamp(gr.highlights, -100.0f, 100.0f) * 0.01f;
    const float sh = std::clamp(gr.shadows, -100.0f, 100.0f) * 0.01f;
    if (std::fabs(hi) > 1e-6f || std::fabs(sh) > 1e-6f) {
        const float y = 0.2126f * r + 0.7152f * g + 0.0722f * b;
        const float sh_mask = (1.0f - ref_smoothstep(0.0f, 0.65f, y)) * ref_smoothstep(0.0f, 0.03f, y);
        const float hi_mask = ref_smoothstep(0.35f, 1.0f, y);
        const float delta = sh * 0.40f * sh_mask * (1.0f - y) + hi * 0.40f * hi_mask * y * (1.0f - 0.15f * y);
        const float y_target = std::clamp(y + delta, 0.0f, 1.0f);
        if (y > 1e-5f) {
            const float scale = y_target / y;
            r = std::clamp(r * scale, 0.0f, 1.0f);
            g = std::clamp(g * scale, 0.0f, 1.0f);
            b = std::clamp(b * scale, 0.0f, 1.0f);
        }
    }

    if (gr.has_wheels()) {
        const float lr = (gr.lift.r + gr.lift.y) * 0.25f;
        const float lg = (gr.lift.g + gr.lift.y) * 0.25f;
        const float lb = (gr.lift.b + gr.lift.y) * 0.25f;
        const float er = std::exp2(-(gr.gamma.r + gr.gamma.y) * 0.9f);
        const float eg = std::exp2(-(gr.gamma.g + gr.gamma.y) * 0.9f);
        const float eb = std::exp2(-(gr.gamma.b + gr.gamma.y) * 0.9f);
        const float mr = std::max(0.0f, 1.0f + (gr.gain.r + gr.gain.y) * 0.65f);
        const float mg = std::max(0.0f, 1.0f + (gr.gain.g + gr.gain.y) * 0.65f);
        const float mb = std::max(0.0f, 1.0f + (gr.gain.b + gr.gain.y) * 0.65f);
        r = std::clamp(std::pow(std::max(r * mr + lr * (1.0f - r), 0.0f), er), 0.0f, 1.0f);
        g = std::clamp(std::pow(std::max(g * mg + lg * (1.0f - g), 0.0f), eg), 0.0f, 1.0f);
        b = std::clamp(std::pow(std::max(b * mb + lb * (1.0f - b), 0.0f), eb), 0.0f, 1.0f);
    }

    if (gr.has_curves()) {
        const auto m_lut = gr.curve_master.sample_table_256();
        const auto r_lut = gr.curve_r.sample_table_256();
        const auto g_lut = gr.curve_g.sample_table_256();
        const auto b_lut = gr.curve_b.sample_table_256();
        r = ref_sample_lut256(r_lut, ref_sample_lut256(m_lut, r));
        g = ref_sample_lut256(g_lut, ref_sample_lut256(m_lut, g));
        b = ref_sample_lut256(b_lut, ref_sample_lut256(m_lut, b));
    }

    const float sat = std::clamp(gr.saturation, -100.0f, 100.0f) * 0.01f;
    const float vib = std::clamp(gr.vibrance, -100.0f, 100.0f) * 0.01f;
    if (std::fabs(sat) > 1e-6f || std::fabs(vib) > 1e-6f) {
        const float y = 0.2126f * r + 0.7152f * g + 0.0722f * b;
        const float mx = std::max(r, std::max(g, b));
        const float mn = std::min(r, std::min(g, b));
        const float chroma = mx - mn;
        const float skin_raw = std::clamp((r - g) * 2.5f, 0.0f, 1.0f) *
                               std::clamp((g - b) * 2.5f, 0.0f, 1.0f);
        const float skin_prot = 1.0f - 0.65f * skin_raw;
        const float vib_eff = (vib >= 0.0f)
            ? (vib * (1.0f - chroma) * skin_prot)
            : (vib * (1.0f - 0.5f * chroma));
        const float sat_mul = std::max(0.0f, (1.0f + sat) * (1.0f + vib_eff));
        r = std::clamp(y + (r - y) * sat_mul, 0.0f, 1.0f);
        g = std::clamp(y + (g - y) * sat_mul, 0.0f, 1.0f);
        b = std::clamp(y + (b - y) * sat_mul, 0.0f, 1.0f);
    }

    return {r, g, b};
}

inline Rgb3f ref_eval_full_grade_pixel(Rgb3f rgb, const PrimaryGradeRef &gr,
                                       GradeInputSpaceRef space,
                                       const CubeLut3D *lut, float lut_intensity) {
    rgb = {std::clamp(rgb.r, 0.0f, 1.0f), std::clamp(rgb.g, 0.0f, 1.0f), std::clamp(rgb.b, 0.0f, 1.0f)};
    if (gr.has_linear_pre()) {
        const Rgb3f sc = ref_linear_pre_scales(gr);
        if (space == GradeInputSpaceRef::kSrgbGamma) {
            auto adj = [](float x, float s) {
                const float lin = std::pow(std::max(x, 0.0f), 2.2f);
                return std::pow(std::clamp(lin * s, 0.0f, 1.0f), 1.0f / 2.2f);
            };
            rgb = {adj(rgb.r, sc.r), adj(rgb.g, sc.g), adj(rgb.b, sc.b)};
        } else if (space == GradeInputSpaceRef::kAppleLog) {
            auto adj = [](float x, float s) {
                const float lin = ref_inverse_apple_log_f32(x);
                const float scaled = (lin > 0.0f) ? std::min(lin * s, 1.0f) : lin;
                return ref_apple_log_oetf_f32(scaled);
            };
            rgb = {adj(rgb.r, sc.r), adj(rgb.g, sc.g), adj(rgb.b, sc.b)};
        }
    }
    rgb = ref_apply_primary_grade(rgb, gr);
    if (lut && lut->size > 1 && lut_intensity > 0.0f) {
        const Rgb3f graded = ref_lut3d_tetrahedral(rgb, *lut);
        rgb = ref_rgb_mix(rgb, graded, std::clamp(lut_intensity, 0.0f, 1.0f));
    }
    return {std::clamp(rgb.r, 0.0f, 1.0f), std::clamp(rgb.g, 0.0f, 1.0f), std::clamp(rgb.b, 0.0f, 1.0f)};
}

// ---------------------------------------------------------------------------
// HDR → SDR Hable (Uncharted 2) Filmic Tonemap（与 StudioGlRenderer.kt GLSL 逐式一致）
// ---------------------------------------------------------------------------
enum class HdrTransferRef {
    kNone = 0,
    kPqSmpte2084 = 1,
    kHlgAribB67 = 2,
};

inline float ref_pq_eotf_nits(float v) {
    constexpr float m1 = 2610.0f / 16384.0f;
    constexpr float m2 = (2523.0f / 4096.0f) * 128.0f;
    constexpr float c1 = 3424.0f / 4096.0f;
    constexpr float c2 = (2413.0f / 4096.0f) * 32.0f;
    constexpr float c3 = (2392.0f / 4096.0f) * 32.0f;
    const float vp = std::pow(std::clamp(v, 0.0f, 1.0f), 1.0f / m2);
    const float num = std::max(vp - c1, 0.0f);
    const float den = std::max(c2 - c3 * vp, 1e-6f);
    return 10000.0f * std::pow(num / den, 1.0f / m1);
}

inline float ref_hlg_inv_oetf(float e) {
    constexpr float a = 0.17883277f;
    constexpr float b = 0.28466892f;
    constexpr float c = 0.55991073f;
    const float x = std::clamp(e, 0.0f, 1.0f);
    if (x <= 0.5f) return (x * x) / 3.0f;
    return (std::exp((x - c) / a) + b) / 12.0f;
}

inline float ref_hable_partial(float x) {
    constexpr float A = 0.15f;
    constexpr float B = 0.50f;
    constexpr float C = 0.10f;
    constexpr float D = 0.20f;
    constexpr float E = 0.02f;
    constexpr float F = 0.30f;
    if (x <= 0.0f) return 0.0f;
    constexpr float kBase = (D * E) / (D * F);
    return std::max(0.0f, ((x * (A * x + C * B) + D * E) / (x * (A * x + B) + D * F)) - kBase);
}

/**
 * 将 PQ / HLG BT.2020 非线性信号映射为 Rec.709 SDR [0..1]（参考白 203 nits，峰值 1000 nits）。
 */
inline Rgb3f ref_tonemap_hable_rgb(Rgb3f src, HdrTransferRef trc) {
    if (trc == HdrTransferRef::kNone) {
        return {std::clamp(src.r, 0.0f, 1.0f), std::clamp(src.g, 0.0f, 1.0f), std::clamp(src.b, 0.0f, 1.0f)};
    }
    constexpr float kRefWhiteNits = 203.0f;
    constexpr float kPeakRatio = 1000.0f / kRefWhiteNits; // ~4.9261
    Rgb3f lin;
    if (trc == HdrTransferRef::kPqSmpte2084) {
        lin = {
            ref_pq_eotf_nits(src.r) / kRefWhiteNits,
            ref_pq_eotf_nits(src.g) / kRefWhiteNits,
            ref_pq_eotf_nits(src.b) / kRefWhiteNits,
        };
    } else {
        lin = {
            ref_hlg_inv_oetf(src.r) * kPeakRatio,
            ref_hlg_inv_oetf(src.g) * kPeakRatio,
            ref_hlg_inv_oetf(src.b) * kPeakRatio,
        };
    }
    // BT.2020 → BT.709 线性色域矩阵
    float r709 = std::max(0.0f, 1.6605f * lin.r - 0.5876f * lin.g - 0.0728f * lin.b);
    float g709 = std::max(0.0f, -0.1246f * lin.r + 1.1329f * lin.g - 0.0083f * lin.b);
    float b709 = std::max(0.0f, -0.0182f * lin.r - 0.1006f * lin.g + 1.1187f * lin.b);

    const float white_scale = 1.0f / ref_hable_partial(kPeakRatio);
    float mr = std::clamp(ref_hable_partial(r709) * white_scale, 0.0f, 1.0f);
    float mg = std::clamp(ref_hable_partial(g709) * white_scale, 0.0f, 1.0f);
    float mb = std::clamp(ref_hable_partial(b709) * white_scale, 0.0f, 1.0f);

    // 轻度高光去饱和，避免亮部霓虹色偏
    const float y = 0.2126f * mr + 0.7152f * mg + 0.0722f * mb;
    const float desat = std::clamp((y - 0.72f) / 0.28f, 0.0f, 1.0f) * 0.35f;
    mr = mr + (y - mr) * desat;
    mg = mg + (y - mg) * desat;
    mb = mb + (y - mb) * desat;

    constexpr float inv_gamma = 1.0f / 2.2f;
    return {
        std::pow(std::clamp(mr, 0.0f, 1.0f), inv_gamma),
        std::pow(std::clamp(mg, 0.0f, 1.0f), inv_gamma),
        std::pow(std::clamp(mb, 0.0f, 1.0f), inv_gamma),
    };
}

// ---------------------------------------------------------------------------
// FilmFx（暗角 / 胶片颗粒 / 轻度 3x3 锐化）纯 C++ 参考实现（与 GLSL 同式）
// ---------------------------------------------------------------------------
inline float ref_vignette_gain(float u, float v, float amount) {
    const float a = std::clamp(amount, -1.0f, 1.0f);
    if (std::fabs(a) <= 1e-4f) return 1.0f;
    const float dx = (u - 0.5f) * 2.0f;
    const float dy = (v - 0.5f) * 2.0f;
    const float r2 = std::min(dx * dx + dy * dy, 2.0f);
    return std::clamp(1.0f + a * 0.45f * (r2 * 0.5f), 0.15f, 1.85f);
}

inline float ref_grain_hash(uint32_t x, uint32_t y, uint32_t frame_idx) {
    uint32_t h = x * 374761393u + y * 668265263u + frame_idx * 2246822519u;
    h = (h ^ (h >> 13)) * 1274126177u;
    h ^= (h >> 16);
    return (static_cast<float>(h & 0x00FFFFFFu) / 8388607.5f) - 1.0f; // [-1, +1]
}

inline float ref_grain_delta(uint32_t x, uint32_t y, uint32_t frame_idx, float luma, float amount) {
    const float a = std::clamp(amount, 0.0f, 1.0f);
    if (a <= 1e-4f) return 0.0f;
    const float y0 = std::clamp(luma, 0.0f, 1.0f);
    const float mid_w = 4.0f * y0 * (1.0f - y0);
    return ref_grain_hash(x, y, frame_idx) * (a * 0.085f) * (0.35f + 0.65f * mid_w);
}

inline float ref_sharpen_luma(float center, float left, float right, float up, float down, float amount) {
    const float a = std::clamp(amount, 0.0f, 1.0f);
    if (a <= 1e-4f) return center;
    const float blur = (left + right + up + down) * 0.25f;
    const float detail = std::clamp(center - blur, -0.18f, 0.18f);
    return std::clamp(center + detail * (a * 1.4f), 0.0f, 1.0f);
}

} // namespace proresforge

#endif // PRORESFORGE_PF_COLOR_REF_H
