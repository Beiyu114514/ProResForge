#!/usr/bin/env bash
# test-host-cpp.sh —— 纯宿主 C++17 单元测试(零 FFmpeg / LibRaw 依赖)。
# 覆盖:
#   * dngzip.h: apple_log_lut16() 4 个契约锚点、单调性、128 KiB 大小
#   * dngframeq.h: DngFrameQueue 兼容性 + FrameQueue<DngFakeAvFrame> 零拷贝 swap/seed/报错
#   * pf_tuning.h: moov_size 估算边界、/proc/meminfo 解析、MemAvailable 预算夹取、fps
#   * pf_filtergraph.h: 转义、旋转、LUT 全/半强度([ga][b] 顺序)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

cat > "$TMP/host_tests.cpp" <<'CPP'
#include <atomic>
#include <cassert>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include "dngframeq.h"
#include "dngzip.h"
#include "pf_color_ref.h"
#include "pf_filtergraph.h"
#include "pf_tuning.h"
#include "strspec.h"

struct FakeAvFrame {
    int id = -1;
    int refcount = 1;
    int value = -1;
};

static std::atomic<int> g_allocs{0};
static std::atomic<int> g_frees{0};

struct DngFakeAvFrame {
    std::vector<uint8_t> raw;
    FakeAvFrame *avf = nullptr;
    int w = 0;
    int h = 0;

    DngFakeAvFrame() = default;
    ~DngFakeAvFrame() {
        if (avf) {
            g_frees.fetch_add(1, std::memory_order_relaxed);
            delete avf;
            avf = nullptr;
        }
    }
    DngFakeAvFrame(const DngFakeAvFrame &) = delete;
    DngFakeAvFrame &operator=(const DngFakeAvFrame &) = delete;
    DngFakeAvFrame(DngFakeAvFrame &&o) noexcept
        : raw(std::move(o.raw)), avf(o.avf), w(o.w), h(o.h) {
        o.avf = nullptr; o.w = 0; o.h = 0;
    }
    DngFakeAvFrame &operator=(DngFakeAvFrame &&o) noexcept {
        if (this != &o) {
            raw = std::move(o.raw);
            if (avf) { g_frees.fetch_add(1, std::memory_order_relaxed); delete avf; }
            avf = o.avf; o.avf = nullptr; w = o.w; h = o.h; o.w = 0; o.h = 0;
        }
        return *this;
    }
    friend void swap(DngFakeAvFrame &a, DngFakeAvFrame &b) noexcept {
        a.raw.swap(b.raw); std::swap(a.avf, b.avf); std::swap(a.w, b.w); std::swap(a.h, b.h);
    }
};

static void test_apple_log_lut() {
    const auto &lut = proresforge::apple_log_lut16();
    assert(sizeof(lut) == 65536 * 2);
    assert(lut[0] == 9861);
    assert(lut[655] == 13665);
    assert(lut[11796] == 31999);
    assert(lut[65535] == 45518);
    for (size_t i = 0; i < 65535; ++i) assert(lut[i] <= lut[i + 1]);
    assert(&lut == &proresforge::apple_log_lut16());
    std::printf("[ok] apple_log_lut16\n");
}

static void test_tuning() {
    using namespace proresforge;
    assert(is_faststart_container("mp4"));
    assert(is_faststart_container("mov"));
    assert(!is_faststart_container("webm"));
    assert(!is_faststart_container(nullptr));

    assert(std::fabs(effective_fps(30000, 1001) - 29.97002997) < 1e-5);
    assert(effective_fps(0, 1) == 0.0);

    // 未知帧数与时长 → 返回 0(回退平移 faststart)
    assert(estimate_reserved_moov_size(-1, 0, 25, 1, true) == 0);
    // 短片下限 64 KiB(不再残留 256 KiB 占位)
    const int64_t m10 = estimate_reserved_moov_size(10, 400000, 25, 1, false);
    assert(m10 >= 64LL * 1024LL && m10 < 128LL * 1024LL);
    // 升帧场景(源 240 帧 10s，输出 60fps 实出 600 帧):应按 duration * out_fps 取更大值
    const int64_t m_up = estimate_reserved_moov_size(240, 10000000LL, 60, 1, false);
    const int64_t m_600 = estimate_reserved_moov_size(600, 10000000LL, 60, 1, false);
    assert(m_up == m_600);
    // 900 帧 25fps 带音轨:远大于 64 KiB 且小于 2 MiB
    const int64_t m900 = estimate_reserved_moov_size(900, 36000000LL, 25, 1, true);
    assert(m900 >= 256LL * 1024LL && m900 < 2LL * 1024LL * 1024LL);
    // 超长视频超出 64 MiB 安全上限 → 返回 0 回退 faststart_move_moov(绝不向下钳制)
    assert(estimate_reserved_moov_size(5000000LL, 0, 60, 1, true) == 0);

    // /proc/meminfo 解析与预算夹取
    const char *sample = "MemTotal:       12288000 kB\nMemAvailable:    4194304 kB\n";
    assert(parse_mem_available_bytes(sample) == 4194304LL * 1024LL);
    assert(parse_mem_available_bytes("MemTotal: 100 kB\n") == 0);
    assert(parse_mem_available_bytes(nullptr) == 0);

    constexpr int64_t kMiB = 1024LL * 1024LL;
    assert(compute_dng_mem_budget_bytes(0) == 1024LL * kMiB);           // 缺失回退 1 GiB
    assert(compute_dng_mem_budget_bytes(512LL * kMiB) == 384LL * kMiB); // 下限 384 MiB
    assert(compute_dng_mem_budget_bytes(2000LL * kMiB) == 700LL * kMiB);
    assert(compute_dng_mem_budget_bytes(16384LL * kMiB) == 1536LL * kMiB); // 上限 1.5 GiB
    std::printf("[ok] pf_tuning\n");
}

static void test_filtergraph() {
    using namespace proresforge;
    assert(pf_esc_filter_opt("a:b,c;d'e\\f") == "a\\:b\\,c\\;d\\'e\\\\f");

    std::string d;
    pf_append_rotation(d, 90);
    assert(d == "transpose=clock,");
    d.clear();
    pf_append_rotation(d, 270);
    assert(d == "transpose=cclock,");
    d.clear();
    pf_append_rotation(d, 180);
    assert(d == "hflip,vflip,");

    d.clear();
    pf_append_lut3d(d, "/tmp/a:b.cube", 1.0, nullptr, false);
    assert(d == "lut3d=file=/tmp/a\\:b.cube:interp=tetrahedral,");

    d.clear();
    pf_append_lut3d(d, "/a.cube", 0.5, nullptr, false);
    assert(d == "split=2[a][b];[a]lut3d=file=/a.cube:interp=tetrahedral[ga];[ga][b]blend=all_mode=normal:all_opacity=0.5000,");

    d.clear();
    pf_append_lut3d(d, "/a.cube", 0.5, "gbrp16", true);
    assert(d == "split=2[a][b];[a]format=gbrp16,lut3d=file=/a.cube:interp=tetrahedral[ga];[b]format=gbrp16[gb];[ga][gb]blend=all_mode=normal:all_opacity=0.5000,");

    d.clear();
    pf_append_lut3d(d, "/a.cube", 0.0, "gbrp", false);
    assert(d.empty());

    // pf_is_raw_source / pf_build_transcode_filter_descr:
    // mcraw / mcraw_noshade 与 dngzip 必须走一致的 RAW filtergraph 路径
    assert(pf_is_raw_source("dngzip"));
    assert(pf_is_raw_source("mcraw"));
    assert(pf_is_raw_source("mcraw_noshade"));
    assert(!pf_is_raw_source(""));
    assert(!pf_is_raw_source("video"));

    for (const char *raw_mode : {"dngzip", "mcraw", "mcraw_noshade"}) {
        // 1) Apple Log + .3dl LUT 回退: 在 gbrp16le 域直接套 LUT，加 bt2020nc，不插冗余 fps
        const std::string g_al = pf_build_transcode_filter_descr(
            raw_mode, "applelog", "lanczos", "/tmp/look.3dl", 1.0,
            30000, 1001, "yuv420p10le", 10, 0, false, 1920, 1080, false, false);
        assert(g_al == "[in]setsar=1,lut3d=file=/tmp/look.3dl:interp=tetrahedral,scale=out_color_matrix=bt2020nc,format=yuv420p10le[out]");
        assert(g_al.find("fps=") == std::string::npos);

        // 2) Apple Log 无 LUT + libavfilter>=10 (bt2020 短名)
        const std::string g_al10 = pf_build_transcode_filter_descr(
            raw_mode, "applelog", "lanczos", "", 0.0,
            24, 1, "yuv422p10le", 10, 0, false, 3840, 2160, false, true);
        assert(g_al10 == "[in]setsar=1,scale=out_color_matrix=bt2020,format=yuv422p10le[out]");

        // 3) 线性 RAW 8bit + .3dl LUT: 先转 gbrp 再套 LUT，显式 bt709 矩阵后转 yuv420p，无冗余 fps
        const std::string g_8b = pf_build_transcode_filter_descr(
            raw_mode, "none", "lanczos", "/tmp/look.3dl", 0.5,
            25, 1, "yuv420p", 8, 0, false, 1920, 1080, false, false);
        assert(g_8b == "[in]setsar=1,format=gbrp,split=2[a][b];[a]lut3d=file=/tmp/look.3dl:interp=tetrahedral[ga];[ga][b]blend=all_mode=normal:all_opacity=0.5000,scale=out_color_matrix=bt709,format=yuv420p[out]");
        assert(g_8b.find("fps=") == std::string::npos);
    }

    // 4) 普通视频(非 RAW): 仍按 format=yuv -> lut3d -> format=yuv + fps 路径
    const std::string g_vid = pf_build_transcode_filter_descr(
        "", "applelog", "lanczos", "/tmp/look.3dl", 1.0,
        30, 1, "yuv420p", 8, 0, false, 1920, 1080, false, false);
    assert(g_vid == "[in]setsar=1,format=yuv420p,format=gbrp,lut3d=file=/tmp/look.3dl:interp=tetrahedral,format=yuv420p,fps=30/1[out]");

    // 5) Studio 剪辑 spec 解析 + 偶数像素裁切 + atempo 级联 + 音频 DSP + 视频滤镜图
    {
        assert(!pf_parse_trim("").active);
        assert(!pf_parse_trim("0,0").active);
        assert(!pf_parse_trim("5000000,3000000").active); // end <= start 拒绝
        const auto tr = pf_parse_trim("1500000,8500000");
        assert(tr.active && tr.start_us == 1500000 && tr.end_us == 8500000);
        const auto tr_open = pf_parse_trim("2000000,0");
        assert(tr_open.active && tr_open.start_us == 2000000 && tr_open.end_us == 0);

        assert(!pf_parse_crop("0,0,1,1").active);
        const auto cr = pf_parse_crop("0.125,0.1,0.75,0.8");
        assert(cr.active && std::fabs(cr.x - 0.125) < 1e-6 && std::fabs(cr.w - 0.75) < 1e-6);
        int cx = 0, cy = 0, cw = 0, ch = 0;
        assert(pf_compute_crop_rect(1921, 1081, cr, cx, cy, cw, ch));
        assert((cx % 2) == 0 && (cy % 2) == 0 && (cw % 2) == 0 && (ch % 2) == 0);
        assert(cx + cw <= 1921 && cy + ch <= 1081);

        assert(!pf_parse_xform("0,0,0,0.0").active);
        const auto xf = pf_parse_xform("90,1,0,-3.5");
        assert(xf.active && xf.extra_rotate_deg == 90 && xf.flip_h && !xf.flip_v);
        assert(std::fabs(xf.straighten_deg + 3.5) < 1e-6);

        assert(!pf_parse_speed("1.0,retime").active);
        const auto sp_slow = pf_parse_speed("0.25,retime");
        assert(sp_slow.active && !sp_slow.conform && std::fabs(sp_slow.factor - 0.25) < 1e-6);
        const auto sp_conf = pf_parse_speed("0.5,conform");
        assert(sp_conf.active && sp_conf.conform && std::fabs(sp_conf.factor - 0.5) < 1e-6);

        assert(pf_build_atempo_chain(1.0).empty());
        assert(pf_build_atempo_chain(0.25) == "atempo=0.5000,atempo=0.5000");
        assert(pf_build_atempo_chain(4.0) == "atempo=2.0000,atempo=2.0000");
        assert(pf_build_atempo_chain(1.5) == "atempo=1.5000");

        assert(!pf_parse_audio_gain("0,0,0").active);
        const auto ag = pf_parse_audio_gain("-6.0,500,1000");
        assert(ag.active && std::fabs(ag.gain_db + 6.0) < 1e-6 && ag.fade_in_ms == 500 && ag.fade_out_ms == 1000);
        const std::string af = pf_build_audio_filter_descr(ag, sp_slow, 10000000LL);
        assert(af == "atempo=0.5000,atempo=0.5000,volume=-6.00dB,afade=t=in:st=0:d=0.500,afade=t=out:st=9.000:d=1.000");

        // 视频滤镜图叠加旋转+镜像+拉直+裁切+重定时变速
        PfEditSpec ed;
        ed.xform = xf;
        ed.crop = cr;
        ed.crop_px_x = 120; ed.crop_px_y = 60; ed.crop_px_w = 1280; ed.crop_px_h = 720;
        ed.speed = pf_parse_speed("2.0,retime");
        const std::string g_ed = pf_build_transcode_filter_descr(
            "mcraw", "applelog", "lanczos", "", 0.0,
            24, 1, "yuv422p10le", 10, 90, false, 1280, 720, true, false, &ed, 1920, 1080);
        // 90(container) + 90(extra) = 180 -> hflip,vflip
        assert(g_ed.find("[in]hflip,vflip,hflip,rotate=") == 0);
        // 拉直后缩放回原显示尺寸 (1920x1080)，确保 crop 坐标系一致且输出不缩小
        assert(g_ed.find("scale=1920:1080:flags=lanczos,crop=1280:720:120:60,setsar=1,scale=out_color_matrix=bt2020nc,format=yuv422p10le,setpts=PTS/2.000000,fps=24/1[out]") != std::string::npos);

        // 未传 pre_straighten 尺寸时，拉直后回退 scale=trunc(iw*zoom/2)*2:trunc(ih*zoom/2)*2
        const std::string g_ed_fb = pf_build_transcode_filter_descr(
            "mcraw", "none", "lanczos", "", 0.0,
            24, 1, "yuv422p10le", 10, 0, false, 1920, 1080, true, false, &ed);
        assert(g_ed_fb.find("scale=trunc(iw*") != std::string::npos);
        assert(g_ed_fb.find("scale=out_color_matrix=bt709,format=yuv422p10le") != std::string::npos);

        // RAW conform 模式不插 setpts 和冗余 fps 滤镜
        PfEditSpec ed_conf;
        ed_conf.speed = sp_conf;
        const std::string g_conf = pf_build_transcode_filter_descr(
            "mcraw", "applelog", "lanczos", "", 0.0,
            24, 1, "yuv422p10le", 10, 0, false, 1920, 1080, true, false, &ed_conf);
        assert(g_conf.find("setpts=") == std::string::npos);
        assert(g_conf.find("fps=") == std::string::npos);

        // tonemap / fx / amap 解析测试
        assert(pf_parse_tonemap_hable("hable"));
        assert(!pf_parse_tonemap_hable(""));
        assert(!pf_parse_tonemap_hable("off"));
        const PfFx fx = pf_parse_fx("-0.4,0.2,0.5");
        assert(fx.active && std::fabs(fx.vignette + 0.4f) < 1e-4f && std::fabs(fx.grain - 0.2f) < 1e-4f);
        assert(!pf_parse_fx("0,0,0").active);
        const auto am = pf_parse_audio_map("1,3,1,-2,bad,2");
        assert(am.size() == 3 && am[0] == 1 && am[1] == 3 && am[2] == 2);
    }
    std::printf("[ok] pf_filtergraph (+ studio edit parsers & audio/video graphs)\n");
}

static void test_strspec_version() {
    using namespace proresforge;
    Spec s;
    // 当前协议版本显式写出 / 缺省 / 空值 均接受
    assert(s.parse("specver=1\nvcodec=libx264\n"));
    assert(s.get(SpecKeys::kVideoCodec) == "libx264");
    assert(s.parse("vcodec=libx264\n"));
    assert(s.parse("specver=\nvcodec=x\n"));
    assert(s.parse(nullptr));
    // 未知版本 / 非法值整份拒绝,且不残留半份解析结果
    assert(!s.parse("specver=2\nvcodec=libx264\n"));
    assert(!s.parse("specver=0\n"));
    assert(!s.parse("specver=abc\n"));
    assert(!s.parse("specver=1x\n"));
    assert(s.items().empty());
    // 生成物一致性:协议版本常量 + kAll 首位 specver
    assert(SpecKeys::kProtocolVersion == 1);
    const size_t nkeys = sizeof(SpecKeys::kAll) / sizeof(SpecKeys::kAll[0]);
    assert(nkeys == 37);
    assert(std::string(SpecKeys::kAll[0]) == "specver");
    std::string allspec = "specver=1\n";
    for (size_t i = 1; i < nkeys; ++i) {
        allspec += std::string(SpecKeys::kAll[i]) + "=v" + std::to_string(i) + "\n";
    }
    assert(s.parse(allspec));
    assert(s.get(SpecKeys::kSpecVersion) == "1");
    for (size_t i = 1; i < nkeys; ++i) {
        assert(s.get(SpecKeys::kAll[i]) == "v" + std::to_string(i));
    }
}

static void test_malformed_parser_inputs() {
    using namespace proresforge;
    // 确定性 xorshift64* PRNG:随机/畸形输入下解析器只能返回结果或错误,不得崩溃/越界(UBSan/ASan)
    uint64_t st = 0x9E3779B97F4A7C15ULL;
    auto next = [&st]() -> uint64_t {
        st ^= st >> 12;
        st ^= st << 25;
        st ^= st >> 27;
        return st * 0x2545F4914F6CDD1DULL;
    };
    auto rand_str = [&](size_t maxlen) {
        static const char alphabet[] = "abcXYZ0123456789=,;.:-+_ \t\n\r()[]{}\x01\x7f\xff";
        const size_t alen = sizeof(alphabet) - 1;
        const size_t n = (size_t)(next() % (maxlen + 1));
        std::string out;
        out.reserve(n);
        for (size_t i = 0; i < n; ++i) out.push_back(alphabet[next() % alen]);
        return out;
    };
    auto mutate = [&](std::string s) {
        const int ops = 1 + (int)(next() % 6);
        for (int k = 0; k < ops; ++k) {
            if (s.empty()) {
                s.push_back((char)(next() & 0xff));
                continue;
            }
            const size_t i = (size_t)(next() % s.size());
            switch (next() % 6) {
                case 0: s[i] = (char)(next() & 0xff); break;
                case 1: s.resize(i); break;
                case 2: s.insert(s.begin() + (long)i, (char)(next() & 0xff)); break;
                case 3: s[i] = "=,;:\n"[next() % 5]; break;
                case 4: s[i] = '\0'; break;
                default: {
                    const size_t j = (size_t)(next() % s.size());
                    s.push_back(s[j]);
                    break;
                }
            }
        }
        return s;
    };

    // 1) spec k=v 解析器
    const char *spec_seeds[] = {
        "specver=1\nvcodec=libx264\nw=1920\nh=1080\ngrade=v1,0,0,0,0,0.435,0,0,0,0,0,0\n",
        "specver=2\nvcodec=h264_mediacodec\naudio=copy\n",
        "specver=\n\n=,==\n\n",
    };
    for (int i = 0; i < 2000; ++i) {
        std::string in = (i % 3 == 0) ? rand_str(96)
                        : mutate(spec_seeds[(size_t)(next() % 3)]);
        Spec sp;
        const bool ok = sp.parse(in);
        if (!ok) {
            assert(sp.items().empty());
        } else {
            for (const auto &kv : sp.items()) assert(!kv.first.empty());
            const std::string v = sp.get(SpecKeys::kVideoCodec);
            (void)v;
            (void)sp.get_i(SpecKeys::kWidth, 0LL);
            (void)sp.get_d(SpecKeys::kLutIntensity, 1.0);
        }
    }

    // 2) ColorGrade 解析 + 评估
    const std::string grade_seeds[] = {
        "v1,0.75,24.0,-12.0,28.0,0.435,-42.0,30.0,12.0,-10.0,18.0,25.0",
        "v2,0.25,0,0,12,0.435,0,0,0,0,0,0,-0.15,0.02,0.18,0.05,0.06,0,-0.04,0.1,0.2,0.05,-0.12,0.08;"
        "L=0:0.04,0.25:0.2,0.75:0.82,1:0.96;R=0:0,0.5:0.56,1:1;B=0:0.03,0.5:0.46,1:0.98",
    };
    for (int i = 0; i < 1500; ++i) {
        const std::string in = (i % 3 == 0) ? rand_str(128)
                               : mutate(grade_seeds[(size_t)(next() % 2)]);
        PrimaryGradeRef gr{};
        if (ref_parse_grade_spec(in, gr)) {
            const Rgb3f out = ref_eval_full_grade_pixel(
                {0.3f, 0.6f, 0.9f}, gr, GradeInputSpaceRef::kAppleLog, nullptr, 0.0f);
            assert(std::isfinite(out.r) && std::isfinite(out.g) && std::isfinite(out.b));
            assert(out.r >= 0.0f && out.r <= 1.0f && out.g >= 0.0f && out.g <= 1.0f &&
                   out.b >= 0.0f && out.b <= 1.0f);
        }
    }

    // 3) .cube 3D LUT 解析 + 四面体求值
    const std::string lut_seed =
        "LUT_3D_SIZE 2\nDOMAIN_MIN 0.2 0.2 0.2\nDOMAIN_MAX 0.6 0.6 0.6\n"
        "0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
    for (int i = 0; i < 1500; ++i) {
        const std::string in = (i % 3 == 0) ? rand_str(160) : mutate(lut_seed);
        CubeLut3D lut;
        std::string err;
        if (parse_cube_lut_text(in, lut, err)) {
            const Rgb3f out = ref_lut3d_tetrahedral({0.37f, 0.61f, 0.19f}, lut);
            assert(std::isfinite(out.r) && std::isfinite(out.g) && std::isfinite(out.b));
        }
    }

    // 4) Studio 剪辑/调色扩展参数解析器(pf_filtergraph.h)
    const char *edit_seeds[] = {
        "1000,2000", "0.1,0.2,0.5,0.6", "90,1,0,12.5", "1.5,conform", "3.0,retime",
        "-6.0,200,400", "1,2,3,4,5,6,7,8,9,10,-1,many", "hable", "-0.3,0.4,0.5", "0.1,2,15,30",
    };
    for (int i = 0; i < 2000; ++i) {
        const std::string in = (i % 3 == 0) ? rand_str(64)
                               : mutate(edit_seeds[(size_t)(next() % 10)]);
        const PfTrim t = pf_parse_trim(in);
        const PfCrop c = pf_parse_crop(in);
        const PfXform x = pf_parse_xform(in);
        const PfSpeed s = pf_parse_speed(in);
        const PfAudioGain ag = pf_parse_audio_gain(in);
        const PfFx fx = pf_parse_fx(in);
        (void)pf_parse_tonemap_hable(in);
        const std::vector<int> amap = pf_parse_audio_map(in);
        assert(std::isfinite(t.start_us) && std::isfinite(c.w) && std::isfinite(x.straighten_deg));
        assert(std::isfinite(s.factor) && std::isfinite(ag.gain_db) && std::isfinite(fx.grain));
        assert(amap.size() <= 64); // 解析器本身应有界(契约上限 16 由上层截断)
    }
}

static void test_queues() {
    proresforge::DngFrameQueue dq;
    proresforge::DngFrame ds;
    ds.rgb = {0, 1, 2};
    assert(dq.seed(std::move(ds)));
    assert(dq.start(100, [](size_t idx, proresforge::DngFrame &out, std::string &) {
        out.rgb.resize(3);
        out.rgb[0] = (uint16_t)idx;
        out.rgb[1] = (uint16_t)(idx + 1);
        out.rgb[2] = (uint16_t)(idx + 2);
        return 0;
    }, 4, 2));
    proresforge::DngFrame df;
    std::string err;
    for (size_t i = 0; i < 100; ++i) {
        assert(dq.next(df, err) == proresforge::DngFrameQueue::kNextOk);
        assert(df.rgb[0] == (uint16_t)i && df.rgb[1] == (uint16_t)(i + 1));
    }
    assert(dq.next(df, err) == proresforge::DngFrameQueue::kNextDrained);
    dq.stop();

    g_allocs = 0; g_frees = 0;
    {
        proresforge::FrameQueue<DngFakeAvFrame> q;
        DngFakeAvFrame seed;
        seed.avf = new FakeAvFrame{0, 1, 0};
        g_allocs.fetch_add(1);
        assert(q.seed(std::move(seed)));
        assert(q.start(150, [](size_t idx, DngFakeAvFrame &out, std::string &) {
            if (!out.avf) { out.avf = new FakeAvFrame{(int)idx, 1, (int)idx}; g_allocs.fetch_add(1); }
            else { assert(out.avf->refcount == 1); out.avf->value = (int)idx; }
            return 0;
        }, 4, 2));
        DngFakeAvFrame out;
        for (size_t i = 0; i < 150; ++i) {
            assert(q.next(out, err) == proresforge::FrameQueue<DngFakeAvFrame>::kNextOk);
            assert(out.avf && out.avf->value == (int)i);
        }
        q.stop();
        assert(g_allocs.load() == 3);
    }
    assert(g_allocs.load() == g_frees.load());
    std::printf("[ok] dngframeq\n");
}

int main() {
    test_apple_log_lut();
    test_tuning();
    test_filtergraph();
    test_strspec_version();
    test_malformed_parser_inputs();
    test_queues();
    return 0;
}
CPP

CXX="${CXX:-g++}"
CXXFLAGS=(-std=c++17 -O1 -g -Wall -Wextra -Werror -pthread -I"$ROOT/app/src/main/cpp")
if "$CXX" "${CXXFLAGS[@]}" -fsanitize=address,undefined "$TMP/host_tests.cpp" -o "$TMP/host_tests_san" 2>/dev/null; then
    "$TMP/host_tests_san"
elif [[ "${PRF_REQUIRE_SANITIZERS:-0}" == "1" ]]; then
    echo "[error] ASan/UBSan build failed and PRF_REQUIRE_SANITIZERS=1" >&2
    exit 1
else
    echo "[warn] ASan/UBSan unavailable; running uninstrumented host binary" >&2
    "$CXX" "${CXXFLAGS[@]}" "$TMP/host_tests.cpp" -o "$TMP/host_tests"
    "$TMP/host_tests"
fi
