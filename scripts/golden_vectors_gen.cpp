// golden_vectors_gen.cpp —— 生成跨语言色彩 golden 向量（testdata/golden/color_vectors.json）
//
// 单一真源：app/src/main/cpp/pf_color_ref.h（与 GLSL 预览着色器逐式一致的参考实现）。
// 由 scripts/gen-golden-vectors.sh 编译并运行；生成结果由以下三端共同消费：
//   * C++ 宿主：scripts/test-gpu-parity.sh（逐条回放全部向量，校验参考实现不回退）
//   * Rust 引擎：crates/prf-dng-engine/tests/golden_vectors.rs（apple_log / grade / lut 三类）
//   * GLSL 预览：通过 pf_color_ref.h 与 StudioGlRenderer.kt 的既有 parity 约束传递覆盖
//
// 输出格式约定（为便于无依赖解析，每个向量占一行，字段顺序固定）：
//   {"id":"...","kind":"<kind>",<kind 参数>,"in":[...],"out":[...]}
// 字符串字段不含引号/反斜杠；数字使用 %.9g（C locale），跨机器字节级可复现。
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <fstream>
#include <map>
#include <sstream>
#include <string>
#include <vector>

#include "pf_color_ref.h"

using namespace proresforge;

static std::string read_file(const std::string &path) {
    std::ifstream ifs(path);
    if (!ifs.is_open()) {
        std::fprintf(stderr, "golden_vectors_gen: cannot open %s\n", path.c_str());
        std::exit(2);
    }
    std::ostringstream oss;
    oss << ifs.rdbuf();
    return oss.str();
}

static std::string fmt_num(double v) {
    char buf[64];
    std::snprintf(buf, sizeof(buf), "%.9g", v);
    return buf;
}

static std::string fmt_rgb(const Rgb3f &c) {
    return "[" + fmt_num(c.r) + "," + fmt_num(c.g) + "," + fmt_num(c.b) + "]";
}

struct Emitter {
    std::vector<std::string> lines;
    void add(const std::string &line) { lines.push_back(line); }
    void write(FILE *out) const {
        std::fprintf(out, "{\n");
        std::fprintf(out, "  \"version\": 1,\n");
        std::fprintf(out, "  \"generator\": \"scripts/golden_vectors_gen.cpp\",\n");
        std::fprintf(out, "  \"vectors\": [\n");
        for (size_t i = 0; i < lines.size(); ++i) {
            std::fprintf(out, "    %s%s\n", lines[i].c_str(), (i + 1 == lines.size()) ? "" : ",");
        }
        std::fprintf(out, "  ]\n");
        std::fprintf(out, "}\n");
    }
};

int main(int argc, char **argv) {
    const std::string root = (argc > 1) ? argv[1] : ".";
    const std::string luts_dir = root + "/sample-luts/";

    // 与 scripts/test-gpu-parity.sh 中既有交叉层 golden 探针保持同一组配方
    const std::string g_v1 = "v1,0.75,24.0,-12.0,28.0,0.435,-42.0,30.0,12.0,-10.0,18.0,25.0";
    const std::string g_v2 =
        "v2,0.2500,0.00,0.00,12.00,0.4350,0.00,0.00,0.00,0.00,0.00,0.00,"
        "-0.1500,0.0200,0.1800,0.0500,"
        "0.0600,0.0000,-0.0400,0.1000,"
        "0.2000,0.0500,-0.1200,0.0800;"
        "L=0.0000:0.0400,0.2500:0.2000,0.7500:0.8200,1.0000:0.9600;"
        "R=0.0000:0.0000,0.5000:0.5600,1.0000:1.0000;"
        "B=0.0000:0.0300,0.5000:0.4600,1.0000:0.9800";

    std::map<std::string, CubeLut3D> lut_cache;
    auto get_lut = [&](const std::string &name) -> const CubeLut3D & {
        auto it = lut_cache.find(name);
        if (it != lut_cache.end()) return it->second;
        CubeLut3D lut;
        std::string err;
        const std::string text = read_file(luts_dir + name);
        if (!parse_cube_lut_text(text, lut, err)) {
            std::fprintf(stderr, "golden_vectors_gen: LUT %s parse failed: %s\n",
                         name.c_str(), err.c_str());
            std::exit(2);
        }
        return lut_cache.emplace(name, lut).first->second;
    };

    Emitter em;

    // ------------------------------------------------------------------
    // 1) Apple Log OETF（线性 → Apple Log），逐通道
    // ------------------------------------------------------------------
    const float al_probes[7][3] = {
        {0.0f, 0.0f, 0.0f},
        {0.01f, 0.01f, 0.01f},
        {0.18f, 0.18f, 0.18f},
        {0.5f, 0.5f, 0.5f},
        {1.0f, 1.0f, 1.0f},
        {1.0f, 0.18f, 0.01f},
        {0.05f, 0.4f, 0.9f},
    };
    for (size_t i = 0; i < sizeof(al_probes) / sizeof(al_probes[0]); ++i) {
        const Rgb3f in{al_probes[i][0], al_probes[i][1], al_probes[i][2]};
        const Rgb3f out = ref_apple_log_oetf(in);
        em.add("{\"id\":\"apple_log/" + std::to_string(i) + "\",\"kind\":\"apple_log\",\"in\":" +
               fmt_rgb(in) + ",\"out\":" + fmt_rgb(out) + "}");
    }

    // ------------------------------------------------------------------
    // 2) Primary / Full grade（v1 / v2 / identity × 3 输入空间 × 探针）
    // ------------------------------------------------------------------
    struct GradeCase {
        const char *name;
        std::string spec;
    };
    const std::vector<GradeCase> grade_cases = {
        {"v1", g_v1},
        {"v2", g_v2},
        {"identity", ""},
    };
    const float grade_probes[4][3] = {
        {0.27f, 0.54f, 0.78f},
        {0.42f, 0.51f, 0.33f},
        {0.05f, 0.05f, 0.05f},
        {0.9f, 0.2f, 0.4f},
    };
    for (const auto &gc : grade_cases) {
        PrimaryGradeRef gr{};
        if (!ref_parse_grade_spec(gc.spec, gr)) {
            std::fprintf(stderr, "golden_vectors_gen: grade spec %s parse failed\n", gc.name);
            return 2;
        }
        for (int sp = 0; sp <= 2; ++sp) {
            const GradeInputSpaceRef space = static_cast<GradeInputSpaceRef>(sp);
            for (size_t p = 0; p < 4; ++p) {
                const Rgb3f in{grade_probes[p][0], grade_probes[p][1], grade_probes[p][2]};
                const Rgb3f out = ref_eval_full_grade_pixel(in, gr, space, nullptr, 0.0f);
                em.add("{\"id\":\"grade/" + std::string(gc.name) + "/s" + std::to_string(sp) + "/p" +
                       std::to_string(p) + "\",\"kind\":\"grade\",\"space\":" + std::to_string(sp) +
                       ",\"grade\":\"" + gc.spec + "\",\"lut\":\"\",\"lutint\":0,\"in\":" +
                       fmt_rgb(in) + ",\"out\":" + fmt_rgb(out) + "}");
            }
        }
    }

    // ------------------------------------------------------------------
    // 3) 直接 3D LUT 四面体插值（两个示例 LUT × 3 探针，覆盖 6 个四面体分支）
    // ------------------------------------------------------------------
    const char *lut_names[2] = {"golden_hour_17.cube", "teal_orange_17.cube"};
    const float lut_probes[3][3] = {
        {0.35f, 0.52f, 0.71f},
        {0.1f, 0.9f, 0.25f},
        {0.8f, 0.8f, 0.8f},
    };
    for (const char *ln : lut_names) {
        const CubeLut3D &lut = get_lut(ln);
        for (size_t p = 0; p < 3; ++p) {
            const Rgb3f in{lut_probes[p][0], lut_probes[p][1], lut_probes[p][2]};
            const Rgb3f out = ref_lut3d_tetrahedral(in, lut);
            em.add("{\"id\":\"lut/" + std::string(ln) + "/p" + std::to_string(p) +
                   "\",\"kind\":\"lut\",\"lut\":\"" + ln + "\",\"in\":" + fmt_rgb(in) +
                   ",\"out\":" + fmt_rgb(out) + "}");
        }
    }

    // ------------------------------------------------------------------
    // 4) Grade + Base LUT 强度混合（v1 / v2 × 两个强度 × 显示/AppleLog 空间）
    // ------------------------------------------------------------------
    const std::vector<GradeCase> lut_grade_cases = {{"v1", g_v1}, {"v2", g_v2}};
    const float grade_lut_probes[2][3] = {
        {0.42f, 0.51f, 0.33f},
        {0.27f, 0.54f, 0.78f},
    };
    for (const auto &gc : lut_grade_cases) {
        PrimaryGradeRef gr{};
        if (!ref_parse_grade_spec(gc.spec, gr)) return 2;
        const CubeLut3D &lut = get_lut("golden_hour_17.cube");
        const float intensities[2] = {0.5f, 1.0f};
        for (int sp = 1; sp <= 2; ++sp) {
            for (float li : intensities) {
                for (size_t p = 0; p < 2; ++p) {
                    const Rgb3f in{grade_lut_probes[p][0], grade_lut_probes[p][1],
                                   grade_lut_probes[p][2]};
                    const Rgb3f out = ref_eval_full_grade_pixel(
                        in, gr, static_cast<GradeInputSpaceRef>(sp), &lut, li);
                    em.add("{\"id\":\"grade_lut/" + std::string(gc.name) + "/s" +
                           std::to_string(sp) + "/i" + fmt_num(li) + "/p" + std::to_string(p) +
                           "\",\"kind\":\"grade\",\"space\":" + std::to_string(sp) + ",\"grade\":\"" +
                           gc.spec + "\",\"lut\":\"golden_hour_17.cube\",\"lutint\":" + fmt_num(li) +
                           ",\"in\":" + fmt_rgb(in) + ",\"out\":" + fmt_rgb(out) + "}");
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // 5) HDR→SDR Hable tonemap（PQ & HLG）
    // ------------------------------------------------------------------
    const float hable_pq[5][3] = {
        {0.0f, 0.0f, 0.0f},
        {0.58f, 0.58f, 0.58f},
        {0.75f, 0.75f, 0.75f},
        {0.4f, 0.6f, 0.8f},
        {1.0f, 1.0f, 1.0f},
    };
    const float hable_hlg[4][3] = {
        {0.0f, 0.0f, 0.0f},
        {0.5f, 0.5f, 0.5f},
        {0.9f, 0.9f, 0.9f},
        {0.2f, 0.5f, 0.7f},
    };
    for (size_t p = 0; p < 5; ++p) {
        const Rgb3f in{hable_pq[p][0], hable_pq[p][1], hable_pq[p][2]};
        const Rgb3f out = ref_tonemap_hable_rgb(in, HdrTransferRef::kPqSmpte2084);
        em.add("{\"id\":\"hable/pq/" + std::to_string(p) +
               "\",\"kind\":\"hable\",\"trc\":1,\"in\":" + fmt_rgb(in) + ",\"out\":" + fmt_rgb(out) +
               "}");
    }
    for (size_t p = 0; p < 4; ++p) {
        const Rgb3f in{hable_hlg[p][0], hable_hlg[p][1], hable_hlg[p][2]};
        const Rgb3f out = ref_tonemap_hable_rgb(in, HdrTransferRef::kHlgAribB67);
        em.add("{\"id\":\"hable/hlg/" + std::to_string(p) +
               "\",\"kind\":\"hable\",\"trc\":2,\"in\":" + fmt_rgb(in) + ",\"out\":" + fmt_rgb(out) +
               "}");
    }

    // ------------------------------------------------------------------
    // 6) FilmFx：暗角 / 胶片颗粒 / 锐化
    // ------------------------------------------------------------------
    const float vig_amounts[5] = {-1.0f, -0.5f, 0.0f, 0.5f, 1.0f};
    const float vig_uvs[5][2] = {{0.0f, 0.0f}, {0.5f, 0.5f}, {1.0f, 1.0f}, {0.25f, 0.75f}, {0.1f, 0.9f}};
    for (float a : vig_amounts) {
        for (size_t i = 0; i < 5; ++i) {
            const float g = ref_vignette_gain(vig_uvs[i][0], vig_uvs[i][1], a);
            char id[96];
            std::snprintf(id, sizeof(id), "vignette/%s/%zu", fmt_num(a).c_str(), i);
            em.add(std::string("{\"id\":\"") + id + "\",\"kind\":\"vignette\",\"amount\":" +
                   fmt_num(a) + ",\"uv\":[" + fmt_num(vig_uvs[i][0]) + "," +
                   fmt_num(vig_uvs[i][1]) + "],\"out\":[" + fmt_num(g) + "]}");
        }
    }

    struct GrainCase {
        uint32_t x, y, frame;
        float luma, amount;
    };
    const GrainCase grain_cases[6] = {
        {17, 42, 3, 0.5f, 0.8f},
        {0, 0, 0, 0.5f, 1.0f},
        {63, 31, 7, 0.05f, 0.5f},
        {100, 200, 1, 0.95f, 0.3f},
        {10, 20, 1, 0.5f, 0.0f},
        {511, 255, 42, 0.25f, 0.6f},
    };
    for (const auto &gc : grain_cases) {
        const float d = ref_grain_delta(gc.x, gc.y, gc.frame, gc.luma, gc.amount);
        char id[128];
        std::snprintf(id, sizeof(id), "grain/%u,%u,%u,%s,%s", gc.x, gc.y, gc.frame,
                      fmt_num(gc.luma).c_str(), fmt_num(gc.amount).c_str());
        em.add(std::string("{\"id\":\"") + id + "\",\"kind\":\"grain\",\"x\":" +
               std::to_string(gc.x) + ",\"y\":" + std::to_string(gc.y) + ",\"frame\":" +
               std::to_string(gc.frame) + ",\"luma\":" + fmt_num(gc.luma) + ",\"amount\":" +
               fmt_num(gc.amount) + ",\"out\":[" + fmt_num(d) + "]}");
    }

    struct SharpenCase {
        float center, left, right, up, down, amount;
    };
    const SharpenCase sharpen_cases[6] = {
        {0.6f, 0.4f, 0.4f, 0.4f, 0.4f, 0.5f},
        {0.5f, 0.4f, 0.4f, 0.4f, 0.4f, 0.0f},
        {0.2f, 0.0f, 0.0f, 0.0f, 0.0f, 1.0f},
        {0.9f, 1.0f, 1.0f, 1.0f, 1.0f, 1.0f},
        {0.45f, 0.5f, 0.35f, 0.6f, 0.3f, 0.8f},
        {0.95f, 0.2f, 0.9f, 0.1f, 0.4f, 0.7f},
    };
    for (const auto &sc : sharpen_cases) {
        const float y = ref_sharpen_luma(sc.center, sc.left, sc.right, sc.up, sc.down, sc.amount);
        em.add("{\"id\":\"sharpen/" + fmt_num(sc.center) + "," + fmt_num(sc.left) + "," +
               fmt_num(sc.right) + "," + fmt_num(sc.up) + "," + fmt_num(sc.down) + "," +
               fmt_num(sc.amount) + "\",\"kind\":\"sharpen\",\"center\":" + fmt_num(sc.center) +
               ",\"left\":" + fmt_num(sc.left) + ",\"right\":" + fmt_num(sc.right) + ",\"up\":" +
               fmt_num(sc.up) + ",\"down\":" + fmt_num(sc.down) + ",\"amount\":" + fmt_num(sc.amount) +
               ",\"out\":[" + fmt_num(y) + "]}");
    }

    em.write(stdout);
    return 0;
}
