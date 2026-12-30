// prf_dng_rs.h —— Rust 条带融合 DNG → Apple ProRes 422 引擎的 C ABI 契约。
//
// 对应静态库: crates/prf-dng-engine → libprf_dng_engine.a
// 设计原则:
//   * 仅在「DNG 序列 zip → ProRes 422 (Proxy/LT/Standard/HQ)」快路径启用；
//   * 任何不支持的 DNG 变体（非 2x2 Bayer CFA、LinearRaw、基线 JPEG 等）
//     或非 .cube LUT 均在首帧预检阶段返回 PRF_RS_UNSUPPORTED，由 transcode.cpp
//     无感回落到既有 LibRaw + FFmpeg 管线（Orientation 按 LibRaw imgdata.image
//     语义保持传感器原始方向，不拒绝 3/6/8）；
//   * 不改动 6 个 JNI 入口、27 个 spec 键及 MOV/audio.wav/faststart 封装链路。
#ifndef PRORESFORGE_PRF_DNG_RS_H
#define PRORESFORGE_PRF_DNG_RS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum PrfRsStatus {
    PRF_RS_OK          = 0,  // 成功
    PRF_RS_UNSUPPORTED = 1,  // 超出快路径范围，调用方回落 LibRaw + FFmpeg
    PRF_RS_INVALID     = 2,  // 输入损坏或参数非法
    PRF_RS_NOMEM       = 3,  // 内存/尺寸上限不足
};

enum PrfRsProresProfile {
    PRF_RS_PRORES_PROXY    = 0,  // apco
    PRF_RS_PRORES_LT       = 1,  // apcs
    PRF_RS_PRORES_STANDARD = 2,  // apcn
    PRF_RS_PRORES_HQ       = 3,  // apch
};

enum PrfRsDngQuality {
    PRF_RS_DNGQ_FAST     = 0,  // 2x2 Bayer binning（半尺寸）
    PRF_RS_DNGQ_BALANCED = 1,  // 5x5 Malvar-He-Cutler 解马赛克（全尺寸）
    PRF_RS_DNGQ_FINE     = 2,  // 5x5 Malvar-He-Cutler 高精度（全尺寸）
};

enum PrfRsDngColor {
    PRF_RS_DNGCOLOR_CAMERA = 0,  // AsShotNeutral / 机身 WB
    PRF_RS_DNGCOLOR_AUTO   = 1,  // 灰世界自动 WB
    PRF_RS_DNGCOLOR_D65    = 2,  // 固定日光（增益 1,1,1）
};

enum PrfRsDngMap {
    PRF_RS_DNGMAP_NONE      = 0,  // sRGB 线性 + BT.709
    PRF_RS_DNGMAP_APPLE_LOG = 1,  // Rec.2020 线性 + Apple Log OETF + BT.2020nc
};

enum PrfRsPixFmt {
    PRF_RS_PIXFMT_YUV420P     = 0,  // 8-bit 4:2:0 平面 (Y, U, V)
    PRF_RS_PIXFMT_NV12        = 1,  // 8-bit 4:2:0 半平面 (Y, 交错 UV)
    PRF_RS_PIXFMT_YUV420P10LE = 2,  // 10-bit LE 4:2:0 平面 (Y, U, V)
    PRF_RS_PIXFMT_YUV422P10LE = 3,  // 10-bit LE 4:2:2 平面 (Y, U, V)
};

typedef struct PrfRsConfig {
    uint32_t out_w;           // 目标输出宽（偶数；0 = 按源尺寸）
    uint32_t out_h;           // 目标输出高（偶数；0 = 按源尺寸）
    int32_t  prores_profile;  // PrfRsProresProfile (0..3)
    int32_t  dng_quality;     // PrfRsDngQuality (0..2)
    int32_t  dng_color;       // PrfRsDngColor (0..2)
    int32_t  dng_map;         // PrfRsDngMap (0..1)
    const char *lut_path;     // 可选 .cube 3D LUT UTF-8 绝对路径（NULL = 无 LUT）
    float    lut_intensity;   // 0.0..1.0
    uint32_t threads;         // 0 = 自动（按可用核数）
} PrfRsConfig;

typedef struct PrfRsFrameMeta {
    uint32_t raw_w;           // 原始有效宽
    uint32_t raw_h;           // 原始有效高
    uint32_t out_w;           // 实际编码宽（偶数）
    uint32_t out_h;           // 实际编码高（偶数）
    uint8_t  fourcc[4];       // 如 'a','p','c','h'
    uint8_t  color_primaries; // 1=bt709, 9=bt2020
    uint8_t  color_trc;       // 1=bt709, 2=unspecified (Apple Log)
    uint8_t  color_space;     // 1=bt709, 9=bt2020nc
} PrfRsFrameMeta;

typedef struct PrfRsSession PrfRsSession;

/**
 * 创建可跨帧复用的转码会话（持有 rayon 线程池、已解析 LUT、复用 Bayer/输出缓冲）。
 * 若配置不受支持（如非 .cube LUT 或 4444 profile）返回 NULL，err_buf 写入原因。
 */
PrfRsSession *prf_rs_session_create(const PrfRsConfig *cfg,
                                    char *err_buf, size_t err_cap);

/** 销毁会话并释放全部缓冲与线程池。传 NULL 安全。 */
void prf_rs_session_destroy(PrfRsSession *sess);

/**
 * 探测首帧 DNG 是否命中 Rust 快路径，并填回输出尺寸、FourCC 与色彩标签。
 * 返回 PRF_RS_OK 表示可走快路径；PRF_RS_UNSUPPORTED 表示回落 LibRaw + FFmpeg。
 */
int32_t prf_rs_probe_dng(const PrfRsSession *sess,
                         const uint8_t *dng_bytes, size_t dng_len,
                         PrfRsFrameMeta *out_meta,
                         char *err_buf, size_t err_cap);

/**
 * 条带融合单帧编码：raw DNG 字节 → Apple ProRes 422 icpf 帧包。
 *
 * 所有权：*out_ptr 指向会话内部复用的输出缓冲，在下次调用 prf_rs_encode_dng 或
 * prf_rs_session_destroy 之前有效，避免每帧堆分配与整包拷贝。
 */
int32_t prf_rs_encode_dng(PrfRsSession *sess,
                          const uint8_t *dng_bytes, size_t dng_len,
                          const uint8_t **out_ptr, size_t *out_len,
                          PrfRsFrameMeta *out_meta,
                          char *err_buf, size_t err_cap);

/**
 * 条带融合单帧解码直出 YUV：raw DNG 字节 → 调用方 AVFrame 平面缓冲
 * （YUV420P / NV12 / YUV420P10LE / YUV422P10LE），直接喂给 H.265 / H.264 / VP9
 * 硬编或软编，跳过 LibRaw、AVFilterGraph、CPU lut3d 与 libswscale。
 * NV12 模式下 dst_v 可传 NULL、stride_v 可传 0。
 */
int32_t prf_rs_decode_dng_yuv(PrfRsSession *sess,
                              const uint8_t *dng_bytes, size_t dng_len,
                              int32_t pix_fmt,
                              uint8_t *dst_y, size_t stride_y,
                              uint8_t *dst_u, size_t stride_u,
                              uint8_t *dst_v, size_t stride_v,
                              PrfRsFrameMeta *out_meta,
                              char *err_buf, size_t err_cap);

/** 返回引擎版本与构建特性标识字符串（静态生命周期）。 */
const char *prf_rs_version(void);

#ifdef __cplusplus
}
#endif

#endif // PRORESFORGE_PRF_DNG_RS_H
