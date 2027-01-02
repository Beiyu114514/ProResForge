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
- `engine/FFmpeg.kt`: §2 契约(JNI 声明与 fd 助手);spec 字符串由 `engine/SpecBuilder.kt` 生成
  (键名常量来自生成的 `engine/SpecKeys.kt`,单一清单 `spec/spec_keys.json`,37 键,首行 `specver=1`;
  生成与校验见 §3)。
  bitrate 换算: H.264/H.265 rc=bitrate,bitrate = tier 对应 `Mbps * 1080p 折算 * 像素比 * fps比`;
  公式:`bps = baseMbps * (w*h)/(1920*1080) * (fps/30)`;CRF 档见 FormatSpec。
     ProRes 母版档: w/h 保持,crf 忽略(prores_ks 无crf),profile 按名取 `hq`/`4444`
   (真实枚举 PROXY=0,LT=1,STANDARD=2,HQ=3,4444=4,别用数字),lutint 照常。
- `engine/JobBus.kt`: object,`StateFlow<Map<String, JobRecord>>` +
  `fun enqueue(list: List<JobSpec>): List<String>`(返回生成的任务 id,供启动服务
  失败时回滚)+ `fun removeQueued(ids)`(仅移除仍 QUEUED 的记录,K-04 回滚用)+
  `fun cancel(id)` / 前台通知取消当前任务(广播 → Service → `JobBus.cancel(JobBus.currentId.value)`),
  队列串行执行由 Service 驱动。**P2 队列恢复**:任务 id 随快照持久化,支持
  `setQueuePersistence(listener)`(非终态集合变化回调 QUEUED/RUNNING 快照)、
  `restore(entries)`(恢复为 QUEUED、按给定顺序追加、已存在 id 跳过、幂等)与 `hasQueued()`。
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
  另管理待执行队列快照 `filesDir/pending_jobs.json`(P2 队列恢复):`updatePending(list)` 合并异步落盘
  (tmp+rename)、`loadPending()` 读取(坏档同样备份 `.corrupt-<时间戳>`);DTO 为 `data/PendingJob.kt`
  (`PendingJob.from(id, state, spec)` / `toSpec()`;只允许 QUEUED/RUNNING,字段与 JobSpec 一一对应)。
- `ProResForgeApp.kt`: `Application.onCreate` 先 `loadPending()` 再注册 `JobBus.setQueuePersistence`
  (顺序不可反:先注册会用空快照覆盖待恢复文件),把非终态任务 `JobBus.restore(...)` 后尝试启动
  `TranscodeService` 续跑(Android 12+ 后台 FGS 限制失败时保留 QUEUED,`MainActivity.onResume` 调
  `ProResForgeApp.resumePendingQueueIfNeeded` 再试)。RUNNING 快照恢复为 QUEUED 重跑,输出 fd 以
  `rwt` 打开截断旧半成品;`HomeViewModel.onFilesPicked` 对选中的输入 URI 调
  `takePersistableUriPermission(READ)` 以便跨进程重开。LUT 暂存文件若已被系统清理则恢复后任务按
  「LUT 无效」失败并清理输出(已知边界)。
- `data/OutputDir.kt`: SAF `OpenDocumentTree`(初始指向真实存在的 `primary:Movies/ProResForge`,
  若 MediaStore 查不到则交给系统选择器),持久化权限;`suspend fun outputUriFor(name): OutputDoc?`(B8:
  是 suspend;`OutputDoc(uri, name)` 里 name 取 provider 侧实际采用名,个别 provider 会自行去重);
  批量用 `suspend fun outputDocsFor(names): List<OutputDoc?>`(目录枚举一次,失败项为 null,
  调用方回滚用 `suspend fun deleteCreated(docs)`,L-新B);输出命名 `原名`(去掉旧扩展名,
  截到 60 字符)+ format 扩展名,重名在同一次批量入队内也追加 ` (2)`…`(99)`,之后退化为时间戳。
- UI(Compose Material3,默认中文,英文见 `values-en/`): MainActivity → AppNav(底部 4 tab: 转码/剪辑/任务/历史) →
  HomeScreen(多选文件 + 信息卡 + 格式 + 质量 + 缩放帧率 + LUT(含前后对比缩略图,调用 nativePreview)+ 音频 + 输出目录 + 开始按钮)
  / StudioScreen(编辑工作台,拆分文件 StudioMonitor/StudioTimeline/StudioPanelsColor/StudioPanelsEdit/
  StudioShared/StudioDialogs)/ JobsScreen / HistoryScreen(打开、分享、重试)。`ui/HomeViewModel.kt`: activity scope,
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

## 10. DNG 序列 zip / MotionCam `.mcraw` 专项契约

> **现状**：ZIP64/DEFLATE 容器读取、Bayer CFA & LinearRaw 解码、Apple Log OETF、`.cube` 3D LUT 与
> ProRes 422/4444 编码全部由内置 Rust 静态库 `crates/prf-dng-engine` 承担（见 §12）；`LibRaw` 与
> `dngzip.cpp` 已彻底移除。
> **历史归档**：原 §10 引言（否决路线）、§10.1（为什么不用 FFmpeg demuxer）、§10.2（`dngzip.cpp`/LibRaw
> 实现）、§10.3（LibRaw 转码管线）、§10.7 的动机/实测/死锁复盘/P1-1·P1-3 矩阵/prores-fast-rc 基准已整体
> 迁至 [`docs/history/raw-pipeline-libraw-archive.md`](history/raw-pipeline-libraw-archive.md)（保留原小节
> 编号）。代码注释里出现的 §10.1–§10.3 / §10.7.x 均指该历史文档；现行契约见 §10.4–§10.8 与 §12。

输入是 MotionCam 导出的 DNG 序列 `.zip`（`frame-*.dng`，未命中时回退全部 `.dng`，可含 `audio.wav`）以及
MotionCam `.mcraw` 原生容器。整条链不落临时文件、不解压到 cacheDir、全程内存并借用 SAF fd：容器读取与
像素解码均由 Rust 引擎完成（§12.2 / §12.4），native 只负责管线编排、LUT/滤镜回退与封装。

### 10.4 RAW 解码参数与 Apple Log 契约（spec `dngq` / `dngcolor` / `dngmap`）

| spec | 现行语义（Rust 引擎） |
|---|---|
| `dngq=0` 快速 | 2×2 半尺寸（LinearRaw 为盒式降采样） |
| `dngq=1` 均衡（默认） | 5×5 Malvar-He-Cutler 全尺寸 |
| `dngq=2` 精细 | 5×5 方向自适应 Hamilton-Adams + 色差插值全尺寸 |
| `dngcolor=camera`（默认） | 相机/机身白平衡 |
| `dngcolor=auto` | 灰世界自动白平衡 |
| `dngcolor=d65` | 固定日光（增益全 1） |
| `dngmap=none`（默认） | 线性，sRGB 输出 |
| `dngmap=applelog` | Rec.2020 线性 + Apple Log OETF（输出流标记 `bt2020nc`/`bt2020`/`transfer=unknown`） |
| 三者通用 | 16-bit 管线；RAW 路径不做自动提亮；`.mcraw` 可选 `LensShadingMap` 校正（`src=mcraw` / `mcraw_noshade`） |

**Apple Log OETF 编码函数**（Apple 白皮书 2023-09 公开常数，不可改动；与 colour-science、
AMPAS IDT CTL 三方一致）：

```
P = γ·log2(R+β)+δ    若 R ≥ Rt
P = c·(R−R₀)²        若 R₀ ≤ R < Rt
P = 0                若 R < R₀

R₀=−0.05641088  Rt=0.01  c=47.28711236  β=0.00964052  γ=0.08550479  δ=0.69336945
```

- 输入 R 为场景线性反射率（0.18 = 18% 灰卡），白点归一（clip white = 1.0），不需要曝光偏置。
- 反函数（验证/回归用）：`R = 2^((P−δ)/γ) − β`（P ≥ Pt）；`R = sqrt(P/c) + R₀`（0 ≤ P < Pt）；
  `Pt = c·(Rt−R₀)² ≈ 0.2085`。
- 数值锚点（回归期望值，16-bit 码；**核对口径**：输入先按 `round(R·65535)` 量化为 16-bit
  码 x、以 `x/65535` 进曲线，输出按 `round(P·65535)` 取码。容差 ±1 LSB）：

| 输入码 x | R = x/65535 | P（Apple Log 出） | 期望 16-bit 码 | 备注 |
|---:|---|---|---:|---|
| 0 | 0.0 | 0.150476 | 9861 | 抛物线上缘（黑位抬起，符合 Apple 设计） |
| 655 | ≈0.01（Rt） | 0.208522 | 13665 | 两段在此连续 |
| 11796 | ≈0.18 | 0.488269 | 31999 | 18% 灰锚点（白皮书/colour-science 一致） |
| 65535 | 1.0 | 0.694553 | 45518 | clip white；曲线全程 ∈[0,1] 不削顶 |

`scripts/applelog-curve-check.sh`、Rust `color.rs` 单元测试与宿主 C++ 测试同时校验
`apple_log_lut16()` 的 4 个锚点与单调性；`testdata/golden/color_vectors.json` 覆盖 Apple Log、
ColorGrade、LUT、Hable、FilmFx 的跨语言向量（§11.2）。

### 10.5 预览（`preview.cpp`）

`nativePreview` 对普通容器走 avformat seek → 解码一帧 → 可选 LUT/缩放 → MJPEG；输入前 8 字节命中
`PK\x03\x04`（DNG zip）或 `"MOTION "\x03`（`.mcraw`）时走 Rust 单帧解码分支（`atUs` 语义变为
**0 基帧号**，zip 按帧解包、`.mcraw` 走半尺寸单帧解码），不进 avformat。失败返回空/`null` 由 UI
显示无预览，**不新增 JNI 签名**（§2 是契约）；分支诊断走 `av_log`。

### 10.6 Kotlin / UI

- 文件选择器 mime 含 `application/zip`、`application/x-zip-compressed`、`.mcraw` 等；探测白名单与
  RAW 参数卡同时覆盖 DNG zip 与 `.mcraw`。
- `MediaFacts` 含 `frames`（RAW 帧数）与 `isDngZip` / `isMcraw`；RAW 源 `fpsnum/fpsden=0` 时
  `FpsMode.ORIG` 不可用，强制用户选帧率（默认 25；`.mcraw` 从容器时间戳取真实帧率）。
- `SpecBuilder.buildSpec` 对 RAW 源写 `src=dngzip|mcraw|mcraw_noshade`、`dngq` / `dngcolor` / `dngmap`；
  热控/外部策略需要限流时写 `dngthreads`（§3；37 键清单见 `spec/spec_keys.json`）；`dngdepth` 不暴露。
- 宽或高 > 4096 时 UI 明确告警（6K/8K 内存风险）；自然排序遇零填充位数不一的混杂命名时退回字典序
  并在 UI 提示。

### 10.7 并行解码（`dngframeq.h`）现行契约摘要

- `DngFrameQueue`（仅头文件，`app/src/main/cpp/dngframeq.h`）是 RAW 帧读取/解码的跨线程有界队列：
  生产者工作线程按序派号解码，消费者（主线程）严格按帧号顺序 `next()` 取帧；失败立即传播
  （`m_failed` + 错误信息，绝不静默跳帧）；`cancel()` 唤醒两侧条件变量；生产者线程用显式 8MB 栈
  pthread 创建（不依赖 Android 默认 1MB 栈），`pthread_attr_*` 任一失败即 fail-fast。
- `next()` 返回码：`0`（kNextOk 成功）、`1`（kNextCancelled 已取消）、`2`（kNextDrained 正常取空）、
  `<0` 失败；`start()` 返回 `false` 表示线程未起来（原因走 `last_error()`），调用方置 result=2 结束。
- 定参（`dngthreads` / `dngdepth`，0 = 自动）：线程数按 `/proc/meminfo` `MemAvailable` 推导的预算
  （35%，夹取 `[384MiB, 1.5GiB]`，读不到回退 1GiB）反推，自动值封顶 4 且不超过 `cores-1`；显式
  `dngthreads>0` 优先并钳制到 `[1,16]` 与 `cores`；预取深度默认 2（depth=1 退化为串行，`<2` 抬到 2、
  `>8` 钳到 8）；单核设备降级 1 线程。
- 历史背景、实测矩阵、死锁复盘与补丁基准见 `docs/history/raw-pipeline-libraw-archive.md`（原 §10.7.1–§10.7.4）。

### 10.8 验收补充（§9 之外）

- 输出 `.mov`（Rust ProRes 422 HQ `apch` / `yuv422p10le`，或 4444 `ap4h`）；输出帧数 == 源序列帧数；
  `duration == nb_frames/fps`（与 README 验收口径一致）。
- 灰卡/白卡中性片与标准色彩参考（Apple Log 锚点、Rec.709/Rec.2020 矩阵）校验通过（PSNR ≥ 40dB）。
- `nativePreview` 帧下标与首帧转码输出 JPEG 色彩同源；非 DNG zip → 空串 →「不可解析」。
- 取消在帧边界生效并清理残片；4K 900 帧不 OOM；已有 `.mov`/`.mxf` 回归用例保持原结果不变。
- 条目名兼容：`frame-#####.dng` / `frame_######.dng` / 带目录前缀的 `frame_*.dng` 均可识别；
  识别不到时 `app.log` 记录 zip 条目名前 8 个 + 匹配/回退计数（便于定位新导出格式）。

## 11. 阶段 3 GPU 融合色彩与 `HwSurfaceEncoder` 契约(M3.1–M3.4)

> **状态提示**:§11 所述 GPU 零拷贝路径为**实验/预留接缝**,默认 `PRF_ENABLE_GPU_ZERO_COPY=0`;
> 即使 opt-in 开启,M3.5 Vulkan Compute Dispatch 后端尚未接入并固定回退到 FFmpeg/CPU 管线。
> 各实验特性的默认状态、开关与测试覆盖见 [`docs/EXPERIMENTAL.md`](EXPERIMENTAL.md)。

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
