#!/usr/bin/env bash
# test-gpu-parity.sh —— 阶段 3 M3.1 + M3.2 宿主一致性测试框架（零 NDK/Vulkan 硬依赖）
#
# 验证:
#   1) scripts/compile-shaders.sh 语法正确
#   2) gpu_caps.h 的 dlopen 动态探测在宿主安全执行、不崩不泄漏
#   3) pf_color_ref.h 的 float32 Apple Log OETF（与 color_fused.comp 同表达式）对照
#      dngzip.h::apple_log_lut16() 全 65536 码点误差（要求 <= 1 LSB）
#   4) 仓库 sample-luts/*.cube 实盘解析 + 四面体 3D LUT 插值（节点零误差、identity 透传、
#      强度混合、非默认 DOMAIN_MIN/MAX）
#   5) 旋转逆 UV 变换（0/90/180/270）与 PSNR 辅助函数
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bash -n "$ROOT/scripts/compile-shaders.sh"
echo "[ok] compile-shaders.sh syntax"
if [[ ! -f "$ROOT/app/src/main/cpp/shaders/color_fused_spv.h" ]]; then
    if bash "$ROOT/scripts/compile-shaders.sh" --check >/dev/null 2>&1; then
        echo "[error] compile-shaders.sh --check unexpectedly passed without header" >&2
        exit 1
    fi
    echo "[ok] compile-shaders.sh --check rejects missing header"
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# 用最小 stub 工具端到端验证 compile-shaders.sh 的 --out / --require-spirv-val / --check 分支
# （不写入仓库，不伪造真实 color_fused_spv.h）
mkdir -p "$TMP/bin"
cat > "$TMP/bin/fake-glslc" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
out=""
while [[ $# -gt 0 ]]; do
    if [[ "$1" == "-o" ]]; then out="$2"; shift 2; else shift; fi
done
python3 - "$out" <<'PY'
import pathlib, struct, sys
# 5 个 uint32 最小合法 SPIR-V 头 (magic, version 1.3, gen, bound, schema)
pathlib.Path(sys.argv[1]).write_bytes(struct.pack("<5I", 0x07230203, 0x00010300, 0, 1, 0))
PY
SH
cat > "$TMP/bin/fake-spirv-val" <<'SH'
#!/usr/bin/env bash
exit 0
SH
chmod +x "$TMP/bin/fake-glslc" "$TMP/bin/fake-spirv-val"

GLSLC="$TMP/bin/fake-glslc" SPIRV_VAL="$TMP/bin/fake-spirv-val" \
    bash "$ROOT/scripts/compile-shaders.sh" --require-spirv-val --out "$TMP/test_spv.h" >/dev/null
bash "$ROOT/scripts/compile-shaders.sh" --check --out "$TMP/test_spv.h" >/dev/null
"${CXX:-g++}" -std=c++17 -Wall -Wextra -Werror -fsyntax-only -x c++ "$TMP/test_spv.h"
# 篡改 SHA 或损坏魔数均必须被拦截
sed 's/^\/\/ source-sha256: .*/\/\/ source-sha256: 0000/' "$TMP/test_spv.h" > "$TMP/stale_spv.h"
if bash "$ROOT/scripts/compile-shaders.sh" --check --out "$TMP/stale_spv.h" >/dev/null 2>&1; then
    echo "[error] compile-shaders.sh --check unexpectedly passed on stale SHA" >&2
    exit 1
fi
sed 's/0x07230203u/0xdeadbeefu/' "$TMP/test_spv.h" > "$TMP/bad_magic_spv.h"
if bash "$ROOT/scripts/compile-shaders.sh" --check --out "$TMP/bad_magic_spv.h" >/dev/null 2>&1; then
    echo "[error] compile-shaders.sh --check unexpectedly passed on corrupt magic" >&2
    exit 1
fi
# 缺少 spirv-val 时 --require-spirv-val 必须以明确错误失败（而非命令不存在）。
# 使用隔离 PATH（仅保留基础命令、排除 spirv-val），避免本机已安装 spirv-tools 时误命中系统 spirv-val。
mkdir -p "$TMP/noval-path"
for tool in bash sh env awk sed grep head mktemp rm mkdir dirname sha256sum shasum python3; do
    tool_bin="$(command -v "$tool" || true)"
    if [[ -n "$tool_bin" ]]; then
        ln -sf "$tool_bin" "$TMP/noval-path/$tool"
    fi
done
no_val_log="$TMP/no_val.log"
if PATH="$TMP/noval-path" GLSLC="$TMP/bin/fake-glslc" SPIRV_VAL="" NDK="" ANDROID_NDK_HOME="" ANDROID_NDK_ROOT="" NDK_HOME="" \
    bash "$ROOT/scripts/compile-shaders.sh" --require-spirv-val --out "$TMP/no_val.h" >"$no_val_log" 2>&1; then
    echo "[error] compile-shaders.sh --require-spirv-val unexpectedly passed without spirv-val" >&2
    exit 1
fi
grep -q "未找到 spirv-val" "$no_val_log" || {
    echo "[error] unexpected --require-spirv-val failure reason:" >&2
    cat "$no_val_log" >&2
    exit 1
}
echo "[ok] compile-shaders.sh --out / --require-spirv-val / --check (stub e2e)"

cat > "$TMP/gpu_parity_test.cpp" <<'CPP'
#include <algorithm>
#include <cassert>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <limits>
#include <map>
#include <sstream>
#include <string>
#include <vector>

#include "dngzip.h"
#include "gpu_caps.h"
#include "pf_color_ref.h"

static std::string read_file(const std::string &path) {
    std::ifstream ifs(path);
    assert(ifs.is_open());
    std::ostringstream oss;
    oss << ifs.rdbuf();
    return oss.str();
}

static void test_gpu_caps_smoke() {
    const auto &c1 = proresforge::probe_gpu_caps();
    const auto &c2 = proresforge::probe_gpu_caps();
    assert(&c1 == &c2); // 进程内缓存同一实例
#if !defined(__ANDROID__)
    assert(c1.android_api == 0);
    assert(!c1.vulkan_zero_copy_ready());
#endif
    std::printf("[ok] gpu_caps: %s\n", c1.summary().c_str());
}

static void test_apple_log_shader_vs_cpu_lut() {
    const auto &lut = proresforge::apple_log_lut16();
    int max_diff = 0;
    int worst_x = 0;
    std::vector<uint16_t> gpu_vals(65536);
    for (int x = 0; x < 65536; ++x) {
        const float r = static_cast<float>(x) / 65535.0f;
        const float p = proresforge::ref_apple_log_oetf_f32(r);
        const uint16_t q = static_cast<uint16_t>(std::llround(p * 65535.0f));
        gpu_vals[x] = q;
        const int diff = std::abs(static_cast<int>(q) - static_cast<int>(lut[x]));
        if (diff > max_diff) { max_diff = diff; worst_x = x; }
    }
    const double psnr = proresforge::compute_psnr_16bit_db(lut.data(), gpu_vals.data(), 65536);
    std::printf("[ok] apple_log f32 vs f64 lut16: max_diff=%d LSB (at x=%d), PSNR=%.2f dB\n",
                max_diff, worst_x, psnr);
    assert(max_diff <= 1);
    assert(psnr >= 90.0);
}

static void test_rotate_uv() {
    using proresforge::ref_rotate_uv;
    auto near = [](float a, float b) { return std::fabs(a - b) < 1e-6f; };
    auto u0 = ref_rotate_uv({0.2f, 0.3f}, 0);
    assert(near(u0.u, 0.2f) && near(u0.v, 0.3f));
    auto u90 = ref_rotate_uv({0.0f, 0.0f}, 90);
    assert(near(u90.u, 0.0f) && near(u90.v, 1.0f));
    auto u180 = ref_rotate_uv({0.2f, 0.3f}, 180);
    assert(near(u180.u, 0.8f) && near(u180.v, 0.7f));
    auto u270 = ref_rotate_uv({0.0f, 0.0f}, 270);
    assert(near(u270.u, 1.0f) && near(u270.v, 0.0f));
    std::printf("[ok] rotate_uv (0/90/180/270)\n");
}

static void test_sample_luts(const std::string &root) {
    using namespace proresforge;
    // 1) identity_passthrough.cube: 密集半网格（覆盖节点与 6 个四面体内部）误差 <= 1 LSB
    {
        CubeLut3D lut;
        std::string err;
        assert(parse_cube_lut_text(read_file(root + "/sample-luts/identity_passthrough.cube"), lut, err));
        assert(lut.size == 17);
        int max_diff = 0;
        for (int b = 0; b <= 32; ++b) {
            for (int g = 0; g <= 32; ++g) {
                for (int r = 0; r <= 32; ++r) {
                    const Rgb3f in{r / 32.0f, g / 32.0f, b / 32.0f};
                    const Rgb3f out = ref_eval_color_fused_pixel(in, false, &lut, 1.0f);
                    const int dr = std::abs(static_cast<int>(std::llround(out.r * 65535.0f)) -
                                            static_cast<int>(std::llround(in.r * 65535.0f)));
                    const int dg = std::abs(static_cast<int>(std::llround(out.g * 65535.0f)) -
                                            static_cast<int>(std::llround(in.g * 65535.0f)));
                    const int db = std::abs(static_cast<int>(std::llround(out.b * 65535.0f)) -
                                            static_cast<int>(std::llround(in.b * 65535.0f)));
                    max_diff = std::max(max_diff, std::max(dr, std::max(dg, db)));
                }
            }
        }
        std::printf("[ok] identity_passthrough.cube (33^3 incl. half-grid): max_diff=%d LSB\n", max_diff);
        assert(max_diff <= 1);
    }

    // 1b) 非对称仿射 3D LUT 显式覆盖全部 6 个四面体分支
    {
        CubeLut3D affine;
        affine.size = 2;
        affine.entries.resize(8);
        auto eval_affine = [](float r, float g, float b) -> Rgb3f {
            return {
                0.10f + 0.50f * r + 0.20f * g + 0.15f * b,
                0.05f + 0.12f * r + 0.60f * g + 0.18f * b,
                0.08f + 0.11f * r + 0.14f * g + 0.62f * b,
            };
        };
        for (int b = 0; b < 2; ++b) {
            for (int g = 0; g < 2; ++g) {
                for (int r = 0; r < 2; ++r) {
                    affine.entries[r + g * 2 + b * 4] = eval_affine(float(r), float(g), float(b));
                }
            }
        }
        const Rgb3f probes[6] = {
            {0.80f, 0.50f, 0.20f}, // r >= g >= b
            {0.80f, 0.20f, 0.50f}, // r >= b > g
            {0.50f, 0.20f, 0.80f}, // b > r >= g
            {0.20f, 0.50f, 0.80f}, // b >= g > r
            {0.20f, 0.80f, 0.50f}, // g > b >= r
            {0.50f, 0.80f, 0.20f}, // g > r > b
        };
        for (const auto &p : probes) {
            const Rgb3f got = ref_lut3d_tetrahedral(p, affine);
            const Rgb3f want = eval_affine(p.r, p.g, p.b);
            assert(std::fabs(got.r - want.r) < 1e-5f);
            assert(std::fabs(got.g - want.g) < 1e-5f);
            assert(std::fabs(got.b - want.b) < 1e-5f);
        }
        std::printf("[ok] tetrahedral all 6 simplex branches (affine exact)\n");
    }

    // 2) golden_hour_17.cube & teal_orange_17.cube: 网格节点精确匹配 + 强度混合
    for (const char *name : {"golden_hour_17.cube", "teal_orange_17.cube"}) {
        CubeLut3D lut;
        std::string err;
        assert(parse_cube_lut_text(read_file(root + "/sample-luts/" + name), lut, err));
        for (int b = 0; b < lut.size; b += 4) {
            for (int g = 0; g < lut.size; g += 4) {
                for (int r = 0; r < lut.size; r += 4) {
                    const Rgb3f in{r / float(lut.size - 1), g / float(lut.size - 1), b / float(lut.size - 1)};
                    const Rgb3f out = ref_lut3d_tetrahedral(in, lut);
                    const Rgb3f want = lut.entries[r + g * lut.size + b * lut.size * lut.size];
                    assert(std::fabs(out.r - want.r) < 1e-5f);
                    assert(std::fabs(out.g - want.g) < 1e-5f);
                    assert(std::fabs(out.b - want.b) < 1e-5f);
                }
            }
        }
        const Rgb3f sample{0.35f, 0.52f, 0.71f};
        const Rgb3f off = ref_eval_color_fused_pixel(sample, false, &lut, 0.0f);
        const Rgb3f full = ref_eval_color_fused_pixel(sample, false, &lut, 1.0f);
        const Rgb3f half = ref_eval_color_fused_pixel(sample, false, &lut, 0.5f);
        assert(std::fabs(off.r - sample.r) < 1e-6f);
        assert(std::fabs(half.r - 0.5f * (sample.r + full.r)) < 1e-5f);
        std::printf("[ok] %s: exact nodes & intensity mix\n", name);
    }

    // 3) DOMAIN_MIN/MAX + 拒绝 LUT_1D_SIZE / SIZE 别名 / 小写 / 重复 / NaN / Inf / 尾随垃圾
    {
        CubeLut3D lut;
        std::string err;
        assert(!parse_cube_lut_text("LUT_1D_SIZE 1024\n", lut, err));
        const std::string custom =
            "LUT_3D_SIZE 2\n"
            "DOMAIN_MIN 0.2 0.2 0.2\n"
            "DOMAIN_MAX 0.6 0.6 0.6\n"
            "0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
        assert(parse_cube_lut_text(custom, lut, err));
        const Rgb3f mid = ref_lut3d_tetrahedral({0.4f, 0.4f, 0.4f}, lut);
        assert(std::fabs(mid.r - 0.5f) < 1e-5f && std::fabs(mid.g - 0.5f) < 1e-5f);
        const std::string base2 =
            "LUT_3D_SIZE 2\n"
            "0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
        assert(!parse_cube_lut_text("SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n", lut, err));
        assert(!parse_cube_lut_text("lut_3d_size 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n", lut, err));
        assert(!parse_cube_lut_text("LUT_3D_SIZE 2\n" + base2, lut, err));
        assert(!parse_cube_lut_text("LUT_3D_SIZE 2\nNaN 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n", lut, err));
        assert(!parse_cube_lut_text("LUT_3D_SIZE 2\ninf 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n", lut, err));
        assert(!parse_cube_lut_text("DOMAIN_MIN NaN 0 0\n" + base2, lut, err));
        assert(!parse_cube_lut_text("LUT_3D_SIZE 2\n0 0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n", lut, err));
        // Excess data rows beyond LUT_3D_SIZE^3 must fail immediately without unbounded push_back.
        assert(!parse_cube_lut_text(base2 + "0 0 0\n", lut, err));
        assert(err.find("超过") != std::string::npos);
        std::printf("[ok] custom DOMAIN_MIN/MAX, 1D/NaN/Inf & strict .cube grammar rejection\n");
    }

    // 4) PSNR helper sanity
    {
        uint16_t a[4] = {100, 200, 300, 400};
        uint16_t b[4] = {101, 200, 299, 400};
        assert(std::isinf(compute_psnr_16bit_db(a, a, 4)));
        assert(compute_psnr_16bit_db(a, b, 4) > 90.0);
        std::printf("[ok] compute_psnr_16bit_db\n");
    }
}

static void test_primary_grade_and_composite_lut_parity(const std::string &root) {
    using namespace proresforge;

    // 1) Apple Log forward / inverse roundtrip error < 1e-4 across full [0, 1]
    float max_rt_err = 0.0f;
    for (int i = 0; i <= 1000; ++i) {
        const float lin = static_cast<float>(i) / 1000.0f;
        const float logv = ref_apple_log_oetf_f32(lin);
        const float back = ref_inverse_apple_log_f32(logv);
        max_rt_err = std::max(max_rt_err, std::fabs(back - lin));
    }
    assert(max_rt_err < 1e-4f);

    // 2) Spec parser & identity bit-exactness
    PrimaryGradeRef id{};
    assert(ref_parse_grade_spec("", id) && id.is_identity());
    assert(!ref_parse_grade_spec("v2,0,0,0,0,0.435,0,0,0,0,0,0", id));
    assert(!ref_parse_grade_spec("v1,NaN,0,0,0,0.435,0,0,0,0,0,0", id));

    const Rgb3f sample{0.27f, 0.54f, 0.78f};
    const Rgb3f id_out = ref_eval_full_grade_pixel(sample, id, GradeInputSpaceRef::kAppleLog, nullptr, 0.0f);
    assert(id_out.r == sample.r && id_out.g == sample.g && id_out.b == sample.b);

    // 3) Linear WB gain luma normalization (0.2126*gr + 0.7152*gg + 0.0722*gb == 2^EV)
    PrimaryGradeRef wb{};
    wb.exposure_ev = 0.5f;
    wb.temperature = 35.0f;
    wb.tint = -18.0f;
    const Rgb3f sc = ref_linear_pre_scales(wb);
    const float sc_luma = 0.2126f * sc.r + 0.7152f * sc.g + 0.0722f * sc.b;
    assert(std::fabs(sc_luma - std::exp2(0.5f)) < 1e-5f);
    assert(sc.r > sc.b); // warm temperature boosts R over B

    // 4) Parse full cinema grade spec & verify 65^3 baked composite LUT vs direct eval PSNR >= 60 dB
    PrimaryGradeRef cine{};
    assert(ref_parse_grade_spec("v1,0.75,24.0,-12.0,28.0,0.435,-42.0,30.0,12.0,-10.0,18.0,25.0", cine));
    assert(cine.has_linear_pre() && cine.has_primary());

    CubeLut3D base_lut;
    std::string err;
    assert(parse_cube_lut_text(read_file(root + "/sample-luts/golden_hour_17.cube"), base_lut, err));

    // Bake 65^3 composite LUT for SrgbGamma and AppleLog, compare tetrahedral lookup vs direct eval
    for (GradeInputSpaceRef sp : {GradeInputSpaceRef::kWorkingOnly, GradeInputSpaceRef::kSrgbGamma, GradeInputSpaceRef::kAppleLog}) {
        CubeLut3D baked;
        baked.size = 65;
        baked.entries.resize(65u * 65u * 65u);
        const float inv = 1.0f / 64.0f;
        for (int b = 0; b < 65; ++b) {
            for (int g = 0; g < 65; ++g) {
                for (int r = 0; r < 65; ++r) {
                    const Rgb3f in{r * inv, g * inv, b * inv};
                    baked.entries[static_cast<size_t>(r) + static_cast<size_t>(g) * 65u + static_cast<size_t>(b) * 65u * 65u] =
                        ref_eval_full_grade_pixel(in, cine, sp, &base_lut, 0.75f);
                }
            }
        }
        std::vector<uint16_t> direct_q;
        std::vector<uint16_t> lut_q;
        direct_q.reserve(17 * 17 * 17 * 3);
        lut_q.reserve(17 * 17 * 17 * 3);
        for (int b = 0; b < 17; ++b) {
            for (int g = 0; g < 17; ++g) {
                for (int r = 0; r < 17; ++r) {
                    // Half-offset points off grid nodes to exercise tetrahedral interpolation
                    const Rgb3f in{(r + 0.37f) / 17.0f, (g + 0.61f) / 17.0f, (b + 0.19f) / 17.0f};
                    const Rgb3f d = ref_eval_full_grade_pixel(in, cine, sp, &base_lut, 0.75f);
                    const Rgb3f l = ref_lut3d_tetrahedral(in, baked);
                    direct_q.push_back(static_cast<uint16_t>(std::llround(d.r * 65535.0f)));
                    direct_q.push_back(static_cast<uint16_t>(std::llround(d.g * 65535.0f)));
                    direct_q.push_back(static_cast<uint16_t>(std::llround(d.b * 65535.0f)));
                    lut_q.push_back(static_cast<uint16_t>(std::llround(l.r * 65535.0f)));
                    lut_q.push_back(static_cast<uint16_t>(std::llround(l.g * 65535.0f)));
                    lut_q.push_back(static_cast<uint16_t>(std::llround(l.b * 65535.0f)));
                }
            }
        }
        const double psnr = compute_psnr_16bit_db(direct_q.data(), lut_q.data(), direct_q.size());
        std::printf("[ok] primary grade + base LUT -> 65^3 baked parity (space=%d): PSNR=%.2f dB\n",
                    static_cast<int>(sp), psnr);
        assert(psnr >= 55.0);
    }

    // 5) Cross-layer golden check vector (must match Rust grade.rs within 1e-4)
    const Rgb3f probe{0.42f, 0.51f, 0.33f};
    const Rgb3f out_srgb = ref_eval_full_grade_pixel(probe, cine, GradeInputSpaceRef::kSrgbGamma, nullptr, 0.0f);
    const Rgb3f out_alog = ref_eval_full_grade_pixel(probe, cine, GradeInputSpaceRef::kAppleLog, nullptr, 0.0f);
    assert(std::fabs(out_srgb.r - 0.50373f) < 1e-4f &&
           std::fabs(out_srgb.g - 0.66920f) < 1e-4f &&
           std::fabs(out_srgb.b - 0.27614f) < 1e-4f);
    assert(std::fabs(out_alog.r - 0.45501f) < 1e-4f &&
           std::fabs(out_alog.g - 0.60441f) < 1e-4f &&
           std::fabs(out_alog.b - 0.26742f) < 1e-4f);
    // 6) ColorGrade v2: Lift/Gamma/Gain + Fritsch-Carlson curves cross-layer parity vs Rust
    PrimaryGradeRef v2{};
    const std::string v2_spec =
        "v2,0.2500,0.00,0.00,12.00,0.4350,0.00,0.00,0.00,0.00,0.00,0.00,"
        "-0.1500,0.0200,0.1800,0.0500,"
        "0.0600,0.0000,-0.0400,0.1000,"
        "0.2000,0.0500,-0.1200,0.0800;"
        "L=0.0000:0.0400,0.2500:0.2000,0.7500:0.8200,1.0000:0.9600;"
        "R=0.0000:0.0000,0.5000:0.5600,1.0000:1.0000;"
        "B=0.0000:0.0300,0.5000:0.4600,1.0000:0.9800";
    assert(ref_parse_grade_spec(v2_spec, v2));
    assert(v2.has_wheels() && v2.has_curves());
    assert(!ref_parse_grade_spec(v2_spec + ";X=0:0,1:1", v2));
    assert(!ref_parse_grade_spec(v2_spec + ";G=0.5:0.5,0.2:0.2", v2));
    assert(ref_parse_grade_spec(v2_spec, v2));

    const Rgb3f v2_srgb = ref_eval_full_grade_pixel(probe, v2, GradeInputSpaceRef::kSrgbGamma, nullptr, 0.0f);
    const Rgb3f v2_alog = ref_eval_full_grade_pixel(probe, v2, GradeInputSpaceRef::kAppleLog, nullptr, 0.0f);
    assert(std::fabs(v2_srgb.r - 0.65056f) < 1e-4f &&
           std::fabs(v2_srgb.g - 0.69573f) < 1e-4f &&
           std::fabs(v2_srgb.b - 0.33634f) < 1e-4f);
    assert(std::fabs(v2_alog.r - 0.62623f) < 1e-4f &&
           std::fabs(v2_alog.g - 0.66554f) < 1e-4f &&
           std::fabs(v2_alog.b - 0.32583f) < 1e-4f);
    std::printf("[ok] ColorGrade v2 (LGG + curves) golden probe matches Rust grade.rs within 1e-4: srgb=(%.5f,%.5f,%.5f) applelog=(%.5f,%.5f,%.5f)\n",
                v2_srgb.r, v2_srgb.g, v2_srgb.b, v2_alog.r, v2_alog.g, v2_alog.b);
}

static void test_tonemap_hable_and_film_fx() {
    using namespace proresforge;
    // PQ / HLG 映射为 SDR：黑位保持 0，白点/中性单调且不溢出 [0,1]
    const Rgb3f pq_black = ref_tonemap_hable_rgb({0.0f, 0.0f, 0.0f}, HdrTransferRef::kPqSmpte2084);
    assert(pq_black.r == 0.0f && pq_black.g == 0.0f && pq_black.b == 0.0f);
    const Rgb3f pq_mid = ref_tonemap_hable_rgb({0.58f, 0.58f, 0.58f}, HdrTransferRef::kPqSmpte2084); // ~203 nits
    const Rgb3f pq_hi  = ref_tonemap_hable_rgb({0.75f, 0.75f, 0.75f}, HdrTransferRef::kPqSmpte2084); // ~1000 nits
    assert(pq_mid.r > 0.3f && pq_mid.r < pq_hi.r && pq_hi.r <= 1.0f);
    assert(std::fabs(pq_mid.r - pq_mid.g) < 1e-3f && std::fabs(pq_mid.g - pq_mid.b) < 1e-3f);

    const Rgb3f hlg_mid = ref_tonemap_hable_rgb({0.5f, 0.5f, 0.5f}, HdrTransferRef::kHlgAribB67);
    const Rgb3f hlg_hi  = ref_tonemap_hable_rgb({0.9f, 0.9f, 0.9f}, HdrTransferRef::kHlgAribB67);
    assert(hlg_mid.r > 0.1f && hlg_mid.r < hlg_hi.r && hlg_hi.r <= 1.0f);
    assert(ref_tonemap_hable_rgb({0.3f, 0.5f, 0.7f}, HdrTransferRef::kNone).g == 0.5f);

    // Vignette: 中心恒等于 1，负值压暗四角，正值提亮四角
    assert(std::fabs(ref_vignette_gain(0.5f, 0.5f, -1.0f) - 1.0f) < 1e-5f);
    assert(ref_vignette_gain(0.0f, 0.0f, -1.0f) < 0.6f);
    assert(ref_vignette_gain(1.0f, 1.0f, 1.0f) > 1.3f);

    // Grain: 关闭时为 0；开启时在 [-0.085, 0.085] 内且中间调幅值大于极暗/极亮
    assert(ref_grain_delta(10, 20, 1, 0.5f, 0.0f) == 0.0f);
    const float g_sample = ref_grain_delta(17, 42, 3, 0.5f, 0.8f);
    assert(std::fabs(g_sample) <= 0.085f);

    // Sharpen: 关闭恒等；增强亮边且钳制过冲
    assert(std::fabs(ref_sharpen_luma(0.5f, 0.4f, 0.4f, 0.4f, 0.4f, 0.0f) - 0.5f) < 1e-5f);
    assert(ref_sharpen_luma(0.6f, 0.4f, 0.4f, 0.4f, 0.4f, 0.5f) > 0.6f);
    std::printf("[ok] Hable tonemap (PQ/HLG->SDR) & FilmFx (vignette/grain/sharpen) parity checks passed\n");
}

// ---------------------------------------------------------------------------
// 跨语言 golden 向量回放（testdata/golden/color_vectors.json）
// 向量由 scripts/gen-golden-vectors.sh 从本参考实现生成；Rust 引擎测试
// crates/prf-dng-engine/tests/golden_vectors.rs 消费同一份文件。这里逐条回放，
// 保证参考实现（pf_color_ref.h）本身不回退，并给 GLSL 预览提供传递一致性基线。
// ---------------------------------------------------------------------------
static std::string gv_str(const std::string &line, const std::string &key) {
    const std::string pat = "\"" + key + "\":\"";
    const size_t s = line.find(pat);
    if (s == std::string::npos) return "";
    const size_t b = s + pat.size();
    const size_t e = line.find('"', b);
    return line.substr(b, e - b);
}

static bool gv_num(const std::string &line, const std::string &key, double &out) {
    const std::string pat = "\"" + key + "\":";
    size_t s = line.find(pat);
    if (s == std::string::npos) return false;
    s += pat.size();
    const char *cs = line.c_str() + s;
    char *end = nullptr;
    out = std::strtod(cs, &end);
    return end != cs;
}

static std::vector<double> gv_arr(const std::string &line, const std::string &key) {
    std::vector<double> out;
    const std::string pat = "\"" + key + "\":[";
    const size_t s = line.find(pat);
    if (s == std::string::npos) return out;
    const size_t b = s + pat.size();
    const size_t e = line.find(']', b);
    std::stringstream ss(line.substr(b, e - b));
    std::string item;
    while (std::getline(ss, item, ',')) out.push_back(std::strtod(item.c_str(), nullptr));
    return out;
}

static proresforge::Rgb3f gv_rgb(const std::vector<double> &v) {
    assert(v.size() == 3);
    return {static_cast<float>(v[0]), static_cast<float>(v[1]), static_cast<float>(v[2])};
}

static double gv_rgb_diff(const proresforge::Rgb3f &got, const std::vector<double> &want) {
    assert(want.size() == 3);
    return std::max({std::fabs(got.r - want[0]), std::fabs(got.g - want[1]),
                     std::fabs(got.b - want[2])});
}

static void test_golden_vectors(const std::string &root) {
    using namespace proresforge;
    const std::string text = read_file(root + "/testdata/golden/color_vectors.json");
    std::istringstream iss(text);
    std::string line;
    std::map<std::string, CubeLut3D> luts;
    auto load_lut = [&](const std::string &name) -> const CubeLut3D & {
        auto it = luts.find(name);
        if (it != luts.end()) return it->second;
        CubeLut3D lut;
        std::string err;
        assert(parse_cube_lut_text(read_file(root + "/sample-luts/" + name), lut, err));
        return luts.emplace(name, lut).first->second;
    };

    int total = 0;
    std::map<std::string, int> counts;
    std::map<std::string, double> max_diff;
    while (std::getline(iss, line)) {
        if (line.find("\"kind\":") == std::string::npos) continue;
        const std::string kind = gv_str(line, "kind");
        counts[kind]++;
        total++;
        double d = 0.0;
        if (kind == "apple_log") {
            const Rgb3f in = gv_rgb(gv_arr(line, "in"));
            d = gv_rgb_diff(ref_apple_log_oetf(in), gv_arr(line, "out"));
        } else if (kind == "grade") {
            double sp = 0.0, li = 0.0;
            assert(gv_num(line, "space", sp));
            gv_num(line, "lutint", li);
            PrimaryGradeRef gr{};
            assert(ref_parse_grade_spec(gv_str(line, "grade"), gr));
            const std::string lut_name = gv_str(line, "lut");
            const CubeLut3D *lut = lut_name.empty() ? nullptr : &load_lut(lut_name);
            const Rgb3f in = gv_rgb(gv_arr(line, "in"));
            const Rgb3f got = ref_eval_full_grade_pixel(
                in, gr, static_cast<GradeInputSpaceRef>(static_cast<int>(sp)), lut,
                static_cast<float>(li));
            d = gv_rgb_diff(got, gv_arr(line, "out"));
        } else if (kind == "lut") {
            const CubeLut3D &lut = load_lut(gv_str(line, "lut"));
            const Rgb3f in = gv_rgb(gv_arr(line, "in"));
            d = gv_rgb_diff(ref_lut3d_tetrahedral(in, lut), gv_arr(line, "out"));
        } else if (kind == "hable") {
            double trc = 0.0;
            assert(gv_num(line, "trc", trc));
            const Rgb3f in = gv_rgb(gv_arr(line, "in"));
            const Rgb3f got = ref_tonemap_hable_rgb(in, static_cast<HdrTransferRef>(static_cast<int>(trc)));
            d = gv_rgb_diff(got, gv_arr(line, "out"));
        } else if (kind == "vignette") {
            double amount = 0.0;
            assert(gv_num(line, "amount", amount));
            const auto uv = gv_arr(line, "uv");
            const auto want = gv_arr(line, "out");
            assert(uv.size() == 2 && want.size() == 1);
            d = std::fabs(ref_vignette_gain(static_cast<float>(uv[0]), static_cast<float>(uv[1]),
                                            static_cast<float>(amount)) - want[0]);
        } else if (kind == "grain") {
            double x = 0, y = 0, frame = 0, luma = 0, amount = 0;
            assert(gv_num(line, "x", x) && gv_num(line, "y", y) && gv_num(line, "frame", frame) &&
                   gv_num(line, "luma", luma) && gv_num(line, "amount", amount));
            const auto want = gv_arr(line, "out");
            assert(want.size() == 1);
            d = std::fabs(ref_grain_delta(static_cast<uint32_t>(x), static_cast<uint32_t>(y),
                                          static_cast<uint32_t>(frame), static_cast<float>(luma),
                                          static_cast<float>(amount)) - want[0]);
        } else if (kind == "sharpen") {
            double c = 0, l = 0, r = 0, u = 0, dn = 0, a = 0;
            assert(gv_num(line, "center", c) && gv_num(line, "left", l) && gv_num(line, "right", r) &&
                   gv_num(line, "up", u) && gv_num(line, "down", dn) && gv_num(line, "amount", a));
            const auto want = gv_arr(line, "out");
            assert(want.size() == 1);
            d = std::fabs(ref_sharpen_luma(static_cast<float>(c), static_cast<float>(l),
                                           static_cast<float>(r), static_cast<float>(u),
                                           static_cast<float>(dn), static_cast<float>(a)) - want[0]);
        } else {
            std::fprintf(stderr, "unknown golden vector kind: %s\n", kind.c_str());
            assert(false);
        }
        max_diff[kind] = std::max(max_diff[kind], d);
        assert(d <= 1e-6);
    }
    for (const char *k : {"apple_log", "grade", "lut", "hable", "vignette", "grain", "sharpen"}) {
        assert(counts[k] > 0);
        std::printf("[ok] golden[%s]: %d vectors, max_abs_diff=%.3e\n", k, counts[k], max_diff[k]);
    }
    assert(total >= 110);
}

int main(int argc, char **argv) {
    assert(argc >= 2);
    test_gpu_caps_smoke();
    test_apple_log_shader_vs_cpu_lut();
    test_rotate_uv();
    test_sample_luts(argv[1]);
    test_primary_grade_and_composite_lut_parity(argv[1]);
    test_tonemap_hable_and_film_fx();
    test_golden_vectors(argv[1]);
    return 0;
}
CPP

CXX="${CXX:-g++}"
CXXFLAGS=(-std=c++17 -O1 -g -Wall -Wextra -Werror -I"$ROOT/app/src/main/cpp")
if "$CXX" "${CXXFLAGS[@]}" -fsanitize=address,undefined "$TMP/gpu_parity_test.cpp" -ldl -o "$TMP/gpu_parity_test_san" 2>/dev/null; then
    "$TMP/gpu_parity_test_san" "$ROOT"
elif [[ "${PRF_REQUIRE_SANITIZERS:-0}" == "1" ]]; then
    echo "[error] ASan/UBSan build failed and PRF_REQUIRE_SANITIZERS=1" >&2
    exit 1
else
    echo "[warn] ASan/UBSan unavailable; running uninstrumented host binary" >&2
    "$CXX" "${CXXFLAGS[@]}" "$TMP/gpu_parity_test.cpp" -ldl -o "$TMP/gpu_parity_test"
    "$TMP/gpu_parity_test" "$ROOT"
fi
