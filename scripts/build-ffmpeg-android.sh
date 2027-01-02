#!/usr/bin/env bash
#
# build-ffmpeg-android.sh —— 为 ProResForge 交叉编译 FFmpeg 6.1 及其依赖
#
# 用法:
#   NDK=/path/to/android-ndk ./scripts/build-ffmpeg-android.sh [arm64|arm|all]
#
#   例:
#     NDK=~/android-ndk-r26d ./scripts/build-ffmpeg-android.sh arm64   # 只编 arm64-v8a
#     NDK=~/android-ndk-r26d ./scripts/build-ffmpeg-android.sh all     # 两个 ABI 全编(默认)
#
#   依赖(host 侧):git make yasm perl python3 cmake pkg-config
#     * x265 只能用 cmake 构建,所以 cmake(>= 3.15)必需;
#     * libx264 / libx265 / libvpx 的探测走 pkg-config,产物装到同一 prefix 后用
#       PKG_CONFIG_PATH 找到(所以编译顺序必须是 x264 → x265 → libvpx → FFmpeg);
#     * yasm / perl / python3 / nasm 只在编 x86_64 时硬性需要,ARM 构建缺失仅告警。
#
#   NDK 探测顺序:NDK → ANDROID_NDK_HOME → ANDROID_NDK_ROOT → NDK_HOME → ~/android-ndk-*
#   兼容 NDK r25 / r26 / r27(用 toolchains/llvm/prebuilt/<host>/bin 下按 API 版本命名的 clang)。
#
#   源码仓与构建树默认放 ~/.prf-ffmpeg-build/(不能提交 git,也不该污染仓库;
#   想换位置用 PRF_BUILD_DIR=/path 覆盖),
#   最终产物装到 app/src/main/cpp/prebuilt/<abi>/{include,lib}(该目录被仓库根
#   .gitignore 忽略、不入 git,理由见 app/src/main/cpp/prebuilt/README.md)。
#   构建结束后在 prebuilt/ 根写一份 BUILDINFO(pin 的 commit / NDK / 脚本 sha256),
#   便于核对这份产物到底由什么版本构建。
#
#   耗时:8 核机器全量(arm64 + armeabi-v7a)约 15~30 分钟。
#
#   幂等:源码目录与 FFmpeg 产物(含 prf-prores-fast-rc 标记)已存在则跳过;
#        想强制重建请删除 app/src/main/cpp/prebuilt/<abi>/。
#
set -euo pipefail

# ---------------------------------------------------------------------------
# 基本变量
# ---------------------------------------------------------------------------
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
SRC="${PRF_BUILD_DIR:-${HOME:-/tmp}/.prf-ffmpeg-build}"  # 源码 + 构建中间产物
DEST="${ROOT}/app/src/main/cpp/prebuilt"           # 安装目标(契约 §6)
API_LEVEL=24                                       # 契约 §6 / Android minSdk 24

# ---------------------------------------------------------------------------
# 版本 pin —— 可复现构建(2026-10-06 审计后的加固)
#
#   修订前:FFmpeg 跟 n6.1 分支 tip(移动目标,实测产物 libavcodec 60.31.102,而
#   6.1.0 tag 的版本头是 60.31.100);x264/x265/libvpx 全部跟上游默认分支
#   (clone_once 第三参数 "-"),即"今天 clone 到 tip、明天 clone 到另一个 tip"。
#   现在每个源码都 pin 到发布 tag + 提交 SHA(x264 上游无 tag,直接按固定 SHA 拉取),
#   clone 后由 verify_pin() 复核,不一致直接 die,防止上游强推 / 镜像漂移悄悄改变产物。
#
#   有意升级:改 tag/SHA、重跑脚本、提交产物与 BUILDINFO 一起更新。换机构建前
#   先同步这里的 SHA(verify_pin 失败信息会写清 HEAD 与期望值)。
#   全部可用同名环境变量覆盖(内网镜像 / 临时试新版)。
# ---------------------------------------------------------------------------
# S-1(2026-10-07):pin 与现存产物版本头逐项对齐并经上游核实:
#   FFmpeg n6.1.6 = libavcodec 60.31.102(与 prebuilt include/ 实测一致,ffmpeg.org 核对);
#   x264 b35605ac = X264_BUILD 165(实测一致);x265 4.2 = X265_BUILD 216(实测一致,
#   旧 pin 4.1@1d117bed 是 BUILD 215,与产物矛盾);libvpx v1.17.0 = vpx.pc 1.17.0(实测一致)。
# 注:现存的 FFmpeg/x264/x265/vpx 二进制由更早的脚本版本构建;版本头与下表一致,
# commit 级归属以下一次完整重建为准(见 prebuilt/BUILDINFO 的 provenance 说明)。
FFMPEG_TAG="${FFMPEG_TAG:-n6.1.6}"   # 2026-06-20(libavcodec 60.31.102)
FFMPEG_SHA="${FFMPEG_SHA:-f1e3a2bf7a2f2cde936d1ed97f09a26853d20125}"
X264_REF="${X264_REF:-stable}"       # 上游无 tag,固定按 X264_SHA 拉取(避免 stable 推进破坏干净缓存构建)
X264_SHA="${X264_SHA:-b35605ace3ddf7c1a5d67a2eb553f034aef41d55}"   # stable head 2025-06-08, X264_BUILD 165
X265_TAG="${X265_TAG:-4.2}"          # X265_BUILD 216(4.1 是 215,与产物不符)
X265_SHA="${X265_SHA:-e444744c03978c1fb4e037168967020cf2648427}"
VPX_TAG="${VPX_TAG:-v1.17.0}"        # 2026-08-21,与产物 vpx.pc 1.17.0 一致
VPX_SHA="${VPX_SHA:-6df3ec34557879fff673706f4a1d9fbd0f3a6f0e}"

# 源码地址(可用环境变量覆盖,便于内网镜像)
FFMPEG_REPO="${FFMPEG_REPO:-https://git.ffmpeg.org/ffmpeg.git}"
FFMPEG_MIRROR="${FFMPEG_MIRROR:-https://github.com/FFmpeg/FFmpeg.git}"
X264_REPO="${X264_REPO:-https://code.videolan.org/videolan/x264.git}"
X264_MIRROR="${X264_MIRROR:-https://github.com/mirror/x264.git}"
X265_REPO="${X265_REPO:-https://bitbucket.org/multicoreware/x265_git.git}"
X265_MIRROR="${X265_MIRROR:-https://github.com/videolan/x265.git}"
VPX_REPO="${VPX_REPO:-https://chromium.googlesource.com/webm/libvpx}"
VPX_MIRROR="${VPX_MIRROR:-}"

log()  { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }
warn() { printf '\033[1;33m[warn] %s\033[0m\n' "$*" >&2; }
die()  { printf '\033[1;31m[error] %s\033[0m\n' "$*" >&2; exit 1; }

# sha256_file <file> / sha256_stdin —— 可移植 sha256(macOS 没有 sha256sum,
# 硬编码它会让 20~40 分钟编译死在校验步);两样都没有就 die,清晰报错。
sha256_file() {
    local f="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "${f}" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "${f}" | awk '{print $1}'
    else
        die "没有可用的 sha256 工具(需要 sha256sum 或 shasum)—— 无法校验 ${f}"
    fi
}
sha256_stdin() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 | awk '{print $1}'
    else
        die "没有可用的 sha256 工具(需要 sha256sum 或 shasum)"
    fi
}

# ---------------------------------------------------------------------------
# 参数
# ---------------------------------------------------------------------------
ARG="${1:-all}"
case "${ARG}" in
    arm64|arm64-v8a)       ABIS=(arm64-v8a) ;;
    arm|armv7|armeabi-v7a) ABIS=(armeabi-v7a) ;;
    x8664|x86_64)          ABIS=(x86_64) ;;
    all)                   ABIS=(arm64-v8a armeabi-v7a) ;;
    *) die "未知 ABI: ${ARG}(可选 arm64 / arm / x86_64 / all)" ;;
esac

X86_BUILD=0
for a in "${ABIS[@]}"; do
    if [[ "${a}" == "x86_64" ]]; then X86_BUILD=1; fi
done

# ---------------------------------------------------------------------------
# 依赖检查
# ---------------------------------------------------------------------------
for t in git make cmake pkg-config; do
    command -v "${t}" >/dev/null 2>&1 || die "缺少依赖: ${t} —— 请先安装(如 apt install ${t})"
done
if [[ ${X86_BUILD} -eq 1 ]]; then
    # x264 / libvpx / x265 的 x86 汇编需要 yasm/nasm;perl、python3 同样只在这种情况下必需
    for t in yasm nasm perl python3; do
        command -v "${t}" >/dev/null 2>&1 || die "缺少依赖: ${t}(x86_64 编解码库汇编需要)"
    done
else
    for t in yasm nasm perl python3; do
        if ! command -v "${t}" >/dev/null 2>&1; then
            warn "未安装 ${t}(本次 ARM 构建不需要)"
        fi
    done
fi

# ---------------------------------------------------------------------------
# NDK 探测
# ---------------------------------------------------------------------------
if [[ -z "${NDK:-}" ]]; then
    for cand in "${ANDROID_NDK_HOME:-}" "${ANDROID_NDK_ROOT:-}" "${NDK_HOME:-}"; do
        if [[ -n "${cand}" && -d "${cand}" ]]; then NDK="${cand}"; break; fi
    done
fi
if [[ -z "${NDK:-}" ]]; then
    for cand in "${HOME}"/android-ndk-*; do
        if [[ -d "${cand}" ]]; then NDK="${cand}"; break; fi
    done
fi
if [[ -z "${NDK:-}" || ! -d "${NDK}" ]]; then
    die "未找到 Android NDK;请用 NDK=/path/to/ndk 指定"
fi
NDK="$(cd "${NDK}" && pwd)"

TC_HOST="linux-x86_64"
case "$(uname -s)" in
    Linux)  TC_HOST="linux-x86_64" ;;
    Darwin) TC_HOST="darwin-x86_64" ;;
    *) die "不支持的构建机系统: $(uname -s)" ;;
esac
TC="${NDK}/toolchains/llvm/prebuilt/${TC_HOST}"
[[ -x "${TC}/bin/clang" ]] || die "NDK 工具链不存在: ${TC}/bin/clang(需要 r25 及以上)"

log "NDK        = ${NDK}"
log "toolchain  = ${TC}"
log "源码目录   = ${SRC}"
log "安装目录   = ${DEST}"
log "目标 ABI   = ${ABIS[*]}"

JOBS="$(nproc 2>/dev/null || echo 4)"

# fetch_commit_once <dir> <url> <sha> —— 按完整 SHA 取源码。
#   优先浅层按 SHA 拉取(支持 allowReachableSHA1InWant 的主机如 GitHub);若上游未开启
#   浅层 SHA 拉取(部分自建 GitLab/Gitea 实例),回退到完整 clone 后 detached checkout 固定 SHA。
#   失败必须删掉半截目录,避免留下 .git 误触发下次「源码已存在」跳过。
fetch_commit_once() {
    local dir="$1" url="$2" sha="$3"
    rm -rf "${dir}"
    git init -q "${dir}" || return 1
    if git -C "${dir}" fetch -q --depth 1 "${url}" "${sha}" 2>/dev/null \
        && git -C "${dir}" checkout -q FETCH_HEAD; then
        return 0
    fi
    rm -rf "${dir}"
    if git clone -q "${url}" "${dir}" \
        && git -C "${dir}" checkout -q --detach "${sha}"; then
        return 0
    fi
    rm -rf "${dir}"
    return 1
}

# clone_once <dir> <url> <branch|sha|-> <mirror|->
#   第三个参数是 40 位完整 SHA 时改走 fetch_commit_once(直接固定到该提交,不受上游分支推进影响);
#   tag/分支名照旧走 clone --depth 1 -b。
clone_once() {
    local dir="$1" url="$2" branch="$3" mirror="$4"
    if [[ -d "${dir}/.git" ]]; then
        echo "[skip] 源码已存在: ${dir}(如需重新 clone 请先删除)"
        return 0
    fi
    mkdir -p "$(dirname "${dir}")"
    if [[ "${branch}" =~ ^[0-9a-fA-F]{40}$ ]]; then
        log "fetch ${url} @ ${branch}"
        if ! fetch_commit_once "${dir}" "${url}" "${branch}"; then
            if [[ "${mirror}" == "-" ]]; then die "fetch 失败: ${url} @ ${branch}"; fi
            warn "主源失败,改用镜像 ${mirror}"
            fetch_commit_once "${dir}" "${mirror}" "${branch}" \
                || die "fetch 失败: ${url} / ${mirror} @ ${branch}"
        fi
        return 0
    fi
    local args=(clone --depth 1)
    if [[ "${branch}" != "-" ]]; then args+=(-b "${branch}"); fi
    log "clone ${url}"
    if ! git "${args[@]}" "${url}" "${dir}"; then
        if [[ "${mirror}" == "-" ]]; then die "clone 失败: ${url}"; fi
        warn "主源失败,改用镜像 ${mirror}"
        git "${args[@]}" "${mirror}" "${dir}" || die "clone 失败: ${url} / ${mirror}"
    fi
}

# verify_pin <dir> <sha | --ref:期望tag>
#   clone 之后复核 HEAD 与 pin 一致:sha 模式比对 git rev-parse HEAD;
#   --ref:X 模式比对 git describe --tags --exact-match(用于拿不到 push SHA 的镜像)。
#   做不到校验(源码目录不是 git 仓)或校验失败都直接 die —— pin 的意义就在于此:
#   不 pin 的话换机 clone 到别的 tip,产物随版本漂移,且无人能发现;
#   pin + verify_pin 使「漂移」从静默变成构建失败。
verify_pin() {
    local dir="$1" want="$2" got
    if [[ "${want}" == --ref:* ]]; then
        local ref="${want#--ref:}"
        got="$(git -C "${dir}" describe --tags --exact-match 2>/dev/null || true)"
        [[ -n "${got}" ]] || die "pin 校验失败: ${dir} 的 HEAD 不在任何 tag 上(期望 ${ref})"
        [[ "${got}" == "${ref}" ]] \
            || die "pin 校验失败: ${dir} HEAD tag=${got},期望 ${ref}"
    else
        got="$(git -C "${dir}" rev-parse HEAD 2>/dev/null || true)"
        [[ -n "${got}" ]] || die "pin 校验失败: ${dir} 不是可用的 git 仓库"
        [[ "${got}" == "${want}" ]] \
            || die "pin 校验失败: ${dir} HEAD=${got},期望 pin ${want}(换机请先同步 pin)"
    fi
}

# ---------------------------------------------------------------------------
# 单个 ABI
#   $1 = Android ABI 目录名(arm64-v8a / armeabi-v7a / x86_64)
# ---------------------------------------------------------------------------
build_abi() {
    local abi="$1"
    local prefix="${DEST}/${abi}"
    local triplet arch cpu vpx_target extra_cflags

    case "${abi}" in
        arm64-v8a)
            triplet="aarch64-linux-android"; arch="aarch64"
            vpx_target="arm64-android-gcc"; cpu=""
            extra_cflags="" ;;
        armeabi-v7a)
            triplet="armv7a-linux-androideabi"; arch="arm"
            vpx_target="armv7-android-gcc"; cpu="armv7-a"
            extra_cflags="-march=armv7-a -mfloat-abi=softfp -mfpu=neon" ;;
        x86_64)
            triplet="x86_64-linux-android"; arch="x86_64"
            vpx_target="x86_64-android-gcc"; cpu=""
            extra_cflags="" ;;
        *) die "未知 ABI: ${abi}" ;;
    esac

    # 版本化 clang(r25/r26/r27 都有 <triplet>24-clang;--target 与 sysroot 都内置)
    local CC_BIN="${TC}/bin/${triplet}${API_LEVEL}-clang"
    local CXX_BIN="${TC}/bin/${triplet}${API_LEVEL}-clang++"
    if [[ ! -x "${CC_BIN}" ]]; then CC_BIN="${TC}/bin/${triplet}-clang"; fi
    if [[ ! -x "${CXX_BIN}" ]]; then CXX_BIN="${TC}/bin/${triplet}-clang++"; fi
    if [[ ! -x "${CC_BIN}" ]]; then
        die "找不到 clang: ${TC}/bin/${triplet}${API_LEVEL}-clang"
    fi
    local AR_BIN="${TC}/bin/llvm-ar"
    local RANLIB_BIN="${TC}/bin/llvm-ranlib"
    local NM_BIN="${TC}/bin/llvm-nm"
    local STRIP_BIN="${TC}/bin/llvm-strip"
    local SYSROOT="${TC}/sysroot"

    # FFmpeg 产物已存在则跳过它的编译。
    local ff_skip=0
    if [[ -f "${prefix}/lib/libavcodec.so" && -f "${prefix}/include/libavcodec/avcodec.h" \
          && -f "${prefix}/prf-prores-fast-rc" ]]; then
        ff_skip=1
        log "[skip] ${abi} FFmpeg 产物已存在: ${prefix}(想重建请先删除该目录)"
    fi
    mkdir -p "${prefix}"

    # 公共编译选项:契约 §6 要求 -fPIC -O3 -fno-strict-aliasing
    local common_cflags="-fPIC -O3 -fno-strict-aliasing"
    if [[ -n "${extra_cflags}" ]]; then
        common_cflags="${common_cflags} ${extra_cflags}"
    fi
    local cpu_flag=""
    if [[ -n "${cpu}" ]]; then cpu_flag="--cpu=${cpu}"; fi

    # -----------------------------------------------------------------------
    # 1) x264 —— 静态库,只用于 H.264 软编（直接按 X264_SHA 拉取,不依赖移动的 stable 分支）
    # -----------------------------------------------------------------------
    local x264_dir="${SRC}/x264"
    clone_once "${x264_dir}" "${X264_REPO}" "${X264_SHA}" "${X264_MIRROR}"
    verify_pin "${x264_dir}" "${X264_SHA}"
    if [[ ! -f "${prefix}/lib/libx264.a" ]]; then
        log "[${abi}] 编译 libx264"
        (
            cd "${x264_dir}"
            make distclean >/dev/null 2>&1 || true
            # NDK r23+ 已删除 gcc 命名包装器(xxx-gcc),cross-prefix 找不到编译器,
            # 必须显式传 CC/AR/RANLIB/STRIP/STRINGS(x264 configure 支持这些 env 覆盖;
            # STRINGS 缺失会直接死在 endian test)
            CC="${CC_BIN}" CXX="${CXX_BIN}" \
            AR="${AR_BIN}" RANLIB="${RANLIB_BIN}" STRIP="${STRIP_BIN}" \
            STRINGS="${TC}/bin/llvm-strings" \
            ./configure \
                --prefix="${prefix}" \
                --host="${triplet}" \
                --cross-prefix="${TC}/bin/${triplet}-" \
                --enable-static --enable-pic \
                --disable-cli --disable-opencl \
                --extra-cflags="${common_cflags}" \
            || { tail -40 config.log 2>/dev/null; exit 1; }
            make -j"${JOBS}"
            make install
        )
    else
        log "[skip] ${abi} libx264.a 已安装"
    fi

    # -----------------------------------------------------------------------
    # 2) x265 —— 静态库,H.265 软编;multilib 打开(8/10/12 位 → main10 可用)
    #    x265 是 C++,用 NDK 自带的 cmake toolchain;ANDROID_STL 必须用 c++_static,
    #    否则最终 .so 会多出一个 libc++_shared.so 的运行时依赖。
    # -----------------------------------------------------------------------
    clone_once "${SRC}/x265" "${X265_REPO}" "${X265_TAG}" "${X265_MIRROR}"
    verify_pin "${SRC}/x265" "${X265_SHA}"
    local x265_src="${SRC}/x265/source"
    # x265 的 .S 走裸 add_custom_command(clang++ 直接编),不带 --target,NDK r19+
    # 的 clang++ 会按构建机 x86_64 编,必报 "unknown target CPU"。给 arm64 分支补
    # 目标三元组;SVE/dotprod/I8MM 汇编依赖 GNU as 特性,NDK 只有集成汇编器,关掉
    # (NEON 基础汇编保留)。
    # 补丁内容随构建轮次的 ABI(--target 三元组)与构建机架构变化,而源码树多个
    # 轮次共用:标记串把两者都记进去,守卫任一不符就还原重打 —— 否则先跑 x86_64
    # 轮次注入的 --target 会一直留在 ARM64 分支里,污染后续 arm64 构建。
    local prf_patch_tag
    prf_patch_tag="PRORESFORGE_TARGET_PATCH($(uname -m):${triplet}${API_LEVEL})"
    if ! grep -qF "${prf_patch_tag}" "${x265_src}/CMakeLists.txt" \
        || ! grep -qF -- "--target=${triplet}${API_LEVEL}" "${x265_src}/CMakeLists.txt"; then
        git -C "${SRC}/x265" checkout -- source/CMakeLists.txt \
            || die "无法还原 ${x265_src}/CMakeLists.txt(${SRC}/x265 不是可用的 git 树?)"
        local prf_branch_re
        # 正则用字符类 [(] / [)] 表达字面括号:gawk 对 -v 变量里的 `\(` 会发出
        # 「escape sequence treated as plain」警告并去掉反斜杠,使裸括号变成 ERE 分组
        # 而匹配不到源码行(GitHub runner 上 x265 补丁静默失效 → asm.S 编不过)。
        if [[ "${abi}" == "arm64-v8a" ]]; then
            prf_branch_re='elseif[(]ARM64 OR CROSS_COMPILE_ARM64[)]'
        else
            prf_branch_re='elseif[(]ARM OR CROSS_COMPILE_ARM[)]'
        fi
        # BSD sed 的替换串里 \n 退化为字面 n(补丁静默失效),改用 awk 逐行插入
        awk -v prf_marker="${prf_patch_tag}" \
            -v prf_re="${prf_branch_re}" \
            -v prf_target_line="        list(APPEND ARM_ARGS \"--target=${triplet}${API_LEVEL}\")" \
            '!prf_done && $0 ~ prf_re {
                print $0 " # " prf_marker
                print prf_target_line
                prf_done = 1
                next
            }
            { print }' \
            "${x265_src}/CMakeLists.txt" > "${x265_src}/CMakeLists.txt.prf" \
            && mv -f "${x265_src}/CMakeLists.txt.prf" "${x265_src}/CMakeLists.txt"
    fi
    if [[ ! -f "${prefix}/lib/libx265.a" ]]; then
        log "[${abi}] 编译 libx265"
        local x265_build="${SRC}/x265/build/${abi}"
        rm -rf "${x265_build}"
        mkdir -p "${x265_build}"
        cmake -S "${x265_src}" -B "${x265_build}" -G "Unix Makefiles" \
            -DCMAKE_TOOLCHAIN_FILE="${NDK}/build/cmake/android.toolchain.cmake" \
            -DANDROID_ABI="${abi}" \
            -DANDROID_PLATFORM="android-${API_LEVEL}" \
            -DANDROID_STL=c++_static \
            -DCMAKE_BUILD_TYPE=Release \
            -DCMAKE_INSTALL_PREFIX="${prefix}" \
            -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
            -DENABLE_SHARED=OFF \
            -DENABLE_CLI=OFF \
            -DENABLE_PIC=ON \
            -DENABLE_MULTILIB=ON \
            -DENABLE_NEON_DOTPROD=OFF \
            -DENABLE_NEON_I8MM=OFF \
            -DENABLE_SVE=OFF \
            -DENABLE_SVE2=OFF \
            -DENABLE_SVE2_BITPERM=OFF \
            -DENABLE_TESTS=OFF
        cmake --build "${x265_build}" -j"${JOBS}"
        make -C "${x265_build}" install
    else
        log "[skip] ${abi} libx265.a 已安装"
    fi
    # x265 只在完整 tag clone 时才装 .pc;而我们用 --depth 1 clone,拿不到它的 tag
    # 描述、ffmpeg configure 又靠 pkg-config 找 x265 —— 手写一份(幂等)。
    # Version 取源码 git describe 的真实输出(修订前写死 "4.1",与实际 clone 到哪个
    # tag 无关,随产物分发时会骗人);X265_BUILD 从装好的
    # x265_config.h 读出来附在 Description 里,便于逐一核对产物版本。
    # 静态库的 C++ 运行时由 ffmpeg configure 的 --extra-libs -lc++_static 承担,
    # 这里不用列。
    if [[ ! -f "${prefix}/lib/pkgconfig/x265.pc" ]]; then
        mkdir -p "${prefix}/lib/pkgconfig"
        local x265_ver x265_build_no
        x265_ver="$(git -C "${SRC}/x265" describe --tags --always 2>/dev/null || echo unknown)"
        x265_build_no="$(sed -n 's/^#define X265_BUILD[[:space:]]*\([0-9]\+\).*/\1/p' \
            "${prefix}/include/x265_config.h" 2>/dev/null || true)"
        [[ -n "${x265_build_no}" ]] || x265_build_no="?"
        cat > "${prefix}/lib/pkgconfig/x265.pc" <<EOF
prefix=${prefix}
exec_prefix=\${prefix}
libdir=\${prefix}/lib
includedir=\${prefix}/include

Name: x265
Description: H.265/HEVC video encoder (X265_BUILD ${x265_build_no})
Version: ${x265_ver}
Libs: -L\${libdir} -lx265
Libs.private: -lm -ldl
Cflags: -I\${includedir}
EOF
    fi

    # -----------------------------------------------------------------------
    # 3) libvpx —— 静态库,VP9 编码/解码,含 10 位 highbitdepth
    # -----------------------------------------------------------------------
    local vpx_dir="${SRC}/libvpx"
    clone_once "${vpx_dir}" "${VPX_REPO}" "${VPX_TAG}" "${VPX_MIRROR}"
    verify_pin "${vpx_dir}" "${VPX_SHA}"
    if [[ ! -f "${prefix}/lib/libvpx.a" ]]; then
        log "[${abi}] 编译 libvpx"
        (
            cd "${vpx_dir}"
            make distclean >/dev/null 2>&1 || true
            CC="${CC_BIN}" CXX="${CXX_BIN}" \
            AR="${AR_BIN}" RANLIB="${RANLIB_BIN}" \
            NM="${NM_BIN}" STRIP="${STRIP_BIN}" \
            ./configure \
                --target="${vpx_target}" \
                --prefix="${prefix}" \
                --enable-pic \
                --disable-examples --disable-tools --disable-docs \
            --enable-vp9-encoder --enable-vp9-decoder --enable-vp9-highbitdepth \
            --disable-vp8-encoder --disable-vp8-decoder \
            --disable-neon-asm \
            --extra-cflags="${common_cflags}" \
            || { tail -40 config.log 2>/dev/null; exit 1; }
            make -j"${JOBS}"
            make install
        )
    else
        log "[skip] ${abi} libvpx.a 已安装"
    fi

    # -----------------------------------------------------------------------
    # 4) FFmpeg 6.1 —— 共享库,装到同一 prefix
    # -----------------------------------------------------------------------
    local ff_dir="${SRC}/ffmpeg"
    clone_once "${ff_dir}" "${FFMPEG_REPO}" "${FFMPEG_TAG}" "${FFMPEG_MIRROR}"
    verify_pin "${ff_dir}" "--ref:${FFMPEG_TAG}"
    verify_pin "${ff_dir}" "${FFMPEG_SHA}"

    # ProRes 422 HQ 的 prores_ks 默认逐 slice 做 trellis 码控搜索:每个 slice 把
    # min..max 档位与 overquant 逐个做 DCT/熵估算,4K 噪声帧动辄几十遍才真正编码
    # (宿主实测默认 17~18s/2帧,固定码控约 1s/2帧),是 DNG→ProRes 管线的绝对瓶颈。
    # 补丁改为「均匀抽样若干 slice + 二分量化参数,整帧统一 q」,码率预算口径不变。
    # 幂等:按补丁标记判断是否已应用,源码 pin 不匹配时 git apply 会显式失败。
    local prores_fast_patch="${SCRIPT_DIR}/patches/ffmpeg-6.1.6-prores-fast-rc.patch"
    [[ -f "${prores_fast_patch}" ]] \
        || die "缺少 FFmpeg ProRes 快速码控补丁: ${prores_fast_patch}"
    if ! grep -qF "PRORESFORGE_FAST_RC_PATCH" "${ff_dir}/libavcodec/proresenc_kostya.c"; then
        git -C "${ff_dir}" apply --whitespace=nowarn "${prores_fast_patch}" \
            || die "FFmpeg ProRes 快速码控补丁应用失败(源码与 ${FFMPEG_TAG} 不匹配?)"
        log "[patch] 已应用 FFmpeg prores_ks 快速帧级码控补丁"
    fi

    if [[ ${ff_skip} -eq 1 ]]; then
        log "[skip] ${abi} 不重复编译 FFmpeg(保留已安装产物)"
    else
    log "[${abi}] 编译 FFmpeg ${FFMPEG_TAG}"

    (
        cd "${ff_dir}"
        # 仅在本子壳内设置当前 ABI 的 PKG_CONFIG_PATH，避免污染父 shell 导致下一 ABI 串库。
        export PKG_CONFIG_PATH="${prefix}/lib/pkgconfig"
        make distclean >/dev/null 2>&1 || true

        # 说明(两处与委托清单/契约字面不同,原因见注释):
        #  * 契约 §6 写的是 --enable-network=no,但 ffmpeg configure 的 --enable-*=值
        #    形式是"组件清单选择"而非布尔赋值(只告警、不生效),关网络必须 --disable-network。
        #  * --enable-jni:configure 6861 行明确要求 mediacodec 依赖 jni,否则直接 die。
        #  * --extra-libs:x265 静态库是 C++,C 驱动(clang,ffmpeg 所有链接都用它)不会
        #    自动补 C++ 运行时,且 operator new/delete 在 libc++abi.a 里、
        #    不在 libc++_static.a 里 —— 必须 -lc++_static -lc++abi 成对出现;
        #    -lm 供 x265 的 exp2/log10 等;这样最终 .so 不会多依赖 libc++_shared.so。
        ./configure \
            --prefix="${prefix}" \
            --enable-cross-compile \
            --target-os=android \
            --arch="${arch}" \
            ${cpu_flag} \
            --cc="${CC_BIN}" \
            --cxx="${CXX_BIN}" \
            --ar="${AR_BIN}" \
            --ranlib="${RANLIB_BIN}" \
            --nm="${NM_BIN}" \
            --strip="${STRIP_BIN}" \
            --sysroot="${SYSROOT}" \
            --extra-cflags="${common_cflags}" \
            --extra-cxxflags="${common_cflags}" \
            --extra-libs="-landroid -lmediandk -lc++_static -lc++abi -lm -ldl" \
            --enable-pic \
            --enable-small \
            --enable-shared \
            --disable-static \
            --enable-gpl \
            --enable-version3 \
            --enable-jni \
            --enable-mediacodec \
            --enable-libx264 \
            --enable-libx265 \
            --enable-libvpx \
            --enable-swscale \
            --enable-avfilter \
            --disable-network \
            --disable-vulkan \
            --disable-doc \
            --disable-ffmpeg \
            --disable-ffplay \
            --disable-ffprobe \
            > ffbuild-config.log 2>&1 \
        || { tail -60 ffbuild-config.log; die "FFmpeg configure 失败(详见 ${ff_dir}/ffbuild-config.log)"; }

        make -j"${JOBS}" > ffbuild-make.log 2>&1 \
        || { tail -60 ffbuild-make.log; die "FFmpeg make 失败(详见 ${ff_dir}/ffbuild-make.log)"; }
        make install > ffbuild-install.log 2>&1 \
        || { tail -60 ffbuild-install.log; die "FFmpeg make install 失败"; }
        # make install 会把 doc/examples 的上游示例源码一起装到 share/ffmpeg/examples/
        # (两 ABI 各 28 个 .c:产物目录变源码快照、平添许可复杂度);proresforge 一个都
        # 不用,直接删(L-N1)。
        rm -rf "${prefix}/share"
    )
    # 标记 FFmpeg 产物已带 prores 快速码控补丁;旧缓存/手工拷贝的产物没有该标记,
    # 下次构建会强制重编,避免 ff_skip 把未打补丁的旧库当成最新产物复用。
    printf '%s\n' "FFmpeg ${FFMPEG_TAG} + scripts/patches/ffmpeg-6.1.6-prores-fast-rc.patch" \
        > "${prefix}/prf-prores-fast-rc"
    fi

    # -----------------------------------------------------------------------
    # 4.5) 校验编码能力:libx264/x265/vp9/prores 必须在 configure 的产物里
    #
    # 为什么必须查:configure 探测不到外部库时只 warn 不 die(「--enable-libx264」
    # 照样往下走),x264/x265/vpx 静态库也装好了 —— 只要某一步链错,proresforge
    # 就会拿到一个「能 demux 但不能 H.264/H.265/VP9 编码」的 .so,只有真机转码
    # 才暴露。验收依据用 ${ff_dir}/ffbuild/config.mak 而不是事后 nm:
    # 发布用的 .so 被 strip 过,llvm-nm 只剩 171 个公共 API 符号,
    # ff_libx264_encoder 这种内部注册符号查不到(实测 arm64 产物)。
    # -----------------------------------------------------------------------
    if [[ ${ff_skip} -eq 1 ]]; then
        log "[skip] ${abi} FFmpeg 复用已安装产物，跳过 ffbuild/config.mak 复核"
    else
        local ff_cfg="${ff_dir}/ffbuild/config.mak"
        if [[ ! -f "${ff_cfg}" ]]; then
            die "找不到 FFmpeg 配置产物 ${ff_cfg}(configure 未成功?)"
        fi
        local enc_bad=0
        for enc in libx264 libx265 libvpx-vp9 prores; do
            if grep -q "^CONFIG_$(echo "${enc}" | tr 'a-z-' 'A-Z_')_ENCODER=yes" "${ff_cfg}"; then
                log "[${abi}] 编码器在位: ${enc}"
            else
                warn "FFmpeg 未启用 ${enc} 编码器(CONFIG_..._ENCODER != yes)"
                enc_bad=1
            fi
        done
        if [[ ${enc_bad} -ne 0 ]]; then
            die "${abi} 编码能力不完整,继续只会得到「一半的产物」(详见 ${ff_cfg})"
        fi
    fi

    # -----------------------------------------------------------------------
    # 5) 校验产物(Android 下 ffmpeg 装出来的就是 libavcodec.so,不带版本后缀)
    # -----------------------------------------------------------------------
    local missing=0
    for l in avformat avcodec avfilter avutil swscale swresample postproc; do
        if [[ ! -f "${prefix}/lib/lib${l}.so" ]]; then
            warn "缺少 lib${l}.so"
            missing=1
        fi
    done
    if [[ ${missing} -ne 0 ]]; then
        die "${abi} 产物不完整,请检查 ${ff_dir}/ffbuild-config.log"
    fi
    for l in x264 x265 vpx; do
        if [[ ! -f "${prefix}/lib/lib${l}.a" ]]; then
            die "缺少静态库 lib${l}.a: ${prefix}/lib/lib${l}.a —— 编码能力已不完整,终止构建"
        fi
    done

    log "[${abi}] 产物大小:"
    du -sh "${prefix}/lib"     | sed 's/^/    /'
    du -sh "${prefix}/include" | sed 's/^/    /'

    echo "done: ${abi}"
}

# ---------------------------------------------------------------------------
# BUILDINFO —— "这批 prebuilt 到底由什么代码/工具链构建的"
#   每次重跑脚本都会刷新;产物变化时必须连它一起更新。
# ---------------------------------------------------------------------------
write_buildinfo() {
    local out="${DEST}/BUILDINFO"
    local ndk_rev script_sha
    ndk_rev="$(sed -n 's/^Pkg.Revision *= *//p' "${NDK}/source.properties" 2>/dev/null | head -1)"
    script_sha="$(sha256_file "${BASH_SOURCE[0]}")"
    {
        echo "BUILDINFO —— 由 scripts/build-ffmpeg-android.sh 自动生成,勿手改"
        echo "生成时间:      $(date -u '+%Y-%m-%dT%H:%M:%SZ')"
        echo "构建机:        $(uname -srm 2>/dev/null || echo unknown)"
        echo "脚本:          scripts/build-ffmpeg-android.sh"
        echo "脚本 sha256:   ${script_sha}"
        echo "NDK:           ${NDK}"
        echo "NDK revision:  ${ndk_rev:-unknown}"
        echo "API level:     ${API_LEVEL}"
        echo "源码 pin(实际 HEAD):"
        echo "  FFmpeg        tag ${FFMPEG_TAG} @ $(git -C "${SRC}/ffmpeg" rev-parse HEAD 2>/dev/null || echo '-')"
        echo "  x264          ${X264_REF} @ $(git -C "${SRC}/x264" rev-parse HEAD 2>/dev/null || echo '-')"
        echo "  x265          tag ${X265_TAG} @ $(git -C "${SRC}/x265" rev-parse HEAD 2>/dev/null || echo '-')"
        echo "  libvpx        tag ${VPX_TAG} @ $(git -C "${SRC}/libvpx" rev-parse HEAD 2>/dev/null || echo '-')"
        echo "  FFmpeg 补丁   scripts/patches/ffmpeg-6.1.6-prores-fast-rc.patch @ $(sha256_file "${SCRIPT_DIR}/patches/ffmpeg-6.1.6-prores-fast-rc.patch" 2>/dev/null || echo '-')"
        echo "产物实际版本头(自 include/ 读出,非 pin 期望值):"
        local a inc v1 v2 v3 x264b x265b
        for a in "${ABIS[@]}"; do
            inc="${DEST}/${a}/include"
            v1="$(sed -n 's/^#define LIBAVCODEC_VERSION_MAJOR[[:space:]]*\([0-9]\+\).*/\1/p' "${inc}/libavcodec/version_major.h" 2>/dev/null)"
            v2="$(sed -n 's/^#define LIBAVCODEC_VERSION_MINOR[[:space:]]*\([0-9]\+\).*/\1/p' "${inc}/libavcodec/version.h" 2>/dev/null)"
            v3="$(sed -n 's/^#define LIBAVCODEC_VERSION_MICRO[[:space:]]*\([0-9]\+\).*/\1/p' "${inc}/libavcodec/version.h" 2>/dev/null)"
            x264b="$(sed -n 's/^#define X264_BUILD[[:space:]]*\([0-9]\+\).*/\1/p' "${inc}/x264.h" 2>/dev/null)"
            x265b="$(sed -n 's/^#define X265_BUILD[[:space:]]*\([0-9]\+\).*/\1/p' "${inc}/x265_config.h" 2>/dev/null)"
            echo "  ${a}: libavcodec ${v1:-?}.${v2:-?}.${v3:-?} | X264_BUILD ${x264b:-?} | X265_BUILD ${x265b:-?}"
        done
    } > "${out}"
    log "BUILDINFO 已写入 ${out}"
}

for abi in "${ABIS[@]}"; do
    build_abi "${abi}"
done

write_buildinfo

log "全部完成,产物目录: ${DEST}/<abi>/{include,lib}"
echo "提醒: ${DEST} 是构建产物,不要提交进 git(见 app/src/main/cpp/prebuilt/README.md)。"
for a in "${ABIS[@]}"; do
    bash "${SCRIPT_DIR}/verify-prebuilt.sh" "${DEST}/${a}" --abi "${a}" \
        || die "自检失败:${a} 的 FFmpeg prebuilt 校验未通过(见上面的明细)"
done
