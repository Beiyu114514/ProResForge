// transcode_filter.cpp —— 由 transcode.cpp 按职责拆出的编译单元(内部声明见 transcode_internal.h)

#include "transcode_internal.h"

namespace proresforge {

// ---------------------------------------------------------------------------
// filtergraph 描述串(契约 §7)
//   buffer → [autorotate transpose] → scale → setsar → format → [lut3d | split+blend] → [fps]
//   → buffersink
// ---------------------------------------------------------------------------
std::string build_descr(const proresforge::Spec &spec, int fps_num, int fps_den,
                        enum AVPixelFormat out_fmt, int rotation,
                        bool need_scale, int out_w, int out_h,
                        bool skip_lut,
                        const PfEditSpec *edit,
                        int pre_straighten_w,
                        int pre_straighten_h)
{
    // [in]/[out] 标签把解析出的链连到手动创建的 buffersrc("in")/buffersink("out"):
    // 没有标签时 parse_ptr 不会自动连线,avfilter_graph_config 会报 pad 未连接。
    const char *pf = av_get_pix_fmt_name(out_fmt);
    const std::string pfname = (pf && *pf) ? pf : "yuv420p";
#if LIBAVFILTER_VERSION_MAJOR >= 10
    const bool use_bt2020_short_name = true;
#else
    const bool use_bt2020_short_name = false;
#endif
    return pf_build_transcode_filter_descr(
        spec.get(SpecKeys::kSource),
        spec.get(SpecKeys::kDngMap),
        spec.get(SpecKeys::kScaleFlags),
        spec.get(SpecKeys::kLut),
        spec.get_d(SpecKeys::kLutIntensity, 1.0),
        fps_num,
        fps_den,
        pfname,
        pix_depth(out_fmt),
        rotation,
        need_scale,
        out_w,
        out_h,
        skip_lut,
        use_bt2020_short_name,
        edit,
        pre_straighten_w,
        pre_straighten_h);
}

// ---------------------------------------------------------------------------
// HDR -> SDR Hable Tonemap 与 FilmFx（暗角 / 胶片颗粒 / 轻度 3x3 锐化）YUV 平面实现
// 支持 YUV420P / YUVJ420P / YUV422P / NV12 / YUV420P10LE / YUV422P10LE / YUV444P10LE
// ---------------------------------------------------------------------------
bool pf_supports_yuv_post_fx(int fmt)
{
    return fmt == AV_PIX_FMT_YUV420P || fmt == AV_PIX_FMT_YUVJ420P ||
           fmt == AV_PIX_FMT_YUV422P || fmt == AV_PIX_FMT_NV12 ||
           fmt == AV_PIX_FMT_YUV420P10LE || fmt == AV_PIX_FMT_YUV422P10LE ||
           fmt == AV_PIX_FMT_YUV444P10LE;
}

void pf_apply_tonemap_hable_frame(AVFrame *f, HdrTransferRef trc)
{
    if (!f || trc == HdrTransferRef::kNone || f->width <= 0 || f->height <= 0) return;
    const int w = f->width;
    const int h = f->height;
    const int fmt = f->format;
    const bool is_10bit = (fmt == AV_PIX_FMT_YUV420P10LE || fmt == AV_PIX_FMT_YUV422P10LE ||
                           fmt == AV_PIX_FMT_YUV444P10LE);
    const bool is_422 = (fmt == AV_PIX_FMT_YUV422P || fmt == AV_PIX_FMT_YUV422P10LE);
    const bool is_444 = (fmt == AV_PIX_FMT_YUV444P10LE);
    const bool is_nv12 = (fmt == AV_PIX_FMT_NV12);
    const bool is_8bit_planar = (fmt == AV_PIX_FMT_YUV420P || fmt == AV_PIX_FMT_YUVJ420P || fmt == AV_PIX_FMT_YUV422P);
    if (!is_10bit && !is_nv12 && !is_8bit_planar) return;

    const bool full = (f->color_range == AVCOL_RANGE_JPEG || fmt == AV_PIX_FMT_YUVJ420P);
    const float max_v = is_10bit ? 1023.0f : 255.0f;
    const float y_off = full ? 0.0f : (is_10bit ? 64.0f : 16.0f);
    const float y_rng = full ? max_v : (is_10bit ? 876.0f : 219.0f);
    const float c_mid = is_10bit ? 512.0f : 128.0f;
    const float c_rng = full ? max_v : (is_10bit ? 896.0f : 224.0f);
    const int sx = is_444 ? 1 : 2;
    const int sy = (is_422 || is_444) ? 1 : 2;
    const int cw = is_444 ? w : (w + 1) / 2;
    const int ch = (is_422 || is_444) ? h : (h + 1) / 2;

    auto read_y = [&](int x, int y) -> float {
        if (is_10bit) {
            const uint16_t *row = reinterpret_cast<const uint16_t *>(f->data[0] + (size_t)y * (size_t)f->linesize[0]);
            return std::clamp(((float)row[x] - y_off) / y_rng, 0.0f, 1.0f);
        }
        return std::clamp(((float)f->data[0][(size_t)y * (size_t)f->linesize[0] + x] - y_off) / y_rng, 0.0f, 1.0f);
    };
    auto write_y = [&](int x, int y, float v) {
        const float raw = std::clamp(v * y_rng + y_off, 0.0f, max_v);
        if (is_10bit) {
            uint16_t *row = reinterpret_cast<uint16_t *>(f->data[0] + (size_t)y * (size_t)f->linesize[0]);
            row[x] = (uint16_t)std::lround(raw);
        } else {
            f->data[0][(size_t)y * (size_t)f->linesize[0] + x] = (uint8_t)std::lround(raw);
        }
    };
    auto read_uv = [&](int cx, int cy, float &u, float &v) {
        if (is_10bit) {
            const uint16_t *ur = reinterpret_cast<const uint16_t *>(f->data[1] + (size_t)cy * (size_t)f->linesize[1]);
            const uint16_t *vr = reinterpret_cast<const uint16_t *>(f->data[2] + (size_t)cy * (size_t)f->linesize[2]);
            u = ((float)ur[cx] - c_mid) / c_rng;
            v = ((float)vr[cx] - c_mid) / c_rng;
        } else if (is_nv12) {
            const uint8_t *uvr = f->data[1] + (size_t)cy * (size_t)f->linesize[1];
            u = ((float)uvr[cx * 2] - c_mid) / c_rng;
            v = ((float)uvr[cx * 2 + 1] - c_mid) / c_rng;
        } else {
            u = ((float)f->data[1][(size_t)cy * (size_t)f->linesize[1] + cx] - c_mid) / c_rng;
            v = ((float)f->data[2][(size_t)cy * (size_t)f->linesize[2] + cx] - c_mid) / c_rng;
        }
    };
    auto write_uv = [&](int cx, int cy, float u, float v) {
        const float ur = std::clamp(u * c_rng + c_mid, 0.0f, max_v);
        const float vr = std::clamp(v * c_rng + c_mid, 0.0f, max_v);
        if (is_10bit) {
            uint16_t *up = reinterpret_cast<uint16_t *>(f->data[1] + (size_t)cy * (size_t)f->linesize[1]);
            uint16_t *vp = reinterpret_cast<uint16_t *>(f->data[2] + (size_t)cy * (size_t)f->linesize[2]);
            up[cx] = (uint16_t)std::lround(ur);
            vp[cx] = (uint16_t)std::lround(vr);
        } else if (is_nv12) {
            uint8_t *uvp = f->data[1] + (size_t)cy * (size_t)f->linesize[1];
            uvp[cx * 2] = (uint8_t)std::lround(ur);
            uvp[cx * 2 + 1] = (uint8_t)std::lround(vr);
        } else {
            f->data[1][(size_t)cy * (size_t)f->linesize[1] + cx] = (uint8_t)std::lround(ur);
            f->data[2][(size_t)cy * (size_t)f->linesize[2] + cx] = (uint8_t)std::lround(vr);
        }
    };

    // BT.2020nc -> RGB -> Hable -> BT.709
    for (int cy = 0; cy < ch; ++cy) {
        for (int cx = 0; cx < cw; ++cx) {
            float u = 0.0f, v = 0.0f;
            read_uv(cx, cy, u, v);
            float u_acc = 0.0f, v_acc = 0.0f;
            int cnt = 0;
            const int y0 = cy * sy;
            const int x0 = cx * sx;
            for (int dy = 0; dy < sy && (y0 + dy) < h; ++dy) {
                for (int dx = 0; dx < sx && (x0 + dx) < w; ++dx) {
                    const float yv = read_y(x0 + dx, y0 + dy);
                    // BT.2020nc (Kr=0.2627, Kb=0.0593) -> R'G'B'
                    const float r2020 = yv + 1.4746f * v;
                    const float b2020 = yv + 1.8814f * u;
                    const float g2020 = yv - 0.16455f * u - 0.57135f * v;
                    const Rgb3f sdr = ref_tonemap_hable_rgb({r2020, g2020, b2020}, trc);
                    // R'G'B' -> BT.709 (Kr=0.2126, Kb=0.0722)
                    const float y709 = 0.2126f * sdr.r + 0.7152f * sdr.g + 0.0722f * sdr.b;
                    const float u709 = (sdr.b - y709) / 1.8556f;
                    const float v709 = (sdr.r - y709) / 1.5748f;
                    write_y(x0 + dx, y0 + dy, y709);
                    u_acc += u709;
                    v_acc += v709;
                    ++cnt;
                }
            }
            if (cnt > 0) write_uv(cx, cy, u_acc / (float)cnt, v_acc / (float)cnt);
        }
    }
    f->colorspace = AVCOL_SPC_BT709;
    f->color_primaries = AVCOL_PRI_BT709;
    f->color_trc = AVCOL_TRC_BT709;
}

void pf_apply_fx_frame(AVFrame *f, const PfFx &fx, uint32_t frame_idx)
{
    if (!f || !fx.active || f->width <= 0 || f->height <= 0) return;
    const int w = f->width;
    const int h = f->height;
    const int fmt = f->format;
    const bool is_10bit = (fmt == AV_PIX_FMT_YUV420P10LE || fmt == AV_PIX_FMT_YUV422P10LE ||
                           fmt == AV_PIX_FMT_YUV444P10LE);
    const bool is_422 = (fmt == AV_PIX_FMT_YUV422P || fmt == AV_PIX_FMT_YUV422P10LE);
    const bool is_444 = (fmt == AV_PIX_FMT_YUV444P10LE);
    const bool is_nv12 = (fmt == AV_PIX_FMT_NV12);
    const bool is_8bit_planar = (fmt == AV_PIX_FMT_YUV420P || fmt == AV_PIX_FMT_YUVJ420P || fmt == AV_PIX_FMT_YUV422P);
    if (!is_10bit && !is_nv12 && !is_8bit_planar) return;

    const bool full = (f->color_range == AVCOL_RANGE_JPEG || fmt == AV_PIX_FMT_YUVJ420P);
    const float max_v = is_10bit ? 1023.0f : 255.0f;
    const float y_off = full ? 0.0f : (is_10bit ? 64.0f : 16.0f);
    const float y_rng = full ? max_v : (is_10bit ? 876.0f : 219.0f);
    const float c_mid = is_10bit ? 512.0f : 128.0f;
    const bool do_vig = (std::fabs(fx.vignette) > 1e-4f);
    const bool do_grain = (fx.grain > 1e-4f);
    const bool do_sharp = (fx.sharpen > 1e-4f);

    auto read_y = [&](int x, int y) -> float {
        if (is_10bit) {
            const uint16_t *row = reinterpret_cast<const uint16_t *>(f->data[0] + (size_t)y * (size_t)f->linesize[0]);
            return std::clamp(((float)row[x] - y_off) / y_rng, 0.0f, 1.0f);
        }
        return std::clamp(((float)f->data[0][(size_t)y * (size_t)f->linesize[0] + x] - y_off) / y_rng, 0.0f, 1.0f);
    };
    auto write_y = [&](int x, int y, float v) {
        const float raw = std::clamp(v * y_rng + y_off, 0.0f, max_v);
        if (is_10bit) {
            uint16_t *row = reinterpret_cast<uint16_t *>(f->data[0] + (size_t)y * (size_t)f->linesize[0]);
            row[x] = (uint16_t)std::lround(raw);
        } else {
            f->data[0][(size_t)y * (size_t)f->linesize[0] + x] = (uint8_t)std::lround(raw);
        }
    };

    // 1) 轻度 3x3 锐化（先行缓冲避免原地读写污染）
    if (do_sharp && w >= 3 && h >= 3) {
        std::vector<float> prev_row((size_t)w), cur_row((size_t)w), next_row((size_t)w);
        for (int x = 0; x < w; ++x) prev_row[(size_t)x] = read_y(x, 0);
        for (int x = 0; x < w; ++x) cur_row[(size_t)x] = read_y(x, 0);
        for (int y = 0; y < h; ++y) {
            const int ny = (y + 1 < h) ? (y + 1) : (h - 1);
            for (int x = 0; x < w; ++x) next_row[(size_t)x] = read_y(x, ny);
            for (int x = 0; x < w; ++x) {
                const int lx = (x > 0) ? (x - 1) : 0;
                const int rx = (x + 1 < w) ? (x + 1) : (w - 1);
                const float out = ref_sharpen_luma(
                    cur_row[(size_t)x], cur_row[(size_t)lx], cur_row[(size_t)rx],
                    prev_row[(size_t)x], next_row[(size_t)x], fx.sharpen);
                write_y(x, y, out);
            }
            prev_row.swap(cur_row);
            cur_row.swap(next_row);
        }
    }

    // 2) 暗角 + 胶片颗粒
    if (do_vig || do_grain) {
        const float inv_w = 1.0f / (float)std::max(w - 1, 1);
        const float inv_h = 1.0f / (float)std::max(h - 1, 1);
        for (int y = 0; y < h; ++y) {
            const float vv = (float)y * inv_h;
            for (int x = 0; x < w; ++x) {
                float yv = read_y(x, y);
                if (do_vig) {
                    yv = std::clamp(yv * ref_vignette_gain((float)x * inv_w, vv, fx.vignette), 0.0f, 1.0f);
                }
                if (do_grain) {
                    yv = std::clamp(yv + ref_grain_delta((uint32_t)x, (uint32_t)y, frame_idx, yv, fx.grain), 0.0f, 1.0f);
                }
                write_y(x, y, yv);
            }
        }
        if (do_vig) {
            const int cw = is_444 ? w : (w + 1) / 2;
            const int ch = (is_422 || is_444) ? h : (h + 1) / 2;
            const float inv_cw = 1.0f / (float)std::max(cw - 1, 1);
            const float inv_ch = 1.0f / (float)std::max(ch - 1, 1);
            for (int cy = 0; cy < ch; ++cy) {
                const float vv = (float)cy * inv_ch;
                for (int cx = 0; cx < cw; ++cx) {
                    const float vg = ref_vignette_gain((float)cx * inv_cw, vv, fx.vignette);
                    const float cg = (vg < 1.0f) ? std::sqrt(vg) : 1.0f;
                    if (is_10bit) {
                        uint16_t *up = reinterpret_cast<uint16_t *>(f->data[1] + (size_t)cy * (size_t)f->linesize[1]);
                        uint16_t *vp = reinterpret_cast<uint16_t *>(f->data[2] + (size_t)cy * (size_t)f->linesize[2]);
                        up[cx] = (uint16_t)std::lround(std::clamp(((float)up[cx] - c_mid) * cg + c_mid, 0.0f, max_v));
                        vp[cx] = (uint16_t)std::lround(std::clamp(((float)vp[cx] - c_mid) * cg + c_mid, 0.0f, max_v));
                    } else if (is_nv12) {
                        uint8_t *uvp = f->data[1] + (size_t)cy * (size_t)f->linesize[1];
                        uvp[cx * 2] = (uint8_t)std::lround(std::clamp(((float)uvp[cx * 2] - c_mid) * cg + c_mid, 0.0f, max_v));
                        uvp[cx * 2 + 1] = (uint8_t)std::lround(std::clamp(((float)uvp[cx * 2 + 1] - c_mid) * cg + c_mid, 0.0f, max_v));
                    } else {
                        uint8_t &u = f->data[1][(size_t)cy * (size_t)f->linesize[1] + cx];
                        uint8_t &v = f->data[2][(size_t)cy * (size_t)f->linesize[2] + cx];
                        u = (uint8_t)std::lround(std::clamp(((float)u - c_mid) * cg + c_mid, 0.0f, max_v));
                        v = (uint8_t)std::lround(std::clamp(((float)v - c_mid) * cg + c_mid, 0.0f, max_v));
                    }
                }
            }
        }
    }
}

} // namespace proresforge
