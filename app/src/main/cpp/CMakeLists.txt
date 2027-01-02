# CMakeLists.txt —— ProResForge native 引擎
#
# target 名固定为 ffmpeg-transcode(契约 §1: libffmpeg-transcode.so,
# Kotlin 侧 System.loadLibrary("ffmpeg-transcode"))。
#
# 依赖预编译产物: app/src/main/cpp/prebuilt/<abi>/{include,lib},
# 其中 FFmpeg 由 scripts/build-ffmpeg-android.sh 生成，
# Rust 条带融合引擎 (libprf_dng_engine.a) 由 scripts/build-rust-android.sh 生成。

cmake_minimum_required(VERSION 3.22.1)

project(ffmpeg-transcode C CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# >>> prf-release-flags-begin
# 段D 硬化(2026-10-06):先剥掉外部传入的所有 -O0/-O1/-O2/-Os/-Oz/-Ofast，
# 再统一强制 -O3 -DNDEBUG，禁止 -ffast-math / -Ofast。
# 必须放在 project() 之后，防止 toolchain 覆盖 pre-project 赋值。
if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release)
endif()
if(CMAKE_BUILD_TYPE STREQUAL "Release" OR CMAKE_BUILD_TYPE STREQUAL "RelWithDebInfo")
  foreach(_lang CXX C)
    if(CMAKE_${_lang}_FLAGS_RELEASE MATCHES "-ffast-math" OR CMAKE_${_lang}_FLAGS_RELEASE MATCHES "-Ofast")
      message(FATAL_ERROR
          "Release ${_lang} flags 里含 -ffast-math/-Ofast: ${CMAKE_${_lang}_FLAGS_RELEASE}\n"
          "本仓库禁用(改变浮点语义,影响转码/PCM 跨平台一致性)。\n"
          "请检查 externalNativeBuild 的 cmake arguments 与 CMakePresets/缓存。")
    endif()
    string(REGEX REPLACE "-O([0123szf]|fast)?" "" _prf_release_flags "${CMAKE_${_lang}_FLAGS_RELEASE}")
    string(REGEX REPLACE "-DNDEBUG" "" _prf_release_flags "${_prf_release_flags}")
    string(STRIP "${_prf_release_flags}" _prf_release_flags)
    string(REGEX REPLACE "  +" " " _prf_release_flags "${_prf_release_flags}")
    if(_prf_release_flags STREQUAL "")
      set(CMAKE_${_lang}_FLAGS_RELEASE "-O3 -DNDEBUG")
    else()
      set(CMAKE_${_lang}_FLAGS_RELEASE "${_prf_release_flags} -O3 -DNDEBUG")
    endif()
    message(STATUS "[prf] Release ${_lang} flags = ${CMAKE_${_lang}_FLAGS_RELEASE}")
  endforeach()
endif()
# <<< prf-release-flags-end

# 预编译 FFmpeg + Rust 引擎产物根目录
set(FFMPEG_PREBUILT "${CMAKE_CURRENT_SOURCE_DIR}/prebuilt/${ANDROID_ABI}")

if(NOT EXISTS "${FFMPEG_PREBUILT}/include")
    message(FATAL_ERROR
        "缺少 FFmpeg 预编译产物: ${FFMPEG_PREBUILT}/include\n"
        "请先执行: NDK=/path/to/android-ndk ./scripts/build-ffmpeg-android.sh "
        "(在仓库 ProResForge/ 下运行),它会把 include/lib 装到该目录。")
endif()

# ---------------------------------------------------------------------------
# 源码:新增/增删 .cpp 请同步更新本处、docs/INTERFACES.md §1 与 scripts/check-contracts.sh
# ---------------------------------------------------------------------------
set(NATIVE_SOURCES
    native-lib.cpp
    preview.cpp
    hw_encoder.cpp
    transcode.cpp
    transcode_io.cpp
    transcode_faststart.cpp
    transcode_encoder.cpp
    transcode_filter.cpp
    transcode_pipe.cpp
    transcode_audio.cpp
    transcode_raw.cpp
)

add_library(ffmpeg-transcode SHARED ${NATIVE_SOURCES})

target_include_directories(ffmpeg-transcode PRIVATE
    "${CMAKE_CURRENT_SOURCE_DIR}"
    "${FFMPEG_PREBUILT}/include"
)

# 将 Gradle 传入的 PRF_* CMake 变量转发为 C++ 预处理宏（否则 C++ 源码看不到 -D 参数）
if(DEFINED PRF_PRORES_THREADS)
    if(NOT PRF_PRORES_THREADS MATCHES "^[1-9][0-9]*$")
        message(FATAL_ERROR "Invalid PRF_PRORES_THREADS='${PRF_PRORES_THREADS}' (expected positive integer)")
    endif()
    target_compile_definitions(ffmpeg-transcode PRIVATE "PRF_PRORES_THREADS=${PRF_PRORES_THREADS}")
    message(STATUS "[prf] PRF_PRORES_THREADS=${PRF_PRORES_THREADS}")
endif()
if(DEFINED PRF_ENABLE_GPU_ZERO_COPY)
    if(NOT PRF_ENABLE_GPU_ZERO_COPY MATCHES "^[01]$")
        message(FATAL_ERROR "Invalid PRF_ENABLE_GPU_ZERO_COPY='${PRF_ENABLE_GPU_ZERO_COPY}' (expected 0 or 1)")
    endif()
    target_compile_definitions(ffmpeg-transcode PRIVATE "PRF_ENABLE_GPU_ZERO_COPY=${PRF_ENABLE_GPU_ZERO_COPY}")
    message(STATUS "[prf] PRF_ENABLE_GPU_ZERO_COPY=${PRF_ENABLE_GPU_ZERO_COPY}")
endif()

# ---------------------------------------------------------------------------
# 链接 FFmpeg 共享库(IMPORTED,显式指定 IMPORTED_LOCATION 便于校验存在性)
#
# 打包语义(实测 AGP 行为):APK 里只会带上「链接图中的 SHARED IMPORTED 库」;
# libavfilter.so 的 DT_NEEDED 依赖 libpostproc.so,因此 postproc 必须留在列表里。
# ---------------------------------------------------------------------------
set(FFMPEG_LIBS avformat avcodec avfilter avutil swscale swresample postproc)

foreach(lib ${FFMPEG_LIBS})
    set(so "${FFMPEG_PREBUILT}/lib/lib${lib}.so")
    if(NOT EXISTS "${so}")
        message(FATAL_ERROR
            "缺少 FFmpeg 动态库: ${so}\n"
            "请先执行 ./scripts/build-ffmpeg-android.sh 生成预编译产物。")
    endif()
    add_library(ffmpeg-${lib} SHARED IMPORTED)
    set_target_properties(ffmpeg-${lib} PROPERTIES IMPORTED_LOCATION "${so}")
    target_link_libraries(ffmpeg-transcode PRIVATE ffmpeg-${lib})
endforeach()

# 日志 + dlopen 动态探测/加载(libmediandk/libandroid/libvulkan/libEGL 一律走 dlopen,
# 不做静态链接,保障 minSdk=24 在 API 24-25 上可安全加载 libffmpeg-transcode.so)
find_library(LOG_LIB log)
target_link_libraries(ffmpeg-transcode PRIVATE ${LOG_LIB} ${CMAKE_DL_LIBS})

# ---------------------------------------------------------------------------
# Rust 条带融合引擎(libprf_dng_engine.a):
#   内置纯 Rust ZIP64 (dngzip) 容器读取 + RFC 1951 DEFLATE + MotionCam .mcraw 直读 +
#   Bayer CFA / LinearRaw DNG 解码 + Apple Log + .cube 3D LUT + ProRes 422/4444 编码。
#   由 scripts/build-rust-android.sh 交叉编译并安装到 prebuilt/<abi>/lib/。
#   LibRaw 与 dngzip.cpp 已彻底移除，Android 构建默认强制要求该静态库就位。
# ---------------------------------------------------------------------------
option(PRF_REQUIRE_RUST_DNG_ENGINE "Require prebuilt libprf_dng_engine.a for Android build" ON)
set(PRF_RUST_A "${FFMPEG_PREBUILT}/lib/libprf_dng_engine.a")
if(EXISTS "${PRF_RUST_A}")
    add_library(prf-dng-engine STATIC IMPORTED)
    set_target_properties(prf-dng-engine PROPERTIES IMPORTED_LOCATION "${PRF_RUST_A}")
    target_link_libraries(ffmpeg-transcode PRIVATE prf-dng-engine)
    target_compile_definitions(ffmpeg-transcode PRIVATE PRF_HAS_RUST_DNG_ENGINE=1)
    message(STATUS "[prf] Rust strip-fused RAW/ZIP64/ProRes engine enabled: ${PRF_RUST_A}")
elseif(PRF_REQUIRE_RUST_DNG_ENGINE)
    message(FATAL_ERROR
        "缺少 Rust 条带融合引擎静态库: ${PRF_RUST_A}\n"
        "DNG 序列 ZIP / LinearRaw / .mcraw / ProRes 均由该引擎承担。\n"
        "请先执行: NDK=/path/to/android-ndk ./scripts/build-rust-android.sh")
else()
    target_compile_definitions(ffmpeg-transcode PRIVATE PRF_HAS_RUST_DNG_ENGINE=0)
    message(WARNING "[prf] Rust engine missing (${PRF_RUST_A}); RAW/ZIP64 features disabled")
endif()

# ---------------------------------------------------------------------------
# 打包说明:FFmpeg 运行时 .so 的 APK 打包完全由上面的 IMPORTED 链接图驱动,
# 这里不再做任何 file(COPY)。
# ---------------------------------------------------------------------------
