# ProResForge · 转码炉

[![Release](https://img.shields.io/github/v/release/Beiyu114514/ProResForge?label=Release)](https://github.com/Beiyu114514/ProResForge/releases)
[![License](https://img.shields.io/badge/license-MIT%20source%20%2F%20GPL--3.0%20APK-informational)](#6-许可与合规)
[![Platform](https://img.shields.io/badge/platform-Android%2024%2B-informational)](https://github.com/Beiyu114514/ProResForge/releases)
[![隐私](https://img.shields.io/badge/%E9%9A%90%E7%A7%81-%E9%9B%B6%E4%B8%8A%E4%BC%A0-success)](PRIVACY.md)

把 **MotionCam 拍摄 RAW（`.mcraw` / DNG 序列 zip）与 Apple ProRes（`.mov` / `.mxf`）** 在 Android 手机上直接进行
**实时 60fps 剪辑调色**，并转码为 **H.264 / H.265 / VP9 / ProRes 母版**；支持把一级调色与 **3D LUT（`.cube` / `.3dl`）**
烘焙进画面或导出为通用 `.cube` 文件（33³ / 65³）。

当前应用底部为 4 个 Tab（Compose Material3 暗房主题，默认中文 / 英文 `values-en`）：

| Tab | 主要能力 |
|---|---|
| 转码 | 多选文件 / RAW 探测、输出格式与质量、缩放 / 帧率、LUT（前后对比缩略图）、音频、输出目录、开始入队 |
| 剪辑（Studio） | GLES 3.0 60fps 实时预览、RAW 线性显影、ColorGrade v2（Lift/Gamma/Gain 色轮 + 曲线）、HDR→SDR Hable、FilmFx、3D LUT / 预设 / `.cube` + `.recipe.json` 边车、裁剪 / 构图 / 变速 / 音频波形淡入淡出、示波器 / False Color / 斑马纹 / A/B 对比 |
| 任务 | 前台服务队列进度、单个 / 整队取消、清除已完成；进程被杀后未完成任务自动恢复（`pending_jobs.json`） |
| 历史 | 打开 / 分享 / 重试、复用完整剪辑与调色配方、开源许可与隐私说明 |

<details>
<summary>早期 3 Tab 界面截图（历史存档，不含「剪辑」Tab；新版 4 Tab 截图待真机补拍）</summary>

| 首页 | 任务页 | 历史页 |
|:---:|:---:|:---:|
| ![Home](docs/store-media/01-home.png) | ![Jobs](docs/store-media/02-jobs.png) | ![History](docs/store-media/03-history.png) |

</details>

- 硬件编码优先(`h264_mediacodec` / `hevc_mediacodec`),软件兜底(`libx264` / `libx265`)
- **剪辑与调色工作台（Studio Tab）**：GLES 3.0 实时 60fps 预览（普通视频走 MediaCodec 零拷贝 OES；`.mcraw` / DNG ZIP / ProRes 走常驻 RGBA16F 会话）
- **MotionCam RAW 线性显影与 ColorGrade v2**：曝光 EV / 色温 / 色调在未截断线性传感器空间（Apple Log / sRGB OETF 之前）生效；内置 **Lift / Gamma / Gain 三向色轮**与 **Fritsch-Carlson 单调三次 Hermite RGB/Luma 色调曲线**（`v1`/`v2` 跨 Rust、C++ 与 GLSL 三端数值一致），可叠加 3D LUT 并导出 33³/65³ 复合 `.cube`
- **实时专业示波器与对比**：直方图、亮度波形、RGB Parade、**Rec.709 矢量示波器（含 123° I-line 肤色线与 75% 靶点）**、**False Color IRE 伪色曝光图**、过曝斑马纹、A/B 拖动分屏、按住看原片
- **单片段剪辑、音频波形与配方边车**：Trim 入出点、**时间线音频波形条与可拖拽淡入/淡出包络手柄**（纯 Kotlin `MediaExtractor`）、裁切/比例/旋转/翻转/拉直、0.25x–4x 变速（RAW 支持 `CONFORM_FPS` 无损慢放）、音频增益/静音、预设持久化，以及 **Recipe Sidecar（`.cube` + `.recipe.json`）成对导出、导入与跨片段复制/粘贴属性**
- **HDR→SDR Hable 色调映射与 FilmFx**：普通容器 PQ / HLG BT.2020 源可一键映射为 BT.709 SDR（203 nits 参考白 / 1000 nits 峰值，Hable filmic 曲线 + 高光去饱和）；**FilmFx 胶片质感**提供暗角（-100%..+100%）、随帧变化胶片颗粒（0–100%）与轻度锐化（0–100%），GLSL 预览与 C++ 导出逐式对齐并写入输出色彩标签
- **预设 LUT 保护与恢复**：用户调色预设绑定基础 LUT 与强度；应用预设自动恢复暂存 LUT（本地缺失时显式提示且不清空当前 LUT），`pruneUnused` 保护活跃任务 / 当前 LUT / 用户预设引用的 LUT，预设胶囊以圆点区分可用/缺失
- **多音轨映射**：`nativeInfo` 输出 `audio_tracks`（流索引 / 编码 / 声道 / 采样率 / 语言），Studio 音频面板多选胶囊（最多 16 轨）并生成 `amap`；额外轨按主策略独立 `copy`（含 `aac_adtstoasc` bsf）或 `swr→AAC`，裁剪 / 增益 / 变速 DSP 同步生效
- 批量队列:一次选多个文件,后台前台服务逐个转码,通知栏进度,可取消
- SAF + `detachFd` + `pread/pwrite` 自定义 AVIO:**不拷贝、不占双倍空间**,G 级文件也直接读
- 全 FFmpeg 6.1 本地交叉编译,无任何远程依赖、无隐私上传

## 0. 下载安装

从 [**GitHub Releases**](https://github.com/Beiyu114514/ProResForge/releases/latest) 获取:

| 产物 | 说明 |
|---|---|
| `ProResForge-<版本>.apk` | release 签名直装包,双 ABI(arm64-v8a + armeabi-v7a),约 52 MiB |
| `ProResForge-source-<版本>.zip` | 对应 tag 的完整源码快照(GPL 对应源码,含构建脚本与版本 pin) |

- 要求 Android 7.0+(API 24);arm64 为主目标,32 位设备未经广泛测试
- 下载后核对 SHA-256(发布页附),手机上直接安装(需允许「未知来源」)
- 当前渠道只发 GitHub Releases,不上架 Google Play。
  二进制分发同样走 Releases 而非 GitHub Packages(registry 形态不适配 APK 直发,
  没有为纯二进制引入 Maven/容器包装的必要)

## 1. 功能一览

| 能力 | 说明 |
|---|---|
| 输入 | ProRes 422 / 422 HQ / 422 LT / 422 Proxy / 4444 / 4444 XQ(.mov / .mxf / .mp4 通用) |
| 输入 | **MotionCam `.mcraw` 原生直读 / DNG 序列 zip(Bayer CFA & LinearRaw)** → Rust NEON 条带融合解码;可选线性或 Apple Log / Rec.2020 |
| 输出 | MP4·H.264 · MP4·H.265(可选 10bit) · WebM·VP9 · MOV·ProRes 422(HQ) 母版 |
| 质量 | 三档预设(高/中/低)→ CRF/CQ;约 20 种分辨率/帧率选项(原始、1080p、720p、50%、25%、60/30/24fps) |
| 剪辑/调色 | **Studio 工作台（第 4 Tab）**：Trim 裁剪 + **音频波形条与淡入/淡出拖拽手柄**、裁切/旋转/镜像/拉直、0.25x–4x 变速与 RAW `CONFORM_FPS` 慢放、音频增益/静音、RAW 线性 EV/WB + **ColorGrade v2（Lift/Gamma/Gain 三向色轮 + RGB/Luma 单调三次曲线）**、**HDR→SDR Hable 色调映射**与 **FilmFx（暗角 / 胶片颗粒 / 锐化）**、Undo/Redo、跨片段复制/粘贴属性（`RecipePasteMask`）与批量同步 Look |
| 示波器 | GLES 3.0 双缓冲 PBO 异步回读：**直方图 / 亮度波形 / RGB Parade / Rec.709 矢量示波器（123° 肤色线与 75% 靶点）**、**False Color IRE 伪色曝光图**、过曝斑马纹、高光/暗部裁切占比、A/B 分屏与按住对比原片 |
| LUT / 配方 | `.cube`(3D,任意点数)、`.3dl` 导入与强度 0–100%；**自定义 `.cube`（33³/65³，Apple Log / Rec.709 / Working）**与 **`.recipe.json` 配方边车成对导出/导入**（含 SHA-256 指纹与去 PII 元数据）、调色预设保存与**关联 LUT 自动恢复 / 防误删保护** |
| 音轨映射 | `nativeInfo` 枚举 `audio_tracks`；Studio 音频面板多选映射（最多 16 轨，`amap` 流索引列表）；额外轨按主策略独立 `copy`（含 `aac_adtstoasc` bsf）或 `swr→AAC`，裁剪 / 增益 / 变速 DSP 同步生效 |
| 其它 | 输出 moov 前置(faststart)、队列可取消(整队取消/单个任务取消)、历史记录（含剪辑配方复用）、分享输出 |

## 2. 架构

```
┌─────────────────────────── 手机端 App(com.proresforge.app) ──────────────────────────┐
│ Compose UI(转码 Home / 剪辑 Studio / 任务 Jobs / 历史 History)                          │
│   ├── HomeViewModel:SAF 选文件 → MediaProbe → 配方与 per-clip EditRecipe → JobBus       │
│   ├── StudioViewModel:GLES 3.0 实时调色(v2 色轮/曲线 + Hable/FilmFx) + 示波器 + 边车导出 + 波形缓存 │
│   │     ├── HwVideoPlayer (MediaCodec → SurfaceTexture OES, 60fps 零拷贝)               │
│   │     ├── NativeRawPlayer (常驻会话 → RGBA16F 3 帧环, 暂停自动高分精解)               │
│   │     └── AudioWaveformExtractor (纯 Kotlin MediaExtractor/MediaCodec 128 桶峰值)     │
│   └── TranscodeService(前台服务,foregroundServiceType=mediaProcessing)                 │
│         ├── contentResolver.openFileDescriptor(...).detachFd()   ← 零拷贝 IO            │
│         ├── FFmpeg JNI(libffmpeg-transcode.so, 10 个入口 / 37 个 spec 键)               │
│         │     nativeRun / nativeInfo / nativePreview / nativeCancel / Studio* / BakeLut │
│         └── JobStore(kotlinx.serialization, filesDir/jobs.json, 含 editRecipe)          │
└───────────────────────────────────────────────────────────────────────────────────────┘
                    │ JNI(参数:输入 fd、输出 fd、spec k=v 串)
                    ▼
┌────────────────── Native Engine (C++17 + FFmpeg 6.1 + Rust NEON) ──────────────────┐
│ 自定义 AVIOContext(pread/pwrite/seek) + AMediaCodec Surface 硬编桥(dlopen)          │
│   普通视频: avformat → avcodec(4 线程解码) → avfilter(autorotate/scale/fps)        │
│            + HDR→SDR Hable tonemap / FilmFx(暗角/颗粒/锐化) / Rust NEON 3D LUT(非 .cube 回落 lut3d) │
│   RAW 序列(.mcraw / DNG zip): crates/prf-dng-engine 纯 Rust ZIP64/DEFLATE/mcraw    │
│            → NEON 条带融合解马赛克(Bayer/LinearRaw) + Apple Log + .cube 3D LUT     │
│   编码输出: h264_mediacodec ─失败→ libx264 │ hevc_mediacodec ─失败→ libx265         │
│            libvpx-vp9 │ Rust ProRes 422/4444 (SMPTE RDD 36) │ aac                  │
│   音频 copy(bsf)/swr→AAC(含 amap 多轨映射); 单遍 moov 预留 + faststart; 进度/取消   │
└────────────────────────────────────────────────────────────────────────────────────┘
```

跨模块唯一契约:`docs/INTERFACES.md`(JNI 签名、spec 键名、数据类、Manifest 权限)。

## 3. 构建(约 3 步)

### 3.1 准备
- Android Studio(建议 Ladybug+,AGP 8.7+)或命令行 Gradle 8.9 + JDK 17
- Android NDK **27.0.12077973**(SDK Manager → NDK;CMake 3.22.1 会随构建自动下载)
- 交叉编译机:Linux/macOS + `cmake pkg-config make git yasm perl python3`

### 3.2 编译 FFmpeg(约 20–40 分钟,8 核)

```bash
export NDK=/path/to/android-ndk-r27        # 或设置 ANDROID_NDK_HOME
bash scripts/build-ffmpeg-android.sh       # 默认 arm64 + arm,生成 app/src/main/cpp/prebuilt/<abi>/{include,lib}
# 只编一个 ABI:
bash scripts/build-ffmpeg-android.sh arm64
# 注:部分文件系统(sdcard/exFAT)不保存可执行位,直接用 bash 调用最稳;若./方式失败,先 chmod +x
```

脚本会交叉编译 x264 / x265 / vpx,再构建 FFmpeg 6.1(`--enable-gpl --enable-version3
--enable-libx264 --enable-libx265 --enable-libvpx --enable-mediacodec --enable-avfilter`),
再配合 `bash scripts/build-rust-android.sh` 交叉编译 Rust 静态引擎 `libprf_dng_engine.a`,
按 ABI 装到 `app/src/main/cpp/prebuilt/`。CMakeLists.txt 检测不到产物会给出明确 `FATAL_ERROR` 提示。

### 3.3 构建 APK

```bash
# Android Studio:Open 本目录 → 等 Gradle Sync → Run
./gradlew :app:assembleDebug               # wrapper 已随仓库提供(Gradle 8.9)
                                         # 产物 app/build/outputs/apk/debug/app-debug.apk
```

Release 需自行配签名;当前 `versionName 1.2.0-beta.4`,未开混淆(proguard-rules.pro 只保 JNI 类)。
ABI 同时打进 `arm64-v8a + armeabi-v7a`;单 ABI 瘦身见 `app/build.gradle.kts` 中的
`defaultConfig.ndk.abiFilters`。

> `.so` 打包无需手工操作:`app/build.gradle.kts` 的 `syncFfmpegJniLibs`(Sync 任务)会把
> CMake 链接图所需的 FFmpeg 运行库从 `src/main/cpp/prebuilt/<abi>/lib/` 展平成
> AGP 的 `jniLibs/<abi>/` 布局再进 APK
> ——也就是说 **3.2 必须先跑**,否则 CMake 配置阶段直接 `FATAL_ERROR`。

### 3.4 契约自检(改 native/文档后跑一遍)

```bash
bash scripts/check-contracts.sh
```

代码是契约的唯一真源:`docs/INTERFACES.md` 是它的投影。该脚本核对 JNI 入口数(10 个)、
CMake 源清单(11 个 `.cpp`,含 transcode 按职责拆分的子单元,禁止静态链接 API 26+ 图形/媒体库)、FFmpeg 运行库清单(7 个,含 `postproc`)、
ProRes profile「按名取」有无回潮、spec 键(37 个,含 `specver` 与 Studio 扩展键 `trim`/`crop`/`xform`/`speed`/`grade`/`again`/`tonemap`/`fx`/`amap`)是否与 `strspec.h`/§3 表一致 —— 任一不符即退出码 1,防文档再次漂移。

### 3.5 测试与 CI 门禁

- **纯 JVM 单测**：`./gradlew :app:testDebugUnitTest`（`app/src/test`，覆盖 data/engine/studio 逻辑）
- **宿主 C++/着色器门禁**：`scripts/test-host-cpp.sh`、`test-gpu-parity.sh`、`test-hw-encoder.sh`、`test-m34-bridge.sh`（ASan/UBSan）
- **Rust 引擎**：`cd crates/prf-dng-engine && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --release`
- **跨语言色彩 golden 向量**：`testdata/golden/color_vectors.json` 由 `bash scripts/gen-golden-vectors.sh` 从唯一参考实现 `pf_color_ref.h`（与 GLSL 预览逐式一致）生成；C++ 宿主门禁 `test-gpu-parity.sh` 与 Rust 测试 `tests/golden_vectors.rs` 消费同一份文件，CI 用 `--check` 阻止向量过期
- **spec 协议与单一清单**：`spec/spec_keys.json` 是 spec 键名的唯一真源，`python3 scripts/gen-spec-keys.py` 生成 `strspec.h` 的 `SpecKeys`/`kAll`、Kotlin `engine/SpecKeys.kt` 与 `docs/INTERFACES.md` §3 表；Kotlin 首行写 `specver=1`，native `Spec::parse` 拒绝未知/非法版本（转码返回 2）；`--check` 由 `check-contracts.sh` 调用
- **解析器鲁棒性**：`cargo test` 自动运行 `crates/prf-dng-engine/tests/parser_robustness.rs`（确定性变异语料覆盖 grade/curve/.cube/LJpeg/mcraw JSON/mcraw type7·6/uncompressed/tiff_dng/dngzip inflate+open/McrawReader）；宿主 `test-host-cpp.sh` 在 ASan/UBSan 下对 spec、grade、.cube 与 Studio 扩展参数解析器喂随机/畸形输入
- **设备端端到端冒烟**：`app/src/androidTest/java/com/proresforge/app/NativeTranscodeSmokeTest.kt`
  —— 用 1 秒样例 `smoke_1s.mp4` 在设备/模拟器上真实跑通 `nativeInfo` → `SpecBuilder.buildSpec` → `FFmpeg.nativeRun` → 输出 ISO BMFF/`nativeInfo` 复探 → 暂存文件清理；
  在 x86_64 模拟器上执行：`./gradlew :app:connectedDebugAndroidTest -PprfEmulatorX8664=true`
- **CI（`.github/workflows/ci.yml`）** 在 push/PR 上跑：契约自检、中英 strings parity、宿主 C++ ASan/UBSan、shellcheck/actionlint、SPIR-V 哈希校验、JVM 单测、Rust fmt/clippy/test（含 qemu-aarch64 NEON parity），以及
  `android-native-smoke`（缓存或交叉编译 arm64-v8a + armeabi-v7a + x86_64 的 FFmpeg/Rust 预编译产物 → `:app:assembleDebug :app:assembleDebugAndroidTest -PprfEmulatorX8664=true` 真正编译 CMake native 并打包 APK → x86_64 KVM 模拟器运行 instrumentation 冒烟）。
  其中 `-PprfEmulatorX8664=true` 只把本次构建的 ABI 过滤切到 `x86_64`，发布构建仍固定 `arm64-v8a + armeabi-v7a`。

## 4. 使用

1. 安装后授予通知权限;点「选择文件」可多选 `.mcraw` / DNG ZIP / ProRes 或普通视频
2. 在「转码」页选输出格式(MP4·H.264 / MP4·H.265 / WebM·VP9 / MOV·ProRes)、质量档、缩放与帧率
3. 切到「剪辑」Tab（Studio 工作台）进行实时 60fps 预览、RAW 线性显影、一级调色、Lift/Gamma/Gain 色轮、RGB/Luma 色调曲线、HDR→SDR Hable 色调映射（PQ/HLG 源）、FilmFx 胶片质感（暗角 / 颗粒 / 锐化）、3D LUT（`sample-luts/` 提供 3 个示例）、示波器监看（直方图 / 波形 / Parade / 矢量示波器 / 伪色曝光）、Trim 裁剪与音频波形淡入/淡出拖拽、构图裁切/拉直与变速、多音轨映射多选；支持成对导出 `.cube` + `.recipe.json` 边车、导入配方（应用当前 / 全部 / 存预设）、应用预设自动恢复关联 LUT 及跨片段复制/粘贴属性
4. 输出目录默认 `Movies/ProResForge`(可改);点「开始转码」或从「剪辑」页一键「导出视频」
5. 通知栏/任务页看进度,可取消;完成后在历史页打开、分享或复用完整配方（含剪辑与调色参数）

## 5. 目录树

```
ProResForge/
├─ LICENSE                        # App 源码 MIT
├─ build.gradle.kts · settings.gradle.kts · gradle.properties
├─ gradle/                        # wrapper(版本随 AGP 升级同步)
├─ docs/
│  ├─ INTERFACES.md               # 跨模块接口契约(现行;历史实现已拆出)
│  ├─ EXPERIMENTAL.md             # 实验特性/预留接缝状态表(默认关闭/待接入)
│  ├─ history/                    # 历史架构归档(原 §10 LibRaw/dngzip.cpp 管线与实测复盘)
│  ├─ RELEASE-SIGNING.md          # 发布签名说明
│  └─ store-media/                # 应用界面截图(早期 3 Tab 存档)
├─ sample-luts/                   # identity/teal-orange/golden-hour 示例 LUT
├─ spec/spec_keys.json            # spec 键单一清单(键名/C++ 名/类型/说明/协议版本)
├─ testdata/golden/               # 跨语言色彩 golden 向量(C++ 参考实现生成,Rust/C++ 共消费)
├─ scripts/
│  ├─ build-ffmpeg-android.sh     # NDK 交叉编译 FFmpeg 6.1 + x264/x265/vpx
│  ├─ build-rust-android.sh       # NDK 交叉编译 Rust 引擎 (libprf_dng_engine.a)
│  ├─ check-contracts.sh          # 契约自检:JNI 数/源清单/runtime 库/spec 键 vs INTERFACES
│  ├─ gen-golden-vectors.sh       # 生成/校验 testdata/golden/color_vectors.json(--check 门禁)
│  ├─ gen-spec-keys.py            # 从 spec/spec_keys.json 生成 strspec.h/SpecKeys.kt/契约 §3 表
│  ├─ gen_sample_luts.py          # 重新生成示例 LUT
│  ├─ applelog-curve-check.sh     # Apple Log 曲线核对
│  ├─ transcode_harness.cpp · probe_harness.cpp   # native 侧本地测试桩(已入库)
│  └─ ...
└─ app/
   ├─ build.gradle.kts            # app 构建配置(NDK 27 / CMake / Compose)
   └─ src/main/
      ├─ AndroidManifest.xml
      ├─ cpp/
      │  ├─ CMakeLists.txt        # 11 .cpp + FFmpeg + Rust 静态引擎链接;详见契约 §6/§12
      │  ├─ native-lib.cpp        # JNI 入口(10 个函数,契约 §2,含 Studio 会话句柄表)
      │  ├─ transcode.cpp/.h      # run_transcode 主流程 + 取消状态/小工具/DNG 并行定参
      │  ├─ transcode_internal.h  # 拆分单元共享内部类型与声明
      │  ├─ transcode_io.cpp · transcode_faststart.cpp   # fd/内存 AVIO · MP4/MOV moov 前置
      │  ├─ transcode_encoder.cpp · transcode_filter.cpp # 编码器 fallback · filtergraph/Hable/FilmFx
      │  ├─ transcode_pipe.cpp · transcode_audio.cpp · transcode_raw.cpp # 视频管线 · 音频管线 · Rust RAW 辅助
      │  ├─ preview.cpp/.h        # JPEG 抽帧预览 + Studio 常驻 RGBA16F 解码会话
      │  ├─ hw_encoder.cpp/.h     # AMediaCodec Surface 硬件编码器(dlopen)
      │  ├─ strspec.h             # spec k=v 解析 + 37 键清单(生成自 spec/spec_keys.json)
      │  ├─ pf_filtergraph.h      # 视频/音频滤镜图与剪辑参数解析(header-only)
      │  ├─ pf_color_ref.h        # 色彩与 ColorGrade v1/v2 + Hable Tonemap/FilmFx 参考实现(与 Rust/GLSL 对齐)
      │  ├─ dngzip.h · prf_dng_rs.h # Header-only Rust ZIP64/RAW/LUT/Grade/ProRes C ABI
      │  ├─ dngframeq.h           # 跨线程帧队列
      │  └─ prebuilt/             # FFmpeg + Rust 交叉编译产物(.gitignore 不入库)
      │                             #   版本 pin/BUILDINFO 见 prebuilt/README.md
      ├─ androidTest/             # 设备端端到端冒烟(NativeTranscodeSmokeTest + 1 秒样例 mp4)
      ├─ java/com/proresforge/app/
      │  ├─ MainActivity.kt · ui/(Home/Studio*/Jobs/History/ViewModel/theme)
      │  ├─ studio/{StudioGlRenderer,HwVideoPlayer,NativeRawPlayer,ScopeCalculator,AudioWaveformExtractor}.kt
      │  ├─ engine/{FFmpeg,SpecBuilder,JobBus,TranscodeService,Notifications}.kt
      │  └─ data/{model,EditModel,RecipeSidecar,FormatCatalog,MediaProbe,LutFile,JobStore,OutputDir,SettingsStore}.kt
      └─ res/                     # 中文默认 + values-en、Material3 主题、自适应图标
```

## 6. 许可与合规

许可结构分两层(与 `app/src/main/assets/licenses/NOTICE.md` 一致,应用内「历史 → 开源许可」可查):

- **App 源码(Kotlin/C++ 本仓库代码):MIT**(`LICENSE`)。
- **发布的 APK 二进制:整体按 GPL-3.0 分发** —— 构建启用 `--enable-gpl
  --enable-version3`(x264/x265 为 GPL 组件),因此对外分发的二进制须遵守
  GPL-3.0。对应源码随每个 Release 以 source zip 形式提供(GPL-3.0 §6(b)
  书面 offer,自 2026-12-30 起至少三年内有效;详见 `app/src/main/assets/licenses/NOTICE.md` §2「GPL-3.0 §6 书面源码 offer」)。
- 想形成闭源友好构建,仅删除 x264/x265 不够;还需关闭 GPL 选项并重新核对
  FFmpeg、libvpx、libpostproc 与其他依赖的许可证义务。
- DNG 序列 ZIP64、MotionCam `.mcraw`、Bayer/LinearRaw 解码、NEON `.cube` 3D LUT 与 ProRes 422/4444
  编码由仓库内置 Rust 引擎 `crates/prf-dng-engine`(MIT + rayon MIT/Apache-2.0)承担,不再依赖
  LibRaw;libvpx 为 BSD-3-Clause;zlib 来自 NDK sysroot(Zlib)。许可证全文随 APK 的 `assets/licenses/` 分发。
- ProRes 解码器 `prores` 由 FFmpeg 原生提供(LGPL/BSD 视版本),不再依赖 Apple 许可条款。
- 隐私:`PRIVACY.md` —— 无 INTERNET 权限、不收集、不上传任何数据。

## 7. 已知限制 & 路线图

- 4K 422 HQ(≈880Mbps)ProRes 解码是纯 CPU,老机器解 4K 可能不足 15fps → 优先硬编+中画质
- `hevc_mediacodec` 10bit 仅部分 SoC 支持;不支持的设备回退 `libx265`(慢,但正确)
- **队列恢复(P2)**:非终态任务(QUEUED/RUNNING)快照持久化到 `filesDir/pending_jobs.json`,进程被杀后下次启动自动恢复为 QUEUED 并拉起转码服务重跑(RUNNING 的半成品输出以 `rwt` 截断重写,失败/取消照常删除残文件);输入 URI 在选文件时持久化读权限。若 LUT 暂存文件已被系统清理,恢复后的任务按「LUT 无效」失败并清理输出。用户主动取消/正常停止仍会把剩余排队任务标为 CANCELLED 并写入历史;通知栏/任务页可单个或整队取消
- **实验 / 预留特性**(GPU 零拷贝 `PRF_ENABLE_GPU_ZERO_COPY`、M3.5 Vulkan Dispatch、`HwSurfaceEncoder` / `HwMuxBridge`、x86_64 模拟器构建)默认关闭或未接入主路径,状态表见 [`docs/EXPERIMENTAL.md`](docs/EXPERIMENTAL.md)
- **RAW 序列(`.mcraw` / DNG 序列 zip)已由内置 Rust NEON 条带融合引擎承担**:
  早期的 LibRaw + `dngzip.cpp` + `prores_ks` 管线已全面退役并移除(`crates/prf-dng-engine`
  负责纯 Rust ZIP64/DEFLATE、`.mcraw` 直读、Bayer CFA & LinearRaw 解码、Apple Log OETF、
  `.cube` 3D LUT 与 ProRes 422/4444 编码;详见 `docs/INTERFACES.md` §12)。三档画质分别为:
  `快速`(2×2 半尺寸)、`均衡`(5×5 Malvar-He-Cutler NEON 全尺寸)、`精细`(5×5 方向自适应
  Hamilton-Adams + 色差插值全尺寸)。4K 长序列仍属高负载后台任务,界面上提供时长预估
- **WebM(VP9)音频限制**:当前构建未内置 Opus/Vorbis 编码器,WebM 容器仅支持源为 Opus/Vorbis
  时的直通拷贝(`copy`)或丢弃音轨(`drop`);若对非 Opus/Vorbis 源强行保留/转 AAC 会显式报错,
  不会静默丢弃音轨
- **HDR→SDR Hable 色调映射**固定 203 nits 参考白 / 1000 nits 峰值,仅对普通容器中的 PQ / HLG 源显示与生效
  (RAW 源走线性 / Apple Log 管线);FilmFx 为 YUV 平面后处理,作用于 8/10bit YUV420/422 输出
- **多音轨映射(`amap`)**当前仅用于普通容器(RAW 源忽略),最多 16 轨;额外音轨在需要 DSP
  (裁剪 / 增益 / 变速)或容器不兼容时由 `copy` 切至 AAC,目标容器不支持 AAC 时显式失败;
  WebM 仍受上述 Opus/Vorbis 直通限制
- 计划:**TODO** 文件夹批量监听

### DNG 序列 zip / `.mcraw` 验收口径(`docs/INTERFACES.md` §10.8 / §12)

- 输出 `.mov`(Rust ProRes 422 HQ `apch` / `yuv422p10le`,或 4444 `ap4h`);输出帧数 == 源序列帧数;
  `duration == nb_frames/fps`
- 灰卡/白卡中性片与标准色彩参考(Apple Log 锚点、Rec.709/Rec.2020 矩阵)校验通过(PSNR ≥ 40dB)
- zip / `.mcraw` → 媒体信息非空(正确的 w/h/nb_frames);非 RAW zip → 「不可解析」
- 预览按帧号取帧(帧号即 seek),JPEG 与转码首帧色彩同源
- 取消在帧边界生效(清理残片),既有 `.mov`/`.mxf` 回归用例保持通过

## 8. 反馈与支持

- **Bug / 功能建议**:[Issues](https://github.com/Beiyu114514/ProResForge/issues)
  (报告转码失败请附上 `files/logs/app.log` 的相关段落,取法见下方)
- 应用完全离线、无崩溃上报;排障日志在本机应用私有目录:
  `adb shell run-as com.proresforge.app cat files/logs/app.log`
  (或系统文件选择器授权 `Android/data/com.proresforge.app/files/logs/` 后直接取)
- 安全问题请勿开公开 issue,直接联系维护者

---

实现细节与联调问题请看 `docs/INTERFACES.md`;编译脚本头部有完整参数说明。
