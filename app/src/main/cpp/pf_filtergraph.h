// pf_filtergraph.h —— transcode.cpp 与 preview.cpp 共享的 filtergraph 描述串助手
// (header-only,纯 C++,零 FFmpeg 依赖,可直接由宿主 g++ 单测)。
//
// 收敛两处手写拼接逻辑,避免旋转/转义/LUT 混合顺序再次漂移。
#ifndef PRORESFORGE_PF_FILTERGRAPH_H
#define PRORESFORGE_PF_FILTERGRAPH_H

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <vector>

namespace proresforge {

// ---------------------------------------------------------------------------
// Studio 剪辑参数结构与解析助手（纯 C++17，零 FFmpeg 依赖，可直接宿主单测）
// ---------------------------------------------------------------------------
struct PfTrim {
    bool active = false;
    int64_t start_us = 0;
    int64_t end_us = 0; // <=0 表示到片尾
};

struct PfCrop {
    bool active = false;
    double x = 0.0;
    double y = 0.0;
    double w = 1.0;
    double h = 1.0;
};

struct PfXform {
    bool active = false;
    int extra_rotate_deg = 0; // 0 / 90 / 180 / 270
    bool flip_h = false;
    bool flip_v = false;
    double straighten_deg = 0.0; // -45 .. +45
};

struct PfSpeed {
    bool active = false;
    double factor = 1.0; // 0.25 .. 4.0
    bool conform = false;
};

struct PfAudioGain {
    bool active = false;
    double gain_db = 0.0; // -24 .. +12
    int fade_in_ms = 0;
    int fade_out_ms = 0;
};

struct PfFx {
    bool active = false;
    float vignette = 0.0f; // -1 .. +1 (negative darkens corners)
    float grain = 0.0f;    //  0 ..  1
    float sharpen = 0.0f;  //  0 ..  1
};

struct PfEditSpec {
    PfTrim trim;
    PfCrop crop;
    PfXform xform;
    PfSpeed speed;
    PfAudioGain audio_gain;
    bool tonemap_hable = false;
    PfFx fx;
    // 已按显示坐标系解析好的偶数像素裁切框（由 pf_compute_crop_rect 计算）
    int crop_px_x = 0;
    int crop_px_y = 0;
    int crop_px_w = 0;
    int crop_px_h = 0;
};

inline std::vector<std::string> pf_split_csv(const std::string &s) {
    std::vector<std::string> out;
    size_t pos = 0;
    while (pos <= s.size()) {
        const size_t c = s.find(',', pos);
        if (c == std::string::npos) {
            out.push_back(s.substr(pos));
            break;
        }
        out.push_back(s.substr(pos, c - pos));
        pos = c + 1;
    }
    return out;
}

inline bool pf_parse_double_strict(const std::string &s, double &out) {
    if (s.empty()) return false;
    char *end = nullptr;
    const double v = std::strtod(s.c_str(), &end);
    if (!end || *end != '\0' || !std::isfinite(v)) return false;
    out = v;
    return true;
}

inline bool pf_parse_i64_strict(const std::string &s, int64_t &out) {
    if (s.empty()) return false;
    char *end = nullptr;
    const long long v = std::strtoll(s.c_str(), &end, 10);
    if (!end || *end != '\0') return false;
    out = static_cast<int64_t>(v);
    return true;
}

/** 解析 trim=startUs,endUs (endUs<=0 表示片尾)。 */
inline PfTrim pf_parse_trim(const std::string &val) {
    PfTrim t;
    if (val.empty()) return t;
    const auto p = pf_split_csv(val);
    if (p.size() != 2) return t;
    int64_t s = 0, e = 0;
    if (!pf_parse_i64_strict(p[0], s) || !pf_parse_i64_strict(p[1], e)) return t;
    if (s < 0) s = 0;
    if (e < 0) e = 0;
    if (e > 0 && e <= s) return t;
    if (s == 0 && e == 0) return t;
    t.active = true;
    t.start_us = s;
    t.end_us = e;
    return t;
}

/** 解析 crop=x,y,w,h (归一化 0..1)。 */
inline PfCrop pf_parse_crop(const std::string &val) {
    PfCrop c;
    if (val.empty()) return c;
    const auto p = pf_split_csv(val);
    if (p.size() != 4) return c;
    double x = 0, y = 0, w = 1, h = 1;
    if (!pf_parse_double_strict(p[0], x) || !pf_parse_double_strict(p[1], y) ||
        !pf_parse_double_strict(p[2], w) || !pf_parse_double_strict(p[3], h)) {
        return c;
    }
    x = std::clamp(x, 0.0, 0.99);
    y = std::clamp(y, 0.0, 0.99);
    w = std::clamp(w, 0.01, 1.0 - x);
    h = std::clamp(h, 0.01, 1.0 - y);
    if (x <= 1e-4 && y <= 1e-4 && w >= 1.0 - 1e-4 && h >= 1.0 - 1e-4) return c;
    c.active = true;
    c.x = x;
    c.y = y;
    c.w = w;
    c.h = h;
    return c;
}

/** 解析 xform=extraRotateDeg,flipH,flipV,straightenDeg。 */
inline PfXform pf_parse_xform(const std::string &val) {
    PfXform xf;
    if (val.empty()) return xf;
    const auto p = pf_split_csv(val);
    if (p.size() != 4) return xf;
    int64_t rot = 0, fh = 0, fv = 0;
    double st = 0.0;
    if (!pf_parse_i64_strict(p[0], rot) || !pf_parse_i64_strict(p[1], fh) ||
        !pf_parse_i64_strict(p[2], fv) || !pf_parse_double_strict(p[3], st)) {
        return xf;
    }
    rot = ((rot % 360) + 360) % 360;
    if (rot != 90 && rot != 180 && rot != 270) rot = 0;
    st = std::clamp(st, -45.0, 45.0);
    if (std::fabs(st) < 0.01) st = 0.0;
    xf.extra_rotate_deg = static_cast<int>(rot);
    xf.flip_h = (fh != 0);
    xf.flip_v = (fv != 0);
    xf.straighten_deg = st;
    xf.active = (xf.extra_rotate_deg != 0 || xf.flip_h || xf.flip_v || xf.straighten_deg != 0.0);
    return xf;
}

/** 解析 speed=factor,retime|conform。 */
inline PfSpeed pf_parse_speed(const std::string &val) {
    PfSpeed sp;
    if (val.empty()) return sp;
    const auto p = pf_split_csv(val);
    if (p.size() != 2) return sp;
    double f = 1.0;
    if (!pf_parse_double_strict(p[0], f)) return sp;
    f = std::clamp(f, 0.25, 4.0);
    const bool conform = (p[1] == "conform");
    if (!conform && std::fabs(f - 1.0) <= 1e-4) return sp;
    if (conform && std::fabs(f - 1.0) <= 1e-4) return sp;
    sp.active = true;
    sp.factor = f;
    sp.conform = conform;
    return sp;
}

/** 解析 again=gainDb,fadeInMs,fadeOutMs。 */
inline PfAudioGain pf_parse_audio_gain(const std::string &val) {
    PfAudioGain ag;
    if (val.empty()) return ag;
    const auto p = pf_split_csv(val);
    if (p.size() != 3) return ag;
    double db = 0.0;
    int64_t fi = 0, fo = 0;
    if (!pf_parse_double_strict(p[0], db) || !pf_parse_i64_strict(p[1], fi) ||
        !pf_parse_i64_strict(p[2], fo)) {
        return ag;
    }
    db = std::clamp(db, -24.0, 12.0);
    fi = std::clamp<int64_t>(fi, 0, 15000);
    fo = std::clamp<int64_t>(fo, 0, 15000);
    if (std::fabs(db) < 0.05 && fi == 0 && fo == 0) return ag;
    ag.active = true;
    ag.gain_db = db;
    ag.fade_in_ms = static_cast<int>(fi);
    ag.fade_out_ms = static_cast<int>(fo);
    return ag;
}

/** 解析 tonemap=hable。 */
inline bool pf_parse_tonemap_hable(const std::string &val) {
    return val == "hable" || val == "1" || val == "true";
}

/** 解析 fx=vignette,grain,sharpen。 */
inline PfFx pf_parse_fx(const std::string &val) {
    PfFx fx;
    if (val.empty()) return fx;
    const auto p = pf_split_csv(val);
    if (p.size() != 3) return fx;
    double vig = 0.0, gr = 0.0, sh = 0.0;
    if (!pf_parse_double_strict(p[0], vig) || !pf_parse_double_strict(p[1], gr) ||
        !pf_parse_double_strict(p[2], sh)) {
        return fx;
    }
    fx.vignette = static_cast<float>(std::clamp(vig, -1.0, 1.0));
    fx.grain = static_cast<float>(std::clamp(gr, 0.0, 1.0));
    fx.sharpen = static_cast<float>(std::clamp(sh, 0.0, 1.0));
    fx.active = (std::fabs(fx.vignette) > 1e-4f || fx.grain > 1e-4f || fx.sharpen > 1e-4f);
    return fx;
}

/** 解析 amap=idx0,idx1,...（返回去重保序的非负流索引，最多 16 轨）。 */
inline std::vector<int> pf_parse_audio_map(const std::string &val) {
    std::vector<int> out;
    if (val.empty()) return out;
    for (const auto &tok : pf_split_csv(val)) {
        int64_t idx = -1;
        if (!pf_parse_i64_strict(tok, idx) || idx < 0 || idx > 1024) continue;
        bool dup = false;
        for (int existing : out) {
            if (existing == static_cast<int>(idx)) { dup = true; break; }
        }
        if (!dup) {
            out.push_back(static_cast<int>(idx));
            if (out.size() >= 16) break;
        }
    }
    return out;
}

/** 将归一化裁切框换算为偶数对齐的像素裁切框，安全钳制在 [0, disp_w] x [0, disp_h]。 */
inline bool pf_compute_crop_rect(int disp_w, int disp_h, const PfCrop &crop,
                                 int &out_x, int &out_y, int &out_w, int &out_h) {
    out_x = 0;
    out_y = 0;
    out_w = disp_w & ~1;
    out_h = disp_h & ~1;
    if (!crop.active || disp_w < 4 || disp_h < 4) return false;

    int cx = static_cast<int>(std::llround(crop.x * disp_w)) & ~1;
    int cy = static_cast<int>(std::llround(crop.y * disp_h)) & ~1;
    int cw = static_cast<int>(std::llround(crop.w * disp_w)) & ~1;
    int ch = static_cast<int>(std::llround(crop.h * disp_h)) & ~1;
    if (cx < 0) cx = 0;
    if (cy < 0) cy = 0;
    if (cx > disp_w - 2) cx = (disp_w - 2) & ~1;
    if (cy > disp_h - 2) cy = (disp_h - 2) & ~1;
    if (cw < 2) cw = 2;
    if (ch < 2) ch = 2;
    if (cx + cw > disp_w) cw = (disp_w - cx) & ~1;
    if (cy + ch > disp_h) ch = (disp_h - cy) & ~1;
    if (cw < 2) cw = 2;
    if (ch < 2) ch = 2;
    if (cx == 0 && cy == 0 && cw >= (disp_w & ~1) && ch >= (disp_h & ~1)) return false;

    out_x = cx;
    out_y = cy;
    out_w = cw;
    out_h = ch;
    return true;
}

/** 构造级联 atempo 滤镜链（FFmpeg atempo 单节点要求 [0.5, 2.0]，级联支持 [0.25, 4.0]）。 */
inline std::string pf_build_atempo_chain(double factor) {
    factor = std::clamp(factor, 0.25, 4.0);
    if (std::fabs(factor - 1.0) <= 1e-4) return std::string();
    std::string out;
    char buf[48];
    double rem = factor;
    while (rem < 0.5 - 1e-6) {
        if (!out.empty()) out += ',';
        out += "atempo=0.5000";
        rem /= 0.5;
    }
    while (rem > 2.0 + 1e-6) {
        if (!out.empty()) out += ',';
        out += "atempo=2.0000";
        rem /= 2.0;
    }
    if (std::fabs(rem - 1.0) > 1e-4) {
        if (!out.empty()) out += ',';
        std::snprintf(buf, sizeof(buf), "atempo=%.4f", rem);
        out += buf;
    }
    return out;
}

/**
 * 构建音频 DSP 滤镜链（volume / atempo / afade），无处理时返回空串。
 * @param out_duration_us 输出片段预估总时长（微秒，用于计算 fade-out 起点；<=0 时跳过 fade-out）
 */
inline std::string pf_build_audio_filter_descr(const PfAudioGain &ag,
                                               const PfSpeed &speed,
                                               int64_t out_duration_us) {
    std::string d;
    char b[128];
    if (speed.active && std::fabs(speed.factor - 1.0) > 1e-4) {
        const std::string at = pf_build_atempo_chain(speed.factor);
        if (!at.empty()) {
            d += at;
            d += ',';
        }
    }
    if (ag.active && std::fabs(ag.gain_db) >= 0.05) {
        std::snprintf(b, sizeof(b), "volume=%.2fdB,", ag.gain_db);
        d += b;
    }
    if (ag.active && ag.fade_in_ms > 0) {
        std::snprintf(b, sizeof(b), "afade=t=in:st=0:d=%.3f,", ag.fade_in_ms / 1000.0);
        d += b;
    }
    if (ag.active && ag.fade_out_ms > 0 && out_duration_us > 0) {
        const double total_s = out_duration_us / 1000000.0;
        const double fd_s = std::min(total_s, ag.fade_out_ms / 1000.0);
        const double st_s = std::max(0.0, total_s - fd_s);
        if (fd_s > 0.001) {
            std::snprintf(b, sizeof(b), "afade=t=out:st=%.3f:d=%.3f,", st_s, fd_s);
            d += b;
        }
    }
    while (!d.empty() && d.back() == ',') d.pop_back();
    return d;
}

/** 转义 FFmpeg filter 选项值中的特殊字符(':' ',' ';' '\'' '\\')。 */
inline std::string pf_esc_filter_opt(const std::string &s) {
    std::string o;
    o.reserve(s.size() + 8);
    for (char c : s) {
        if (c == ':' || c == ',' || c == ';' || c == '\'' || c == '\\') o += '\\';
        o += c;
    }
    return o;
}

/** 按顺时针角度追加旋转滤镜(带尾部逗号;0/未知不追加)。 */
inline void pf_append_rotation(std::string &descr, int rot_deg) {
    if (rot_deg == 90) descr += "transpose=clock,";
    else if (rot_deg == 270) descr += "transpose=cclock,";
    else if (rot_deg == 180) descr += "hflip,vflip,";
}

/**
 * 追加 lut3d(全强度直通;部分强度 split+blend)。
 *
 * 约定(R12-1):blend 的 all_opacity 作用于第一个输入,LUT 路必须放在 top([ga])。
 * @param rgb_fmt      LUT 所需 RGB 平面格式(如 "gbrp16le" / "gbrp");nullptr = 当前已是目标格式
 * @param per_branch_fmt true = 在 split 两个分支内各自插入 format=<rgb_fmt>(常规 YUV 输入);
 *                       false = 在 split 前按需插入一次 format=<rgb_fmt>(DNG zip RGB 输入 / 预览)
 */
inline void pf_append_lut3d(std::string &descr, const std::string &lut_path,
                            double intensity, const char *rgb_fmt,
                            bool per_branch_fmt) {
    if (lut_path.empty()) return;
    intensity = std::clamp(intensity, 0.0, 1.0);
    if (intensity <= 0.0) return;

    const std::string lut3d = "lut3d=file=" + pf_esc_filter_opt(lut_path) + ":interp=tetrahedral";
    const bool has_fmt = (rgb_fmt && rgb_fmt[0] != '\0');
    if (intensity >= 0.999) {
        if (has_fmt) {
            descr += "format=";
            descr += rgb_fmt;
            descr += ',';
        }
        descr += lut3d;
        descr += ',';
        return;
    }

    char op[32];
    std::snprintf(op, sizeof(op), "%.4f", intensity);
    if (per_branch_fmt && has_fmt) {
        descr += "split=2[a][b];[a]format=";
        descr += rgb_fmt;
        descr += ',';
        descr += lut3d;
        descr += "[ga];[b]format=";
        descr += rgb_fmt;
        descr += "[gb];[ga][gb]blend=all_mode=normal:all_opacity=";
        descr += op;
        descr += ',';
    } else {
        if (has_fmt) {
            descr += "format=";
            descr += rgb_fmt;
            descr += ',';
        }
        descr += "split=2[a][b];[a]";
        descr += lut3d;
        descr += "[ga];[ga][b]blend=all_mode=normal:all_opacity=";
        descr += op;
        descr += ',';
    }
}

/** 是否为原生 RAW 序列源(进入 FFmpeg filtergraph 时已是 gbrp16le 且严格 CFR)。 */
inline bool pf_is_raw_source(const std::string &src_mode) {
    return src_mode == "dngzip" || src_mode == "mcraw" || src_mode == "mcraw_noshade";
}

/**
 * 构建转码视频 filtergraph 描述串(与 transcode.cpp::build_descr 共享，可直接宿主单测)。
 *
 * RAW 源(dngzip / mcraw / mcraw_noshade)进入滤镜图时本身已是 gbrp16le 且严格 CFR:
 *   - 若有 LUT(如 .3dl 回退)则在 RGB 域直接套用，避免 YUV→RGB→YUV 往返；
 *   - 若启用 applelog 则附加 out_color_matrix=bt2020(nc)；
 *   - 跳过冗余 fps 滤镜，避免帧拷贝及扣留 AVFrame 引用计数。
 */
inline std::string pf_build_transcode_filter_descr(
    const std::string &src_mode,
    const std::string &dng_map,
    const std::string &scale_flags,
    const std::string &lut_path,
    double lut_intensity,
    int fps_num,
    int fps_den,
    const std::string &out_pix_fmt_name,
    int out_pix_depth,
    int rotation,
    bool need_scale,
    int out_w,
    int out_h,
    bool skip_lut = false,
    bool use_bt2020_short_name = false,
    const PfEditSpec *edit = nullptr,
    int pre_straighten_w = 0,
    int pre_straighten_h = 0) {
    std::string d = "[in]";
    char b[256];

    const int total_rot = edit
        ? (((rotation + edit->xform.extra_rotate_deg) % 360) + 360) % 360
        : rotation;
    pf_append_rotation(d, total_rot);

    if (edit && edit->xform.flip_h) d += "hflip,";
    if (edit && edit->xform.flip_v) d += "vflip,";
    if (edit && std::fabs(edit->xform.straighten_deg) >= 0.01) {
        constexpr double kDegToRad = 3.14159265358979323846 / 180.0;
        const double rad = edit->xform.straighten_deg * kDegToRad;
        // 顺时针微调拉直，使用自动内接缩放消除黑角与 Studio GL Shader 保持一致;
        // 拉直裁切后必须缩放回原显示尺寸，保证后续 crop 坐标系一致且输出帧尺寸匹配编码器。
        const double abs_r = std::fabs(rad);
        const double zoom = std::cos(abs_r) + std::sin(abs_r);
        const char *sf = scale_flags.empty() ? "lanczos" : scale_flags.c_str();
        if (pre_straighten_w >= 2 && pre_straighten_h >= 2) {
            std::snprintf(b, sizeof(b),
                          "rotate=%.6f:fillcolor=black:ow=iw:oh=ih,"
                          "crop=w=trunc(iw/%.6f/2)*2:h=trunc(ih/%.6f/2)*2,"
                          "scale=%d:%d:flags=%s,",
                          rad, zoom, zoom, pre_straighten_w, pre_straighten_h, sf);
        } else {
            std::snprintf(b, sizeof(b),
                          "rotate=%.6f:fillcolor=black:ow=iw:oh=ih,"
                          "crop=w=trunc(iw/%.6f/2)*2:h=trunc(ih/%.6f/2)*2,"
                          "scale=trunc(iw*%.6f/2)*2:trunc(ih*%.6f/2)*2:flags=%s,",
                          rad, zoom, zoom, zoom, zoom, sf);
        }
        d += b;
    }

    if (edit && edit->crop.active && edit->crop_px_w >= 2 && edit->crop_px_h >= 2) {
        std::snprintf(b, sizeof(b), "crop=%d:%d:%d:%d,",
                      edit->crop_px_w, edit->crop_px_h,
                      edit->crop_px_x, edit->crop_px_y);
        d += b;
    }

    if (need_scale) {
        std::snprintf(b, sizeof(b), "scale=%d:%d:flags=%s,", out_w, out_h,
                      scale_flags.empty() ? "lanczos" : scale_flags.c_str());
        d += b;
    }

    d += "setsar=1,";

    const bool raw_src = pf_is_raw_source(src_mode);
    const bool applelog = raw_src && dng_map == "applelog";
    const std::string pfname = out_pix_fmt_name.empty() ? "yuv420p" : out_pix_fmt_name;
    const bool use_lut = !skip_lut && !lut_path.empty() && lut_intensity > 0.0;

    if (raw_src) {
        if (use_lut) {
            // applelog 固定在 16-bit gbrp16le 域套 LUT(与预览同精度);
            // 普通 RAW 10bit+ 走 gbrp16le(零转换),8bit 走 gbrp。
            const char *rgb = (applelog || out_pix_depth >= 10) ? nullptr : "gbrp";
            pf_append_lut3d(d, lut_path, lut_intensity, rgb, false);
        }
        if (applelog) {
            d += use_bt2020_short_name ? "scale=out_color_matrix=bt2020,"
                                       : "scale=out_color_matrix=bt2020nc,";
        } else {
            // 非 Apple Log RAW 的 RGB→YUV 回退显式使用 BT.709，与容器标签及 Rust 直出路径一致
            d += "scale=out_color_matrix=bt709,";
        }
        d += "format=" + pfname + ",";
    } else {
        d += "format=" + pfname + ",";
        // LUT(lut3d 只接受 RGB planar,普通容器需要一次 YUV→RGB→YUV 往返)
        if (use_lut) {
            const char *rgb = (out_pix_depth >= 10) ? "gbrp16" : "gbrp";
            pf_append_lut3d(d, lut_path, lut_intensity, rgb, lut_intensity < 0.999);
            d += "format=" + pfname + ",";
        }
    }

    // 变速重定时(非 conform 模式): 缩放 PTS 后再进 fps 滤镜统一帧率
    if (edit && edit->speed.active && !edit->speed.conform &&
        std::fabs(edit->speed.factor - 1.0) > 1e-4) {
        std::snprintf(b, sizeof(b), "setpts=PTS/%.6f,", edit->speed.factor);
        d += b;
    }

    // RAW 序列源无变速时本身已是严格 CFR(time_base=fps_den/fps_num, pts=0,1,2,...),
    // 跳过冗余的 fps 滤镜既减少帧缓冲拷贝,也避免 AVFrame 引用计数被扣留。
    const bool need_fps_filter = (!raw_src || (edit && edit->speed.active && !edit->speed.conform)) &&
                                 fps_num > 0 && fps_den > 0;
    if (need_fps_filter) {
        std::snprintf(b, sizeof(b), "fps=%d/%d,", fps_num, fps_den);
        d += b;
    }

    while (!d.empty() && (d.back() == ',' || d.back() == ';')) d.erase(d.size() - 1);
    d += "[out]";
    return d;
}

} // namespace proresforge

#endif // PRORESFORGE_PF_FILTERGRAPH_H
