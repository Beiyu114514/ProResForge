# ProResForge 内部接口契约(唯一权威,所有代码以此为准)

目标:把 MotionCam 拍摄 raw 转出的 Apple ProRes(.mov / .mxf)转码为 H.264 / H.265 / VP9 / ProRes,
可嵌入 LUT(.cube / .3dl)烘焙进画面,支持批量队列、硬件编码优先、SAF 无拷贝 IO。

- 包名 / namespace / applicationId: `com.proresforge.app`
- 工程根目录: `ProResForge/`
- 最低 Android: 24 (API 24); target/compile: 35; Kotlin 2.0+; Compose BOM; AGP 8.7+
- native CMake target 名: `ffmpeg-transcode` → 产物 `libffmpeg-transcode.so`,
  Kotlin 侧 `System.loadLibrary("ffmpeg-transcode")`

## 1. 目录结构(各模块只写自己负责的部分)

```
ProResForge/
  settings.gradle.kts, build.gradle.kts, gradle.properties   [gradle 代理]
  gradle/libs.versions.toml, gradle/wrapper/*                [gradle 代理]
  app/build.gradle.kts, app/proguard-rules.pro               [gradle 代理]
  app/src/main/AndroidManifest.xml, app/src/main/res/**      [gradle 代理]
  app/src/main/cpp/**                                        [native 代理]
  scripts/build-ffmpeg-android.sh                            [native 代理]
  app/src/main/java/com/proresforge/app/**                   [kotlin 代理]
  spec/spec_keys.json                                        [spec 键单一清单,生成 strspec.h/SpecKeys.kt/§3 表]
  testdata/golden/color_vectors.json                         [跨语言色彩 golden 向量(pf_color_ref.h 生成)]
  docs/, sample-luts/, README.md                             [lead]
```

CPP 源文件共 11 个 `.cpp`: `native-lib.cpp`(JNI 入口)、`preview.cpp`+`preview.h`(抽帧预览)、
`hw_encoder.cpp`+`hw_encoder.h`+`hw_encoder_abi.h`(阶段 3
M3.3 `AMediaCodec` InputSurface 硬件编码器与 EGL 精确 PTS 桥,全量 `dlopen`,见 §11),
以及按职责拆分的转码管线（共享内部头 `transcode_internal.h`,主流程 `run_transcode` 在 `transcode.cpp`）:
`transcode.cpp`+`transcode.h`(主流程 / 取消状态 / 小工具 / DNG 并行定参)、
`transcode_io.cpp`(fd 与内存 AVIOContext)、`transcode_faststart.cpp`(MP4/MOV moov 前置)、
`transcode_encoder.cpp`(编码器家族 / fallback chain / 封装兼容)、
`transcode_filter.cpp`(filtergraph 描述串 + Hable/FilmFx 帧处理)、
`transcode_pipe.cpp`(视频解码→滤镜→编码→写盘)、`transcode_audio.cpp`(AAC / 多轨音频管线)、
`transcode_raw.cpp`(Rust 条带融合引擎 RAW / mcraw / ProRes / LUT 辅助);
另有 header-only 助手 `dngzip.h`(DNG 档位枚举 / `apple_log_lut16()` / Rust `prf_rs_dngzip_*` RAII 包装，
原 `dngzip.cpp` 与 LibRaw 已彻底迁入 Rust 静态库 `crates/prf-dng-engine`，见 §10/§12)、
`prf_dng_rs.h`(Rust 引擎 C ABI)、`dngframeq.h`(§10.7 预读帧队列)、`strspec.h`(spec k=v 解析)、
`pf_tuning.h` / `pf_filtergraph.h` / `pf_encpump.h`(阶段 2 调参/滤镜/泵控)、
`gpu_caps.h` / `gpu_pipeline.h` / `hw_mux_bridge.h` / `pf_color_ref.h`(阶段 3 M3.1–M3.4
能力探测、零拷贝策略/复用桥与色彩参考实现)。
CMakeLists.txt `NATIVE_SOURCES` 必须与上述 11 个 `.cpp` 一致(不静态链接 API 26+ 图形/媒体库)。

## 2. JNI 契约(签名逐字一致,改一处两边同步)

Kotlin 侧 `com.proresforge.app.engine.FFmpeg`(object,单例):

```kotlin
package com.proresforge.app.engine

object FFmpeg {
    init { System.loadLibrary("ffmpeg-transcode") }

    interface Progress {
        /** pct: 0..100 进度; -1 表示该 stage 无百分比。stage 见 STAGES。 */
        fun onProgress(pct: Int, stage: String, frame: Long, totalFrames: Long)
    }
    /** @return 0 成功; 1 用户取消; 2 输出格式/编码器不支持; 3 输入文件损坏或无法解码; <0 = ffmpeg 错误码的相反数(AVERROR 取正) */
    external fun nativeRun(fd: Int, length: Long, outFd: Int, spec: String, progress: Progress): Int
    external fun nativeCancel(): Int
    /** 返回 "k=v;k=v" 点分串,失败返回空串。key 见 §4 */
    external fun nativeInfo(fd: Int, length: Long): String
    /** 抽 atUs 处一帧(seek 后取最近关键帧之后解码到 atUs),返回 JPEG 字节;失败返回 null。
     *  dngQuality/dngColor/dngMap 是 DNG 序列 zip 的解码档位(与 spec 的 dngq/dngcolor/dngmap
     *  同序),预览必须与转码同参数,否则预览画面和成品不一致;普通容器忽略。 */
    external fun nativePreview(
        fd: Int, length: Long, atUs: Long,
        lutPath: String?, lutIntensity: Double,
        graded: Boolean, maxW: Int,
        dngQuality: Int, dngColor: Int, dngMap: Int
    ): ByteArray?
    /** 把 AppLog 的日志文件绝对路径交给 native:FFmpeg av_log 从此与 Kotlin 共写该文件(O_APPEND)。 */
    external fun initNativeLogging(logFilePath: String)
    /** 只清「待生效」的取消标记。上一个任务在 nativeRun 之前就被取消时,取消位会残留,
     *  不清掉会让下一个任务开局即取消;转码运行中调它无效(那时取消的是当前任务)。 */
    external fun clearPendingCancel()
    /** 打开常驻 Studio 解码会话(.mcraw / DNG ZIP / ProRes 等),返回非 0 会话句柄(接管 fd)。 */
    external fun nativeOpenStudioSession(
        fd: Int, length: Long,
        dngQ: Int, dngColor: Int, dngMap: Int, lensShading: Boolean
    ): Long
    /** 从 Studio 会话读取一帧至调用方 direct ByteBuffer(RGBA16F, 8B/px),outMeta[4]=(w,h,isRawLinear,rotDeg)。 */
    external fun nativeReadStudioFrame(
        session: Long, atUs: Long, maxW: Int, fastPreview: Boolean,
        outRgba16f: java.nio.ByteBuffer, outMeta: IntArray
    ): Int
    /** 关闭 Studio 会话并释放底层句柄与 fd。 */
    external fun nativeCloseStudioSession(session: Long)
    /** 将一级调色 + 可选基础 .cube LUT 烘焙为标准 Adobe/DaVinci .cube 文件直写 outFd(接管 fd)。 */
    external fun nativeBakeCubeLut(
        grade: String, baseLutPath: String?, lutInt: Double,
        inputSpace: Int, gridSize: Int, title: String, outFd: Int
    ): Int
}
```

C 侧符号(注意 object 的方法仍是实例方法,JNI 第二参数是 jobject):

```
Java_com_proresforge_app_engine_FFmpeg_nativeRun(JNIEnv*, jobject, jint fd, jlong length, jint outFd, jstring spec, jobject progress)
Java_com_proresforge_app_engine_FFmpeg_nativeCancel(JNIEnv*, jobject)
Java_com_proresforge_app_engine_FFmpeg_nativeInfo(JNIEnv*, jobject, jint fd, jlong length)
Java_com_proresforge_app_engine_FFmpeg_nativePreview(JNIEnv*, jobject, jint fd, jlong length, jlong atUs, jstring lutPath, jdouble lutIntensity, jboolean graded, jint maxW, jint dngQuality, jint dngColor, jint dngMap)
Java_com_proresforge_app_engine_FFmpeg_initNativeLogging(JNIEnv*, jobject, jstring logFilePath)
Java_com_proresforge_app_engine_FFmpeg_clearPendingCancel(JNIEnv*, jobject)
Java_com_proresforge_app_engine_FFmpeg_nativeOpenStudioSession(JNIEnv*, jobject, jint fd, jlong length, jint dngQ, jint dngColor, jint dngMap, jboolean lensShading)
Java_com_proresforge_app_engine_FFmpeg_nativeReadStudioFrame(JNIEnv*, jobject, jlong session, jlong atUs, jint maxW, jboolean fastPreview, jobject outRgba16f, jintArray outMeta)
Java_com_proresforge_app_engine_FFmpeg_nativeCloseStudioSession(JNIEnv*, jobject, jlong session)
Java_com_proresforge_app_engine_FFmpeg_nativeBakeCubeLut(JNIEnv*, jobject, jstring grade, jstring baseLutPath, jdouble lutInt, jint inputSpace, jint gridSize, jstring title, jint outFd)
```

### fd 语义(重要)
- fd 均为 Kotlin `contentResolver.openFileDescriptor(uri, mode)!!.detachFd()` 得到,native 拥有,
  native 内部用 `pread(fd,buf,n,off)` 读、`pwrite(fd,buf,n,off)` 写,自己维护偏移,用完 close(fd)。
- 输入输出都要自定义 `AVIOContext`(avio_alloc_context),read/seek/write/seek 都要实现;
  seek 必须支持 AVSEEK_SIZE(输入返回 length 参数,输出返回已写字节数)。
- 输入 avformat_open_input 的 url 传空串 `""`,并设 `ctx->pb`;探测容器后再打开。
- LUT 不传 fd:Kotlin 把选中的 LUT 文件暂存到 `cacheDir/luts/<sha256(uri)>.<cube|3dl>` 后传绝对路径,
  由 FFmpeg lut3d filter 的 `file=` 选项读取(依赖 `--enable-protocol=file`)。

## 3. spec 字符串(UTF-8,`\n` 分行,每行 `k=v`,值内不得出现 `\n`)

<!-- >>> BEGIN GENERATED: spec keys table (spec/spec_keys.json, spec 协议版本 1) -->
| key | 类型 | 说明 |
|---|---|---|
| `specver` | int | spec 协议版本,当前恒为 `1`;缺省视为 `1`(向后兼容),其他值或非法值整份 spec 拒绝(`Spec::parse` 返回 false,转码返回 2) |
| `vcodec` | str | 首选编码器名,见 §3.2 fallback 链 |
| `pixfmt` | str | 输出像素格式:`yuv420p` / `yuv420p10le` / `yuv422p10le` |
| `w` | int | 输出宽度,0 = 保持源宽高(仍按 rotate/显示矩阵修正方向) |
| `h` | int | 输出高度,0 = 保持源宽高(同上) |
| `fpsnum` | int | 输出帧率分子;与 `fpsden` 同为 0 表示源帧率,否则用 `fps` filter 固定 |
| `fpsden` | int | 输出帧率分母 |
| `rc` | str | `crf`(质量优先) / `bitrate`(目标码率) / `q`(VP9 CQ) |
| `crf` | int | rc=crf 时使用 |
| `bitrate` | long | rc=bitrate 时(bps) |
| `gop` | int | 关键帧间隔秒,0 = 编码器默认(换算成帧数给编码器) |
| `profile` | str | 可空,如 `high` `main` `main10` |
| `lut` | str | LUT 绝对路径(cacheDir),空 = 不应用 LUT |
| `lutint` | double | 0.0~1.0,<1 时用 split+blend 与原帧混合;仅在 `lut` 行存在时写(无 LUT 时 `lut`/`lutint` 两行都省略,B11) |
| `scale` | str | `lanczos`(默认) / `bicubic` / `fast_bilinear` |
| `rotate` | str | `auto`(按显示矩阵,ProRes 常见) / `0` / `90` / `180` / `270` |
| `cspace` | str | 可空输出色彩空间标签(如 `bt709`,记入流 metadata,不转换) |
| `cprim` | str | 可空输出色彩原色标签(记入流 metadata,不转换) |
| `ctrc` | str | 可空输出传递特性标签(记入流 metadata,不转换) |
| `audio` | str | `copy`(容器兼容则直接拷贝,必要时 bsf;MP4/MOV 不兼容时降级 AAC;WebM 不兼容且非 Opus/Vorbis 时显式失败) / `aac`(重采样 48k stereo,仅 MP4/MOV) / `drop` |
| `faststart` | int | 0/1,MP4/MOV 结束时二次扫描把 moov 前置 |
| `title` | str | 可空元数据 |
| `src` | str | `dngzip` / `mcraw` / `mcraw_noshade`(默认空=普通容器输入)。MotionCam RAW 序列源,由内置 Rust 条带融合引擎解码(见 §10/§12) |
| `dngq` | int | RAW 序列源有效: Rust 解马赛克画质档 `0`(快速,2×2 半尺寸) / `1`(均衡,5×5 Malvar-He-Cutler 全尺寸) / `2`(精细,5×5 方向自适应 Hamilton-Adams + 色差插值全尺寸)。默认 1 |
| `dngcolor` | str | RAW 序列源有效: `camera`(相机/机身 WB,默认) / `auto`(灰世界自动 WB) / `d65`(固定日光,增益全 1) |
| `dngmap` | str | RAW 序列源有效: `none`(线性,sRGB 输出,默认) / `applelog`(Rec.2020 线性 + Apple Log OETF) |
| `dngthreads` | int | RAW 序列源有效: 并行解码线程数,`0`(默认)= 按内存与核数自动推算,见 §10.7/§12 |
| `dngdepth` | int | RAW 序列源有效: 预取深度(已解码帧在队列里排队的上限),`0`(默认)= 2 |
| `trim` | str | Studio 裁剪区间:`startUs,endUs`(`endUs=0` 表示到片尾;RAW 直接切片帧区间) |
| `crop` | str | Studio 构图裁切:`x,y,w,h`(归一化 `0..1`,旋转后显示坐标系,导出自动偶数对齐) |
| `xform` | str | Studio 几何变换:`extraRotateDeg,flipH,flipV,straightenDeg`(旋转 0/90/180/270,拉直 -45..+45) |
| `speed` | str | Studio 变速:`factor,retime\|conform`(`0.25..4.0`;`conform` 保留全部 RAW 帧改写输出帧率) |
| `grade` | str | Studio 调色配方:`v1,ev,temp,tint,contrast,pivot,highlights,shadows,whites,blacks,sat,vib` 或向后兼容 `v2,<11项>,lift(4),gamma(4),gain(4)[;L=x:y,...][;R=...][;G=...][;B=...]`(三向色轮与单调三次 Hermite 曲线;RAW 线性前置 EV/WB,其余烘焙入复合 65³ LUT) |
| `again` | str | Studio 音频微调:`gainDb,fadeInMs,fadeOutMs`(`-24..+12 dB`,启用时自动由 copy 切至 AAC) |
| `tonemap` | str | HDR→SDR Hable 色调映射:`hable`(仅对 PQ/HLG 源生效,输出标记为 BT.709 SDR) |
| `fx` | str | FilmFx 质感后处理:`vignette,grain,sharpen`(`vignette ∈ [-1,1]`,`grain/sharpen ∈ [0,1]`) |
| `amap` | str | 多音轨映射:逗号分隔的输入音轨流索引(如 `1,2`,最多 16 轨);缺省保留最佳单轨 |
<!-- <<< END GENERATED: spec keys table -->

**协议版本(`specver`)**：Kotlin `SpecBuilder` 在 spec 首行写 `specver=1`；native `Spec::parse` 对缺省/空值按 `1` 兼容处理，对非法或非当前版本的值返回 false，`run_transcode` 以返回码 `2`（不支持的参数/格式）拒绝，绝不按当前语义静默执行未知版本。升级协议时同步修改 `spec/spec_keys.json` 的 `spec_version` 与 `SpecKeys::kProtocolVersion`（生成物自动更新）。

**单一清单生成**：上表、`app/src/main/cpp/strspec.h` 的 `SpecKeys` 结构体/`kAll` 定义、Kotlin `engine/SpecKeys.kt` 均由 `python3 scripts/gen-spec-keys.py` 从 `spec/spec_keys.json` 生成；`--check` 模式在 CI 与 `scripts/check-contracts.sh` 中防止生成物过期。改键名/增删键时只改清单并重跑生成脚本。

### 3.2 编码器 fallback 链(C 端按序尝试 avcodec_find_encoder_by_name,全失败返回 2)
- H.264: `h264_mediacodec` → `libx264`
- H.265: `hevc_mediacodec` → `libx265`
- VP9:  `libvpx-vp9`(无回退,必须编进 FFmpeg)
- ProRes: `prores_ks`(必须编进)

码率控制映射:
- libx264: `preset=medium`, rc=crf → `crf=<n>`; rc=bitrate → `bitrate=<bps>`+`nal-hrd=cbr` 可选;
  容器要求 even 尺寸。
- libx265: `crf=<n>` / `bitrate=<bps>`;pixfmt yuv420p10le 时 profile main10。
- libvpx-vp9: rc=q → `cq-level=<n>`, `cpu-used=4`, `row-mt=1`, `deadline=good`;rc=bitrate → `b=<bps>`。
- prores_ks: 用具名 profile —— `hq`(422 HQ,默认)/`standard`(422)/`lt`(422)/`proxy`(422) /
  `4444`(yuv444p10le)。真实枚举 `PROXY=0, LT=1, STANDARD=2, HQ=3, 4444=4`,
  **不要用数字**(早期契约写的 `profile=2=HQ` 与真实枚举错位一位,2 是 standard)。
  码率无意义可忽略。
- h264_mediacodec/hevc_mediacodec: rc=bitrate → `bitrate=<bps>`;rc=crf/q → 按
  `估算bps = crf→画面复杂度`(简单做法: 用源码率×(crf映射系数:crf18=0.35, crf23=0.18, crf28=0.10,
  线性插值) 给 bitrate;`bitrate_mode=vbr`(**下划线**,n6.1 选项名);`gop_size=fps*(gop/fps)`(取整到帧);
  `time_base=1/fps`;`max_b_frames=0`;只支持 8bit 4:2:0(10bit 请求会被编码器协商降级)。
  码率兜底:源码率<=0 时按 `w*h*fps*0.5` 估算,clamp [200kbps,80Mbps](实现取值)。
  不需要设置 profile(由像素格式决定)。

## 4. nativeInfo 返回 key(用于 UI 信息卡与 HDR 提示)
`codec`(如 prores) `codec_tag` `profile` `w` `h` `pixfmt`(如 yuv422p10le) `fpsnum` `fpsden`
`duration_us`(-1 未知) `bitrate` `nb_frames`(-1) `rotation`(0/90/180/270)
`container`(mov/mp4/mkv...) `audio_codec`(空=无) `audio_ch` `audio_rate`
`cspace` `cprim` `ctrc`(smpte2084/bic 空间时 UI 告警建议先加 tonemap LUT)
`frames`(-1 未知;DNG zip = ZIP 内 frame-NNNNN.dng 帧数,容器输入 = nb_frames)

### 4.1 DNG zip(MotionCam)识别
`nativeInfo` 读输入前 8 字节,是 ZIP 魔数 `PK\x03\x04` 时走纯 Rust ZIP64 分支(`prf_rs_dngzip_*`):
按中央目录数 `frame[_-]?\d+\.dng`(无命中则回退所有 `.dng`)条目,首帧走 Rust `prf_rs_probe_dng_header`
零像素解压轻量校验 TIFF/IFD(支持 Bayer CFA 与 LinearRaw)与条带/瓦片字节边界,返回原始有效尺寸 w/h
(`codec=dng`, `pixfmt=rgb48le`, `container=zip`, `fpsnum=fpsden=0`, `duration_us=0`,
`nb_frames=frames=<帧数>`)。不是 DNG zip(无匹配条目/前 8 帧均损坏或不支持)→ 返回空串,
Kotlin 侧沿用"不可解析"终态。

## 5. STAGES(Progress.stage 取值)
`init`(打开输入/构建 filter)→ `decode`(音视频解码与重编码主循环)→ `audio`(音频阶段)
`finalize`(faststart/写尾)→ `done` / `error`。UI 直接展示 stage 文字映射(中文由 Kotlin 负责)。

## 6. FFmpeg 编译要求(native 代理负责,scripts/build-ffmpeg-android.sh)
- FFmpeg 6.1 LTS;**pin 到发布 tag `n6.1.6`**(libavcodec 60.31.102;S-1 整改:
  已按现存产物版本头与上游发布信息核对),不再跟分支 tip;
  x264 `stable`@`b35605ac`(X264_BUILD 165)、x265 `4.2`(X265_BUILD 216)、
  libvpx `v1.17.0` 同理(早期 `LibRaw-cmake` 已随 §12 Rust 引擎退役移除)
  (commit 以脚本头部的 pin 表为准,clone 后由 `verify_pin()` 复核,不符即终止),
  构建产物与 pin 的对应关系写入 `prebuilt/BUILDINFO`
- abi: `arm64-v8a`(必须)、`armeabi-v7a`(必须),脚本支持 `x86_64` 可选
- configure 必须包含: `--enable-gpl --enable-version3 --enable-libx264 --enable-libx265
  --enable-libvpx --enable-mediacodec --enable-swscale --enable-avfilter --disable-network
  `__`(*n6.1 的 `--enable-network=no` 不生效,configure 只 warn;正确写法是 `--disable-network`)*
- 解码: prores, pcm_s16le, aac, opus, vorbis, flac(尽量)
- 编码: libx264, libx265, libvpx-vp9, prores_ks, aac, mjpeg
- 过滤器: scale, format, setsar, setpts, fps, transpose, lut3d, lut1d, split, blend, buffersink,
  aresample, aformat(全部 default-on 的已含,显式确认)
- 协议: file(LUT 读取)
- ABI 输出到 `app/src/main/cpp/prebuilt/<abi>/{include,lib}`,.so 与 CMake IMPORTED 对应
- **APK 打包**:AGP 的 jniLibs 约定是 `<srcDir>/<abi>/*.so`,不接受 `<abi>/lib/` 嵌套。
  `app/build.gradle.kts` 已注册 `Sync` 任务 `syncFfmpegJniLibs`(展平 `prebuilt/<abi>/lib/*.so`
  → `build/generated/ffmpegJniLibs/<abi>/`)并注册为 `sourceSets.main.jniLibs.srcDir`;
  `cpp/CMakeLists.txt:98-103` 明写「不再做任何 `file(COPY())`」:AGP 只打包链接图内的
   SHARED IMPORTED 目标,兜底复制早已移除,不要再加回来(曾经的重复兜底会双份 .so 入库)。
  源码树默认放仓库外(`~/.prf-ffmpeg-build`,`PRF_BUILD_DIR` 可覆盖);`prebuilt/` 不上 git。
- x264/x265/vpx 用 NDK toolchain 交叉编译;Android API level 24;`-fPIC -O3 -fno-strict-aliasing`
- 脚本要幂等(存在则跳过下载/编译),输出 7 个库:`libavformat/libavcodec/libavfilter/libavutil/libswscale/libswresample/libpostproc`
  (`libavfilter.so` 的 DT_NEEDED 依赖 `libpostproc.so`,必须进链接图/APK,见 CMakeLists.txt:46-52)
- **Rust 条带融合引擎(必需,`libprf_dng_engine.a`,已全面取代 LibRaw)**:
  由 `scripts/build-rust-android.sh` 从 `crates/prf-dng-engine` 交叉编译并装到
  `app/src/main/cpp/prebuilt/<abi>/lib/libprf_dng_engine.a`,承担全部 DNG 序列 ZIP64 容器
  解析(含纯 Rust RFC 1951 DEFLATE 与 IEEE CRC-32)、MotionCam `.mcraw` 容器直读、Bayer CFA
  与 LinearRaw DNG 解码、Apple Log OETF、`.cube` 3D LUT(RAW 与普通视频)、以及 Apple ProRes
  422/4444 编码。`LibRaw` 与 `dngzip.cpp` 已从构建链与 APK 彻底移除。
- 脚本头部注释写清依赖(NDK、yasm/nasm for x264 arm 不需要;autoconf/pkg-config+python)

## 7. native 内部实现要点
- 解码器线程: `avctx->thread_count = 4; thread_type = FF_THREAD_FRAME|FF_THREAD_SLICE`(prores 安全)
- filter graph 自绘: buffer → (autorotate transpose) → scale(w,h,lanczos) → setsar=1 →
  format(pixfmt) → [lut3d (intensity<1 时 split+blend)] → fps(if fixed) → buffersink
- mediacodec 编码前需把 frame `pts` 改成编码器 time_base,并使用 `AV_PIX_FMT_MEDIACODEC` 无关:
  libavcodec 的 mediacodec 封装自动处理(直接 send_frame 即可,不需要 av_hwframe)
- audio copy: `avformat` 直通 packets;MP4/MOV 容器不兼容时降级 aac(aac_adtstoasc 等 bsf 处理);
  WebM 仅接受 Opus/Vorbis,遇到非兼容音轨或显式 `audio=aac` 时直接返回 `RC_UNSUPPORTED(2)` 并打错误日志,不静默丢弃音轨
- faststart: MP4/MOV 在写完后重新打开输出,把 moov box 前移(可用 ffmpeg 的 `avformat` 二次读写)
- 取消: 全局 `std::atomic<bool> g_cancel`,读 packet/写 frame 每个循环检查,取消时正常收尾并
  删除输出文件(C 端 unlink 输出路径需要 Kotlin 传的 outFd 不可 unlink → 由 Kotlin 侧负责删残file)
- 进度: 解码端用 `frame->pts` 换算 `av_rescale_q` 到 AV_TIME_BASE,与 duration 比较;
  音频 stage 单独报

## 8. Kotlin 层契约(kotlin 代理负责)

### 8.1 data/model.kt(单一数据类定义处,全 App 引用)
```kotlin
enum class OutFormat(val labelRes: Int, val ext: String, val mime: String) {
    H264(R.string.fmt_h264, "mp4", "video/mp4"),
    H265(R.string.fmt_h265, "mp4", "video/mp4"),
    VP9 (R.string.fmt_vp9,  "webm","video/webm"),
    PRORES(R.string.fmt_prores,"mov","video/quicktime")
}
data class FormatSpec(
    val format: OutFormat, val vcodec: String, val pixFmt: String,
    val supports10Bit: Boolean, val audioModes: List<AudioMode>,
    val crfHigh: Int, val crfMedium: Int, val crfLow: Int,   // H264/H265 三档 CRF(HIGH 画质最好=数值最小)
    val vp9CqHigh: Int, val vp9CqMedium: Int, val vp9CqLow: Int  // VP9 三档 CQ(B1/B2:不再是 crfQuality/vp9Cq 单字段)
)
enum class AudioMode { COPY, AAC, DROP }
enum class ScaleMode(val labelRes: Int, val shortEdge: Int) { ORIG(R.string.scale_orig,0), P1080(R.string.scale_1080,1080), P720(R.string.scale_720,720), P50(R.string.scale_50,-1), P25(R.string.scale_25,-2) }
enum class FpsMode(val labelRes: Int, val fps: Int) { ORIG(R.string.fps_orig,0), F60(R.string.fps_60,60), F30(R.string.fps_30,30), F24(R.string.fps_24,24), F25(R.string.fps_25,25), F48(R.string.fps_48,48), F50(R.string.fps_50,50) }
enum class QualityTier { HIGH, MEDIUM, LOW }
data class JobSpec(
    val inputUri: Uri, val inputName: String,
    val outputUri: Uri, val outputName: String,      // outputUri 必须已创建好(SAF CreateDocument)后传入
    val format: OutFormat, val tier: QualityTier,
    val scale: ScaleMode, val fps: FpsMode,
    val lutPath: String?, val lutName: String?, val lutIntensity: Float,
    val audio: AudioMode, val tenBit: Boolean, val faststart: Boolean,
    // B3:下面三个字段仅 DNG 序列 zip 消费(普通容器忽略);有默认值
    val dngQuality: DngQuality = DngQuality.BALANCED,
    val dngColor: DngColorMode = DngColorMode.CAMERA,
    val dngMap: DngMap = DngMap.NONE
)
enum class JobState { QUEUED, RUNNING, DONE, FAILED, CANCELLED }
data class JobRecord(
    val id: String, val spec: JobSpec, val state: JobState,
    val pct: Int, val stage: String, val frame: Long, val totalFrames: Long,
    val error: String?, val startedAt: Long, val endedAt: Long,
    val outSize: Long, val inSize: Long, val durationMs: Long
)
// B4:MediaFacts 字段表(nativeInfo 的 "k=v;k=v" 解析结果,contract §4):
//   codec: String            容器内首选视频流编码名(空 = 探测失败)
//   width/height: Int        显示宽高(>0,否则视为探测失败)
//   fpsNum/fpsDen: Int       容器帧率(未知为 0)
//   durationUs: Long         时长微秒(未知 -1)
//   bitrate: Long            码率 bps(未知 0)
//   nbFrames: Long           容器帧数(未知 -1;zip 场景与 frames 同值)
//   rotation: Int            容器/矩阵旋转角 0/90/180/270
//   container: String        容器格式名(如 mov,mp4;zip 为 "zip")
//   pixFmt: String           像素格式名
//   audioCodec: String?      音频编码(null = 无音轨)
//   audioChannels: Int       声道数(无音轨 0)
//   audioRate: Int           音频采样率(无音轨 0)
//   cspace/cprim/ctrc: String? 色彩标签(null = 容器未标)
//   isHdr: Boolean           cspace/cprim/ctrc 任一为 smpte2084/arib-std-b67
//   frames: Long = -1L       DNG zip 总帧数(nativeInfo "frames" 键;普通容器 -1)
//   isDngZip: Boolean(计算属性)codec=="dng" 或 container=="zip"
data class MediaFacts(/* 字段见上表;由 data/MediaProbe.parseInfo 从 nativeInfo 串解析 */)
```

### 8.2 其它 Kotlin 模块与硬性要求
- `engine/FFmpeg.kt`: §2 契约,`nativeRun` 须把 JobSpec 序列化成 spec 字符串(strspec.h 同款 k=v,\n 分隔)。
  bitrate 换算: H.264/H.265 rc=bitrate,bitrate = tier 对应 `Mbps * 1080p 折算 * 像素比 * fps比`;
  公式:`bps = baseMbps * (w*h)/(1920*1080) * (fps/30)`;CRF 档见 FormatSpec。
     ProRes 母版档: w/h 保持,crf 忽略(prores_ks 无crf),profile 按名取 `hq`/`4444`
   (真实枚举 PROXY=0,LT=1,STANDARD=2,HQ=3,4444=4,别用数字),lutint 照常。
- `engine/JobBus.kt`: object,`StateFlow<Map<String, JobRecord>>` +
  `fun enqueue(list: List<JobSpec>): List<String>`(返回生成的任务 id,供启动服务
  失败时回滚)+ `fun removeQueued(ids)`(仅移除仍 QUEUED 的记录,K-04 回滚用)+
  `fun cancel(id)` / 前台通知取消当前任务(广播 → Service → `JobBus.cancel(JobBus.currentId.value)`),
  队列串行执行由 Service 驱动;队列仅存内存(进程死后不恢复)。
  `data/JobStore.kt` 用 `JobStore.get(context)` 取进程内单例(多实例会互相覆盖同一 json)。
- `engine/TranscodeService.kt`: 前台服务,`foregroundServiceType="mediaProcessing"`,
  循环消费 JobBus 队列,每 job 调 `FFmpeg.nativeRun`(fd 用 detachFd);
  进度回调 → 更新 JobBus + 通知(节流 1s / 1%);`nativeCancel()` 由 cancel 触发,
  服务 `onDestroy()` 时也会触发(阻塞 JNI 不会被协程取消中断);
  失败/成功后写 JobStore 历史并删除残file `DocumentFile.fromSingleUri` canDelete。
- `data/SettingsStore.kt`: SharedPreferences 保存最近 format/tier/lut(audio/tenBit/faststart/
  dng 三项同);强度 lutIntensity 由 HomeViewModel 的 setter 即时落盘(B14:
  LutManager 只写 uri+名称,**不**写强度,见下条)。
- `data/LutFile.kt`: 只接受 `.cube/.3dl`(实现;_doc 曾提 .dat,已不作为目标);
  解析头部(TITLE / LUT_3D_SIZE / LUT_1D_SIZE / SIZE,数据行兜底)校验;`suspend fun stage(uri): StagedLut`
  写入 `context.cacheDir/luts/<sha256-of-uri>.<ext>`(tmp 带 nanoTime 后缀,避免并发互踩);
  LUT 上限 16MB;stage 成功时记录最近使用(uri + 名称,**刻意不含强度**,B14:
  强度滑条由 SettingsStore.lutIntensity 单独负责)到 SettingsStore。
- `data/JobStore.kt`: kotlinx.serialization,`filesDir/jobs.json`,最多留 200 条,提供
  `Flow<List<HistoryItem>>`;字段: id/时间戳/输入名/输出名/format/state/err/lutName/intensity/输入输出大小/耗时。
  坏档不清空(S-3):解析失败备份成 jobs.json.corrupt-<时间戳> 并打日志后从空历史开始。
- `data/OutputDir.kt`: SAF `OpenDocumentTree`(初始指向真实存在的 `primary:Movies/ProResForge`,
  若 MediaStore 查不到则交给系统选择器),持久化权限;`suspend fun outputUriFor(name): OutputDoc?`(B8:
  是 suspend;`OutputDoc(uri, name)` 里 name 取 provider 侧实际采用名,个别 provider 会自行去重);
  批量用 `suspend fun outputDocsFor(names): List<OutputDoc?>`(目录枚举一次,失败项为 null,
  调用方回滚用 `suspend fun deleteCreated(docs)`,L-新B);输出命名 `原名`(去掉旧扩展名,
  截到 60 字符)+ format 扩展名,重名在同一次批量入队内也追加 ` (2)`…`(99)`,之后退化为时间戳。
- UI(Compose Material3,默认中文,英文见 `values-en/`): MainActivity → AppNav(底部 3 tab: 转码/任务/历史) →
  HomeScreen(多选文件 + 信息卡 + 格式 + 质量 + 缩放帧率 + LUT(含前后对比缩略图,调用 nativePreview)+ 音频 + 输出目录 + 开始按钮)
  / JobsScreen / HistoryScreen(打开、分享、重试)。`ui/HomeViewModel.kt`: activity scope,
  `StateFlow<HomeUiState>`,文件选择、facts 解析(nativeInfo)、LUT 暂存、开始(预检 → enqueue)。
  入队 guard 用 `AtomicBoolean`(判定+置位原子,防重复入队);入队前有 preflight(输出目录未授权 /
  探测失败的文件直接挡住)。
  权限: POST_NOTIFICATIONS(33+)运行时请求(进程内只问一次)。

### 8.3 Manifest / res 归属(gradle 代理,契约在此固化)
- 权限: `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_MEDIA_PROCESSING`, `POST_NOTIFICATIONS`, `WAKE_LOCK`
- `<service android:name=".engine.TranscodeService" android:exported="false"
    android:foregroundServiceType="mediaProcessing" />`
- MainActivity `android:exported="true"` + LAUNCHER intent-filter;theme `@style/Theme.ProResForge`
- strings 默认中文(`values/strings.xml`),附 `values-en/strings.xml` 英文
- 主题 `Theme.ProResForge` parent `Theme.Material3.DayNight.NoActionBar`;自适应图标
  `mipmap-anydpi-v26/ic_launcher.xml` + `drawable/ic_launcher_foreground.xml`(矢量胶片图案)

## 9. 交付验收标准(lead 逐项核对)
1. `native-lib.cpp` 中 10 个 JNI 函数名/参数与 §2 一字不差:
   `nativeRun` / `nativeCancel` / `nativeInfo` / `nativePreview` / `initNativeLogging` /
   `clearPendingCancel` / `nativeOpenStudioSession` / `nativeReadStudioFrame` /
   `nativeCloseStudioSession` / `nativeBakeCubeLut`(`scripts/check-contracts.sh` 每次自动核对)
2. `app/src/main/java/com/proresforge/app/engine/FFmpeg.kt` 的 external 声明与 §2 一致
3. CMake 引用的源文件集合 == 上述 11 个 `.cpp`(`native-lib.cpp` `preview.cpp` `hw_encoder.cpp` `transcode.cpp` 及 `transcode_*.cpp` 拆分单元),链接 prebuilt 同名 abi(7 个 FFmpeg `.so` + `libprf_dng_engine.a`,且不静态链接 `mediandk`/`vulkan`/`EGL`)
4. Manifest service 全限定名 `.engine.TranscodeService` 与 Kotlin 类路径一致
5. app/build.gradle.kts 的 externalNativeBuild 指向 `src/main/cpp/CMakeLists.txt`
6. Kotlin 编译单元不引用不存在的类(所有跨文件引用以 §8 为准)

## 10. DNG 序列 zip(MotionCam)专项契约

> **架构演进说明(§12 取代历史 LibRaw/`dngzip.cpp` 实现)**:本节原记录初代「`dngzip.cpp` +
> zlib + LibRaw 0.21 → `AVFilterGraph` → `prores_ks`」的设计与实测归档。当前代码已将
> ZIP64/DEFLATE 容器读取、Bayer CFA & LinearRaw 解码、Apple Log OETF、`.cube` 3D LUT 与
> ProRes 422/4444 编码**全面迁入内置 Rust 静态库 `crates/prf-dng-engine`(见 §12)**,
> `LibRaw` 与 `dngzip.cpp` 已彻底移除。以下 §10.1–§10.7 中的 LibRaw / `dngzip.cpp` 细节保留为
> 历史架构与基准证据;当前有效行为(如条目匹配规则、Apple Log OETF 常数与锚点、并发队列与
> `faststart` 契约)请以 §12 及代码实现为准。

输入是 MotionCam 拍完导出的 `.zip`(以及现已原生支持的 `.mcraw`,见 §12.4): 里面有 ~900 个
`frame-00001.dng`(零填充 5 位),单帧 4K/4444XQ 无压缩 DNG ~10MB+ 量级。整条链不落临时文件、
不解压到 cacheDir,全程内存(早期为 SAF fd → `dngzip.cpp` + zlib → LibRaw → filtergraph →
`prores_ks`;现行见 §12 纯 Rust 条带融合引擎)。设计取舍(已否决路线的完整分析曾记录于过程文档,
其结论浓缩如下):
- **否决「FFmpeg 自带 demuxer」**(§10.1):无 demosaic/WB/色彩矩阵,输出必然偏色;
- **否决「升 FFmpeg 7.1 用 libraw demuxer」**:破坏 §6 的 6.1 pin,配套(--enable-mediacodec
  等)全得重验,收益只是少写 ~600 行 glue,zip 容器仍要自己解;
- **否决「解 zip 到 cacheDir 再交 image2」**:多占一倍磁盘(4K chunk 可达 10GB)、多一次
  全量 IO,违背 SAF 零拷贝 fd 的立意;
- **风险预案**:若 MotionCam 新格式 `.mcraw` 成为主要输入,届时再把 dngzip 抽象成
  内部 FrameSource 接口(open / next_frame / close)接入,transcode.cpp 主流程不动。

### 10.1 为什么不用 FFmpeg 自带 demuxer
- FFmpeg 6.1 的 `tiff.c` 对 DNG 只能给 CFA Bayer 帧(`AV_PIX_FMT_BAYER_*16`),没有解马赛克、
  没有相机 WB、没有色彩矩阵、不跑 DNG opcodes;DNG tiled 路径直接 `AVERROR_PATCHWELCOME`。
- FFmpeg 7.1 才有 `libraw` demuxer,但会违反 §6 的 6.1 锁定 → 自己链 LibRaw 0.21.x(§6)。

### 10.2 `dngzip.h` / `dngzip.cpp`（历史归档；现已由 §12.2 纯 Rust `dngzip.rs` + header-only `dngzip.h` 取代）
```cpp
namespace proresforge {
struct DngZipEntry { std::string name; uint16_t method; uint64_t csize, usize, lho; };
class DngZip {
public:
    static bool is_zip(const uint8_t *head, size_t n);   // 头 4 字节 PK\x03\x04
    int  open(int fd, int64_t len, std::string &err);    // 解析中央目录,按帧序号自然排序
    size_t frame_count() const;                          // ^frame[_-]?\d+\.dng$ 或回退的全部 .dng
    const DngZipEntry &entry(size_t i) const;            // 已按自然序排好(不是字典序、不是 lho 序)
    int  read_frame(size_t i, std::vector<uint8_t> &out, std::string &err); // 单帧解压到内存
    bool has_audio() const;                              // basename=audio.wav 时为真
    const DngZipEntry &audio_entry() const;
    int  read_audio(std::vector<uint8_t> &out, std::string &err); // audio.wav 解压到内存
private:
    int m_fd = -1; int64_t m_len = 0;
    std::vector<DngZipEntry> m_frames;
    DngZipEntry m_audio;
    bool m_have_audio = false;
};
}
```
字节级规则: 尾部 64KB 窗口扫 EOCD(`0x06054b50`,总条目@10,CD 偏移@16);
ZIP64 sentinel `0xFFFFFFFF` 时读 ZIP64 EOCD locator(`0x07064b50`,EOCD 前 20 字节)→
ZIP64 EOCD(`0x06064b50`,条目数在 locator+32)。中央目录项 `0x02014b50`: method@10,
csize@20/usize@24(8B ZIP64 走 extra id 0x0001,字段顺序不保证)、name_len@28/extra_len@30/
comment_len@32、lho@42。本地头 `0x04034b50`: name_len@26/extra_len@28,
数据起点 = lho + 30 + name_len(**本地** extra_len)(本地 extra 可能与中央目录不同,必须按本地算)。
inflate 用 `inflateInit2(&strm, -15)` 裸 deflate,按 1MB pread 喂,`inflateReset` 复用同一个 z_stream;
解出长度必须 == usize。**不许** mmap 整个 zip、**不许**写临时文件。

**条目匹配与回退(2026-10-04 真机反馈「导入 zip 后无法解析」后修订)**:
1. 主规则 `^frame[_-]?\d+\.dng$`(大小写不敏感)—— 位数**不写死**。
   历史约定是 `frame-#####.dng`(连字符 5 位),但不同导出工具/版本会给
   `frame_000000.dng`(下划线 6 位)、`frame-1.dng`(1 位)、`raw/frame-00001.dng`(带目录)。
2. 一个 `frame-*` 都没命中时,**回退成 zip 内所有 `.dng` 条目**(usize>0 或 csize>0
   或 method==8),仍按自然序。别的 `.dng` 不被误掺进来:只要命中过 `frame-*`,就只用它们。
3. 非 `.dng` 的条目(readme/元数据)一律忽略; basename 为 `audio.wav` 的成员单独保留为音频输入。
4. 全链路诊断走 `av_log`(native-lib 的 `pf_av_log` 落 logcat + app.log,用户点「日志」可见):
   `open()` 失败、0 帧(附前 8 个条目名)、命中帧数、回退帧数都会打印。
   **禁止**再出现「探测失败却一条日志都没有」的状态。
5. 单帧解压失败仍是 `AVERROR_INVALIDDATA` + 明确帧号(见 §10.3),不静默跳帧。

### 10.3 转码管线(`transcode.cpp`)
- `run_transcode` 读 spec `src=dngzip`(在读 `src` 之前就要判断),是 zip 就跳过 avformat_open_input:
  `DngZip::open(fd,length)` → 解出首帧 `LibRaw::open_buffer` → `unpack()` + `dcraw_process()`,
  用 `imgdata.sizes.width/height`、`imgdata.colors`、`imgdata.params` 建 filtergraph。
- source buffer 参数改为 `buffer=video_size=WxH:pix_fmt=rgb48le:time_base=1/fps:sar=1`
  (DNG 无旋转,不做 autorotate);`fpsnum/fpsden` 必须由 spec 给(zip 没有容器帧率,Kotlin 强制用户选,默认 25)。
- 每帧: `open_buffer` → `unpack` → `dcraw_process` → 把 `imgdata.image[i][0..2]`
  (每像素 4 个 ushort 交错,取前 3 通道)逐行拷进 `AV_PIX_FMT_RGB48LE` 帧(`av_frame_get_buffer`),
  `pts=i`(time_base 1/fps)→ `av_buffersrc_write_frame` → 既有 `drain_graph`/`encode_out`;
  每帧结束 `recycle()`(不 recycle 会按帧累积内存)。
- **并行解码**(2026-10-05,见 §10.7):解码占整条链 ~86% 耗时,所以每帧的
  `read_frame + dng_decode_to_rgb48` 搬到 `DngFrameQueue` 的 N 条工作线程里做,
  主线程只按帧号顺序 `next()` 取帧 → 滤镜图 → 编码 → 写盘。帧号严格有序交付,
  失败/取消语义与串行版完全一致(不静默跳帧、错误带帧号)。
- 音频:ZIP 内嵌 `audio.wav` 会先解压到受限内存缓冲,再通过 seekable memory AVIO 交给 FFmpeg WAV demuxer;不写临时文件。
- 色彩标签: 输出 `cprim=bt709` + `ctrc=bt709`(sRGB 的 transfer 名字就是 `bt709`)、
  `cspace=bt709`,与 Kotlin 侧普通路径一致。
- `dngmap=applelog`:LibRaw 使用 `output_color=8` 生成 Rec.2020 线性 RGB,filtergraph 应用 Apple Log OETF 后以
  `bt2020nc` 矩阵转 YUV;流标记为 `primaries=bt2020`、`colorspace=bt2020nc`、`transfer=unknown`。
  MOV/MP4 muxer 使用 `+write_colr` 写 `nclc 9-2-9`。
- 取消沿用 `g_cancel`(每帧边界检查);进度 `total_frames = DngZip::frame_count()`;
  faststart/STAGES/on_progress 全部复用,不新建第二套。
- 单帧解压失败: 返回 `AVERROR_INVALIDDATA`,错误消息明确 `zip 第 N 帧(frame-NNNNN.dng)解压失败`,
  **不许**静默跳帧。
- 16bit → 10bit 交给既有 scale/format 链,native 不做手工量化。

### 10.4 RAW 解码参数与 Apple Log 契约(按 spec `dngq` / `dngcolor` / `dngmap`)
> 下表“旧 LibRaw 语义”为历史归档;现行由 Rust 引擎 `crates/prf-dng-engine` 实现(见 §12.2):
> `dngq=0` 2×2 半尺寸、`dngq=1` 5×5 Malvar-He-Cutler 全尺寸、`dngq=2` 5×5 方向自适应
> Hamilton-Adams + 色差插值全尺寸;Apple Log OETF 常数与 4 个 16-bit 锚点完全不变。

| spec | 旧 LibRaw 历史参数 / 现行 Rust 语义 |
|---|---|
| `dngq=0` 快速 | `half_size=1`, `user_qual=0` |
| `dngq=1` 均衡(默认) | `user_qual=2`(PPG) |
| `dngq=2` 精细 | `user_qual=3`(AHD) |
| `dngcolor=camera`(默认) | `use_camera_wb=1` |
| `dngcolor=auto` | `use_auto_wb=1` |
| `dngcolor=d65` | `user_mul[0..3]=1,1,1,1`(不动相机 WB) |
| `dngmap=none`(默认) | `output_color=1`(sRGB,保持现有输出) |
| `dngmap=applelog` | `output_color=8`(Rec.2020 线性);曲线在 filtergraph 中编码 |
| 三者通用 | `output_bps=16`; `no_auto_bright=1`(**必须显式**,
  LibRaw 默认会给半尺寸解算做提亮,改变曝光语义); `gamm[0]=gamm[1]=0` |

`applelog` 档不再使用 `lutrgb` 节点,而是在 `dng_decode_to_gbrp16_frame()` 解包循环内通过
128 KiB 预计算表 `apple_log_lut16()`(见 `dngzip.h`,magic static 初始化)直接写入
`AV_PIX_FMT_GBRP16LE`(统一单池零拷贝槽位,取代 `DngFrame::rgb` + `AvFramePool`);
转码与预览若叠加 LUT,均直接在 16-bit `gbrp16le` 域套用。转码侧随后以
`scale=out_color_matrix=bt2020nc` 做 RGB→YUV 的 Rec.2020 非恒定亮度矩阵转换(配合容器
`write_colr`);预览侧输出普通 JFIF JPEG(`yuvj420p`)时保持标准 BT.601 矩阵(不写
`bt2020nc`,避免与 Android `BitmapFactory` 的 BT.601 解码错配)。

**Apple Log OETF 编码函数**(Apple 白皮书 2023-09 公开常数,不可改动;与 colour-science、
AMPAS IDT CTL 三方一致):

```
P = γ·log2(R+β)+δ    若 R ≥ Rt
P = c·(R−R₀)²        若 R₀ ≤ R < Rt
P = 0                若 R < R₀

R₀=−0.05641088  Rt=0.01  c=47.28711236  β=0.00964052  γ=0.08550479  δ=0.69336945
```

- 输入 R 为场景线性反射率(0.18 = 18% 灰卡),与 LibRaw 线性输出的白点归一(clip white =
  1.0)直接衔接,不需要曝光偏置。
- 反函数(验证/回归用):`R = 2^((P−δ)/γ) − β`(P ≥ Pt);`R = sqrt(P/c) + R₀`(0 ≤ P < Pt);
  `Pt = c·(Rt−R₀)² ≈ 0.2085`。
- 数值锚点(回归期望值,16-bit 码;**核对口径**:输入先按 `round(R·65535)` 量化为 16-bit
  码 x、以 `x/65535` 进曲线,输出按 `round(P·65535)` 取码。容差 ±1 LSB):

| 输入码 x | R = x/65535 | P(Apple Log 出) | 期望 16-bit 码 | 备注 |
|---:|---|---|---:|---|
| 0 | 0.0 | 0.150476 | 9861 | 抛物线上缘(黑位抬起,符合 Apple 设计) |
| 655 | ≈0.01(Rt) | 0.208522 | 13665 | 两段在此连续 |
| 11796 | ≈0.18 | 0.488269 | 31999 | 18% 灰锚点(白皮书/colour-science 一致) |
| 65535 | 1.0 | 0.694553 | 45518 | clip white;曲线全程 ∈[0,1] 不削顶 |

`scripts/applelog-curve-check.sh` 核对契约公式与锚点表;宿主 C++ 测试同时直接校验
`apple_log_lut16()` 的全部 4 个锚点与单调性,两端任一改动不符即回归。

### 10.5 预览(`preview.cpp`)
`nativePreview` 读前 4 字节,`is_zip` 为真走 zip 分支:`atUs` 语义变成**帧下标**
(0 基),解出该帧 → 既有权制/缩放/LUT → mjpeg JPEG。首帧失败时按 §10.3 的空串失败态返回
(UI 显示无预览),**不新增 JNI 签名**(§2 是契约)。zip 分支的失败同样要 `av_log`。

### 10.6 Kotlin / UI
- 文件选择器 mime 增补 `application/zip`、`application/x-zip-compressed`;
  `PROBEABLE_EXTENSIONS` 增补 `zip`;ZIP 带 jpg 内嵌预览图也走"不可解析"终态(只认 DNG 序列)。
- `MediaFacts` 增 `frames`(zip 帧数);zip 的 `fpsnum/fpsden` = 0 → `FpsMode.ORIG` 不可用,
  强制用户选 24/25/30/48/50/60(默认 25);zip 参数卡给 dngq 三档(快速/均衡/精细)、
  dngcolor 三档(相机WB/自动WB/固定日光),缩放仍走 `ScaleMode`。
- `FFmpeg.buildSpec` 对 zip 源追加 `src=dngzip`、`dngq=<0|1|2>`、`dngcolor=<camera|auto|d65>`、
  `dngmap=<none|applelog>`(默认 `none`);
  `FpsMode` 需新增 25/48/50 三档(默认 25)。`dngthreads`/`dngdepth` 不写(默认自动),Kotlin 不暴露旋钮。
- 宽或高 > 4096 时 UI 明确告警(R3: 6K/8K 内存风险)。
- 自然排序遇到零填充位数不一的混杂命名时退回字典序(以播出的帧顺序为准)并在 UI 提示。

### 10.7 并行解码(`dngframeq.h`)
**动机**:2026-10-05 真机反馈「dng 序列转码吃不满线程,arm 设备只能看到单核在跑」。
实测(4096x3072 Apple Log DNG,BALANCED):读帧 0.056s + 解码 0.351s = **0.407s/帧**,
解码占 86%;串行时主线程被 decode 独占,只剩滤镜/编码那 14% 能用第二个核。

**结构**:`DngFrameQueue`(仅头文件,app/src/main/cpp/dngframeq.h)。
- 生产者是 N 条工作线程,派号 `m_assigned++`,解完按 `seq % depth` 挂进环形槽位并
  `notify` 消费者;消费者(主线程)`next()` 只认队首 `m_consumed` —— **帧号严格有序**,
  等价于串行版的输出(progress/时间戳/写盘顺序都不变)。
- 槽位占用判定用「未完成帧数 `assigned - consumed < depth`」而不是 ready 数:解码中的帧也占槽。
- 失败:任一帧解不开 → `m_failed` + 错误信息,`next()` 立刻返回 -1(不死等、不跳帧),
  主线程按 §10.3 老规矩 `AVERROR_INVALIDDATA` + 帧号失败。
- 取消:`cancel()` 置标志并唤醒两侧 cv,`next()` 返回 `kNextCancelled`;`stop()` 先 cancel 再 join,
  所以**不存在调用方忘了 cancel 就 join 卡死**的路径。析构函数也调 stop(双保险)。
- **返回值契约(2026-10-06,L-5/L-8)**:`next()` 返回 `int` —— `0`(kNextOk)成功取到帧;
  `1`(kNextCancelled)已取消(err="已取消");`2`(kNextDrained)队列已取空
  (err="队列已取空(正常收尾)");`<0` 失败(err 有原因)。区分 cancelled 与 drained 是必须的:
  调用方(transcode.cpp:1781-1800)按码分流,drained 只应出现在固定 `i < total_frames` 循环之外
  (属派帧侧 bug,直接报 AVERROR_INVALIDDATA),正常收尾**不会**被误显成「已取消」。
  `start()` 返回 `bool`:false = 没起来(原因走 `last_error()`),调用方置 result=2 后结束;
  `next()` 开头有 `m_started` 守卫:`stop()` 之后/`start()` 之前调用返回 -1(否则 `m_slots`
  已 clear,按下标访问空 vector = UB)。
- 线程栈:pthread 显式创建 + **8MB 栈**。不能用 `std::thread`(拿不到栈大小)——
  Android bionic 给新建原生线程的默认栈只有 **1MB**,而 `dng_decode_to_rgb48()` 里的
  `LibRaw lr;` 实测 `sizeof` = 767,320 字节,同一帧解码实测 **768KB 栈就 SIGSEGV、850KB 才跑通**
  → 1MB 默认只剩 ~15% 余量,NDK Release 的 arm64/armv7 编法稍一变就可能翻过去。
  `pthread_attr_init/setstacksize/setdetachstate` 任一失败都 **fail-fast**(2026-10-06 L-6):
  `start()` 记 `m_err` 并返回 false,调用方 result=2 结束 —— 拒绝「静默退回默认 1MB 栈跑
  LibRaw」,那正好落在实测会 SIGSEGV 的区间里。

**定参(dngthreads/dngdepth,默认 0 = 自动)**:
- 内存优先:LibRaw 解一帧的 `VmHWM` ≈ rgb48le 字节数 × 2.95 + 16MB
  (4096x3072 → 72MB rgb → 213MB 峰值)。N 路并行要 N 份,所以线程数由 **1GB 预算** 反推,
  封顶 4,再封顶 `cores-1`(给主线程的滤镜+编码+写盘留一个核)。实测 4096x3072 开 4 线程
  `VmHWM` ~500MB(bionic/scudo 的 malloc 复用率比 glibc 还高),预算里已留一倍余量给
  编码器/IO buffer;`dngthreads>0` 可强制指定(调参/绕过低内存机型)。
- depth 固定 2:depth=1 会退化成串行(帧 i+1 必须等帧 i 被取走才开始解,实测 433ms→424ms
  没有重叠);depth=3/4 相对 2 几乎没有收益,却每帧多占 72MB。2026-10-06 P1-1 用 60 帧矩阵
  复核「默认 depth 是否随线程数联动(clamp(nthreads,2,cap))」,**结论:不联动**,默认仍 2
  —— 实测定量见 §10.7.2。
- 单核设备降级成 1 线程(仍正确,只是没并行);`dngdepth<2` 被抬到 2。

**实测(主机 x86_64,12 核,WSL 9p 读盘会低估并行收益;下表数字 2026-10-05 修掉死锁后
用仓库现版本头文件重测,与修前一致)**:

| 配置 | 每帧耗时 | 内存 VmHWM |
|---|---|---|
| 1 线程(串行基线) | 419 ms | 213 MB |
| 2 线程 / depth 2 | 235 ms(1.78×) | 421 MB |
| 3 线程 / depth 2 | 247 ms | 460 MB |
| 4 线程 / depth 2 | 239 ms | 496 MB |
| 2 线程 / depth 1 | 424 ms(**没有重叠,别用**) | 253 MB |

纯 LibRaw 解码(同一份内存帧,排除 IO)扩展性更好:368ms → 212ms(2T) → 124ms(4T) → 117ms(8T),
也就是说**上限不在 LibRaw 而在主机 9p 读盘**;真机是本地 fd 直读,应按更接近纯解码的曲线走。

**buffer 复用(重要,别改回 move)**:槽位里的 `raw`(15.7MB)与 `rgb`(72MB)capacity 跨轮复用,
`next()` 用 **swap** 而不是 move 把 buffer 还给槽位 —— 335 帧少 670 次大块 mmap/munmap,
峰值内存也更稳。

**验证**:单测 `~/dzwork/harness/src/test_frameq.cpp`(host,不依赖 FFmpeg/LibRaw):
顺序交付 300 帧无错位 / 3 线程 >1.6×加速 / 第 7 帧失败后消费端停在 7 且错误信息原样带回 /
失败态再次 next 不死等 / cancel 立即生效 / total=3 depth=16 边界 / 不调 stop 直接析构不卡死 /
**§6 慢解码(150ms)× 2/3/4/8 线程 40 帧全交付、看门狗未触发**(§10.7.1 死锁的回归)/
**§7 `thread_count()` 在 start 后为真实线程数、stop 后为 0**。
**TSan 全绿**(`setarch -R` 绕开 WSL 的 TSan 映射问题)。
停滞诊断(`dngframeq: 等第 N 帧已 Xs 无进展...`)由 `test_stalllog.cpp` 单独验证会打。

#### 10.7.1 真机「卡在转码中(初始化)」死锁 —— 根因与教训(2026-10-05)
**症状**:交付并行化 APK 后真机转码**零进度**停在 `stage_init`(`transcode.cpp:1086 vp.rep(0,"init",0)`
之后,唯一的 `"decode"` 进度要等 `push_decoded` 推进,所以 init = **一帧都没进滤镜图**)。
主机的单测/bench 全绿,真机必现 —— 典型的 interleaving 依赖 bug。

**根因(一个 `size()` 数错了容器)**:
- `dngframeq.h:118-124 int thread_count() const { return (int)(m_workers.size() + m_threads.size()); }`
   —— 修复前只写 `return (int)m_workers.size();`,POSIX 路径下线程全 push 进 `m_threads`,
   `m_workers`(std::thread 退路)永远空,所以那时 `thread_count()` **恒为 0**。
- `start():190 if (thread_count() == 0) m_no_workers = true;` 于是**恒真**,
  `next()` 开头每次都先在自己(消费)线程上跑 `produce_one()`:
  环满(`assigned - consumed == depth`)时它阻塞在 `m_cv_prod` 等空位,
  而 ready 的队首帧应该由它去 `m_cv_cons` 取;worker 也都在等空位
  → **全部线程睡在 `cv_prod`,`cv_cons` 无人问津 = 死锁**。
- 为什么 bench/单测没抓到:单测 decode 只要几 ms(消费线程几乎总能立刻拿到空位),
  真机一帧 350ms,`start()` 返回后 worker 先把两个槽占满,消费线程第一次 `next()`
  就进 `produce_one()` 等空位 → 立刻死锁。**bench 用的还是老版本头文件**
  (WSL 侧 `/mnt/c/.../dzwork` 的副本没跟着仓库更新),所以连《实测》表都是旧代码的数据。

**修法(3 处,`app/src/main/cpp/dngframeq.h`)**:
1. `thread_count()` 改成 `m_workers.size() + m_threads.size()`(POSIX) —— 真实线程数,
   `m_no_workers` 只在**真的**一条线程都没起来时才置位。
2. depth 钳制补回 `if (m_total && m_depth > m_total) m_depth = m_total;`
   (原来那行 `m_depth = m_total ? m_depth : 1;` 是 no-op,等于没钳)。
3. `next()` 的等待由 `wait` 改 `wait_for(15s)` + 谓词循环:语义不变,但万一再出
   「没人唤醒」的回归,每 15s 打一条带现场数据的诊断
   (`dngframeq: 等第 N 帧已 Xs 无进展(线程/depth/已派/已取/失败)`),不会静默挂死。

**复现与验证**(host,`~/dzwork/harness/src/test_deadlock.cpp` / `test_deadlock2.cpp`):
- 修前:nt ∈ {2,3,4,8} × 2 次 = **8/8 全挂**,`consumed=0`、两条 ready 帧无人取、
  看门狗 3s 打印 `thread_count()=0`(明知 4 条 pthread 活着)。
- 修后:nt ∈ {1,2,3,4,8} 全部 `DONE consumed=300`;12 次重复 nt=2/depth=2 零挂;
  depth=8 也正常;单测 + TSan 全绿;真实 5.22GiB zip bench 与修前一致
  (1T 418ms / 2T 235ms / 4T 239ms,VmHWM 213/421/496MB)。
- **教训**:① 头文件里「数线程」这种小函数必须同时覆盖 pthread 与 std::thread 两条路径,
  否则降级分支会被永久打开;② host 测试通过 ≠ 真机通过,慢 IO/慢解码会暴露只在
  特定 interleaving 下出现的死锁;③ 测试用的头文件要和仓库保持同步(本次差点用旧副本下结论)。

#### 10.7.2 P1-1/P1-3:depth 不联动 + AVFrame 跨帧池化(2026-10-06,方案 P1-1 / P1-3)

**P1-1 取证矩阵(host x86_64,AMD Ryzen 5 7500F 6C/12T,WSL 12 vCPU,24GB RAM;输入 60 帧
4096×3072 zip,每帧 DNG 15.7MB;`/usr/bin/time -v` 报 Elapsed 与 MaxRSS;负载 2.4–3.1,
单次跑有噪声,定论以「受控 round-robin 重复」为准)**:

| dngthreads | depth | Elapsed(s) | user(s) | CPU% | MaxRSS |
|---|---|---|---|---|---|
| 2 | 2 | 137.08 | 318.52 | 238% | 935,552 KB |
| 2 | 3 | 103.49 | 275.68 | 274% | 1,064,956 KB |
| 2 | 4 | 118.92 | 306.16 | 264% | 1,207,480 KB |
| 2 | 6 | 131.98 | 355.35 | 275% | 1,379,640 KB |
| 4 | 2 | 48.14 | 141.90 | 309% | 969,428 KB |
| 4 | 3 | 39.18 | 140.01 | 375% | 1,047,016 KB |
| 4 | 4 | 107.75 | 250.84 | 240% | 1,335,332 KB |
| 4 | 6 | 146.00 | 372.39 | 260% | 1,515,160 KB |

12 帧受控 round-robin 4 轮(同一二进制,交替跑,噪声影响互相抵消):T=2 下 depth=2 为
18.5/16.3/23.5/23.7s,而 depth=3 为 40.7/39.1/37.2/37.1s(**d3 慢 ~2×,user CPU 同步涨**);
T=4 下 depth=2 23.9/15.7/25.1/23.1s vs depth=4 30.0/33.5/30.0/33.5s。
**结论:d 越大一致地更慢,瓶颈不在解码 worker(线程级采样:多出的 CPU 100% 在 `prores_ks`
帧线程编码内部,主线程 + 4 worker 各自只 ~4.5s),且每个深度槽位 +130~160MB RSS。**
表中 T=2/T=4 的 d3「更快」是单次负载噪声,与受控重复方向相反,**不满足 ≥10% 门槛 →
`dng_parallel_params` 不改,默认 depth 仍 2**;`dngdepth>0` 强制优先、`<2` 抬到 2、`>8` 钳到 8
的语义不变。host 全管线下 2+ 解码 worker 反而比 1 worker 慢 ~3×(12 帧 sweep:T=1 7.5s →
T=2 17.6~24.3s),user CPU 同步涨 2.3×,判定为宿主 SMT 拥挤 + 9p 读盘,不是 decode bug
(decode-only 微基准 1T 419ms → 2T 235ms 健康)。

**P1-3 第一步(AVFrame 跨帧小池,历史方案)**:旧编译宏 `PRF_AVFRAME_POOL` 与 `AvFramePool`
已在阶段 1 被统一单池零拷贝 `FrameQueue<DngAvFrame>`(`dng_decode_to_gbrp16_frame()` 直写
`gbrp16le` `AVFrame`)取代并移除;下方保留原 host A/B 实验数据与 2026-10-06 整改口径作历史证据:
> **当前默认值口径(2026-10-06 整改)**:发布默认已由 1 改为 **0**
> (`app/src/main/cpp/transcode.cpp:216-218`)。依据即下方 host A/B 负收益证据原文
> (墙钟慢 1.4~1.7×、RSS +220MB)与 arm64 真机证据缺失;开启(=1)准入条件见本节末尾真机协议。
> 宿主(A/B)证据一律按「历史/宿主证据」保留,不外推真机。
- *所有权结论*(`libavfilter/buffersrc.h` 对 `AV_BUFFERSRC_FLAG_KEEP_REF` 的文档 + 反推):
  flags=0 时 `av_buffersrc_add_frame_flags` 走 `av_frame_move_ref`,**buffer 所有权整体交给
  滤镜图**,我们的壳被 `get_frame_defaults` 重置(老路径里随后的 `av_frame_unref` 是 no-op);
  flags=`AV_BUFFERSRC_FLAG_KEEP_REF`(8) 时走 `av_frame_ref` 建一份新引用(计数 +1),
  **壳继续持有 buffer**,池化才成立。
- *安全复用判据*:`av_buffer_get_ref_count(f->buf[0]) == 1`(只有池持有)才原地覆盖写;
  推帧后计数 2,`drain_graph` 消费完回到 1。计数仍 >1 时该壳退化成
  `av_frame_unref` + `av_frame_get_buffer` 重新分配(正确回退,不写滤镜图还在引用的 buffer)。
  `av_frame_get_buffer` 不检查壳上已有 buffer,所以判据必须自己先做。
- *池大小*:N = depth+2(4096×3072 ≈ 72MB/槽,按 1GB 预算的 1/4 封顶 → N=3;1080p N=4;
  8K N=1),帧数比 N 少时按帧数收。N 不是正确性条件(引用计数兜底),只是余量。
- *host A/B 实测*(60 帧,interleaved 2 轮):nopool 74.01s/183.29user/975,980KB 与
  38.93s/130.47user/963,792KB;pool 126.33s/337.97user/1,207,160KB 与
  132.99s/349.90user/1,202,952KB;池计数「原地复用 57 / 重新分配 3」。minor page faults
  -22%(572k vs 737k),但墙钟慢 1.6~1.7×、RSS +220MB —— **总 user CPU 与 nopool 持平甚至更少,
  墙钟却更长**,线程级采样显示多出的 CPU 全在编码线程内部。
  「KEEP_REF clone vs move」对照实验(xmove:池壳轮转但 push 前 `av_frame_unref` 让 buffersrc
  走 move)与 pool 同档且都差于 nopool,说明负收益来自镜像 A/B 的拓扑(编码线程主导),
  不是 memcpy 侧;内存微基准:每帧 72MB alloc+首触边际仅 ~39.6ms(60 帧 ≈ 2.4s 理论收益),
  撑不起观察到的差(默认值判定依据见下一条)。
- *默认值 = 1 的判定依据*(host 证据全为负,仍保留默认 1 的理由):① host 5 个独立口径
  (60 帧 2 轮 interleaved、12 帧 3 轮 A/B/C、12 帧受控 depth round-robin 8 组)一致显示
  池化墙钟慢 1.4~1.7×、RSS +220MB,而收益(省 72MB alloc)理论上限只有 2.4s/60 帧;
  ② 线程级归因表明多出的 CPU 在 `prores_ks` 编码线程内,与 memcpy/acquire 无关;
  ③ 但 host 拓扑(12 vCPU WSL + 9p 读盘 + SMT 拥挤)与真机 arm64 差异大,且
  `#if/#else` 两路径输出帧数一致(59 packets)、只有性能差异;
  ④ 任务契约要求默认 1 便于真机 A/B 与快速回退,**默认保持 1**。
  真机证据(见下方协议)若确认负收益,把宏改成 0 即回到原行为,两侧代码都在。

> **2026-10-06 整改口径(醒目)**:已按上述 host 负收益把**发布默认改为 0**
> (`app/src/main/cpp/transcode.cpp:216-218`)——宿主证据不足以支撑默认 1;
> 重新开启(=1)见下方真机协议(准入:同设备同负载 ≥10% 吞吐提升且 `VmHWM` 不增、
> interleaved 4 轮方向一致),默认 1 的两侧代码都保留,回退只改一个宏。
> 上一条 bullet 的「默认保持 1」是整改前的历史决定,原文保留作历史证据。
- **验证(全部 host)**:
  - 功能:4 帧 zip(`src=dngzip faststart=0 dngthreads=2 dngdepth=2`)rc=0,`duration=0.120s`,
    prores/yuv422p10le,4096×3072,Elapsed 11.66s / MaxRSS 927,156KB,池 N=3。
  - Soak:60 帧 zip,pool/nopool 各 2 轮 rc=0、输出帧数一致(见上表)。
  - ASan:`-fsanitize=address -g -O1`,detect_leaks=0,pool/nopool 各跑 60 帧 ——
    **零报告**(log_path 与 inline 双查),帧数一致 → 无 use-after-free / heap-overflow,
    「refcount==1 才覆盖写」判据成立。
  - 泄漏口径降级说明(如实):本进程混合静态 libav,**LeakSanitizer 不工作** —— 注入
    「静态不可达 malloc(8KB)」探针(只在 WSL 副本,未动仓库)rc=0 且无任何
    LeakSanitizer 段,`__lsan_do_recoverable_leak_check()` 返回 0,LD_PRELOAD libasan 同样
    静默。因此「ASan 验证」只覆盖内存错误类,**不等于零泄漏证据**;`AvFramePool` 的释放靠
    RAII 析构(取消/fail 路径是 `goto` 跳出作用域,析构兜底 `av_frame_free`)。
  - 既有问题(只记录,不属于本段):容器 `counted_video_packets` 比输入帧数少 1
    (4→3、12→11、60→59,harness 进度 4/4 vs 容器 3);同二进制同输入每轮输出字节不同
    (prores 量化/线程排布非确定性)。
  - 偶发 I/O:受控 depth 第 4 轮出现 rc=183
    `DNG: LibRaw unpack 失败: Input/output error`(宿主负载 2.5+);截断帧专用输入
    (bad5,pool/nopool 同错同码)证明错误在 LibRaw 读盘层,非池化引入。
- **第二步(worker 直写目标 buffer 的零拷贝)延后**:方案自称生命周期风险最高(worker 线程
  的生命周期跨帧,与滤镜图/Sink 的所有权交织),无真机 soak 前不落地。
- **真机复测协议**(池化默认值与第二步能否解除延后的判定口径):arm64 **Release** 构建,
  60 帧真机 DNG zip 子集(帧数 ≥ 4×N),负载 <1.0,**interleaved 4 轮**交替跑
  `PRF_AVFRAME_POOL=1/0`,记 `VmHWM`(procstat)与墙钟。判定:池化墙钟优于 nopool ≥10%
  且 `VmHWM` 不高于 nopool 才保留默认 1;否则把宏改成 0(即原行为,回退只改一行)
  ——**「把宏改成 0」这一步已于 2026-10-06 整改执行**(当前发布默认即 0);该协议现在用于
  判定是否值得把默认改回 1。真机 A/B 结果:**未验证/待真机**。

#### 10.7.3 P2:faststart 0/1 实测取证 + 首帧 seed(2026-10-06,方案 P2 段)

> 本节三部分:A = `faststart` 默认值取证(不改默认);B = `DngFrameQueue::seed()` 首帧去重解码
> (已实现,含实测);C = Kotlin `HomeViewModel` 默认值评估(只评估,不改值)。

**A. `faststart` 0/1 实测(host x86_64,WSL,本地 NVMe `/dev/sdd`,页缓存热)**

代码锚点:`faststart_move_moov()` 在 `transcode.cpp:616-693`(proresforge 匿名 namespace,
扫顶层 box → 读 moov(>256MB 放弃)→ 把 `[ftyp 尾, moov 前)` 区域 A 按
`kChunk=4MB, chunk_sz=min(kChunk, moov.size)` 从尾部向前 `pread`+`pwrite` 右移,moov 写到
`a_begin`);调用点 `transcode.cpp:2361`(正常收尾,`// best effort`)与 `transcode.cpp:2425`
(`loop_error` 补救);默认 `faststart=1` 来自 `spec.get_i(SpecKeys::kFastStart, 1LL)`
(`transcode.cpp:1322`,`strspec.h:290`);Kotlin 侧 `HomeUiState.faststart` 默认 true
(`HomeViewModel.kt:62`,从 SettingsStore 恢复 `:108`;VP9 恒写 0,`FFmpeg.kt:228`)。

> **行锚点口径更新(2026-10-06 整改)**:C 段改动后函数体在
> `transcode.cpp:621-754`(新增搬移后顶层 box 自检与具名失败点),调用点为
> 正常收尾 `transcode.cpp:2449-2475`、`loop_error` 收尾 `transcode.cpp:2542-2561`;
> 上文的 `:616-693`/`:2361`/`:2425` 是整改前锚点,原文保留作历史证据;
> `largesize` 支持由 `:632-636` 随函数体顺移(见下方失败处理口径)。

- **4 帧真实转码**(`/tmp/prf_p1_4f.zip`,4096×3072,输出 17.6MB,instrumented interleaved 3 轮):
  `faststart` 阶段 **0.041 / 0.041 / 0.042s**;墙钟 A/B(同一二进制,interleaved 4 轮)
  fs=0 `13.43/11.56/11.64/11.60` vs fs=1 `11.74/13.26/11.62/11.91`(中位 11.62 vs 11.83,
  **噪声内,无显著差**);MaxRSS 两侧一致(~927MB);输出大小区间重叠
  (fs=0 17,592,479–17,596,287;fs=1 17,594,241–17,597,647,符合 prores 非确定 ±0.5% 容差,
  字节重排不改大小)。
- **box 结构**(自写 probe dump):fs=0 = `[ftyp(20)][wide(8)][mdat(17,591,785)][moov(734)]`;
  fs=1 = `[ftyp(20)][moov(734)][wide(8)][mdat(17,587,205)]` → **moov 确实被前置且结构完整**。
- **合成大文件**(probe `gen/move` 模式,支持 `size=1 + 64 位 largesize`;真实 FFmpeg muxer
  写 >4GB mdat 也走 largesize,`faststart_move_moov :632-636` 已支持;口径 = 读+写合计):

  | 成品大小 | moov 大小 | 实测耗时(2 轮) | 折算读+写吞吐 |
  |---|---|---|---|
  | 512 MB | 512 KB | 0.098 / 0.101 s | ~5.1–5.2 GB/s |
  | 1 GB | 512 KB | 0.175 / 0.180 s | ~5.7–5.8 GB/s |
  | 2 GB | 512 KB | 0.378 / 0.397 s | — |
  | 4 GB | 512 KB | 1.083 / 1.164 s | ~3.5–3.8 GB/s |
  | 5 GB | 512 KB | 1.201 / 1.216 s | — |
  | 8 GB | 512 KB | 2.065 / 2.069 s | — |
  | 8 GB | 2 MB | 2.206 / 2.240 s | — |

  **moov 大小几乎不影响耗时**(chunk 已是 512KB,系统调用数不是瓶颈);
  成本 ≈ **2×成品字节 / 盘速**(有效吞吐 ~2–2.9 GB/s)。**5GB ≈ 1.2s、8GB ≈ 2.1s**。
- 既有实现细节(只记录,非 bug):moov 只有 734B 时 `chunk_sz=min(4MB, 734)`,
  17.6MB 被切成 ~24k 个 734B 小 IO(预读失效),实测仍只 0.041s;真实 moov 通常 ≫ 4MB,
  chunk=4MB 正常。
- **结论与产品建议(不改代码默认)**:`faststart` 默认 1 **保留**。理由:① Web 播放 /
  DASH / HLS 兼容性(moov 前置 = 边下边播)是确定的收益;② 实测成本极低(5GB 1.2s、
  8GB 2.1s,页缓存热口径;Android 闪存冷启动会更贵,但同为 1~2s 量级),相对 4K 900 帧
  < 90min 的任务可忽略;③ 关掉只省 1~2s,却让所有云端/Web 消费场景失去流式播放。
  **不建议按成品大小阈值自动关**:数据里没有「>X GB 就显著」的拐点(8GB 也仅 2.1s)。
  若将来真机证据显示某档位成本占比过高,阈值口径应按「成品预估字节 ×2 / 目标盘速
  < 任务总时长 2%」判定,**不要用固定 GB 数**(盘速与任务时长差两个数量级)。

**A′. 当前实现口径(2026-10-06 整改:C 段 faststart 失败可观测)**

> 本节为 faststart 失败处理的**当前有效契约**(对照上文 A 的取证与默认值结论;默认
> `faststart=1` 不变,变的是失败路径的可观测性与任务结果)。

- **成功路径失败 = 任务显式失败**(不再 best-effort 静默):`faststart_move_moov()` 失败时
  写 `AV_LOG_ERROR`,带 `stage=moov-move` / `point`(具名失败点)/ `errno` / `out_len` /
  `out_ctx.size`,并把 `result` 置非 0(`AVERROR(EIO)`)→ 任务显式失败,由既有 done
  错误清理 `vp.rep(-1, "error")` 上报,Kotlin 侧 `deleteOutputDocument` 删除输出文件
  —— 不留下可被误认为完整成品的半搬移文件,也不补写 trailer(`trailer_written` 守卫,
  已写过且仅此一次)。锚点:`transcode.cpp:2449-2475`。
- **错误收尾路径(`loop_error`)只告警、不覆盖原始错误**:仅写 `AV_LOG_WARNING`
  (同样带 `stage=moov-move` / point / errno / out_len / out_ctx.size),**不改 result**、
  不重复 `av_write_trailer`。锚点:`transcode.cpp:2542-2561`。
- **搬移后有顶层 box 自检**:`faststart_move_moov()` 在搬移完成后重新扫描顶层 box,
  校验 `[ftyp][moov]`、moov 偏移 = 搬移起点、尺寸不变、box 数/总长度;失败点具名为
  `FaststartFail.point` / `err`。锚点:`transcode.cpp:621-754`。
- **第二步(staging/临时 fd 上 faststart 后验证再提交)未实施**:它需要输出层契约变更
  (Kotlin `createFile`/`detachFd` 流程提供可回滚的临时输出),**列为后续项**。因此当前
  第一步语义是:原地搬移若中途失败,文件可能停在部分搬移状态,但任务会显式失败并删除输出。
- **未验证/待真机**:真机 faststart 失败注入测试未做(建议注入 `ENOSPC`/`EBADF` 或破坏
  staging 副本 moov),运行时 log 与 `result` 联动未在设备验证;host 侧仅完成 NDK Release
  arm64-v8a 编译验证(编译通过不等于功能验证)。

**B. 首帧 seed:`DngFrameQueue::seed()`(已实现,仅 `src=dngzip` 路径生效)**

动机:zip init 段(`transcode.cpp:1369-1377`)已经 `read_frame(0)+dng_decode_to_rgb48` 解过
seq=0 拿 `zip_w/zip_h`(~0.4s/帧 @4096×3072 BALANCED),worker 随后又会从 seq=0 重解同一帧。

- **接口**:`bool seed(DngFrame &&f)`(`dngframeq.h:113-129` 声明、`:208-214` 实现)。
  仅 `start()` 前调用一次;已 seed 过或 start 后调用返回 false(调用方 bug,忽略)。
  `start()` 内 `m_slots.resize(m_depth)` 之后落地(`:235-247`):帧 move 进 slot0,
  `seq=0`、`ready=true`,`m_assigned` 置 1 → worker 只会碰到 seq≥1。
  `stop()` 复位 `m_seed_frame`/`m_seeded`(`:445-453`),同一对象可再 start。
- **不变式(逐条对照过)**:帧号严格有序(`next()` 谓词 `s.seq==m_consumed`);
  `total_frames==1` 时 worker 见 `m_assigned(1)>=m_total(1)`,`produce_one()` 立即返回
  false 退出,`next()` 第一轮即消费 seed 帧(**不卡**);`depth==1` 时空位判定
  `(assigned-consumed)<1` 在首帧被取走后才放行 seq=1,同样正确;
  取消(`kNextCancelled`)/失败(`m_failed` 扩散,`next()` 返回 -1)/`kNextDrained` 语义不变;
  `thread_count()` 未动(仍覆盖 `m_workers`+`m_threads`,见 §10.7.1);**无新增栈大户**
  (seed 只 move 两个 vector,8MB 工作线程栈不受影响);`~DngFrameQueue()` 仍 `stop()` 兜底。
- **调用方**(`transcode.cpp`):`:1291-1294` 声明 `DngFrame seed_frame; bool have_seed=false;`
  (非 zip 路径恒 false → 零影响);`:1378-1386` init 段首帧解码成功后
  `seed_frame.rgb.swap(dng_rgb); seed_frame.raw.swap(dng_buf);` + 记 w/h
  (swap 转移所有权,避免 72MB 拷贝;`dng_buf`/`dng_rgb` 之后不再使用);
  `:1975-1985` 在 `pool.start()` 前 `pool.seed(std::move(seed_frame))`,被拒只告警不失败。
- **pts 语义**:`DngFrame` 没有 pts 字段,pts 由消费端按循环 `i` 给
  (`AvFramePool::acquire(..., (int64_t)i, ...)`,`transcode.cpp:2054`),
  **seed 不改时间戳**。容器层实证:stts run-length 展开 pts 序列 `[0, 512, 1024]`、
  每帧 dur=512 tick、首 chunk offset `36 == 36`,seed 前后**完全一致**。
- **功能/边界实测(host,4 帧 `/tmp/prf_p1_4f.zip`,帧数/duration 与 seed 前一致)**:
  `dngthreads=1 dngdepth=1` 配置下输出与 base **逐字节相同**(md5 `e6d99d883ceeb75c760aa3f3c4e02524`,
  该参数 prores_ks 确定);单帧 `/tmp/prf_p1_1f.zip`(`total_frames==1`)rc=0、0.43–0.53s、
  输出 185B(`[ftyp][moov(149)][wide][mdat(8)]`),**不卡**。
- **取消路径**(自建探针:run_transcode 跑在 std::thread,main 到点 `request_cancel()`):
  4 帧 delay `0/50/200/500ms` → rc=1 且分别 0.03/0.89/0.82/2.42s 内退出;
  delay `1500/3000ms` → rc=0(4 帧在 ~1.5s 内已完成,取消来得晚,与 base 同行为);
  单帧 delay `0/50/200ms` → rc=1,均秒退不卡。
- **A/B 性能(interleaved,同一对二进制 `tcharness_fbase`/`tcharness_fseed`)**:

  | 配置 | base 墙钟 | seed 墙钟 | 差异 | MaxRSS base→seed |
  |---|---|---|---|---|
  | 默认(自动 4 线程 / depth 2) | 11.74 / 11.81 s | 11.53 / 11.17 s | ~2–5%(噪声内) | 927,068/927,132 → 843,156/837,368 KB |
  | `dngthreads=1 dngdepth=1` | 3.61 / 3.65 / 3.57 s | 3.12 / 3.18 / 3.14 s | **-0.46s,12.5%** | 890,384–890,756 → 801,444–801,572 KB |

  默认参数下差异落在 host SMT 噪声内,`dngthreads=1` 下显著;**MaxRSS 两侧一致降 ~87MB**
  (= 一份 72MB rgb + 一份 15.7MB raw:未 seed 时 init 解码帧与 worker 首帧两份同时驻留)。
- **为何默认参数下收益不明显(如实,含对后续优化的指向)**:4 帧端到端阶段时间线
  init `0.000` → decode 100% `1.372` →(视频编码器 flush ~10.1s)→ audio 100% `11.515`
  → finalize/done `11.559`。**编码阶段占 ~86%,解码只占 ~12%**;seed 省掉的那次 seq=0 解码
  在 4 线程并行余量里被吸收。host 上 `dngthreads=1` 反而整体快 3× 是 §10.7.2 记录的
  宿主 SMT 拥挤效应(解码 worker 抢 prores_ks 帧线程),不是可移植结论。
  → **后续性能工作应优先看编码侧(`PRF_PRORES_THREADS`/prores_ks 参数),解码侧已接近下限。**

**C. `HomeViewModel` 默认值评估(只评估,未改任何 Kotlin 文件)**

- `faststart` 默认 true:**保留**。依据见 A(小文件无感,5GB 才 1.2s)+ 流式播放收益确定;
  VP9 已由 `FFmpeg.kt:228` 强制 0,路径自洽。**建议不加「按大小自动关」**,避免 UI 文案
  与实测(成本与任务时长强相关、与文件大小弱相关)脱节。
- `dngthreads` / `dngdepth` **不建议暴露到 UI**:① Kotlin spec 构造(`FFmpeg.kt:234-241`)
  根本不发这两个键,C 侧默认 `0=自动`(`dng_parallel_params` 按 1GB 内存预算反推、封顶 4 且
  `≤cores-1`,depth 固定 2),自动策略已被 §10.7.2 host 矩阵证实不劣于手工拍值;
  ② 暴露需要新增 SettingsStore 键 + HomeScreen 控件 + JobSpec 字段,而 §3 的 27 键契约
  由 `scripts/check-contracts.sh` 校验(键变量 ≡ `kAll[]` ≡ 注释「共 N 个」,每键登记 §3),
  **不能新增键**(只能复用现有键),把一个「0=自动 / 1–8」的专家旋钮交给普通用户,风险大于收益;
  ③ 若真机证据表明自动值不合适,该改的是 `dng_parallel_params` 的定参,而不是让用户兜底。
- 未发现 `HomeViewModel.kt` 的 bug:`faststart` 从 SettingsStore 恢复(`:108`/`:489`),
  data class 默认值 true(`:62`)与 C 侧默认 1 一致;VP9 的 0 覆盖在 spec 构造处,不在 UI 层。

**本节验证命令(WSL Ubuntu-24.04,host FFmpeg `/home/ubuntu/ffx86/inst`,LibRaw
`/home/ubuntu/dzwork/libraw_host`;host 无 ffprobe,容器结构用自写 python/probe box 解析)**:
4 帧 / 单帧功能 + 取消矩阵 + A/B 全部 rc=0/秒退,未见卡死;`probe_faststart stats|dump`
解 moov→trak→mdia→minf→stbl 的 stts/stsz/stco 做帧数与 pts 取证。

#### 10.7.4 DNG→ProRes 编码侧加速:`prores_ks` 快速帧级码控补丁(2026-12-29)

**背景**:§10.7.3 B 的端到端时间线已指出「编码阶段占 ~86%」;进一步对 FFmpeg 6.1.6
`libavcodec/proresenc_kostya.c` 取证:默认 `prores_ks` 对**每个 slice** 跑 trellis 码控
——先把 `min_quant..max_quant` 每档各做一遍 DCT/熵估算,噪声帧还要从 `max_quant+1`
起逐档线性扫到能塞进 `bits_per_mb` 为止(4K 噪声帧常见 20~40 档),最后才做一次真正
的 `encode_slice`。所以编码耗时远高于实际编码本身,且 DNG 原始帧噪声越大越慢。

**做法(构建期补丁,不改 JNI/spec 契约)**:`scripts/patches/ffmpeg-6.1.6-prores-fast-rc.patch`
由 `scripts/build-ffmpeg-android.sh` 在 FFmpeg clone+pin 校验后幂等 `git apply`:
- 从画面均匀抽 16 个满宽 slice 做探测;**先测 `min_quant`**(干净/简单帧 1 轮即命中),
  否则在 `[min_quant+1, 128]` 上二分最小 q 使抽样平均 bits/MB ≤ profile 的 `bits_per_mb`;
- 整帧统一用该 q 编码,跳过逐 slice trellis / overquant 线性扫描;码率预算口径仍是
  prores_ks 自己的 `bits_per_mb`(hq 4K 950 bits/MB),按帧内容自适应;
- `global_quality`(用户/上层强制固定码化)路径保持原语义(`force_quant` 优先,不受影响);
- 旧 prebuilt 缓存没有 `${prefix}/prf-prores-fast-rc` 标记会强制重编;BUILDINFO 记录补丁 sha256。

**宿主实测**(x86_64 4 vCPU,自编 FFmpeg 6.1.6 minimal,`-c:v prores_ks -profile:v hq
-thread_type frame -threads 3`,原始 yuv422p10le 喂入,不是 DNG 端到端):

| 素材 | 默认耗时 | 补丁耗时 | 加速 | 输出大小(默认→补丁) |
|---|---|---|---|---|
| 4096×3072 4 帧 testsrc2 | 5.23 s | 0.62–0.92 s | ~6–8× | 6.80 MB → 6.85 MB(+0.8%) |
| 4096×3072 2 帧 testsrc2+noise40 | 18.0 s | 0.93–1.01 s | ~18–19× | 11.63 MB → 11.53 MB(−0.8%) |
| 1920×1080 30 帧 testsrc2 | 5.36 s | 0.58 s | ~9× | 9.65 MB → 12.07 MB(仍远低于档位预算) |
| 1920×1080 30 帧 testsrc2+noise30 | 24.4 s | 1.17 s | ~21× | 28.82 MB → 27.20 MB(−5.6%) |

解码后与未打补丁输出逐样本对比(合成片):PSNR 4K clean 105.0 dB / 4K noise 78.6 dB /
1080p clean 89.0 dB / 1080p noise 77.9 dB;噪声片相对源码 PSNR 与默认档基本持平
(73.43 vs 73.73 dB)。**未验证/待真机**:arm64 真机 DNG 端到端耗时与 VmHWM 未测;补丁
只改 FFmpeg 源码,需按 §10.7 既有协议做真机 A/B(若异常,删补丁/标记重编即回退)。

### 10.8 验收补充(§9 之外)
- md5 数输出帧数 == zip 帧数;`duration == nb_frames/fps`;容器 `.mov`,
  `prores_ks` profile=`hq`,`pixfmt=yuv422p10le`(按名取,不按数字)。
- 灰卡/白卡中性片对比桌面 LibRaw+ffmpeg 同参数: PSNR ≥ 40dB。
- `nativePreview` 帧下标与首帧转码输出 JPEG 一致;非 DNG zip → 空串 → "不可解析"。
- arm64 1080p60 900 帧 < 20min;4K 900 帧 < 90min(P50 档);900 帧不 OOM(内存分档:1080p ≤400MB / 4K ≤500MB,4096×3072 四线程实测 VmHWM 496MB);取消可用。
- 已有 `.mov`/`.mxf` 回归用例全部保持原结果不变(新增分支不许影响老路径)。
- **条目名兼容(2026-10-04 反馈)**: `frame-#####.dng` / `frame_######.dng` /
  `IMG_####.dng`(大小写不敏感、可带目录前缀)都要能识别;识别不到时 app.log 里要能查到
  zip 的实际条目名前 8 个 + 匹配/回退计数(便于远程定位新导出格式)。

## 11. 阶段 3 GPU 融合色彩与 `HwSurfaceEncoder` 契约(M3.1–M3.4)

### 11.1 `minSdk = 24` 动态加载红线
- `CMakeLists.txt` **禁止**静态链接 `libmediandk.so`、`libandroid.so`、`libvulkan.so`、
  `libEGL.so`(由 `scripts/check-contracts.sh` 校验 `target_link_libraries` 行)。
- 所有 API 26+/33+ 能力一律经 `dlopen(RTLD_NOW | RTLD_LOCAL)` + `dlsym` 运行时探测/加载:
  - `gpu_caps.h`: `probe_gpu_caps()` 进程内只探测一次(magic static),报告
    `libvulkan.so` / `VK_ANDROID_external_memory_android_hardware_buffer` /
    `VK_KHR_sampler_ycbcr_conversion` / `AHardwareBuffer_*` / `eglPresentationTimeANDROID`。
  - `hw_encoder.cpp`: `HwSurfaceEncoder::start()` 在 API < 26、缺符号或编码器拒绝配置时
    返回 `false` 并附错误文本,调用方必须回退现有 FFmpeg/CPU 管线。

### 11.2 SPIR-V 预编译与色彩数值基准(M3.1 / M3.2)
- `app/src/main/cpp/shaders/color_fused.comp` 由 `scripts/compile-shaders.sh` 离线编译为
  `color_fused_spv.h`(不打包运行时 shaderc),`--check` 核对 `source-sha256`。
- `pf_color_ref.h` 提供与 shader 逐项对齐的 C++17 参考实现;宿主门禁
  `scripts/test-gpu-parity.sh` 验证 Apple Log(f32 vs f64 `apple_log_lut16()` max_diff <= 1 LSB)、
  旋转逆 UV、全部 6 个四面体分支与仓库 `sample-luts/*.cube`。
- **跨语言 golden 向量**:`testdata/golden/color_vectors.json` 由 `scripts/gen-golden-vectors.sh`
  编译运行 `scripts/golden_vectors_gen.cpp`(唯一真源 = `pf_color_ref.h`)生成,覆盖 Apple Log OETF、
  ColorGrade v1/v2(3 输入空间)± 基础 LUT 强度混合、四面体 LUT、Hable tonemap、FilmFx
  (vignette/grain/sharpen);C++ 宿主门禁 `test-gpu-parity.sh` 逐条回放,Rust 引擎
  `crates/prf-dng-engine/tests/golden_vectors.rs` 消费同一文件(容差 1e-5),CI 用 `--check`
  防止向量文件过期。GLSL 预览通过 `pf_color_ref.h` 与 `StudioGlRenderer.kt` 的逐式对齐间接约束。

### 11.3 `HwSurfaceEncoder` 与 `EglWindowBridge`(M3.3)
- 源文件:`hw_encoder_abi.h`(纯 C++17 常量/校验/Annex-B 扫描/`HwOutputAssembler` 状态机)、
  `hw_encoder.h` / `hw_encoder.cpp`(运行时加载 `libmediandk.so` / `libandroid.so` / `libEGL.so`)。
- 不耦合 `AVFormatContext`,通过 `HwEncoderCallbacks` 输出:
  - `on_config_data(extradata_annexb)`: 在首帧媒体包前下发 SPS/PPS(H.264)或 VPS/SPS/PPS(HEVC)。
    `HwOutputAssembler` 依次兼容 `INFO_OUTPUT_FORMAT_CHANGED`(`csd-0`/`csd-1`)、
    独立或拆分的 `BUFFER_FLAG_CODEC_CONFIG`、以及缺失两者时的首帧内嵌参数集兜底;
    `CODEC_CONFIG | KEY_FRAME` 同包携带 VCL 时不得丢首帧。
  - `on_packet(pkt)`: 合并 `BUFFER_FLAG_PARTIAL_FRAME` 分片,并强制微秒 PTS 严格单调递增
    (`mono_pts >= 0 && mono_pts > last_pts_us`)。
- 死锁与挂死防护:
  - 输出排空在独立后台线程运行(轮询超时默认 10 ms),避免主线程 `eglSwapBuffers` 与 BufferQueue 互锁。
  - `signal_end_of_stream()` 幂等;EOS 后超过 `eos_stall_limit_us`(默认 5 s)无输出即判失败退出,
    析构自动调用 `finish(cancel=true)`。
- 10-bit 契约: 仅 `kHevc` 允许 `ten_bit=true`;`configure` 或 `EGL 10/10/10/2` 选型失败时
  **禁止静默降级为 8-bit**,必须返回 `false` 交给上层显式决策。
- `EglWindowBridge`: 绑定 `EGL_RECORDABLE_ANDROID(0x3142)`,在每次 `eglSwapBuffers` 前调用
  `eglPresentationTimeANDROID(pts_ns)` 注入精确 PTS。
- JNI 契约(§2)与 37 个 `spec` 键(§3)以 `scripts/check-contracts.sh` 核对为准;与 Vulkan Compute Dispatch 主循环联调
  归入后续 M3.5。

### 11.4 零拷贝策略接缝与 `HwMuxBridge`(M3.4)
- `gpu_pipeline.h`: 以 `PRF_ENABLE_GPU_ZERO_COPY`(默认 `0`,可由 `-PprfEnableGpuZeroCopy=1`
  经 CMake `target_compile_definitions` 开启)门控;按序校验 SPV、编码家族、`.cube` 3D LUT
  (native 读取限 16 MiB)、偶数尺寸、GPU 能力与 API 33+ 10-bit 约束,任一失败均在写容器前安全回退
  FFmpeg/CPU 管线,并按 Apple Log / PQ / HLG / BT.709 正确映射 MediaCodec 色彩空间。
- `hw_mux_bridge.h`: 串行化后台 drain 线程与主线程音频写入对 `AVFormatContext` 的并发访问,
  并在收到 `on_config_data` 并完成 `write_header` 前以有界队列缓存首段音视频包。

## 12. Rust 条带融合 RAW / ZIP64 / ProRes 422 & 4444 / NEON LUT 引擎契约

### 12.1 定位与边界
- 独立 Rust 静态库 crate `crates/prf-dng-engine`(编译产物 `libprf_dng_engine.a`,由
  `scripts/build-rust-android.sh` 交叉编译至 `app/src/main/cpp/prebuilt/<abi>/lib/`),
  经纯 C ABI 头文件 `app/src/main/cpp/prf_dng_rs.h` 接入 `native-lib.cpp`、`preview.cpp` 与 `transcode.cpp`。
- **架构收敛**:`LibRaw` 与 `dngzip.cpp` 已彻底退役;CMakeLists.txt 保留 11 个自有 `.cpp`
  (`native-lib.cpp`/`preview.cpp`/`hw_encoder.cpp` + `transcode.cpp` 及其 7 个按职责拆分的
  `transcode_*.cpp` 子单元),强制链接 `libprf_dng_engine.a`
  (`PRF_REQUIRE_RUST_DNG_ENGINE=ON`, `PRF_HAS_RUST_DNG_ENGINE=1`),同时保持 7 个 FFmpeg 运行时 `.so`,
  当前包含 10 个 JNI 函数与 37 个 `spec` 键(含 `specver` 版本键与 Studio 调色/剪辑/tonemap/fx/audio_map)。

### 12.2 纯 Rust ZIP64 (`dngzip.rs`) + Bayer CFA & LinearRaw 条带融合
- **纯 Rust ZIP64 读取器**(`dngzip.rs`, `prf_rs_dngzip_*`):借用 POSIX `fd` 通过 `FileExt::read_at`
  (`pread64`) 并发零拷贝按帧读取,支持 >4 GiB ZIP64、自然序帧排序、`audio.wav` 提取、STORE 与
  纯 Rust RFC 1951 raw DEFLATE(9-bit L1 Huffman LUT + 256 KiB 分块流式读)+ Slice-by-4 IEEE CRC-32
  校验,零外部 crate、零 `libz` 链接依赖。
- **Bayer CFA & LinearRaw 双支持**:单帧 DNG 经 TIFF/IFD 解析(`Photometric=32803` Bayer CFA 与
  `Photometric=34892` 3 通道/单通道 LinearRaw,如 Apple ProRAW / Expert RAW / Pixel DNG)→
  多线程并行 Lossless JPEG(`Compression=7`, 1/2/3/4 分量快路径)或未压缩打包(`Compression=1`,
  8/10/12/14/16-bit)解包进复用的单帧缓冲 → rayon 按 16 行宏块条带在 L2 缓存内融合执行:
  1. Bayer 路径:AArch64 NEON 8 像素并行归一化 + `FAST` 2×2 半尺寸 / `BALANCED` 5×5
     Malvar-He-Cutler NEON / `FINE` 5×5 方向自适应 Hamilton-Adams + 色差插值全尺寸去马赛克;
     LinearRaw 路径:直接按通道归一化(或 `FAST` 2×2 盒式降采样),跳过马赛克插值;
  2. Camera / Auto / D65 白平衡、`adjust_maximum(thr=0.75)` 与 3×3 `ColorMatrix` → sRGB / Rec.2020;
  3. AArch64 NEON 无分支全精度 float32 Apple Log OETF 与进程级 LRU 缓存的 `.cube` 3D LUT 四面体插值;
  4. AArch64 NEON 10-bit YUV422 / YUV444 / YUV420 / NV12 / GBRP16LE 转换;
  5. AArch64 NEON / 便携 8×8 FDCT + SMPTE RDD 36 Apple ProRes 422 (`apco`/`apcs`/`apcn`/`apch`)
     与 ProRes 4444 (`ap4h`, 4:4:4) 码流封装。
- 普通视频(MP4/MOV/MKV/MXF)亦共用同一套 Rust 引擎的 NEON 原地 YUV `.cube` 3D LUT (`video_lut.rs`)
  与 10-bit YUV→ProRes 422/4444 编码器 (`prf_rs_encode_yuv_prores`),彻底告别 `prores_ks` 与 CPU `lut3d`。

### 12.3 RAW 转码与预览路径
- **ProRes 422 / 4444 直出**(`use_rust_prores`):`src=dngzip|mcraw` 且目标为 ProRes 422
  (`proxy`/`lt`/`standard`/`hq`) 或 ProRes 4444 (`4444` 无 Alpha)时,首帧预检并缓存 `seed_rs_pkt`,
  直出 `icpf` 包写入 FFmpeg MOV muxer。
- **H.265 / H.264 / VP9 YUV 直出**(`use_rust_yuv`):经 `prf_rs_decode_{dng,mcraw}_yuv` 将条带融合结果
  直接写入可复用 `AVFrame` 平面喂给 MediaCodec / FFmpeg 编码器。
- **GBRP16LE 兜底与预览**(`prf_rs_decode_{dng,mcraw}_gbrp16`):单帧预览(`preview.cpp`,内置进程级
  `.cube` LUT 缓存)与极少数需经 `AVFilterGraph` 的路径(如 `.3dl` LUT 或 `yuva444p10le`)统一由 Rust
  输出 16-bit `GBRP16LE`,与主路径色彩 100% 同源,彻底零 LibRaw 依赖。

### 12.4 MotionCam `.mcraw` 原生容器直读契约
- **容器与压缩支持**:`crates/prf-dng-engine` 内置零外部依赖 `.mcraw` v3 (`"MOTION "\x03`) 容器读取器
  (`mcraw.rs` / `mcraw_json.rs` / `mcraw_codec.rs`),通过借用 POSIX `fd` 的 `FileExt::read_at`(`pread64`)
  实现线程安全并发按帧随机读(不关闭调用方 `fd`),支持:
  - 现行 `CompressionType=7`(前导 `bits`/`refs` 偏移前缀和 + Rayon 4 行条带并行 + AArch64 NEON
    8-lane 位解包与 `vst2q_u16` Bayer 交错)、旧版 `CompressionType=6`(Legacy)与未压缩
    `raw16`/`raw10`/`raw12`;
  - 容器与逐帧 JSON 元数据(`colorMatrix1/2`、`forwardMatrix1/2`、`calibrationMatrix1/2`、
    `blackLevel`/`dynamicBlackLevel`、`whiteLevel`/`dynamicWhiteLevel`、`asShotNeutral`、
    `sensorArrangment`/`sensorArrangement`、`originalWidth`/`originalHeight`、`lensShadingMap`)
    直接组装 `DngMetadata`,跳过 DNG/TIFF 与 LJpeg 解码;
  - 可选 2D 镜头暗角/偏色校正(`LensShadingMap`):按 `originalWidth×originalHeight → width×height`
    中心裁切映射双线性插值 Camera2 `[R, Gr, Gb, B]` 增益图(归一化最小增益 `= 1.0` 保中心曝光与高光纯白),
    在 AArch64 NEON 上按网格区间线性递增零查表融合进 Bayer 归一化;自动尊重容器 `disableShadingMap=true`,
    并支持用户经 `src=mcraw` / `src=mcraw_noshade` 与预览 `dngMap | 0x100` 实时开关;
  - 内嵌音频流(`AUDIO_INDEX` + `AUDIO_DATA` int16 / `AUDIO_DATA_F32` float32)按首帧与音频首块
    纳秒时间戳对齐后合成内存 RIFF/WAV 交给既有 FFmpeg `mem_io_open_input` 混流;
  - 帧纳秒时间戳导出真实 `duration_us` 与精确 `fpsnum/fpsden`(标准帧率 ±0.15% 对齐,非标相机帧率
    保留三位小数比例确保长视频音画零漂移)。
- **全链路接入(零契约新增)**:
  - `native-lib.cpp`(`nativeInfo`)与 `preview.cpp`(`nativePreview`)先探 8 字节 `"MOTION "\x03` 魔数,
    分别走 `prf_rs_mcraw_open_fd` 探测与 `prf_rs_decode_mcraw_gbrp16` 半尺寸单帧预览;
  - `transcode.cpp` 复用既有 `src` spec 键接收 `src=mcraw` / `src=mcraw_noshade`(现有 37 个
    spec 键、11 个 `.cpp`、10 个 JNI 函数; `nativeInfo` 新增 `audio_tracks` 描述多音轨信息),支持 ProRes 422/4444 直出、H.265/H.264/VP9 YUV 直出
    以及经 Rust `GBRP16LE` → `AVFilterGraph` 的完整 RAW 滤镜回退(如 `.3dl` LUT,保持 RGB 域套
    LUT、`out_color_matrix=bt2020(nc)` 与无冗余 `fps`),Kotlin 侧 `HomeViewModel` / `SpecBuilder`
    / `HomeScreen` 将 `.mcraw` 纳入探测白名单与 RAW 参数卡,并保留 `ORIG` 原帧率档位。
