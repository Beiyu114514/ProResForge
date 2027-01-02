#!/usr/bin/env bash
# build-rust-android.sh —— 交叉编译 crates/prf-dng-engine 为 Android 静态库
#   输出: app/src/main/cpp/prebuilt/<abi>/lib/libprf_dng_engine.a
#
# 用法:
#   NDK=/path/to/android-ndk ./scripts/build-rust-android.sh [arm64|arm|x8664|all]
#
# 环境变量:
#   NDK / ANDROID_NDK_ROOT / ANDROID_NDK_HOME : Android NDK r27+ 路径
#   API_LEVEL                                 : Android minSdk (默认 24)
#   CARGO_TARGET_DIR                          : 可选自定义 Cargo target 目录

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CRATE_DIR="${ROOT}/crates/prf-dng-engine"
API_LEVEL="${API_LEVEL:-24}"
TARGET_ARG="${1:-all}"

resolve_ndk() {
    local cand=""
    for cand in \
        "${NDK:-}" \
        "${ANDROID_NDK_ROOT:-}" \
        "${ANDROID_NDK_HOME:-}" \
        "${ANDROID_SDK_ROOT:+${ANDROID_SDK_ROOT}/ndk/27.0.12077973}" \
        "${ANDROID_HOME:+${ANDROID_HOME}/ndk/27.0.12077973}"; do
        if [[ -n "$cand" && -d "$cand/toolchains/llvm/prebuilt" ]]; then
            printf '%s\n' "$cand"
            return 0
        fi
    done
    return 1
}

NDK_DIR="$(resolve_ndk || true)"
if [[ -z "$NDK_DIR" ]]; then
    echo "ERROR: 未找到 Android NDK，请设置 NDK=/path/to/android-ndk (或 ANDROID_NDK_ROOT)" >&2
    exit 1
fi

HOST_OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
HOST_ARCH="$(uname -m)"
case "${HOST_OS}-${HOST_ARCH}" in
    linux-x86_64)  HOST_TAG="linux-x86_64" ;;
    darwin-x86_64) HOST_TAG="darwin-x86_64" ;;
    darwin-arm64)  HOST_TAG="darwin-x86_64" ;;
    *)             HOST_TAG="${HOST_OS}-${HOST_ARCH}" ;;
esac

TOOLCHAIN_BIN="${NDK_DIR}/toolchains/llvm/prebuilt/${HOST_TAG}/bin"
if [[ ! -d "$TOOLCHAIN_BIN" ]]; then
    # Fallback: pick first prebuilt host directory in NDK
    for d in "${NDK_DIR}/toolchains/llvm/prebuilt/"*; do
        if [[ -d "$d/bin" ]]; then
            TOOLCHAIN_BIN="$d/bin"
            break
        fi
    done
fi
if [[ ! -x "${TOOLCHAIN_BIN}/llvm-ar" ]]; then
    echo "ERROR: NDK LLVM toolchain 不可用: ${TOOLCHAIN_BIN}" >&2
    exit 1
fi

if ! command -v cargo >/dev/null 2>&1; then
    if [[ -x "${HOME}/.cargo/bin/cargo" ]]; then
        export PATH="${HOME}/.cargo/bin:${PATH}"
    else
        echo "ERROR: 未找到 cargo / rustc，请先安装 Rust 工具链 (rustup)" >&2
        exit 1
    fi
fi

build_abi() {
    local abi="$1"
    local rust_triple=""
    local clang_prefix=""
    local linker_env=""
    local ar_env=""
    local rustflags_env=""
    local extra_rustflags=""

    case "$abi" in
        arm64-v8a)
            rust_triple="aarch64-linux-android"
            clang_prefix="aarch64-linux-android${API_LEVEL}"
            linker_env="CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
            ar_env="CARGO_TARGET_AARCH64_LINUX_ANDROID_AR"
            rustflags_env="CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS"
            extra_rustflags="-C target-feature=+neon"
            ;;
        armeabi-v7a)
            rust_triple="armv7-linux-androideabi"
            clang_prefix="armv7a-linux-androideabi${API_LEVEL}"
            linker_env="CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER"
            ar_env="CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_AR"
            rustflags_env="CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_RUSTFLAGS"
            extra_rustflags="-C target-feature=+neon,+vfp3"
            ;;
        x86_64)
            # 仅用于 CI 模拟器冒烟(Android x86_64 模拟器加载;发布 APK 不含 x86_64)
            rust_triple="x86_64-linux-android"
            clang_prefix="x86_64-linux-android${API_LEVEL}"
            linker_env="CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER"
            ar_env="CARGO_TARGET_X86_64_LINUX_ANDROID_AR"
            rustflags_env="CARGO_TARGET_X86_64_LINUX_ANDROID_RUSTFLAGS"
            extra_rustflags=""
            ;;
        *)
            echo "ERROR: 不支持的 ABI: ${abi}" >&2
            exit 1
            ;;
    esac

    local clang_cc="${TOOLCHAIN_BIN}/${clang_prefix}-clang"
    local llvm_ar="${TOOLCHAIN_BIN}/llvm-ar"
    if [[ ! -x "$clang_cc" ]]; then
        echo "ERROR: 未找到 NDK clang: ${clang_cc}" >&2
        exit 1
    fi

    if command -v rustup >/dev/null 2>&1; then
        if ! rustup target list --installed | grep -qx "$rust_triple"; then
            echo "[rust] Installing Rust target ${rust_triple}..."
            rustup target add "$rust_triple"
        fi
    fi

    local target_dir="${CARGO_TARGET_DIR:-${CRATE_DIR}/target}"
    local out_dir="${ROOT}/app/src/main/cpp/prebuilt/${abi}/lib"
    local out_lib="${out_dir}/libprf_dng_engine.a"

    echo "[rust] Building prf-dng-engine for ${abi} (${rust_triple}, API ${API_LEVEL})..."
    (
        cd "$CRATE_DIR"
        env \
            "${linker_env}=${clang_cc}" \
            "${ar_env}=${llvm_ar}" \
            "${rustflags_env}=${extra_rustflags}" \
            CARGO_TARGET_DIR="$target_dir" \
            cargo build --lib --release --target "$rust_triple"
    )

    local built_lib="${target_dir}/${rust_triple}/release/libprf_dng_engine.a"
    if [[ ! -f "$built_lib" ]]; then
        echo "ERROR: 编译完成但未找到产物: ${built_lib}" >&2
        exit 1
    fi

    mkdir -p "$out_dir"
    cp -f "$built_lib" "$out_lib"
    if [[ -x "${TOOLCHAIN_BIN}/llvm-strip" ]]; then
        "${TOOLCHAIN_BIN}/llvm-strip" --strip-debug "$out_lib" || true
    fi
    ls -lh "$out_lib"
    echo "[ok] Installed ${out_lib}"
}

case "$TARGET_ARG" in
    arm64|arm64-v8a)
        build_abi "arm64-v8a"
        ;;
    arm|armeabi-v7a)
        build_abi "armeabi-v7a"
        ;;
    x8664|x86_64)
        build_abi "x86_64"
        ;;
    all)
        build_abi "arm64-v8a"
        build_abi "armeabi-v7a"
        ;;
    *)
        echo "Usage: $0 [arm64|arm|x8664|all]" >&2
        exit 1
        ;;
esac
