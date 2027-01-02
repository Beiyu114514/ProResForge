# 实验特性与预留接缝状态表

> 目的：把「已入库但默认关闭 / 尚未接入主路径」的能力与稳定主路径明确区分，避免被误当成默认行为。
> 契约主体见 [`docs/INTERFACES.md`](INTERFACES.md) §11；本表随代码状态更新。

| 特性 | 入口 / 开关 | 默认状态 | 是否影响默认转码 / 发布 APK | 测试覆盖 | 状态 |
|---|---|---|---|---|---|
| GPU 零拷贝整链（Vulkan Compute + `HwSurfaceEncoder` + `HwMuxBridge`） | 构建参数 `-PprfEnableGpuZeroCopy=1` 或环境变量 `PRF_ENABLE_GPU_ZERO_COPY=1` → 宏 `PRF_ENABLE_GPU_ZERO_COPY` | **关闭（0）** | **否**。默认编译时 `transcode.cpp` 不触碰 `libvulkan.so`/MediaCodec Surface，只打一条 debug 日志 | `scripts/test-gpu-parity.sh`、`test-m34-bridge.sh`、`test-hw-encoder.sh`（宿主 ASan/UBSan） | 实验/预留接缝；即使开启也固定安全回退 |
| Vulkan Compute Dispatch 后端（M3.5） | `gpu_pipeline.h::try_init_vulkan_color_backend()`；`transcode.cpp` 中 M3.5 挂载 `HwMuxBridge` 主循环的占位注释 | 未实现 | 否 | 仅验证显式拒绝并返回原因（绝不伪造成功） | 待接入（M3.5） |
| `color_fused.comp` / `color_fused_spv.h`（M3.1/M3.2） | `scripts/compile-shaders.sh`；CI `shader-check` | SPIR-V 头文件已入库，`source-sha256` 校验 | 否（仅作为离线着色器资源与 parity 基准） | `shader-check`、`test-gpu-parity.sh` | 已编译校验；默认路径未 dispatch |
| `HwSurfaceEncoder` / `EglWindowBridge`（M3.3） | `hw_encoder.cpp/.h`、`hw_encoder_abi.h` | 已实现并编入 `libffmpeg-transcode.so` | 否。默认路径不调用；仅当 `PRF_ENABLE_GPU_ZERO_COPY=1` 且前置预检通过时在 opt-in 预检中 `start()`/`attach()` 后立即释放 | `scripts/test-hw-encoder.sh`（宿主 ASan/UBSan）；`test-m34-bridge.sh` 覆盖失败回退烟雾 | 实验/仅作为零拷贝接缝 |
| `HwMuxBridge`（M3.4） | `hw_mux_bridge.h`（header-only） | 已实现，未接入主循环 | 否 | `scripts/test-m34-bridge.sh` | 实验/仅作为零拷贝接缝 |
| x86_64 构建 | Gradle `-PprfEmulatorX8664=true`（或 `PRF_EMULATOR_X8664=1`） | 关闭；发布/常规构建固定 `arm64-v8a + armeabi-v7a` | 否（仅 CI 模拟器冒烟生成 x86_64 Debug APK + androidTest APK） | CI `android-native-smoke`（x86_64 API 34 KVM 模拟器运行 `NativeTranscodeSmokeTest`） | 仅测试工具链支持，不进 Release |
| `HwSurfaceEncoder` 之外的硬编路径（`h264_mediacodec` / `hevc_mediacodec`） | FFmpeg 编码器 fallback chain（§3.2） | **稳定主路径**（失败回退 `libx264` / `libx265`） | 是（MP4·H.264/H.265 首选） | 设备端冒烟、现有单测与真机 | 稳定（列出仅为与上表区分） |

## 如何确认某次构建的实际开关

- Release 构建会生成 `app/build/native-flags-manifest.txt`，记录 `prfEnableGpuZeroCopy`、`prfProresThreads`
  的生效值与来源（Gradle 属性 / 环境变量 / 源码 `#define` 默认值）。
- 默认转码路径（不传上述 opt-in 参数）：普通容器 = FFmpeg 6.1.6 解码/滤镜（`h264_mediacodec` /
  `hevc_mediacodec` 优先 → `libx264` / `libx265` / `libvpx-vp9`）；RAW（`.mcraw` / DNG zip）与
  ProRes 422/4444 = Rust 条带融合引擎（[`docs/INTERFACES.md`](INTERFACES.md) §12）。
- 若未来接入 M3.5 Vulkan Dispatch 并挂载 `HwMuxBridge` 主循环：必须先在真机完成 soak 与 A/B，
  再同步更新本表与 `docs/INTERFACES.md` §11。
