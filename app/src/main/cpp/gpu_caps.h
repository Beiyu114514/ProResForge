// gpu_caps.h —— 阶段 3 M3.1 Vulkan / AHardwareBuffer / EGL 运行时能力探测
// (header-only，零静态链接依赖，兼容 minSdk = 24)。
//
// 设计原则:
//   * 绝不直接链接 libvulkan.so / AHardwareBuffer_* / AMediaCodec_createInputSurface,
//     否则 Android 7.0/7.1(API 24-25)在 System.loadLibrary("ffmpeg-transcode") 时即崩溃。
//   * 全部经 dlopen(RTLD_NOW | RTLD_LOCAL) + dlsym 探测，句柄由 RAII 守卫释放。
//   * probe_gpu_caps() 通过 C++11 magic static 在进程内只探测一次，线程安全。
//   * 本头只探测图形栈能力；MediaCodec 10-bit Surface（API 33+）等编码器级能力
//     留在 M3.3 HwSurfaceEncoder::start() 实测协商。
#ifndef PRORESFORGE_GPU_CAPS_H
#define PRORESFORGE_GPU_CAPS_H

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>

#if defined(__linux__) || defined(__ANDROID__)
#include <dlfcn.h>
#define PRF_HAVE_DLFCN 1
#else
#define PRF_HAVE_DLFCN 0
#endif

#if defined(__ANDROID__)
#include <sys/system_properties.h>
#endif

namespace proresforge {

struct GpuCaps {
    int android_api = 0;                ///< Android SDK 版本（非 Android 为 0）
    bool vulkan_loader = false;         ///< libvulkan.so 及基础枚举符号可用
    bool vulkan_instance_ok = false;    ///< 成功创建 Vulkan 1.1 实例并发现物理设备
    bool vulkan_ahb_ext = false;        ///< 设备支持 VK_ANDROID_external_memory_android_hardware_buffer
    bool vulkan_ycbcr_ext = false;      ///< 设备支持 VK_KHR_sampler_ycbcr_conversion
    bool ahb_symbols = false;           ///< libandroid.so 导出 AHardwareBuffer_allocate/release（API 26+）
    bool egl_loader = false;            ///< libEGL.so 可加载
    bool egl_presentation_time = false; ///< eglPresentationTimeANDROID 可解析（离线精确 PTS 前提）
    uint32_t vulkan_device_count = 0;

    /** 端到端 Vulkan → AHB → EGL InputSurface 零拷贝图形栈是否就绪。 */
    bool vulkan_zero_copy_ready() const {
        return android_api >= 26 &&
               vulkan_instance_ok &&
               vulkan_ahb_ext &&
               ahb_symbols &&
               egl_presentation_time;
    }

    std::string summary() const {
        char buf[256];
        std::snprintf(buf, sizeof(buf),
                      "api=%d vk_loader=%d vk_inst=%d vk_devs=%u vk_ahb=%d vk_ycbcr=%d "
                      "ahb_sym=%d egl=%d egl_pts=%d ready=%d",
                      android_api, (int)vulkan_loader, (int)vulkan_instance_ok,
                      vulkan_device_count, (int)vulkan_ahb_ext, (int)vulkan_ycbcr_ext,
                      (int)ahb_symbols, (int)egl_loader, (int)egl_presentation_time,
                      (int)vulkan_zero_copy_ready());
        return std::string(buf);
    }
};

namespace gpu_caps_detail {

#if PRF_HAVE_DLFCN
struct DlHandle {
    void *h = nullptr;
    explicit DlHandle(const char *soname) : h(dlopen(soname, RTLD_NOW | RTLD_LOCAL)) {}
    ~DlHandle() { if (h) dlclose(h); }
    DlHandle(const DlHandle &) = delete;
    DlHandle &operator=(const DlHandle &) = delete;
    template <typename Fn>
    Fn sym(const char *name) const {
        return h ? reinterpret_cast<Fn>(dlsym(h, name)) : nullptr;
    }
};

// Vulkan 1.0/1.1 最小 ABI 冻结声明（避免编译期引入 vulkan/vulkan.h 硬依赖）
using VkResult = int32_t;
using VkFlags = uint32_t;
using VkInstance = void *;
using VkPhysicalDevice = void *;
constexpr VkResult kVkSuccess = 0;
constexpr int32_t kVkStructureTypeApplicationInfo = 0;
constexpr int32_t kVkStructureTypeInstanceCreateInfo = 1;
constexpr uint32_t kVkApiVersion11 = (1u << 22) | (1u << 12);

struct VkApplicationInfoMin {
    int32_t sType;
    const void *pNext;
    const char *pApplicationName;
    uint32_t applicationVersion;
    const char *pEngineName;
    uint32_t engineVersion;
    uint32_t apiVersion;
};

struct VkInstanceCreateInfoMin {
    int32_t sType;
    const void *pNext;
    VkFlags flags;
    const VkApplicationInfoMin *pApplicationInfo;
    uint32_t enabledLayerCount;
    const char *const *ppEnabledLayerNames;
    uint32_t enabledExtensionCount;
    const char *const *ppEnabledExtensionNames;
};

struct VkExtensionPropertiesMin {
    char extensionName[256];
    uint32_t specVersion;
};

using PfnVkCreateInstance = VkResult (*)(const VkInstanceCreateInfoMin *, const void *, VkInstance *);
using PfnVkDestroyInstance = void (*)(VkInstance, const void *);
using PfnVkEnumeratePhysicalDevices = VkResult (*)(VkInstance, uint32_t *, VkPhysicalDevice *);
using PfnVkEnumerateDeviceExtensionProperties = VkResult (*)(VkPhysicalDevice, const char *, uint32_t *, VkExtensionPropertiesMin *);
using PfnEglGetProcAddress = void *(*)(const char *);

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

inline void probe_vulkan(GpuCaps &caps) {
    DlHandle vk("libvulkan.so");
    if (!vk.h) return;

    auto create_inst = vk.sym<PfnVkCreateInstance>("vkCreateInstance");
    auto destroy_inst = vk.sym<PfnVkDestroyInstance>("vkDestroyInstance");
    auto enum_devs = vk.sym<PfnVkEnumeratePhysicalDevices>("vkEnumeratePhysicalDevices");
    auto enum_ext = vk.sym<PfnVkEnumerateDeviceExtensionProperties>("vkEnumerateDeviceExtensionProperties");
    if (!create_inst || !destroy_inst || !enum_devs || !enum_ext) return;
    caps.vulkan_loader = true;

    VkApplicationInfoMin app{};
    app.sType = kVkStructureTypeApplicationInfo;
    app.pApplicationName = "ProResForge";
    app.applicationVersion = 1;
    app.pEngineName = "ProResForge";
    app.engineVersion = 1;
    app.apiVersion = kVkApiVersion11;

    VkInstanceCreateInfoMin ci{};
    ci.sType = kVkStructureTypeInstanceCreateInfo;
    ci.pApplicationInfo = &app;

    VkInstance inst = nullptr;
    if (create_inst(&ci, nullptr, &inst) != kVkSuccess || !inst) return;

    struct InstGuard {
        VkInstance inst;
        PfnVkDestroyInstance destroy;
        ~InstGuard() { if (inst && destroy) destroy(inst, nullptr); }
    } guard{inst, destroy_inst};

    constexpr VkResult kVkIncomplete = 5;
    uint32_t dev_count = 0;
    const VkResult cnt_rc = enum_devs(inst, &dev_count, nullptr);
    if ((cnt_rc != kVkSuccess && cnt_rc != kVkIncomplete) || dev_count == 0) return;
    caps.vulkan_instance_ok = true;
    caps.vulkan_device_count = dev_count;

    // 只检查首个物理设备（Android 通常单 GPU；多设备时允许 VK_INCOMPLETE）
    uint32_t one = 1;
    VkPhysicalDevice phys = nullptr;
    const VkResult dev_rc = enum_devs(inst, &one, &phys);
    if ((dev_rc != kVkSuccess && dev_rc != kVkIncomplete) || !phys) return;

    uint32_t ext_count = 0;
    const VkResult ext_cnt_rc = enum_ext(phys, nullptr, &ext_count, nullptr);
    if ((ext_cnt_rc != kVkSuccess && ext_cnt_rc != kVkIncomplete) || ext_count == 0) return;
    if (ext_count > 4096u) ext_count = 4096u; // 防御异常驱动返回值

    // 按需堆分配，避免大栈对象影响线程栈余量
    auto *exts = new VkExtensionPropertiesMin[ext_count];
    const VkResult ext_rc = enum_ext(phys, nullptr, &ext_count, exts);
    if (ext_rc == kVkSuccess || ext_rc == kVkIncomplete) {
        for (uint32_t i = 0; i < ext_count; ++i) {
            exts[i].extensionName[255] = '\0';
            if (std::strcmp(exts[i].extensionName,
                            "VK_ANDROID_external_memory_android_hardware_buffer") == 0) {
                caps.vulkan_ahb_ext = true;
            } else if (std::strcmp(exts[i].extensionName,
                                   "VK_KHR_sampler_ycbcr_conversion") == 0) {
                caps.vulkan_ycbcr_ext = true;
            }
        }
    }
    delete[] exts;
}

inline void probe_ahb(GpuCaps &caps) {
    if (caps.android_api < 26) return;
    DlHandle android_lib("libandroid.so");
    if (!android_lib.h) return;
    void *alloc_sym = dlsym(android_lib.h, "AHardwareBuffer_allocate");
    void *rel_sym = dlsym(android_lib.h, "AHardwareBuffer_release");
    caps.ahb_symbols = (alloc_sym != nullptr && rel_sym != nullptr);
}

inline void probe_egl(GpuCaps &caps) {
    DlHandle egl("libEGL.so");
    if (!egl.h) return;
    caps.egl_loader = true;
    if (dlsym(egl.h, "eglPresentationTimeANDROID") != nullptr) {
        caps.egl_presentation_time = true;
        return;
    }
    auto get_proc = egl.sym<PfnEglGetProcAddress>("eglGetProcAddress");
    if (get_proc && get_proc("eglPresentationTimeANDROID") != nullptr) {
        caps.egl_presentation_time = true;
    }
}
#endif // PRF_HAVE_DLFCN

} // namespace gpu_caps_detail

/** 探测当前设备 GPU 零拷贝图形栈能力（进程内缓存一次，线程安全）。 */
inline const GpuCaps &probe_gpu_caps() {
    static const GpuCaps kCaps = [] {
        GpuCaps caps;
#if PRF_HAVE_DLFCN
        caps.android_api = gpu_caps_detail::query_android_api_level();
        gpu_caps_detail::probe_vulkan(caps);
        gpu_caps_detail::probe_ahb(caps);
        gpu_caps_detail::probe_egl(caps);
#endif
        return caps;
    }();
    return kCaps;
}

} // namespace proresforge

#endif // PRORESFORGE_GPU_CAPS_H
