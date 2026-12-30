// pf_filtergraph.h —— transcode.cpp 与 preview.cpp 共享的 filtergraph 描述串助手
// (header-only,纯 C++,零 FFmpeg 依赖,可直接由宿主 g++ 单测)。
//
// 收敛两处手写拼接逻辑,避免旋转/转义/LUT 混合顺序再次漂移。
#ifndef PRORESFORGE_PF_FILTERGRAPH_H
#define PRORESFORGE_PF_FILTERGRAPH_H

#include <algorithm>
#include <cstdio>
#include <string>

namespace proresforge {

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
    bool use_bt2020_short_name = false) {
    std::string d = "[in]";
    char b[160];

    pf_append_rotation(d, rotation);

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

    // RAW 序列源本身已是严格 CFR(time_base=fps_den/fps_num, pts=0,1,2,...),
    // 跳过冗余的 fps 滤镜既减少帧缓冲拷贝,也避免 AVFrame 引用计数被扣留。
    if (!raw_src && fps_num > 0 && fps_den > 0) {
        std::snprintf(b, sizeof(b), "fps=%d/%d,", fps_num, fps_den);
        d += b;
    }

    while (!d.empty() && (d.back() == ',' || d.back() == ';')) d.erase(d.size() - 1);
    d += "[out]";
    return d;
}

} // namespace proresforge

#endif // PRORESFORGE_PF_FILTERGRAPH_H
