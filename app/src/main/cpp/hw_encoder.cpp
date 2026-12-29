// hw_encoder.cpp —— 阶段 3 M3.3 HwSurfaceEncoder 与 EglWindowBridge 实现
//
// 全量动态加载（dlopen/dlsym），零静态链接 API 26+ 符号（兼容 minSdk = 24）。
// 仅依赖 C++17 标准库与 POSIX dlfcn（Android 上另读 ro.build.version.sdk）。
#include "hw_encoder.h"

#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>

#if defined(__linux__) || defined(__ANDROID__)
#include <dlfcn.h>
#define PRF_HW_HAVE_DLFCN 1
#else
#define PRF_HW_HAVE_DLFCN 0
#endif

#if defined(__ANDROID__)
#include <sys/system_properties.h>
#endif

namespace proresforge {
namespace {

inline int query_android_api_level() {
#if defined(__ANDROID__)
    char prop[PROP_VALUE_MAX] = {};
    if (__system_property_get("ro.build.version.sdk", prop) > 0) {
        return std::atoi(prop);
    }
    return 0;
#else
    return 0;
#endif
}

inline void emit_log(const HwEncoderCallbacks &cbs, int level, const char *msg) {
    if (cbs.on_log && msg) cbs.on_log(level, msg);
}

#if PRF_HW_HAVE_DLFCN
struct DlHandle {
    void *h = nullptr;
    explicit DlHandle(const char *soname) : h(dlopen(soname, RTLD_NOW | RTLD_LOCAL)) {}
    ~DlHandle() {
        if (h) {
            dlclose(h);
            h = nullptr;
        }
    }
    DlHandle(const DlHandle &) = delete;
    DlHandle &operator=(const DlHandle &) = delete;

    void reset() {
        if (h) {
            dlclose(h);
            h = nullptr;
        }
    }
    template <typename Fn>
    Fn sym(const char *name) const {
        return h ? reinterpret_cast<Fn>(dlsym(h, name)) : nullptr;
    }
};
#endif

// NDK MediaCodec / MediaFormat 最小不透明指针声明与函数签名
struct AMediaCodec;
struct AMediaFormat;
struct AMediaCrypto;
struct ANativeWindow;

using MediaStatus = int32_t;
constexpr MediaStatus kMediaOk = 0;

using PfnFormatNew = AMediaFormat *(*)();
using PfnFormatDelete = MediaStatus (*)(AMediaFormat *);
using PfnFormatSetString = void (*)(AMediaFormat *, const char *, const char *);
using PfnFormatSetInt32 = void (*)(AMediaFormat *, const char *, int32_t);
using PfnFormatSetFloat = void (*)(AMediaFormat *, const char *, float);
using PfnFormatGetBuffer = bool (*)(AMediaFormat *, const char *, void **, size_t *);

using PfnCodecCreateByType = AMediaCodec *(*)(const char *);
using PfnCodecCreateByName = AMediaCodec *(*)(const char *);
using PfnCodecConfigure = MediaStatus (*)(AMediaCodec *, const AMediaFormat *,
                                          ANativeWindow *, AMediaCrypto *, uint32_t);
using PfnCodecCreateInputSurface = MediaStatus (*)(AMediaCodec *, ANativeWindow **);
using PfnCodecStart = MediaStatus (*)(AMediaCodec *);
using PfnCodecStop = MediaStatus (*)(AMediaCodec *);
using PfnCodecDelete = MediaStatus (*)(AMediaCodec *);
using PfnCodecSignalEos = MediaStatus (*)(AMediaCodec *);
using PfnCodecDequeueOutput = ssize_t (*)(AMediaCodec *, AMediaCodecBufferInfoAbi *, int64_t);
using PfnCodecGetOutputBuffer = uint8_t *(*)(AMediaCodec *, size_t, size_t *);
using PfnCodecReleaseOutput = MediaStatus (*)(AMediaCodec *, size_t, bool);
using PfnCodecGetOutputFormat = AMediaFormat *(*)(AMediaCodec *);
using PfnCodecGetName = MediaStatus (*)(AMediaCodec *, char **);
using PfnCodecReleaseName = void (*)(AMediaCodec *, char *);
using PfnWindowRelease = void (*)(ANativeWindow *);

// EGL 最小 ABI 声明
using EglDisplay = void *;
using EglContext = void *;
using EglSurface = void *;
using EglConfig = void *;
using EglNativeWindow = void *;
using EglBoolean = unsigned int;
using EglInt = int32_t;
using EglNsecsAndroid = int64_t;

using PfnEglGetDisplay = EglDisplay (*)(void *);
using PfnEglInitialize = EglBoolean (*)(EglDisplay, EglInt *, EglInt *);
using PfnEglChooseConfig = EglBoolean (*)(EglDisplay, const EglInt *, EglConfig *, EglInt, EglInt *);
using PfnEglCreateContext = EglContext (*)(EglDisplay, EglConfig, EglContext, const EglInt *);
using PfnEglCreateWindowSurface = EglSurface (*)(EglDisplay, EglConfig, EglNativeWindow, const EglInt *);
using PfnEglMakeCurrent = EglBoolean (*)(EglDisplay, EglSurface, EglSurface, EglContext);
using PfnEglSwapBuffers = EglBoolean (*)(EglDisplay, EglSurface);
using PfnEglDestroySurface = EglBoolean (*)(EglDisplay, EglSurface);
using PfnEglDestroyContext = EglBoolean (*)(EglDisplay, EglContext);
using PfnEglTerminate = EglBoolean (*)(EglDisplay);
using PfnEglGetCurrentContext = EglContext (*)();
using PfnEglGetError = EglInt (*)();
using PfnEglGetProcAddress = void *(*)(const char *);
using PfnEglPresentationTimeAndroid = EglBoolean (*)(EglDisplay, EglSurface, EglNsecsAndroid);

} // namespace

// ---------------------------------------------------------------------------
// EglWindowBridge
// ---------------------------------------------------------------------------
struct EglWindowBridge::Impl {
#if PRF_HW_HAVE_DLFCN
    // DlHandle 放首位：逆序析构保证 EGL 句柄在 dlclose 前释放。
    DlHandle egl_lib{"libEGL.so"};
#endif
    PfnEglGetDisplay get_display = nullptr;
    PfnEglInitialize initialize = nullptr;
    PfnEglChooseConfig choose_config = nullptr;
    PfnEglCreateContext create_context = nullptr;
    PfnEglCreateWindowSurface create_window_surface = nullptr;
    PfnEglMakeCurrent make_current = nullptr;
    PfnEglSwapBuffers swap_buffers = nullptr;
    PfnEglDestroySurface destroy_surface = nullptr;
    PfnEglDestroyContext destroy_context = nullptr;
    PfnEglTerminate terminate = nullptr;
    PfnEglGetCurrentContext get_current_context = nullptr;
    PfnEglGetError get_error = nullptr;
    PfnEglGetProcAddress get_proc_address = nullptr;
    PfnEglPresentationTimeAndroid presentation_time = nullptr;

    EglDisplay display = nullptr;
    EglContext context = nullptr;
    EglSurface surface = nullptr;

    void teardown() {
        if (display) {
            if (make_current && get_current_context && get_current_context() == context) {
                make_current(display, nullptr, nullptr, nullptr);
            }
            if (surface && destroy_surface) {
                destroy_surface(display, surface);
            }
            if (context && destroy_context) {
                destroy_context(display, context);
            }
            if (terminate) {
                terminate(display);
            }
        }
        surface = nullptr;
        context = nullptr;
        display = nullptr;
    }

    ~Impl() { teardown(); }
};

EglWindowBridge::~EglWindowBridge() {
    release();
}

bool EglWindowBridge::attach(void *native_window, bool ten_bit, std::string &err) {
    release();
    if (!native_window) {
        err = "native_window 为空";
        return false;
    }
#if !PRF_HW_HAVE_DLFCN
    (void)ten_bit;
    err = "当前平台不支持 dlopen libEGL.so";
    return false;
#else
    auto *p = new Impl();
    auto fail = [&](const std::string &msg) -> bool {
        err = msg;
        delete p;
        return false;
    };
    if (!p->egl_lib.h) {
        return fail("dlopen libEGL.so 失败");
    }

    p->get_display = p->egl_lib.sym<PfnEglGetDisplay>("eglGetDisplay");
    p->initialize = p->egl_lib.sym<PfnEglInitialize>("eglInitialize");
    p->choose_config = p->egl_lib.sym<PfnEglChooseConfig>("eglChooseConfig");
    p->create_context = p->egl_lib.sym<PfnEglCreateContext>("eglCreateContext");
    p->create_window_surface = p->egl_lib.sym<PfnEglCreateWindowSurface>("eglCreateWindowSurface");
    p->make_current = p->egl_lib.sym<PfnEglMakeCurrent>("eglMakeCurrent");
    p->swap_buffers = p->egl_lib.sym<PfnEglSwapBuffers>("eglSwapBuffers");
    p->destroy_surface = p->egl_lib.sym<PfnEglDestroySurface>("eglDestroySurface");
    p->destroy_context = p->egl_lib.sym<PfnEglDestroyContext>("eglDestroyContext");
    p->terminate = p->egl_lib.sym<PfnEglTerminate>("eglTerminate");
    p->get_current_context = p->egl_lib.sym<PfnEglGetCurrentContext>("eglGetCurrentContext");
    p->get_error = p->egl_lib.sym<PfnEglGetError>("eglGetError");
    p->get_proc_address = p->egl_lib.sym<PfnEglGetProcAddress>("eglGetProcAddress");

    if (!p->get_display || !p->initialize || !p->choose_config ||
        !p->create_context || !p->create_window_surface || !p->make_current ||
        !p->swap_buffers || !p->destroy_surface || !p->destroy_context || !p->terminate) {
        return fail("libEGL.so 缺少核心符号");
    }

    p->presentation_time = p->egl_lib.sym<PfnEglPresentationTimeAndroid>("eglPresentationTimeANDROID");
    if (!p->presentation_time && p->get_proc_address) {
        p->presentation_time = reinterpret_cast<PfnEglPresentationTimeAndroid>(
            p->get_proc_address("eglPresentationTimeANDROID"));
    }
    if (!p->presentation_time) {
        return fail("缺少 eglPresentationTimeANDROID（离线精确 PTS 必需）");
    }

    p->display = p->get_display(nullptr); // EGL_DEFAULT_DISPLAY
    if (!p->display) {
        return fail("eglGetDisplay 失败");
    }
    EglInt maj = 0, min = 0;
    if (!p->initialize(p->display, &maj, &min)) {
        p->display = nullptr;
        return fail("eglInitialize 失败");
    }

    const EglInt ch_rgb = ten_bit ? 10 : 8;
    const EglInt ch_a = ten_bit ? 2 : 0;
    const EglInt attrs_es3[] = {
        kEglRedSize, ch_rgb,
        kEglGreenSize, ch_rgb,
        kEglBlueSize, ch_rgb,
        kEglAlphaSize, ch_a,
        kEglSurfaceType, kEglWindowBit,
        kEglRenderableType, kEglOpenglEs3Bit,
        kEglRecordableAndroid, kEglTrue,
        kEglNone,
    };
    const EglInt attrs_es2[] = {
        kEglRedSize, 8,
        kEglGreenSize, 8,
        kEglBlueSize, 8,
        kEglAlphaSize, 0,
        kEglSurfaceType, kEglWindowBit,
        kEglRenderableType, kEglOpenglEs2Bit,
        kEglRecordableAndroid, kEglTrue,
        kEglNone,
    };

    EglConfig cfg = nullptr;
    EglInt num_cfg = 0;
    EglInt gles_ver = 3;
    if (!p->choose_config(p->display, attrs_es3, &cfg, 1, &num_cfg) || num_cfg < 1) {
        if (ten_bit) {
            return fail("未找到 10-bit recordable EGLConfig（拒绝静默降级为 8-bit）");
        }
        gles_ver = 2;
        if (!p->choose_config(p->display, attrs_es2, &cfg, 1, &num_cfg) || num_cfg < 1) {
            return fail("未找到 recordable EGLConfig");
        }
    }

    const EglInt ctx_attrs[] = {kEglContextClientVersion, gles_ver, kEglNone};
    p->context = p->create_context(p->display, cfg, nullptr, ctx_attrs);
    if (!p->context) {
        return fail("eglCreateContext 失败");
    }

    p->surface = p->create_window_surface(p->display, cfg, native_window, nullptr);
    if (!p->surface) {
        return fail("eglCreateWindowSurface 失败");
    }

    impl_ = p;
    attached_ = true;
    return true;
#endif
}

bool EglWindowBridge::make_current(std::string &err) {
    if (!attached_ || !impl_) {
        err = "EGL 尚未 attach";
        return false;
    }
    if (!impl_->make_current(impl_->display, impl_->surface, impl_->surface, impl_->context)) {
        char buf[64];
        const int e = impl_->get_error ? impl_->get_error() : 0;
        std::snprintf(buf, sizeof(buf), "eglMakeCurrent 失败 (0x%x)", e);
        err = buf;
        return false;
    }
    return true;
}

bool EglWindowBridge::swap_with_pts_ns(int64_t pts_ns, std::string &err) {
    if (!attached_ || !impl_) {
        err = "EGL 尚未 attach";
        return false;
    }
    if (!impl_->presentation_time(impl_->display, impl_->surface, pts_ns)) {
        err = "eglPresentationTimeANDROID 失败";
        return false;
    }
    if (!impl_->swap_buffers(impl_->display, impl_->surface)) {
        char buf[64];
        const int e = impl_->get_error ? impl_->get_error() : 0;
        std::snprintf(buf, sizeof(buf), "eglSwapBuffers 失败 (0x%x)", e);
        err = buf;
        return false;
    }
    return true;
}

void EglWindowBridge::release() {
    if (impl_) {
        delete impl_;
        impl_ = nullptr;
    }
    attached_ = false;
}

// ---------------------------------------------------------------------------
// HwSurfaceEncoder
// ---------------------------------------------------------------------------
struct HwSurfaceEncoder::Runtime {
#if PRF_HW_HAVE_DLFCN
    // DlHandle 放首位：保证先释放 AMedia*/ANativeWindow 再 dlclose。
    DlHandle media_lib{"libmediandk.so"};
    DlHandle android_lib{"libandroid.so"};
#endif
    PfnFormatNew fmt_new = nullptr;
    PfnFormatDelete fmt_delete = nullptr;
    PfnFormatSetString fmt_set_str = nullptr;
    PfnFormatSetInt32 fmt_set_i32 = nullptr;
    PfnFormatSetFloat fmt_set_f32 = nullptr;
    PfnFormatGetBuffer fmt_get_buf = nullptr;

    PfnCodecCreateByType codec_create_type = nullptr;
    PfnCodecCreateByName codec_create_name = nullptr;
    PfnCodecConfigure codec_configure = nullptr;
    PfnCodecCreateInputSurface codec_create_surface = nullptr;
    PfnCodecStart codec_start = nullptr;
    PfnCodecStop codec_stop = nullptr;
    PfnCodecDelete codec_delete = nullptr;
    PfnCodecSignalEos codec_signal_eos = nullptr;
    PfnCodecDequeueOutput codec_dequeue_out = nullptr;
    PfnCodecGetOutputBuffer codec_get_out_buf = nullptr;
    PfnCodecReleaseOutput codec_release_out = nullptr;
    PfnCodecGetOutputFormat codec_get_out_fmt = nullptr;
    PfnCodecGetName codec_get_name = nullptr;         // API 28+ 可选
    PfnCodecReleaseName codec_release_name = nullptr; // API 28+ 可选
    PfnWindowRelease win_release = nullptr;

    AMediaCodec *codec = nullptr;
    AMediaFormat *format = nullptr;
    ANativeWindow *window = nullptr;
    bool codec_started = false;

    void teardown_objects() {
        if (codec && codec_started && codec_stop) {
            codec_stop(codec);
        }
        codec_started = false;
        if (window && win_release) {
            win_release(window);
        }
        window = nullptr;
        if (codec && codec_delete) {
            codec_delete(codec);
        }
        codec = nullptr;
        if (format && fmt_delete) {
            fmt_delete(format);
        }
        format = nullptr;
    }

    ~Runtime() { teardown_objects(); }
};

HwSurfaceEncoder::~HwSurfaceEncoder() {
    std::string ignored;
    finish(/*cancel=*/true, ignored);
}

bool HwSurfaceEncoder::start(const HwEncoderConfig &cfg, HwEncoderCallbacks cbs, std::string &err) {
    if (started_.load(std::memory_order_acquire)) {
        err = "HwSurfaceEncoder 已在运行";
        return false;
    }
    if (!hw_validate_config(cfg, err)) {
        return false;
    }

    const int api = query_android_api_level();
    if (api < 26) {
        char buf[96];
        std::snprintf(buf, sizeof(buf),
                      "AMediaCodec InputSurface 需要 Android API >= 26（当前 api=%d）", api);
        err = buf;
        return false;
    }

#if !PRF_HW_HAVE_DLFCN
    (void)cbs;
    err = "当前平台不支持 dlopen libmediandk.so";
    return false;
#else
    auto *r = new Runtime();
    auto fail = [&](const std::string &msg) -> bool {
        err = msg;
        emit_log(cbs, 2, msg.c_str());
        delete r;
        return false;
    };

    if (!r->media_lib.h || !r->android_lib.h) {
        return fail("dlopen libmediandk.so / libandroid.so 失败");
    }

    r->fmt_new = r->media_lib.sym<PfnFormatNew>("AMediaFormat_new");
    r->fmt_delete = r->media_lib.sym<PfnFormatDelete>("AMediaFormat_delete");
    r->fmt_set_str = r->media_lib.sym<PfnFormatSetString>("AMediaFormat_setString");
    r->fmt_set_i32 = r->media_lib.sym<PfnFormatSetInt32>("AMediaFormat_setInt32");
    r->fmt_set_f32 = r->media_lib.sym<PfnFormatSetFloat>("AMediaFormat_setFloat");
    r->fmt_get_buf = r->media_lib.sym<PfnFormatGetBuffer>("AMediaFormat_getBuffer");

    r->codec_create_type = r->media_lib.sym<PfnCodecCreateByType>("AMediaCodec_createEncoderByType");
    r->codec_create_name = r->media_lib.sym<PfnCodecCreateByName>("AMediaCodec_createCodecByName");
    r->codec_configure = r->media_lib.sym<PfnCodecConfigure>("AMediaCodec_configure");
    r->codec_create_surface = r->media_lib.sym<PfnCodecCreateInputSurface>("AMediaCodec_createInputSurface");
    r->codec_start = r->media_lib.sym<PfnCodecStart>("AMediaCodec_start");
    r->codec_stop = r->media_lib.sym<PfnCodecStop>("AMediaCodec_stop");
    r->codec_delete = r->media_lib.sym<PfnCodecDelete>("AMediaCodec_delete");
    r->codec_signal_eos = r->media_lib.sym<PfnCodecSignalEos>("AMediaCodec_signalEndOfInputStream");
    r->codec_dequeue_out = r->media_lib.sym<PfnCodecDequeueOutput>("AMediaCodec_dequeueOutputBuffer");
    r->codec_get_out_buf = r->media_lib.sym<PfnCodecGetOutputBuffer>("AMediaCodec_getOutputBuffer");
    r->codec_release_out = r->media_lib.sym<PfnCodecReleaseOutput>("AMediaCodec_releaseOutputBuffer");
    r->codec_get_out_fmt = r->media_lib.sym<PfnCodecGetOutputFormat>("AMediaCodec_getOutputFormat");
    r->codec_get_name = r->media_lib.sym<PfnCodecGetName>("AMediaCodec_getName");
    r->codec_release_name = r->media_lib.sym<PfnCodecReleaseName>("AMediaCodec_releaseName");
    r->win_release = r->android_lib.sym<PfnWindowRelease>("ANativeWindow_release");

    if (!r->fmt_new || !r->fmt_delete || !r->fmt_set_str || !r->fmt_set_i32 ||
        !r->fmt_set_f32 || !r->fmt_get_buf || !r->codec_create_type ||
        !r->codec_configure || !r->codec_create_surface || !r->codec_start ||
        !r->codec_stop || !r->codec_delete || !r->codec_signal_eos ||
        !r->codec_dequeue_out || !r->codec_get_out_buf || !r->codec_release_out ||
        !r->codec_get_out_fmt || !r->win_release) {
        return fail("libmediandk.so / libandroid.so 缺少 API 26+ 必需符号");
    }

    const char *mime = hw_mime_type(cfg.codec);
    if (!cfg.codec_name.empty() && r->codec_create_name) {
        r->codec = r->codec_create_name(cfg.codec_name.c_str());
    } else {
        r->codec = r->codec_create_type(mime);
    }
    if (!r->codec) {
        return fail(std::string("创建硬件编码器失败: ") +
                    (cfg.codec_name.empty() ? mime : cfg.codec_name));
    }

    auto build_format = [&](bool with_profile) -> AMediaFormat * {
        AMediaFormat *f = r->fmt_new();
        if (!f) return nullptr;
        int32_t cstd = 0, ctrc = 0, crng = 0;
        hw_color_aspects(cfg.color_space, cstd, ctrc, crng);
        r->fmt_set_str(f, kKeyMime, mime);
        r->fmt_set_i32(f, kKeyWidth, cfg.width);
        r->fmt_set_i32(f, kKeyHeight, cfg.height);
        r->fmt_set_i32(f, kKeyColorFormat, kColorFormatSurface);
        r->fmt_set_i32(f, kKeyBitRate, hw_clamp_bitrate_i32(cfg.bitrate_bps));
        r->fmt_set_i32(f, kKeyBitrateMode, cfg.bitrate_mode);
        r->fmt_set_f32(f, kKeyFrameRate, hw_effective_fps(cfg.fps_num, cfg.fps_den));
        // 整数秒 GOP 优先 setInt32（兼容 API 26-28 旧 OMX 硬件编码器），小数秒再走 setFloat。
        const float rounded_gop = std::round(cfg.i_frame_interval_s);
        if (std::fabs(cfg.i_frame_interval_s - rounded_gop) < 1e-4f &&
            rounded_gop >= 0.0f && rounded_gop <= 86400.0f) {
            r->fmt_set_i32(f, kKeyIFrameInterval, static_cast<int32_t>(rounded_gop));
        } else {
            r->fmt_set_f32(f, kKeyIFrameInterval, cfg.i_frame_interval_s);
        }
        r->fmt_set_i32(f, kKeyColorStandard, cstd);
        if (ctrc > 0) r->fmt_set_i32(f, kKeyColorTransfer, ctrc);
        r->fmt_set_i32(f, kKeyColorRange, crng);
        if (with_profile) {
            const int32_t prof = hw_profile_for_config(cfg.codec, cfg.ten_bit);
            if (prof > 0) r->fmt_set_i32(f, kKeyProfile, prof);
        }
        return f;
    };

    r->format = build_format(/*with_profile=*/true);
    if (!r->format) {
        return fail("AMediaFormat_new 失败");
    }

    MediaStatus st = r->codec_configure(r->codec, r->format, nullptr, nullptr,
                                        kMediaCodecConfigureFlagEncode);
    if (st != kMediaOk && !cfg.ten_bit) {
        // 部分厂商拒收显式 profile（如旧 SoC 某些分辨率）；仅在 8-bit 时去掉 profile 重试一次，
        // 10-bit 请求绝不静默降级。
        emit_log(cbs, 2, "HwSurfaceEncoder: 显式 profile 配置失败，去掉 profile 重试一次");
        r->fmt_delete(r->format);
        r->format = build_format(/*with_profile=*/false);
        if (!r->format) return fail("AMediaFormat_new 重试失败");
        st = r->codec_configure(r->codec, r->format, nullptr, nullptr,
                                kMediaCodecConfigureFlagEncode);
    }
    if (st != kMediaOk) {
        char buf[96];
        std::snprintf(buf, sizeof(buf), "AMediaCodec_configure 失败 (status=%d, ten_bit=%d)",
                      st, (int)cfg.ten_bit);
        return fail(buf);
    }

    st = r->codec_create_surface(r->codec, &r->window);
    if (st != kMediaOk || !r->window) {
        char buf[96];
        std::snprintf(buf, sizeof(buf), "AMediaCodec_createInputSurface 失败 (status=%d)", st);
        return fail(buf);
    }

    st = r->codec_start(r->codec);
    if (st != kMediaOk) {
        char buf[96];
        std::snprintf(buf, sizeof(buf), "AMediaCodec_start 失败 (status=%d)", st);
        return fail(buf);
    }
    r->codec_started = true;

    std::string actual_name = cfg.codec_name.empty() ? mime : cfg.codec_name;
    if (r->codec_get_name && r->codec_release_name) {
        char *nm = nullptr;
        if (r->codec_get_name(r->codec, &nm) == kMediaOk && nm) {
            actual_name = nm;
            r->codec_release_name(r->codec, nm);
        }
    }

    cfg_ = cfg;
    cbs_ = std::move(cbs);
    rt_ = r;
    cancel_.store(false, std::memory_order_release);
    eos_signaled_.store(false, std::memory_order_release);
    {
        std::lock_guard<std::mutex> lk(stats_mu_);
        stats_ = HwEncoderStats{};
        stats_.actual_codec_name = actual_name;
    }
    started_.store(true, std::memory_order_release);

    try {
        drain_thread_ = std::thread(&HwSurfaceEncoder::drain_loop, this);
    } catch (...) {
        started_.store(false, std::memory_order_release);
        delete rt_;
        rt_ = nullptr;
        err = "启动 drain 线程失败";
        return false;
    }
    return true;
#endif
}

void *HwSurfaceEncoder::input_window() const {
    return (rt_ && started_.load(std::memory_order_acquire)) ? rt_->window : nullptr;
}

bool HwSurfaceEncoder::signal_end_of_stream(std::string &err) {
    if (!started_.load(std::memory_order_acquire) || !rt_ || !rt_->codec) {
        err = "HwSurfaceEncoder 未启动";
        return false;
    }
    std::lock_guard<std::mutex> lk(eos_mu_);
    if (eos_signaled_.load(std::memory_order_acquire)) {
        return true; // 幂等（仅对已成功发送的 EOS 生效）
    }
    const MediaStatus st = rt_->codec_signal_eos(rt_->codec);
    if (st != kMediaOk) {
        char buf[96];
        std::snprintf(buf, sizeof(buf), "AMediaCodec_signalEndOfInputStream 失败 (status=%d)", st);
        err = buf;
        return false;
    }
    eos_signaled_.store(true, std::memory_order_release);
    return true;
}

bool HwSurfaceEncoder::finish(bool cancel, std::string &err) {
    if (!rt_ && !drain_thread_.joinable()) {
        return true; // 幂等
    }

    bool ok = true;
    if (cancel) {
        cancel_.store(true, std::memory_order_release);
    } else if (started_.load(std::memory_order_acquire) && !eos_signaled_.load(std::memory_order_acquire)) {
        if (!signal_end_of_stream(err)) {
            ok = false;
            cancel_.store(true, std::memory_order_release);
        }
    }

    if (drain_thread_.joinable()) {
        drain_thread_.join();
    }

    HwEncoderStats final_stats;
    {
        std::lock_guard<std::mutex> lk(stats_mu_);
        final_stats = stats_;
    }
    if (!cancel && final_stats.failed) {
        ok = false;
        if (err.empty()) err = final_stats.drain_error;
    }

    started_.store(false, std::memory_order_release);
    delete rt_;
    rt_ = nullptr;
    cbs_ = HwEncoderCallbacks{};
    return ok;
}

HwEncoderStats HwSurfaceEncoder::stats() const {
    std::lock_guard<std::mutex> lk(stats_mu_);
    return stats_;
}

void HwSurfaceEncoder::drain_loop() {
    HwOutputAssembler asmbl(cfg_.codec, cbs_);
    {
        std::lock_guard<std::mutex> lk(stats_mu_);
        asmbl.mutable_stats().actual_codec_name = stats_.actual_codec_name;
    }

    auto sync_stats = [&]() {
        std::lock_guard<std::mutex> lk(stats_mu_);
        stats_ = asmbl.stats();
    };

    bool eos_clock_started = false;
    auto last_progress = std::chrono::steady_clock::now();

    while (!cancel_.load(std::memory_order_acquire)) {
        AMediaCodecBufferInfoAbi info{};
        const ssize_t idx = rt_->codec_dequeue_out(rt_->codec, &info, cfg_.dequeue_timeout_us);

        if (idx == kInfoTryAgainLater) {
            if (eos_signaled_.load(std::memory_order_acquire)) {
                const auto now = std::chrono::steady_clock::now();
                if (!eos_clock_started) {
                    eos_clock_started = true;
                    last_progress = now;
                } else {
                    const auto idle_us = std::chrono::duration_cast<std::chrono::microseconds>(
                        now - last_progress).count();
                    if (idle_us >= cfg_.eos_stall_limit_us) {
                        asmbl.mutable_stats().failed = true;
                        asmbl.mutable_stats().drain_error = "EOS 超时：编码器未返回 END_OF_STREAM";
                        emit_log(cbs_, 3, asmbl.stats().drain_error.c_str());
                        break;
                    }
                }
            }
            continue;
        }

        last_progress = std::chrono::steady_clock::now();

        if (idx == kInfoOutputBuffersChanged) {
            continue; // 现代 API 已废弃 getOutputBuffers
        }

        if (idx == kInfoOutputFormatChanged) {
            AMediaFormat *out_fmt = rt_->codec_get_out_fmt(rt_->codec);
            if (out_fmt) {
                void *c0 = nullptr, *c1 = nullptr;
                size_t n0 = 0, n1 = 0;
                const bool has0 = rt_->fmt_get_buf(out_fmt, kKeyCsd0, &c0, &n0);
                const bool has1 = rt_->fmt_get_buf(out_fmt, kKeyCsd1, &c1, &n1);
                const int rc = asmbl.on_format_changed(
                    has0 ? static_cast<const uint8_t *>(c0) : nullptr, has0 ? n0 : 0,
                    has1 ? static_cast<const uint8_t *>(c1) : nullptr, has1 ? n1 : 0);
                rt_->fmt_delete(out_fmt);
                sync_stats();
                if (rc < 0) break;
            }
            continue;
        }

        if (idx < 0) {
            char buf[96];
            std::snprintf(buf, sizeof(buf), "AMediaCodec_dequeueOutputBuffer 异常返回值: %zd", idx);
            asmbl.mutable_stats().failed = true;
            asmbl.mutable_stats().drain_error = buf;
            emit_log(cbs_, 3, buf);
            break;
        }

        size_t buf_size = 0;
        uint8_t *raw = rt_->codec_get_out_buf(rt_->codec, static_cast<size_t>(idx), &buf_size);
        const uint8_t *slice = nullptr;
        size_t slice_len = 0;
        if (info.size > 0) {
            if (!raw || info.offset < 0 ||
                static_cast<size_t>(info.offset) > buf_size ||
                static_cast<size_t>(info.size) > buf_size - static_cast<size_t>(info.offset)) {
                rt_->codec_release_out(rt_->codec, static_cast<size_t>(idx), /*render=*/false);
                char buf[128];
                std::snprintf(buf, sizeof(buf),
                              "AMediaCodec 输出缓冲越界或为空 (offset=%d size=%d buf_size=%zu)",
                              info.offset, info.size, buf_size);
                asmbl.mutable_stats().failed = true;
                asmbl.mutable_stats().drain_error = buf;
                emit_log(cbs_, 3, buf);
                sync_stats();
                break;
            }
            slice = raw + info.offset;
            slice_len = static_cast<size_t>(info.size);
        }

        const int rc = asmbl.on_output_buffer(slice, slice_len, info.presentationTimeUs, info.flags);
        rt_->codec_release_out(rt_->codec, static_cast<size_t>(idx), /*render=*/false);
        sync_stats();
        if (rc != 0) break; // 1 = EOS, <0 = 回调错误
    }

    sync_stats();
}

} // namespace proresforge
