// prf_dng_rs.h —— Rust 条带融合 RAW (CinemaDNG / LinearRaw / .mcraw) + ZIP64 +
// ProRes 422/4444 + NEON 视频 LUT 引擎的 C ABI 契约。
//
// 对应静态库: crates/prf-dng-engine → libprf_dng_engine.a
// 设计原则:
//   * 覆盖 DNG 序列 ZIP64 容器解析（STORE + 纯 Rust RFC 1951 DEFLATE + CRC-32）、
//     MotionCam `.mcraw` 容器直读、Bayer CFA + LinearRaw DNG 条带融合解码、
//     Apple Log OETF、`.cube` 3D LUT（RAW 与普通视频）、以及 ProRes 422/4444 编码；
//   * 零 LibRaw / 零外部 zlib 依赖，不改动 6 个 JNI 入口与 27 个 spec 键。
#ifndef PRORESFORGE_PRF_DNG_RS_H
#define PRORESFORGE_PRF_DNG_RS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum PrfRsStatus {
    PRF_RS_OK          = 0,  // 成功
    PRF_RS_UNSUPPORTED = 1,  // 超出当前快路径范围（例如 .3dl LUT 或不支持的压缩格式）
    PRF_RS_INVALID     = 2,  // 输入损坏或参数非法
    PRF_RS_NOMEM       = 3,  // 内存/尺寸上限不足
};

enum PrfRsProresProfile {
    PRF_RS_PRORES_PROXY    = 0,  // apco
    PRF_RS_PRORES_LT       = 1,  // apcs
    PRF_RS_PRORES_STANDARD = 2,  // apcn
    PRF_RS_PRORES_HQ       = 3,  // apch
    PRF_RS_PRORES_4444     = 4,  // ap4h (4:4:4 无 Alpha)
};

enum PrfRsDngQuality {
    PRF_RS_DNGQ_FAST     = 0,  // 2x2 Bayer binning（半尺寸）
    PRF_RS_DNGQ_BALANCED = 1,  // 5x5 Malvar-He-Cutler 解马赛克（全尺寸）
    PRF_RS_DNGQ_FINE     = 2,  // 5x5 方向自适应 Hamilton-Adams + 色差插值（全尺寸精细档）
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
    PRF_RS_PIXFMT_YUV444P10LE = 4,  // 10-bit LE 4:4:4 平面 (Y, U, V)
};

enum PrfRsColorSpace {
    PRF_RS_CS_BT709  = 0,
    PRF_RS_CS_BT601  = 1,
    PRF_RS_CS_BT2020 = 2,
};

typedef struct PrfRsConfig {
    uint32_t out_w;                // 目标输出宽（偶数；0 = 按源尺寸）
    uint32_t out_h;                // 目标输出高（偶数；0 = 按源尺寸）
    int32_t  prores_profile;       // PrfRsProresProfile (0..3)
    int32_t  dng_quality;          // PrfRsDngQuality (0..2)
    int32_t  dng_color;            // PrfRsDngColor (0..2)
    int32_t  dng_map;              // PrfRsDngMap (0..1)
    const char *lut_path;          // 可选 .cube 3D LUT UTF-8 绝对路径（NULL = 无 LUT）
    float    lut_intensity;        // 0.0..1.0
    uint32_t threads;              // 0 = 自动（按可用核数）
    int32_t  disable_lens_shading; // 0 = 自动启用 .mcraw lensShadingMap；1 = 强制关闭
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
 * 无会话轻量级 DNG 文件头 + payload 边界探测（供 nativeInfo 使用，不创建线程池、不解压像素）。
 * 返回 PRF_RS_OK 时填入裁剪后有效原始尺寸 (out_raw_w, out_raw_h)；
 * 返回 PRF_RS_UNSUPPORTED 表示不支持的 DNG 变体（如 JPEG XL / 非 2x2 CFA）；
 * 返回 PRF_RS_INVALID 表示帧截断或损坏。
 */
int32_t prf_rs_probe_dng_header(const uint8_t *dng_bytes, size_t dng_len,
                                uint32_t *out_raw_w, uint32_t *out_raw_h,
                                char *err_buf, size_t err_cap);

/**
 * 探测首帧 DNG 是否命中 Rust 快路径，并填回输出尺寸、FourCC 与色彩标签。
 * 返回 PRF_RS_OK 表示可走快路径；PRF_RS_UNSUPPORTED 表示回落 GBRP16 + FFmpeg 或不支持。
 * 并发契约：不得在同一 PrfRsSession 上与 prf_rs_encode_* / prf_rs_decode_* / destroy 并发调用。
 */
int32_t prf_rs_probe_dng(const PrfRsSession *sess,
                         const uint8_t *dng_bytes, size_t dng_len,
                         PrfRsFrameMeta *out_meta,
                         char *err_buf, size_t err_cap);

/**
 * 条带融合单帧编码：raw DNG 字节 → Apple ProRes 422/4444 icpf 帧包。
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
 * （YUV420P / NV12 / YUV420P10LE / YUV422P10LE / YUV444P10LE），直接喂给 H.265 / H.264 / VP9
 * 硬编或软编，跳过 AVFilterGraph、CPU lut3d 与 libswscale。
 * NV12 模式下 dst_v 可传 NULL、stride_v 可传 0。各输出平面缓冲区必须互不重叠。
 */
int32_t prf_rs_decode_dng_yuv(PrfRsSession *sess,
                              const uint8_t *dng_bytes, size_t dng_len,
                              int32_t pix_fmt,
                              uint8_t *dst_y, size_t stride_y,
                              uint8_t *dst_u, size_t stride_u,
                              uint8_t *dst_v, size_t stride_v,
                              PrfRsFrameMeta *out_meta,
                              char *err_buf, size_t err_cap);

/**
 * 单帧 DNG → GBRP16LE 平面（含 NEON 3x3 色彩矩阵 + 可选 Apple Log + 可选 .cube 3D LUT），
 * 供 preview.cpp 缩略图预览与 ProRes 4444 使用，与转码主路径色彩 100% 同源。
 * 各输出平面缓冲区 dst_g / dst_b / dst_r 必须互不重叠。
 */
int32_t prf_rs_decode_dng_gbrp16(PrfRsSession *sess,
                                 const uint8_t *dng_bytes, size_t dng_len,
                                 int32_t force_half_size,
                                 uint8_t *dst_g, size_t stride_g,
                                 uint8_t *dst_b, size_t stride_b,
                                 uint8_t *dst_r, size_t stride_r,
                                 PrfRsFrameMeta *out_meta,
                                 char *err_buf, size_t err_cap);

/** 返回引擎版本与构建特性标识字符串（静态生命周期）。 */
const char *prf_rs_version(void);

// ===========================================================================
// MotionCam `.mcraw` 原生容器读取与条带融合直出接口
// ===========================================================================

typedef struct PrfRsMcraw PrfRsMcraw;

typedef struct PrfRsMcrawInfo {
    uint32_t width;
    uint32_t height;
    uint64_t nb_frames;
    int64_t  duration_us;
    uint32_t fps_num;
    uint32_t fps_den;
    int32_t  has_audio;
    uint32_t audio_sample_rate;
    uint16_t audio_channels;
    int32_t  audio_is_float;
} PrfRsMcrawInfo;

/** 检查文件头 8 字节是否为 MotionCam `.mcraw` v3 魔数 ("MOTION "\x03)。 */
int32_t prf_rs_mcraw_is_magic(const uint8_t *magic, size_t len);

/** 打开借用 fd 上的 `.mcraw` 容器（不接管 close，调用方继续持有 fd）。 */
PrfRsMcraw *prf_rs_mcraw_open_fd(int32_t fd, int64_t file_len,
                                 PrfRsMcrawInfo *out_info,
                                 char *err_buf, size_t err_cap);

/** 关闭 `.mcraw` 句柄（不关闭底层 fd）。传 NULL 安全。 */
void prf_rs_mcraw_close(PrfRsMcraw *mc);

/** 查询指定帧打包 blob 字节数（4 + raw_len + json_len）；线程安全。 */
int32_t prf_rs_mcraw_frame_blob_size(const PrfRsMcraw *mc, size_t frame_idx,
                                     size_t *out_size,
                                     char *err_buf, size_t err_cap);

/** 线程安全按帧读取压缩 RAW + 帧 JSON 到调用方复用缓冲（基于 pread64，无锁）。 */
int32_t prf_rs_mcraw_read_frame_blob_into(const PrfRsMcraw *mc, size_t frame_idx,
                                          uint8_t *dst, size_t dst_cap,
                                          size_t *out_len,
                                          char *err_buf, size_t err_cap);

/** 读取内嵌音频块并合成与首帧时间戳对齐的内存 RIFF/WAV；需用 prf_rs_free_bytes 释放。 */
int32_t prf_rs_mcraw_read_audio_wav(const PrfRsMcraw *mc,
                                    uint8_t **out_ptr, size_t *out_len,
                                    char *err_buf, size_t err_cap);

/** 释放 prf_rs_mcraw_read_audio_wav 分配的内存缓冲。 */
void prf_rs_free_bytes(uint8_t *ptr, size_t len);

/**
 * 探测 `.mcraw` 帧 blob 几何尺寸与色彩标签（不解像素）。
 * 并发契约：不得在同一 PrfRsSession 上与 prf_rs_encode_* / prf_rs_decode_* / destroy 并发调用。
 */
int32_t prf_rs_probe_mcraw(const PrfRsSession *sess, const PrfRsMcraw *mc,
                           const uint8_t *blob, size_t blob_len,
                           PrfRsFrameMeta *out_meta,
                           char *err_buf, size_t err_cap);

/** `.mcraw` 帧 blob → Apple ProRes 422 icpf 帧包（全核 NEON 并行条带融合）。 */
int32_t prf_rs_encode_mcraw(PrfRsSession *sess, const PrfRsMcraw *mc,
                            const uint8_t *blob, size_t blob_len,
                            const uint8_t **out_ptr, size_t *out_len,
                            PrfRsFrameMeta *out_meta,
                            char *err_buf, size_t err_cap);

/** `.mcraw` 帧 blob → YUV 平面直出（YUV420P/NV12/YUV420P10LE/YUV422P10LE）；各输出平面必须互不重叠。 */
int32_t prf_rs_decode_mcraw_yuv(PrfRsSession *sess, const PrfRsMcraw *mc,
                                const uint8_t *blob, size_t blob_len,
                                int32_t pix_fmt,
                                uint8_t *dst_y, size_t stride_y,
                                uint8_t *dst_u, size_t stride_u,
                                uint8_t *dst_v, size_t stride_v,
                                PrfRsFrameMeta *out_meta,
                                char *err_buf, size_t err_cap);

/** `.mcraw` 帧 blob → GBRP16LE 平面（供单帧预览 preview.cpp 与 ProRes 4444 使用）；各输出平面必须互不重叠。 */
int32_t prf_rs_decode_mcraw_gbrp16(PrfRsSession *sess, const PrfRsMcraw *mc,
                                   const uint8_t *blob, size_t blob_len,
                                   int32_t force_half_size,
                                   uint8_t *dst_g, size_t stride_g,
                                   uint8_t *dst_b, size_t stride_b,
                                   uint8_t *dst_r, size_t stride_r,
                                   PrfRsFrameMeta *out_meta,
                                   char *err_buf, size_t err_cap);

// ===========================================================================
// 普通视频（MP4/MOV/MKV/MXF）NEON 原地 .cube 3D LUT 与直接 YUV → ProRes 编码
// ===========================================================================

typedef struct PrfRsLut PrfRsLut;

/** 创建可复用的并行 NEON .cube 3D LUT 视频会话（命中进程级 LUT 解析缓存）。 */
PrfRsLut *prf_rs_lut_create(const char *lut_path, float intensity, uint32_t threads,
                            char *err_buf, size_t err_cap);

/** 销毁由 prf_rs_lut_create 创建的句柄。传 NULL 安全。 */
void prf_rs_lut_destroy(PrfRsLut *lut);

/**
 * 原地对 YUV AVFrame 平面施加 .cube 3D LUT + 强度混合（支持 YUV420P / NV12 /
 * YUV420P10LE / YUV422P10LE / YUV444P10LE；跳过 FFmpeg CPU lut3d 与 YUV↔RGB 往返）。
 * NV12 时 plane_v 可传 NULL、stride_v 传 0。各平面缓冲区必须互不重叠。
 */
int32_t prf_rs_lut_apply_yuv(const PrfRsLut *lut,
                             int32_t pix_fmt,
                             uint32_t width, uint32_t height,
                             int32_t color_space, int32_t full_range,
                             uint8_t *plane_y, size_t stride_y,
                             uint8_t *plane_u, size_t stride_u,
                             uint8_t *plane_v, size_t stride_v,
                             char *err_buf, size_t err_cap);

/**
 * 将 10-bit 平面 YUV 帧（YUV422P10LE 对应 ProRes 422；YUV444P10LE 对应 ProRes 4444 ap4h）
 * 直接并行 NEON 编码为 SMPTE RDD 36 icpf 包，供普通视频转 ProRes 替代 prores_ks。
 */
int32_t prf_rs_encode_yuv_prores(PrfRsSession *sess,
                                 int32_t pix_fmt,
                                 uint32_t width, uint32_t height,
                                 uint8_t color_primaries, uint8_t color_trc,
                                 uint8_t color_space,
                                 const uint8_t *plane_y, size_t stride_y,
                                 const uint8_t *plane_u, size_t stride_u,
                                 const uint8_t *plane_v, size_t stride_v,
                                 const uint8_t **out_ptr, size_t *out_len,
                                 PrfRsFrameMeta *out_meta,
                                 char *err_buf, size_t err_cap);

// ===========================================================================
// 纯 Rust DNG 序列 ZIP64 容器读取器（取代 dngzip.cpp + zlib，线程安全 pread64）
// ===========================================================================

typedef struct PrfRsDngZip PrfRsDngZip;

typedef struct PrfRsDngZipInfo {
    uint64_t frame_count;
    int32_t  has_audio;
    int32_t  used_fallback;
} PrfRsDngZipInfo;

/** 检查文件头 4 字节是否为 ZIP 本地头魔数 PK\x03\x04。 */
int32_t prf_rs_dngzip_is_magic(const uint8_t *magic, size_t len);

/** 打开借用 fd 上的 DNG 序列 ZIP/ZIP64 容器（不接管 close，file_len<=0 时自动探测长度）。 */
PrfRsDngZip *prf_rs_dngzip_open_fd(int32_t fd, int64_t file_len,
                                   PrfRsDngZipInfo *out_info,
                                   char *err_buf, size_t err_cap);

/** 关闭 ZIP 句柄（不关闭底层借用 fd）。传 NULL 安全。 */
void prf_rs_dngzip_close(PrfRsDngZip *zip);

/** 查询第 frame_idx 帧（自然排序）解压后字节数（含 512 MiB 上限检查）；线程安全。 */
int32_t prf_rs_dngzip_frame_size(const PrfRsDngZip *zip, size_t frame_idx,
                                 size_t *out_size,
                                 char *err_buf, size_t err_cap);

/** 线程安全按帧读取并解压（STORE / 纯 Rust DEFLATE + CRC-32 校验）进调用方复用缓冲。 */
int32_t prf_rs_dngzip_read_frame_into(const PrfRsDngZip *zip, size_t frame_idx,
                                      uint8_t *dst, size_t dst_cap,
                                      size_t *out_len,
                                      char *err_buf, size_t err_cap);

/** 查询内嵌 audio.wav 解压后字节数。 */
int32_t prf_rs_dngzip_audio_size(const PrfRsDngZip *zip, size_t *out_size,
                                 char *err_buf, size_t err_cap);

/** 线程安全读取并解压内嵌 audio.wav 到调用方缓冲。 */
int32_t prf_rs_dngzip_read_audio_into(const PrfRsDngZip *zip,
                                      uint8_t *dst, size_t dst_cap,
                                      size_t *out_len,
                                      char *err_buf, size_t err_cap);

// ===========================================================================
// 一级调色、复合 3D LUT 烘焙、标准 .cube 导出与 Studio RGBA16F 线性 RAW 解码
// ===========================================================================

enum PrfRsGradeInputSpace {
    PRF_RS_GRADE_SPACE_WORKING   = 0,  // 仅 Stage 2 Primary + Stage 3 LUT（RAW 导出，Stage 1 已在线性域执行）
    PRF_RS_GRADE_SPACE_SRGB      = 1,  // 普通 Rec.709/sRGB 视频（gamma 2.2 线性化 EV/WB + Primary + LUT）
    PRF_RS_GRADE_SPACE_APPLE_LOG = 2,  // Apple Log 空间（精确反 Apple Log EV/WB + Primary + LUT）
};

typedef struct PrfRsGrade {
    float exposure_ev;
    float temperature;
    float tint;
    float contrast;
    float pivot;
    float highlights;
    float shadows;
    float whites;
    float blacks;
    float saturation;
    float vibrance;
} PrfRsGrade;

/** 解析版本化调色串 ("v1,ev,temp,tint,contrast,pivot,hi,sh,wh,bl,sat,vib")。 */
int32_t prf_rs_grade_parse(const char *grade_spec,
                           PrfRsGrade *out_grade,
                           char *err_buf, size_t err_cap);

/** 为已创建的 RAW 会话附加或清空一级调色（Stage 1 乘入线性矩阵，Stage 2+3 自动烘焙为 65^3 复合 LUT）。 */
int32_t prf_rs_session_set_grade(PrfRsSession *sess,
                                 const char *grade_spec,
                                 char *err_buf, size_t err_cap);

/** 创建融合了一级调色 + 可选 .cube 基础 LUT 的普通视频 NEON YUV 处理会话。 */
PrfRsLut *prf_rs_lut_create_graded(const char *grade_spec,
                                   const char *base_lut_path,
                                   float lut_intensity,
                                   int32_t input_space,
                                   uint32_t threads,
                                   char *err_buf, size_t err_cap);

/** 将调色与可选基础 LUT 烘焙为标准 Adobe/DaVinci .cube 文件直写借用 out_fd（不关闭 fd）。 */
int32_t prf_rs_bake_cube_lut_to_fd(const char *grade_spec,
                                   const char *base_lut_path,
                                   float lut_intensity,
                                   int32_t input_space,
                                   uint32_t grid_size,
                                   const char *title,
                                   int32_t out_fd,
                                   char *err_buf, size_t err_cap);

/** 将调色与可选基础 LUT 烘焙为内存 UTF-8 .cube 缓冲；需用 prf_rs_free_bytes 释放。 */
int32_t prf_rs_bake_cube_lut_alloc(const char *grade_spec,
                                   const char *base_lut_path,
                                   float lut_intensity,
                                   int32_t input_space,
                                   uint32_t grid_size,
                                   const char *title,
                                   uint8_t **out_ptr, size_t *out_len,
                                   char *err_buf, size_t err_cap);

/** DNG 单帧 → 未裁剪线性 RGBA16F（8 字节/像素，保留高光余量），供 Studio GLES 3.0 实时调色使用。 */
int32_t prf_rs_decode_dng_rgba16f(PrfRsSession *sess,
                                  const uint8_t *dng_bytes, size_t dng_len,
                                  int32_t force_half_size,
                                  uint32_t max_w,
                                  uint8_t *dst_rgba16f, size_t dst_cap,
                                  PrfRsFrameMeta *out_meta,
                                  char *err_buf, size_t err_cap);

/** `.mcraw` 单帧 blob → 未裁剪线性 RGBA16F（8 字节/像素），供 Studio GLES 3.0 实时调色使用。 */
int32_t prf_rs_decode_mcraw_rgba16f(PrfRsSession *sess, const PrfRsMcraw *mc,
                                    const uint8_t *blob, size_t blob_len,
                                    int32_t force_half_size,
                                    uint32_t max_w,
                                    uint8_t *dst_rgba16f, size_t dst_cap,
                                    PrfRsFrameMeta *out_meta,
                                    char *err_buf, size_t err_cap);

#ifdef __cplusplus
}
#endif

#endif // PRORESFORGE_PRF_DNG_RS_H
