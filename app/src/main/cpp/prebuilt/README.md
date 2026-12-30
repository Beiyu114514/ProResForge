# prebuilt/ —— FFmpeg 6.1 与 Rust 引擎交叉编译产物目录

本目录存放按 Android ABI 划分的原生预编译产物（除本说明与 `BUILDINFO` 外均由 `.gitignore` 忽略，不入库）：

- **FFmpeg 6.1.6 (+ x264 / x265 / libvpx)**：由 `scripts/build-ffmpeg-android.sh` 交叉编译生成；
- **Rust 条带融合引擎 (`libprf_dng_engine.a`)**：由 `scripts/build-rust-android.sh` 从 `crates/prf-dng-engine` 交叉编译生成，承担全部 DNG ZIP64 容器读取、MotionCam `.mcraw` 直读、Bayer CFA & LinearRaw DNG 解码、Apple Log / `.cube` 3D LUT、以及 ProRes 422/4444 编码（原 LibRaw 与 `dngzip.cpp` 已彻底移除）。

```
prebuilt/
├── arm64-v8a/
│   ├── include/                # libavformat/libavcodec/... + x264/x265/vpx 头文件
│   ├── lib/
│   │   ├── libavformat.so libavcodec.so libavfilter.so libavutil.so
│   │   ├── libswscale.so libswresample.so libpostproc.so  # 7 个进 APK
│   │   ├── libx264.a libx265.a libvpx.a
│   │   └── libprf_dng_engine.a                            # Rust 条带融合静态库
│   └── prf-prores-fast-rc      # FFmpeg fast-rc 补丁标记
├── armeabi-v7a/
│   └── ...
└── BUILDINFO                   # FFmpeg 版本 pin 与产物版本头汇总
```

## 生成方式

```bash
# 1) 交叉编译 FFmpeg 6.1 + x264 / x265 / libvpx
NDK=/path/to/android-ndk bash scripts/build-ffmpeg-android.sh [arm64|arm|all]

# 2) 交叉编译 Rust 引擎 (libprf_dng_engine.a)
NDK=/path/to/android-ndk bash scripts/build-rust-android.sh [arm64|arm|all]

# 3) 完整性校验
bash scripts/verify-prebuilt.sh app/src/main/cpp/prebuilt/arm64-v8a --require-rust
bash scripts/verify-prebuilt.sh app/src/main/cpp/prebuilt/armeabi-v7a --require-rust
```

## FFmpeg 版本 pin（可复现构建）

| 库 | pin | 许可证 | 说明 |
|---|---|---|---|
| FFmpeg | `n6.1.6` (`libavcodec 60.31.102`) | LGPL-2.1 / GPL-3.0 | `--enable-gpl --enable-version3` |
| x264 | `stable` @ `b35605ace3ddf7c1a5d67a2eb553f034aef41d55` | GPL-2.0 | `X264_BUILD 165` |
| x265 | `4.2` @ `e444744c03978c1fb4e037168967020cf2648427` | GPL-2.0 | `X265_BUILD 216` |
| libvpx | `v1.17.0` @ `6df3ec34557879fff673706f4a1d9fbd0f3a6f0e` | BSD-3-Clause | `vpx.pc 1.17.0` |
| prf-dng-engine | 仓库内 `crates/prf-dng-engine` (Rust) | MIT / Apache-2.0 (rayon) | DNG ZIP64 / `.mcraw` / Bayer+LinearRaw / LUT / ProRes 422 & 4444 |
