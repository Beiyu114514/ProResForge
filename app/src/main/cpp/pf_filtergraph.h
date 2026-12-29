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

} // namespace proresforge

#endif // PRORESFORGE_PF_FILTERGRAPH_H
