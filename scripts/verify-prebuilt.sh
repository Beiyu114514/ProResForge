#!/usr/bin/env bash
# verify-prebuilt.sh —— prebuilt FFmpeg 6.1 (+ x264 / x265 / libvpx) 产物完整性校验器
#
# 用法:
#   verify-prebuilt.sh <prefix-dir> [--abi <abi>] [--ndk-bin <dir>] [--require-rust]
#
# 校验项:
#   1) 7 个 FFmpeg 运行时动态库 (avformat/avcodec/avfilter/avutil/swscale/swresample/postproc)
#   2) 核心静态编码器库 (libx264.a / libx265.a / libvpx.a)
#   3) 头文件与版本宏 (libavcodec 60.31.102, X264_BUILD 165, X265_BUILD 216, vpx.pc 1.17.0)
#   4) FFmpeg ProRes 快速码控补丁标记 (prf-prores-fast-rc)
#   5) 可选 (--require-rust): Rust 引擎静态库 libprf_dng_engine.a
#
# 退出码: 0 = 全部通过 (PASS); 1 = 有任一项 FAIL; 2 = 参数错误。
set -uo pipefail

ts()   { date -u '+%Y-%m-%dT%H:%M:%SZ'; }
log()  { printf '%s\n' "$*"; }
warn() { printf '\033[1;33m[warn] %s\033[0m\n' "$*" >&2; }
die()  { printf '\033[1;31m[error] %s\033[0m\n' "$*" >&2; exit 2; }

PASS_N=0
FAIL_N=0
CHECK_N=0
pass() { printf '  \033[1;32mPASS\033[0m  %s\n' "$*"; PASS_N=$((PASS_N+1)); CHECK_N=$((CHECK_N+1)); }
fail() { printf '  \033[1;31mFAIL\033[0m  %s\n' "$*"; FAIL_N=$((FAIL_N+1)); CHECK_N=$((CHECK_N+1)); }

PREFIX=""
ABI_IN=""
NDK_BIN=""
NO_SYMBOLS=0
REQUIRE_RUST=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --abi)          ABI_IN="$2"; shift 2 ;;
        --ndk-bin)      NDK_BIN="$2"; shift 2 ;;
        --no-symbols)   NO_SYMBOLS=1; shift ;;
        --print-manifest) shift ;;
        --require-rust) REQUIRE_RUST=1; shift ;;
        -h|--help)      sed -n '2,16p' "$0"; exit 0 ;;
        -*)             die "未知参数: $1 (用 --help 看用法)" ;;
        *)
            [[ -z "${PREFIX}" ]] || die "只能给一个 <prefix-dir> (已给 ${PREFIX})"
            PREFIX="$1"; shift ;;
    esac
done
[[ -n "${PREFIX}" ]] || die "缺少 <prefix-dir>; 用法: $0 <prefix-dir> [--abi <abi>] [--require-rust]"

PREFIX="${PREFIX%/}"
[[ -d "${PREFIX}" ]] || die "目录不存在: ${PREFIX}"
ABI="${ABI_IN:-$(basename "${PREFIX}")}"

log ""
log "======================================================================"
log "verify-prebuilt (FFmpeg 6.1): ${PREFIX}"
log "  ABI      = ${ABI}"
log "  校验时间 = $(ts)"
log "======================================================================"

EXPECTED_ELF_MACH=""
case "${ABI}" in
    arm64-v8a)   EXPECTED_ELF_MACH="AArch64" ;;
    armeabi-v7a) EXPECTED_ELF_MACH="ARM" ;;
    x86_64)      EXPECTED_ELF_MACH="Advanced Micro Devices X86-64" ;;
esac
READELF_BIN=""
if [[ -n "${NDK_BIN}" && -x "${NDK_BIN}/llvm-readelf" ]]; then
    READELF_BIN="${NDK_BIN}/llvm-readelf"
elif command -v llvm-readelf >/dev/null 2>&1; then
    READELF_BIN="$(command -v llvm-readelf)"
elif command -v readelf >/dev/null 2>&1; then
    READELF_BIN="$(command -v readelf)"
fi
NM_BIN=""
if [[ -n "${NDK_BIN}" && -x "${NDK_BIN}/llvm-nm" ]]; then
    NM_BIN="${NDK_BIN}/llvm-nm"
elif command -v llvm-nm >/dev/null 2>&1; then
    NM_BIN="$(command -v llvm-nm)"
elif command -v nm >/dev/null 2>&1; then
    NM_BIN="$(command -v nm)"
fi

for lib in avformat avcodec avfilter avutil swscale swresample postproc; do
    so="${PREFIX}/lib/lib${lib}.so"
    if [[ -s "${so}" ]]; then
        pass "lib${lib}.so 存在 ($(du -h "${so}" 2>/dev/null | awk '{print $1}'))"
        if [[ -n "${READELF_BIN}" && -n "${EXPECTED_ELF_MACH}" ]]; then
            mach="$("${READELF_BIN}" -h "${so}" 2>/dev/null | sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p' | head -n 1 || true)"
            if [[ "${mach}" == *"${EXPECTED_ELF_MACH}"* ]]; then
                pass "lib${lib}.so ELF Machine 匹配 ${ABI} (${mach})"
            else
                fail "lib${lib}.so ELF Machine 不符: got '${mach:-unknown}', expected '${EXPECTED_ELF_MACH}'"
            fi
        fi
    else
        fail "缺少或为空: ${so}"
    fi
done

if [[ -n "${READELF_BIN}" && -s "${PREFIX}/lib/libavcodec.so" ]]; then
    needed="$("${READELF_BIN}" -d "${PREFIX}/lib/libavcodec.so" 2>/dev/null | grep '(NEEDED)' || true)"
    if [[ "${needed}" == *"libavutil.so"* ]]; then
        pass "libavcodec.so DT_NEEDED 包含 libavutil.so"
    else
        fail "libavcodec.so DT_NEEDED 异常 (缺少 libavutil.so)"
    fi
fi

if [[ ${NO_SYMBOLS} -eq 0 && -n "${NM_BIN}" ]]; then
    for sym_check in "libx264.a:x264_encoder_encode" "libx265.a:x265_encoder_encode" "libvpx.a:vpx_codec_enc_init_ver"; do
        arc="${sym_check%%:*}"
        sym="${sym_check##*:}"
        if [[ -s "${PREFIX}/lib/${arc}" ]]; then
            # 不能用 grep -q:它匹配到首个符号就提前退出并关闭管道,大静态库(如 53MB 的
            # libx265.a)会让上游 nm 收到 SIGPIPE,在 `set -o pipefail` 下整条管道被判失败
            # (NDK llvm-nm 在 release 工作流 --ndk-bin 路径下必现)。改为 grep 读完全部输入。
            if "${NM_BIN}" -g --defined-only "${PREFIX}/lib/${arc}" 2>/dev/null | grep "${sym}" >/dev/null; then
                pass "${arc} 包含关键符号 ${sym}"
            else
                fail "${arc} 缺少关键符号 ${sym}"
            fi
        fi
    done
fi

BUILDINFO="${PREFIX}/../BUILDINFO"
if [[ -f "${BUILDINFO}" ]]; then
    pass "BUILDINFO 存在 (${BUILDINFO})"
    if grep -q "FFMPEG_SHA=" "${BUILDINFO}" && grep -q "X264_SHA=" "${BUILDINFO}"; then
        pass "BUILDINFO 包含 pin SHA 记录"
    else
        warn "BUILDINFO 缺少部分 pin SHA 记录"
    fi
fi

for lib in x264 x265 vpx; do
    ar="${PREFIX}/lib/lib${lib}.a"
    if [[ -s "${ar}" ]]; then
        pass "lib${lib}.a 存在 ($(du -h "${ar}" 2>/dev/null | awk '{print $1}'))"
    else
        fail "缺少或为空: ${ar}"
    fi
done

if [[ -f "${PREFIX}/include/libavcodec/avcodec.h" && -f "${PREFIX}/include/libavformat/avformat.h" ]]; then
    pass "FFmpeg 头文件目录完整"
else
    fail "缺少 FFmpeg 核心头文件 (${PREFIX}/include/libavcodec/avcodec.h)"
fi

if [[ -f "${PREFIX}/prf-prores-fast-rc" ]]; then
    pass "FFmpeg fast-rc 补丁标记存在: $(head -n 1 "${PREFIX}/prf-prores-fast-rc")"
else
    fail "缺少 ${PREFIX}/prf-prores-fast-rc (请重跑 scripts/build-ffmpeg-android.sh)"
fi

v1="$(sed -n 's/^#define LIBAVCODEC_VERSION_MAJOR[[:space:]]*\([0-9]\+\).*/\1/p' "${PREFIX}/include/libavcodec/version_major.h" 2>/dev/null || true)"
v2="$(sed -n 's/^#define LIBAVCODEC_VERSION_MINOR[[:space:]]*\([0-9]\+\).*/\1/p' "${PREFIX}/include/libavcodec/version.h" 2>/dev/null || true)"
v3="$(sed -n 's/^#define LIBAVCODEC_VERSION_MICRO[[:space:]]*\([0-9]\+\).*/\1/p' "${PREFIX}/include/libavcodec/version.h" 2>/dev/null || true)"
avc_ver="${v1:-?}.${v2:-?}.${v3:-?}"
if [[ "${avc_ver}" == "60.31.102" ]]; then
    pass "libavcodec 版本头匹配 n6.1.6 (${avc_ver})"
else
    fail "libavcodec 版本头不符: got ${avc_ver}, expected 60.31.102"
fi

x264b="$(sed -n 's/^#define X264_BUILD[[:space:]]*\([0-9]\+\).*/\1/p' "${PREFIX}/include/x264.h" 2>/dev/null || true)"
if [[ "${x264b}" == "165" ]]; then
    pass "X264_BUILD 匹配 (${x264b})"
else
    fail "X264_BUILD 不符: got ${x264b:-?}, expected 165"
fi

x265b="$(sed -n 's/^#define X265_BUILD[[:space:]]*\([0-9]\+\).*/\1/p' "${PREFIX}/include/x265_config.h" 2>/dev/null || true)"
if [[ "${x265b}" == "216" ]]; then
    pass "X265_BUILD 匹配 (${x265b})"
else
    fail "X265_BUILD 不符: got ${x265b:-?}, expected 216"
fi

vpx_pc="${PREFIX}/lib/pkgconfig/vpx.pc"
vpx_ver="$(sed -n 's/^Version:[[:space:]]*\([^[:space:]]\+\).*/\1/p' "${vpx_pc}" 2>/dev/null | head -n 1 || true)"
if [[ -f "${vpx_pc}" && "${vpx_ver}" == "1.17.0" ]]; then
    pass "vpx.pc 版本匹配 (${vpx_ver})"
else
    fail "vpx.pc 版本不符或缺失: got ${vpx_ver:-missing}, expected 1.17.0 (${vpx_pc})"
fi

if [[ ${REQUIRE_RUST} -eq 1 ]]; then
    rust_a="${PREFIX}/lib/libprf_dng_engine.a"
    if [[ -s "${rust_a}" ]]; then
        pass "Rust 引擎 libprf_dng_engine.a 存在 ($(du -h "${rust_a}" 2>/dev/null | awk '{print $1}'))"
    else
        fail "缺少 Rust 引擎静态库: ${rust_a} (请先运行 scripts/build-rust-android.sh)"
    fi
fi

log ""
log "----------------------------------------------------------------------"
log "结果: $([[ ${FAIL_N} -eq 0 ]] && echo 'PASS' || echo 'FAIL')  (${PASS_N} 通过 / ${FAIL_N} 失败 / 共 ${CHECK_N} 项)"
log "时间: $(ts)"
log "----------------------------------------------------------------------"

[[ ${FAIL_N} -eq 0 ]]
