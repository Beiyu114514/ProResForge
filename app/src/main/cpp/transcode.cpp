// transcode.cpp
//
// 转码管线主体:
//   输入(fd) → 自定义 AVIO → avformat 解码 → filtergraph → 编码 → 自定义 AVIO → 输出(fd)
//   音频:copy 直通 / aac 重采样转码 / drop 丢弃
//   faststart(mp4/mov):结束后把 moov box 挪到 ftyp 之后
//
// 设计要点(与契约 INTERFACES.md 对齐):
//   * 自定义 AVIOContext 由本文件负责释放:avformat_open_input / avformat_close_input /
//     avformat_free_context 都不会关闭 CUSTOM_IO 的 pb(n6.1 源码实测);
//     buffer 的释放见 fd_io_free_avio(必须 free pb->buffer,不是留存指针)。
//   * 取消:全局 std::atomic<bool> g_cancel,主循环轮询;收到取消后立即收尾清理,
//     不写 trailer(残file由 Kotlin 删除)。
//   * 编码器按契约 fallback chain 用 avcodec_find_encoder_by_name 逐个尝试。
//   * 进度:reporter(pct, stage) 在转码线程直接回调 Kotlin(attach 后的同步调用)。

// prores_ks 帧级线程数:3(实测拐点=2,方案"从 3 或 4 中选",0=auto 禁止)。
// 需要 A/B 时用 -DPRF_PRORES_THREADS=1/2/4 覆盖。
#ifndef PRF_PRORES_THREADS
#define PRF_PRORES_THREADS 3
#endif

#include "transcode.h"
#include "dngzip.h"
#include "dngframeq.h"
#include "pf_tuning.h"
#include "pf_filtergraph.h"
#include "pf_color_ref.h"
#include "pf_encpump.h"
#include "gpu_caps.h"
#include "gpu_pipeline.h"
#include "hw_encoder.h"
#include "hw_mux_bridge.h"
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
#include "prf_dng_rs.h"
#endif

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cmath>
#include <string>
#include <vector>
#include <utility>
#include <limits>
#include <thread>
#include <mutex>
#include <new>

#include <unistd.h>
#include <errno.h>
#if defined(__ANDROID__)
#include <sched.h>
#endif

extern "C" {
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersrc.h>
#include <libavfilter/buffersink.h>
#include <libavutil/opt.h>
#include <libavutil/avutil.h>
#include <libavutil/mem.h>
#include <libavutil/imgutils.h>
#include <libavutil/display.h>
#include <libavutil/channel_layout.h>
#include <libavutil/audio_fifo.h>
#include <libavutil/error.h>
#include <libavutil/pixdesc.h>
#include <libavcodec/bsf.h>
#include <libswresample/swresample.h>
}

namespace proresforge {

// ---------------------------------------------------------------------------
// 取消标志
// ---------------------------------------------------------------------------
std::atomic<bool> g_cancel{false};
std::mutex g_cancel_mu;
bool g_transcode_active = false;
bool g_cancel_pending = false;

bool begin_transcode()
{
    std::lock_guard<std::mutex> lk(g_cancel_mu);
    if (g_transcode_active) return false;
    // 消费 nativeRun 启动前已经到达的取消请求。任务结束时会清掉 pending,
    // 因而这里不会把上一任务的旧取消带进新任务。
    g_cancel.store(g_cancel_pending, std::memory_order_relaxed);
    g_cancel_pending = false;
    g_transcode_active = true;
    return true;
}

void end_transcode()
{
    std::lock_guard<std::mutex> lk(g_cancel_mu);
    g_transcode_active = false;
    g_cancel.store(false, std::memory_order_relaxed);
    g_cancel_pending = false;
}

void request_cancel()
{
    std::lock_guard<std::mutex> lk(g_cancel_mu);
    if (g_transcode_active) {
        g_cancel.store(true, std::memory_order_relaxed);
    } else {
        // JobBus 已将任务标成当前任务,但 nativeRun 尚未完成 JNI 参数准备时,
        // 取消先放在 pending,由 begin_transcode 消费为启动即取消。
        g_cancel_pending = true;
    }
}

// 让「未消费的 pending 取消」显式过期:
// 转码根本没起来(probe/fd 早退、nativeRun 前就被判 CANCELLED 跳过)时,残留的
// pending 会被下一次 begin_transcode 消费,把无关的新任务误判成取消。
// 只清 pending:任务已经开跑(g_transcode_active)时取消的是当前转码,不能抹。
void clear_cancel_pending()
{
    std::lock_guard<std::mutex> lk(g_cancel_mu);
    if (!g_transcode_active) g_cancel_pending = false;
}

bool is_cancelled() { return g_cancel.load(std::memory_order_relaxed); }

// R10-5:连续「零进展」轮数上限 kFlushStallLimit = 8 已收敛至 pf_encpump.h，
// 供收尾 flush、主路径 encode_out(R12-3)与 BSF 泵控共用，此处不再重复定义。

// ---------------------------------------------------------------------------
// DNG 序列 zip 的并行解码定参(dngthreads/dngdepth)
// ---------------------------------------------------------------------------
// 为什么不是「有几个核就开几个线程」:LibRaw 解一帧的内存峰值与分辨率成正比,
// 实测(4096x3072 rgb48le=72MB)VmHWM 213MB,即 ≈ rgb 字节数 × 2.95 + 16MB
// (DNG 压缩态 15.7MB + unpack raw 25MB + imgdata.image 100MB + 输出 rgb 72MB,
// 其中大部分 malloc 块 recycle 后不还给内核)。N 路并行就要 N 份,所以线程数
// 必须由内存预算反推,否则 4K DNG 序列会直接把进程推到 LMK 枪口上。
// 预算默认 1GB(= kBudget,见下):dngthreads>0 可强制指定(调参/绕过低内存机型)。
// 同时给主线程(滤镜+编码+写盘)留一个核:线程数最多 cores-1。
// 预取深度默认 2(depth=1 会退化成串行 —— 帧 i+1 的解码必须等帧 i 被取走才开始,
// 实测 433ms→424ms 没有重叠;depth=3/4 相比 2 几乎没有额外收益却多占 72MB/帧)。
// P1-1(2026-10-06)复核「默认 depth 是否随 dngthreads 联动」:host 60 帧矩阵
// (interleaved 4 reps,T=2/T=4 × d2/d3/d4)显示 d 越大墙钟与 user CPU 一致地升
// (瓶颈在 prores_ks 编码线程,不在解码 worker),且每个深度槽位 +130-160MB RSS;
// 唯二看似「d3 更快」的单次跑与受控重复方向相反,判为负载噪声,不满足 ≥10% 门槛。
// 结论:不联动,默认保持 2;spec>0 仍强制优先(语义 0=自动不变)。
// 实测明细与真机复测协议见 docs/INTERFACES.md §10.7.2。
struct DngParallel {
    int nthreads = 1;
    int depth = 2;
    int64_t mem_avail_bytes = 0;
    int64_t budget_bytes = 0;
};

DngParallel dng_parallel_params(int spec_threads, int spec_depth, int w, int h)
{
    DngParallel p;

    // 可用核数:Android 上优先 sched_getaffinity(它反映 cpuset/大核限制),
    // 失败再退回 sysconf,最后退回 4。
    int cores = 0;
#if defined(__ANDROID__)
    cpu_set_t set;
    if (sched_getaffinity(0, sizeof(set), &set) == 0) {
        cores = (int)CPU_COUNT(&set);
    }
#endif
    if (cores <= 0) {
        long sc = sysconf(_SC_NPROCESSORS_ONLN);
        cores = (sc > 0) ? (int)sc : 4;
    }
    if (cores < 1) cores = 1;

    // 单帧峰值预算(bytes)
    const double rgb_bytes = (double)(w > 0 ? w : 4096) * (double)(h > 0 ? h : 3072) *
                             3.0 * 2.0;
    const double peak_per_frame = rgb_bytes * 2.95 + 16.0 * 1048576.0;
    // 阶段 2:按 /proc/meminfo MemAvailable 动态推导预算(35%,夹取 [384MiB, 1.5GiB],
    // 读不到时回退 1GiB),避免低内存机 LMK 同时允许旗舰机吃满内存余量。
    p.mem_avail_bytes = read_mem_available_bytes();
    p.budget_bytes = compute_dng_mem_budget_bytes(p.mem_avail_bytes);
    const double kBudget = static_cast<double>(p.budget_bytes);

    int by_mem = (int)(kBudget / (peak_per_frame > 1.0 ? peak_per_frame : 1.0));
    if (by_mem < 1) by_mem = 1;
    if (by_mem > 4) by_mem = 4;
    if (by_mem > cores - 1) by_mem = cores - 1;   // 给编码留一个核
    if (by_mem < 1) by_mem = 1;                   // 单核设备:仍然正确,只是没并行

    p.nthreads = (spec_threads > 0) ? spec_threads : by_mem;
    if (p.nthreads > cores) p.nthreads = cores;
    if (p.nthreads < 1) p.nthreads = 1;
    if (p.nthreads > 16) p.nthreads = 16;

    p.depth = (spec_depth > 0) ? spec_depth : 2;
    if (p.depth < 2) p.depth = 2;      // 深度 1 没有重叠,等于串行
    if (p.depth > 8) p.depth = 8;
    return p;
}

// ---------------------------------------------------------------------------
// 阶段 1 统一单池帧载体(DNG zip 直写 AV_PIX_FMT_GBRP16LE AVFrame):
//   删掉 DngFrame::rgb(72 MiB) + 独立 AvFramePool(最多 3×72 MiB)双重缓冲,
//   改为把 AVFrame* 直接放进 FrameQueue<DngAvFrame> 槽位。
//   worker 直接解包进 avf(Apple Log 顺手查 128 KiB 1D 表);next() 仅做指针
//   swap(0 B 拷贝);消费端以 AV_BUFFERSRC_FLAG_KEEP_REF 借引用进滤镜图,
//   drain_graph 消费后引用计数回落 1,环回时 worker 通过 av_frame_is_writable()
//   校验后原地复用热页,仅在 fps 滤镜等临时扣帧时安全回退重新分配。
// ---------------------------------------------------------------------------
struct DngAvFrame {
    std::vector<uint8_t> raw;   ///< zip 里读出的原始 DNG 字节(压缩态,容量跨轮复用)
    AVFrame *avf = nullptr;     ///< gbrp16le 帧缓冲(由 av_frame_free 回收)
    int w = 0;
    int h = 0;

    DngAvFrame() = default;
    ~DngAvFrame() { if (avf) av_frame_free(&avf); }

    DngAvFrame(const DngAvFrame &) = delete;
    DngAvFrame &operator=(const DngAvFrame &) = delete;

    DngAvFrame(DngAvFrame &&o) noexcept
        : raw(std::move(o.raw)), avf(o.avf), w(o.w), h(o.h) {
        o.avf = nullptr;
        o.w = 0;
        o.h = 0;
    }

    DngAvFrame &operator=(DngAvFrame &&o) noexcept {
        if (this != &o) {
            raw = std::move(o.raw);
            if (avf) av_frame_free(&avf);
            avf = o.avf;
            o.avf = nullptr;
            w = o.w;
            h = o.h;
            o.w = 0;
            o.h = 0;
        }
        return *this;
    }

    friend void swap(DngAvFrame &a, DngAvFrame &b) noexcept {
        a.raw.swap(b.raw);
        std::swap(a.avf, b.avf);
        std::swap(a.w, b.w);
        std::swap(a.h, b.h);
    }
};

// ---------------------------------------------------------------------------
// fd IO 回调(pread/pwrite + 自维护偏移)
// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// 大文件偏移:本文件 IO 一律 pread64/pwrite64/lseek64(详见 dngzip.cpp 顶部注释)。
// _FILE_OFFSET_BITS=64 不能全文件定义:它会经 FFmpeg 头改变
// ff_AMediaCodec_queueInputBuffer 的 off_t 形参 ABI,并与 libraw.a(以 NDK 默认
// 32 位 off_t 编译)不一致。
// 大文件偏移策略(P2-01,2026-10-11):
//   - 内部(FdIoCtx.pos/size、AVIO 回调形参)统一用 int64_t(与 AVIO 回调一致);
//   - pread64/pwrite64/lseek64 参数处显式转成 off64_t(POSIX 形参要求);
//   - Android LP64: off64_t ≡ int64_t ≡ long(无损);
//   - Android LP32: off64_t ≡ int64_t ≡ long long(无损,host harness 已验证 >4GB)。
// ---------------------------------------------------------------------------
int fd_io_read(void *opaque, uint8_t *buf, int buf_size)
{
    FdIoCtx *c = static_cast<FdIoCtx *>(opaque);
    if (buf_size <= 0) return AVERROR(EINVAL);
    int64_t total = 0;
    while (total < buf_size) {
        ssize_t n = pread64(c->fd, buf + total, (size_t)(buf_size - total),
                            (off64_t)(c->pos + total));
        if (n < 0) {
            if (errno == EINTR) continue;
            return AVERROR(errno);
        }
        if (n == 0) break; // 到文件尾
        total += n;
    }
    c->pos += total;
    return total > 0 ? (int)total : AVERROR_EOF;
}

int fd_io_write(void *opaque, PrfAvioWriteBuf buf, int buf_size)
{
    FdIoCtx *c = static_cast<FdIoCtx *>(opaque);
    if (buf_size <= 0) return AVERROR(EINVAL);
    int64_t total = 0;
    while (total < buf_size) {
        ssize_t n = pwrite64(c->fd, buf + total, (size_t)(buf_size - total),
                             (off64_t)(c->pos + total));
        if (n < 0) {
            if (errno == EINTR) continue;
            return AVERROR(errno);
        }
        // A4:pwrite64 返回 0 表示毫无进展,继续循环只会原地打转(阻塞整条管线),break。
        if (n == 0) break;
        total += n;
    }
    c->pos += total;
    if (c->pos > c->size) c->size = c->pos;
    // A4 后续(Round11「pwrite64==0 空转」项):total==0 说明一个字节都没写出去,
    // 返回 0 会被 avio 当成功,静默产出截断文件;升格为 EIO 让 muxer 走错误路径。
    return total == 0 ? AVERROR(EIO) : (int)total;
}

int64_t fd_io_seek(void *opaque, int64_t offset, int whence)
{
    FdIoCtx *c = static_cast<FdIoCtx *>(opaque);
    // 兼容旧调用方:掩掉 FORCE 位(avio_seek 自身也会掩)
    if (whence & AVSEEK_FORCE) whence &= ~AVSEEK_FORCE;
    int64_t base = 0;
    switch (whence) {
        case AVSEEK_SIZE:
            // 输入返回文件长度,输出返回已写字节数
            return c->size;
        case SEEK_SET:
            base = 0;
            break;
        case SEEK_CUR:
            base = c->pos;
            break;
        case SEEK_END:
            base = c->size;
            break;
        default:
            return AVERROR(EINVAL);
    }
    if (offset > 0 && base > std::numeric_limits<int64_t>::max() - offset)
        return AVERROR(EINVAL);
    if (offset < 0 && base < std::numeric_limits<int64_t>::min() - offset)
        return AVERROR(EINVAL);
    int64_t np = base + offset;
    if (np < 0) return AVERROR(EINVAL);
    c->pos = np;
    return np; // 成功必须返回新偏移
}

AVIOContext *fd_io_new_avio(FdIoCtx *ctx, int buffer_size, bool for_write, uint8_t **out_buf)
{
    *out_buf = nullptr;
    if (buffer_size <= 0) buffer_size = 0x10000;
    uint8_t *buf = (uint8_t *)av_malloc((size_t)buffer_size);
    if (!buf) return nullptr;
    AVIOContext *pb = avio_alloc_context(buf, buffer_size, for_write ? 1 : 0, ctx,
                                         for_write ? nullptr : fd_io_read,
                                         for_write ? fd_io_write : nullptr,
                                         fd_io_seek);
    if (!pb) {
        av_freep(&buf);
        return nullptr;
    }
    if (out_buf) *out_buf = buf;
    return pb;
}

void fd_io_free_avio(AVIOContext **pb, uint8_t **buf)
{
    // 释放语义(关键!):avio_alloc_context 传入的 buffer "可能被 libavformat 换掉"——
    // ffio_set_buf_size(探测/ffio_ensure_seekback)会 av_free 旧 buffer 再装新 buffer,
    // 所以唯一正确的释放对象是 pb->buffer(当前 buffer);调用方留存的原始指针此刻要么
    // 已被释放、要么恰好还等于 pb->buffer,单独 free 都会双free/堆损坏。
    if (pb && *pb) {
        av_freep(&(*pb)->buffer);
        avio_context_free(pb);
        if (buf && *buf) *buf = nullptr;
    } else if (buf && *buf) {
        // pb 没建起来:buffer 从未被托管,还是调用方自己的
        av_freep(buf);
    }
}

int fd_io_open_input(int fd, int64_t length,
                     AVFormatContext **out_ic, FdIoCtx **out_ctx,
                     AVIOContext **out_pb, uint8_t **out_buf)
{
    *out_ic = nullptr;
    *out_ctx = nullptr;
    *out_pb = nullptr;
    *out_buf = nullptr;

    FdIoCtx *ctx = new FdIoCtx();
    ctx->fd = fd;
    ctx->pos = 0;
    if (length > 0) {
        ctx->size = length;
    } else {
        // Kotlin 没给长度:自己探一次(不影响后续,偏移已回到 0)
        // lseek64:off_t 在 LP32 上 32 位,>2GB 的输入长度会截断
        off64_t end = lseek64(fd, 0, SEEK_END);
        ctx->size = end > 0 ? (int64_t)end : 0;
        lseek64(fd, 0, SEEK_SET);
    }

    AVIOContext *pb = fd_io_new_avio(ctx, 0x10000, false, out_buf);
    if (!pb) {
        delete ctx;
        return AVERROR(ENOMEM);
    }

    AVFormatContext *ic = avformat_alloc_context();
    if (!ic) {
        fd_io_free_avio(&pb, out_buf);
        delete ctx;
        return AVERROR(ENOMEM);
    }

    ic->pb = pb;
    ic->flags |= AVFMT_FLAG_CUSTOM_IO;

    // url 传 "",format 传 nullptr,让 avformat 自己探测容器(ProRes .mov/.mxf)
    int ret = avformat_open_input(&ic, "", nullptr, nullptr);
    if (ret < 0) {
        // 失败时 ic 已被 open_input 内部 avformat_free_context 并置 NULL,
        // 自定义 pb 不会被关闭,这里释放。
        fd_io_free_avio(&pb, out_buf);
        delete ctx;
        return ret;
    }

    *out_ic = ic;
    *out_ctx = ctx;
    *out_pb = pb;
    return 0;
}

void fd_io_free_input(AVFormatContext **ic, FdIoCtx **ctx, AVIOContext **pb, uint8_t **buf)
{
    if (ic && *ic) avformat_close_input(ic); // 自定义 pb 不会被它关闭
    fd_io_free_avio(pb, buf);
    if (ctx && *ctx) {
        delete *ctx;
        *ctx = nullptr;
    }
}

int mem_io_read(void *opaque, uint8_t *buf, int buf_size)
{
    MemIoCtx *c = static_cast<MemIoCtx *>(opaque);
    if (!c || !buf || buf_size <= 0) return AVERROR(EINVAL);
    if (c->pos >= c->size) return AVERROR_EOF;
    const int64_t left = c->size - c->pos;
    const int n = (int)std::min<int64_t>(left, buf_size);
    std::memcpy(buf, c->data + c->pos, (size_t)n);
    c->pos += n;
    return n;
}

int64_t mem_io_seek(void *opaque, int64_t offset, int whence)
{
    MemIoCtx *c = static_cast<MemIoCtx *>(opaque);
    if (!c) return AVERROR(EINVAL);
    if (whence & AVSEEK_FORCE) whence &= ~AVSEEK_FORCE;
    if (whence == AVSEEK_SIZE) return c->size;
    int64_t base = 0;
    switch (whence) {
        case SEEK_SET: base = 0; break;
        case SEEK_CUR: base = c->pos; break;
        case SEEK_END: base = c->size; break;
        default: return AVERROR(EINVAL);
    }
    if (base < 0) return AVERROR(EINVAL);
    if (offset > 0 && base > std::numeric_limits<int64_t>::max() - offset)
        return AVERROR(EINVAL);
    if (offset < 0 && (offset == std::numeric_limits<int64_t>::min() || base < -offset))
        return AVERROR(EINVAL);
    const int64_t next = base + offset;
    if (next < 0 || next > c->size) return AVERROR(EINVAL);
    c->pos = next;
    return next;
}

AVIOContext *mem_io_new_avio(MemIoCtx *ctx, int buffer_size, uint8_t **out_buf)
{
    if (out_buf) *out_buf = nullptr;
    if (!ctx) return nullptr;
    if (buffer_size <= 0) buffer_size = 0x10000;
    uint8_t *buf = (uint8_t *)av_malloc((size_t)buffer_size);
    if (!buf) return nullptr;
    AVIOContext *pb = avio_alloc_context(buf, buffer_size, 0, ctx,
                                         mem_io_read, nullptr, mem_io_seek);
    if (!pb) {
        av_free(buf);
        return nullptr;
    }
    if (out_buf) *out_buf = buf;
    return pb;
}

int mem_io_open_input(const uint8_t *data, int64_t length,
                      AVFormatContext **out_ic, MemIoCtx **out_ctx,
                      AVIOContext **out_pb, uint8_t **out_buf)
{
    if (!out_ic || !out_ctx || !out_pb || !out_buf || !data || length <= 0)
        return AVERROR(EINVAL);
    *out_ic = nullptr;
    *out_ctx = nullptr;
    *out_pb = nullptr;
    *out_buf = nullptr;

    MemIoCtx *ctx = new (std::nothrow) MemIoCtx();
    if (!ctx) return AVERROR(ENOMEM);
    ctx->data = data;
    ctx->size = length;
    ctx->pos = 0;
    AVIOContext *pb = mem_io_new_avio(ctx, 0x10000, out_buf);
    if (!pb) {
        delete ctx;
        return AVERROR(ENOMEM);
    }
    AVFormatContext *ic = avformat_alloc_context();
    if (!ic) {
        fd_io_free_avio(&pb, out_buf);
        delete ctx;
        return AVERROR(ENOMEM);
    }
    ic->pb = pb;
    ic->flags |= AVFMT_FLAG_CUSTOM_IO;
    int ret = avformat_open_input(&ic, "", nullptr, nullptr);
    if (ret < 0) {
        fd_io_free_avio(&pb, out_buf);
        delete ctx;
        return ret;
    }
    *out_ic = ic;
    *out_ctx = ctx;
    *out_pb = pb;
    return 0;
}

void mem_io_free_input(AVFormatContext **ic, MemIoCtx **ctx,
                       AVIOContext **pb, uint8_t **buf)
{
    if (ic && *ic) avformat_close_input(ic);
    fd_io_free_avio(pb, buf);
    if (ctx && *ctx) {
        delete *ctx;
        *ctx = nullptr;
    }
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------
const char *err_str(int errnum)
{
    static thread_local char buf[AV_ERROR_MAX_STRING_SIZE];
    av_strerror(errnum, buf, sizeof(buf));
    return buf;
}

enum AVPixelFormat parse_pix_fmt(const std::string &s)
{
    if (s.empty()) return AV_PIX_FMT_NONE;
    return av_get_pix_fmt(s.c_str());
}

int detect_rotation_deg(AVStream *st, const std::string &rotate_spec)
{
    // 显式值优先(auto 才识别 display matrix side data)
    if (!rotate_spec.empty() && rotate_spec != "auto") {
        long v = std::strtol(rotate_spec.c_str(), nullptr, 10);
        if (v < 0) v = -v;
        v = v % 360;
        switch (v) {
            case 90: return 90;
            case 180: return 180;
            case 270: return 270;
            default: return 0;
        }
    }
    if (!st) return 0;
    const int32_t *matrix =
        (const int32_t *)av_stream_get_side_data(st, AV_PKT_DATA_DISPLAYMATRIX, nullptr);
    if (!matrix && st->codecpar) {
        // 探测路径不跑 avformat_find_stream_info,_mov demuxer 把矩阵挂在
        // codecpar->coded_side_data(只有 find_stream_info 才迁到 stream side data),
        // 这里兜底读一遍,否则摄像头竖拍文件探测会报 rot=0。
        const AVPacketSideData *sd = av_packet_side_data_get(
            st->codecpar->coded_side_data, st->codecpar->nb_coded_side_data,
            AV_PKT_DATA_DISPLAYMATRIX);
        if (sd && sd->size >= 9 * sizeof(int32_t))
            matrix = (const int32_t *)sd->data;
    }
    if (!matrix) return 0;
    // 与 ffmpeg CLI autorotate 同一套算法(display matrix → 顺时针角度)
    double theta = -av_display_rotation_get(matrix);
    theta -= 360.0 * std::floor(theta / 360.0 + 0.9 / 360.0);
    if (std::fabs(theta - 90.0) < 0.01) return 90;
    if (std::fabs(theta - 180.0) < 0.01) return 180;
    if (std::fabs(theta - 270.0) < 0.01) return 270;
    return 0;
}

// ---------------------------------------------------------------------------
// 以下为文件内部实现
// ---------------------------------------------------------------------------
namespace {

int round_down_even(int v) { return v & ~1; }

int pix_depth(enum AVPixelFormat f)
{
    const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(f);
    return d ? d->comp[0].depth : 8;
}

// 进度上报:frames 由调用方传入(Pipe::frames),这里不持有计数状态
struct Reporter {
    const TranscodeParams *p = nullptr;
    int64_t total = -1;

    void operator()(int pct, const char *stage, int64_t frames) const
    {
        if (p && p->on_progress) p->on_progress(pct, stage, frames, total, p->user);
    }
};

uint32_t be32(const uint8_t *p)
{
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) | ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

uint64_t be64(const uint8_t *p)
{
    uint64_t v = 0;
    for (int i = 0; i < 8; i++) v = (v << 8) | (uint64_t)p[i];
    return v;
}

struct TopBox {
    int64_t off;
    int64_t size;
    char type[5];
};

struct MoovOffsetCheck {
    bool have_first = false;
    size_t relative_offset = 0;
    size_t width = 0;
    uint64_t expected = 0;
};

static bool local_box(const uint8_t *data, size_t limit, size_t off,
                      size_t *size, size_t *header)
{
    if (!data || !size || !header || off > limit || limit - off < 8) return false;
    const uint32_t s32 = be32(data + off);
    uint64_t raw_size = s32;
    size_t hdr = 8;
    if (s32 == 1) {
        if (limit - off < 16) return false;
        raw_size = be64(data + off + 8);
        hdr = 16;
    } else if (s32 == 0) {
        raw_size = (uint64_t)(limit - off);
    }
    if (raw_size < hdr || raw_size > (uint64_t)(limit - off) ||
        raw_size > (uint64_t)std::numeric_limits<size_t>::max()) return false;
    *size = (size_t)raw_size;
    *header = hdr;
    return true;
}

static bool box_type_is(const uint8_t *type, const char *name)
{
    return type && name && std::memcmp(type, name, 4) == 0;
}

static void put_be32(uint8_t *p, uint32_t v)
{
    p[0] = (uint8_t)(v >> 24);
    p[1] = (uint8_t)(v >> 16);
    p[2] = (uint8_t)(v >> 8);
    p[3] = (uint8_t)v;
}

static void put_be64(uint8_t *p, uint64_t v)
{
    for (int i = 7; i >= 0; i--) {
        p[i] = (uint8_t)v;
        v >>= 8;
    }
}

static bool is_moov_container(const uint8_t *type)
{
    return box_type_is(type, "moov") || box_type_is(type, "trak") ||
           box_type_is(type, "mdia") || box_type_is(type, "minf") ||
           box_type_is(type, "stbl");
}

static bool rewrite_chunk_offsets(uint8_t *data, size_t off, size_t size, size_t header,
                                  uint64_t delta, MoovOffsetCheck *check,
                                  const char **why)
{
    const size_t width = box_type_is(data + off + 4, "stco") ? 4 : 8;
    if (size < header + 8) {
        if (why) *why = "chunk-offset-header";
        return false;
    }
    const size_t payload_size = size - header;
    const uint32_t count = be32(data + off + header + 4);
    if (count > (payload_size - 8) / width) {
        if (why) *why = "chunk-offset-count";
        return false;
    }
    uint8_t *entry = data + off + header + 8;
    for (uint32_t i = 0; i < count; i++, entry += width) {
        const uint64_t old_value = width == 4 ? (uint64_t)be32(entry) : be64(entry);
        const uint64_t max_value = width == 4
                                       ? (uint64_t)std::numeric_limits<uint32_t>::max()
                                       : std::numeric_limits<uint64_t>::max();
        if (delta > max_value || old_value > max_value - delta) {
            if (why) *why = width == 4 ? "stco-overflow" : "co64-overflow";
            return false;
        }
        const uint64_t value = old_value + delta;
        if (width == 4) put_be32(entry, (uint32_t)value);
        else put_be64(entry, value);
        if (check && !check->have_first) {
            check->have_first = true;
            check->relative_offset = (size_t)(entry - data);
            check->width = width;
            check->expected = value;
        }
    }
    return true;
}

static bool rewrite_moov_children(uint8_t *data, size_t begin, size_t end,
                                  uint64_t delta, MoovOffsetCheck *check,
                                  const char **why)
{
    size_t off = begin;
    while (off < end) {
        size_t size = 0, header = 0;
        if (!local_box(data, end, off, &size, &header)) {
            if (why) *why = "moov-child-structure";
            return false;
        }
        const uint8_t *type = data + off + 4;
        if (box_type_is(type, "stco") || box_type_is(type, "co64")) {
            if (!rewrite_chunk_offsets(data, off, size, header, delta, check, why))
                return false;
        } else if (is_moov_container(type)) {
            const size_t child_begin = off + header;
            if (!rewrite_moov_children(data, child_begin, off + size, delta, check, why))
                return false;
        }
        off += size;
    }
    return off == end;
}

static bool rewrite_moov_chunk_offsets(std::vector<uint8_t> &data, int64_t delta,
                                       MoovOffsetCheck *check, const char **why)
{
    if (delta <= 0 || data.size() < 8) {
        if (why) *why = "moov-rewrite-arg";
        return false;
    }
    size_t root_size = 0, root_header = 0;
    if (!local_box(data.data(), data.size(), 0, &root_size, &root_header) ||
        root_size != data.size() || !box_type_is(data.data() + 4, "moov")) {
        if (why) *why = "moov-root-structure";
        return false;
    }
    return rewrite_moov_children(data.data(), root_header, root_size,
                                 (uint64_t)delta, check, why);
}

// ---------------------------------------------------------------------------
// faststart:把顶层 moov 挪到 ftyp 之后(box 边界分块搬移)。
// 内存只占 moov 本体 + 一个 4MB 块,任意大小文件都适用;失败/异常一律返回 false,
// 调用方保持原文件即可。
// ---------------------------------------------------------------------------
bool pread_exact(int fd, void *buf, size_t n, int64_t off)
{
    uint8_t *p = (uint8_t *)buf;
    size_t got = 0;
    while (got < n) {
        // pread64:见文件头「大文件偏移」注释
        ssize_t r = pread64(fd, p + got, n - got, (off64_t)(off + (int64_t)got));
        if (r < 0) {
            if (errno == EINTR) continue;
            return false;
        }
        if (r == 0) return false;
        got += (size_t)r;
    }
    return true;
}

bool pwrite_exact(int fd, const void *buf, size_t n, int64_t off)
{
    const uint8_t *p = (const uint8_t *)buf;
    size_t done = 0;
    while (done < n) {
        // pwrite64:见文件头「大文件偏移」注释
        ssize_t r = pwrite64(fd, p + done, n - done, (off64_t)(off + (int64_t)done));
        if (r < 0) {
            if (errno == EINTR) continue;
            return false;
        }
        // 与 fd_io_write(A4)对齐:pwrite64 返回 0 表示无进展,避免收尾死循环。
        if (r == 0) {
            errno = EIO;
            return false;
        }
        done += (size_t)r;
    }
    return true;
}

// 扫描 fd 上 [0, size) 的顶层 box 序列(逐个 pread 8/16 字节头,不整读文件)。
// 返回:0 = 完整铺满整个文件;1 = IO 失败(pre/pwrite 返回 false);2 = 结构不可信
// (box 头截断、大小越界、或顶层 box 没有精确铺满整个文件)。
// 调用方按返回值区分「IO 错」与「结构错」,不要把陈旧 errno 当失败原因。
static int scan_top_level(int fd, int64_t size, std::vector<TopBox> &boxes)
{
    boxes.clear();
    if (size < 0) return 2;
    int64_t i = 0;
    while (size - i >= 8) {
        uint8_t h[16];
        if (!pread_exact(fd, h, 8, i)) return 1;
        const uint32_t s32 = be32(h);
        uint64_t sz_u64 = 0;
        int64_t hdr = 8;
        if (s32 == 1) {
            if (size - i < 16) return 2;
            if (!pread_exact(fd, h, 16, i)) return 1;
            sz_u64 = be64(h + 8);
            hdr = 16;
        } else if (s32 == 0) {
            sz_u64 = (uint64_t)(size - i); // 直到文件尾
        } else {
            sz_u64 = (uint64_t)s32;
        }
        const uint64_t rem = (uint64_t)(size - i);
        if (sz_u64 < (uint64_t)hdr ||
            sz_u64 > rem ||
            sz_u64 > (uint64_t)std::numeric_limits<int64_t>::max()) {
            return 2; // 截断/损坏/溢出
        }
        const int64_t sz = (int64_t)sz_u64;
        TopBox b;
        b.off = i;
        b.size = sz;
        std::memcpy(b.type, h + 4, 4);
        b.type[4] = 0;
        boxes.push_back(b);
        i += sz;
    }
    if (i != size) return 2; // 顶层结构不完整,放弃
    return 0;
}

// 输出 fd 的当前文件长度(真实字节数)。faststart 调用点处 out_pb 已释放,
// avio_size/avio_tell 不再可用,这里直接问 fd。只查询、不写文件;
// 失败(含 fd 无效)返回 -1。
static int64_t out_fd_len(int fd)
{
    if (fd < 0) return -1;
    off64_t e = lseek64(fd, 0, SEEK_END);
    return (e < 0) ? (int64_t)-1 : (int64_t)e;
}

// faststart 失败点(P1-03 可观测性):point = 阶段内的具体步骤;
// err != 0 = 相关 errno(IO 类失败点),0 = 不适用(参数/结构/自检类)。
struct FaststartFail {
    const char *point = "unknown";
    int err = 0;
};

// 置失败点并返回 false。IO 类失败点(刚刚 pread/pwrite 失败,errno 必定是新的)
// 用 PRF_FS_FAIL;参数/结构/自检类失败点 errno 不适用,用 PRF_FS_FAIL_NOERR,
// 避免把陈旧 errno 当成失败原因上报。
#define PRF_FS_FAIL(msg)       do { if (fail) { fail->point = (msg); fail->err = errno; } return false; } while (0)
#define PRF_FS_FAIL_NOERR(msg) do { if (fail) { fail->point = (msg); fail->err = 0; } return false; } while (0)

bool faststart_move_moov(FdIoCtx *oc, FaststartFail *fail = nullptr)
{
    if (!oc || oc->fd < 0) PRF_FS_FAIL_NOERR("bad-arg");
    const int64_t size = oc->size;
    if (size <= 0) PRF_FS_FAIL_NOERR("bad-size");

    // 扫描顶层 box(逐个 pread 头部,不整读文件)
    std::vector<TopBox> boxes;
    const int sr = scan_top_level(oc->fd, size, boxes);
    if (sr == 1) PRF_FS_FAIL("scan-io");
    if (sr == 2) PRF_FS_FAIL_NOERR("scan-structure");
    if (boxes.size() < 2) PRF_FS_FAIL_NOERR("too-few-boxes");

    int moov = -1, ftyp = -1;
    for (size_t k = 0; k < boxes.size(); k++) {
        if (moov < 0 && std::strcmp(boxes[k].type, "moov") == 0) moov = (int)k;
        if (ftyp < 0 && std::strcmp(boxes[k].type, "ftyp") == 0) ftyp = (int)k;
    }
    if (moov < 0) PRF_FS_FAIL_NOERR("no-moov");            // 没有 moov,保持原样
    if (moov == 0) return true;                            // 已在文件头
    if (ftyp >= 0 && moov == ftyp + 1) return true;        // 已紧跟 ftyp

    // moov 是元数据(通常几百 KB)整个读进内存;异常大时放弃(best effort)
    if (boxes[moov].size > ((int64_t)256 << 20)) PRF_FS_FAIL_NOERR("moov-too-large");
    std::vector<uint8_t> moov_data((size_t)boxes[moov].size);
    if (!pread_exact(oc->fd, moov_data.data(), moov_data.size(), boxes[moov].off))
        PRF_FS_FAIL("read-moov");

    // 布局 [ftyp][A][moov][B] → [ftyp][moov][A][B]:
    // A 整体右移 moov 大小,moov 落到 a_begin,B 不动。
    // 从尾部往前按块搬:每个块的目的地址都在未搬源数据之后(最远落入旧 moov 区,
    // 已缓冲),不会自我覆盖;A 右移后的终点恰好是旧 moov 末尾,永不越入 B。
    const int64_t a_begin = (ftyp >= 0) ? boxes[ftyp].off + boxes[ftyp].size : 0;
    const int64_t a_end = boxes[moov].off;
    const int64_t delta = boxes[moov].size;
    if (a_end < a_begin) PRF_FS_FAIL_NOERR("bad-layout");

    // Chunk offsets are absolute file positions. Rewrite the in-memory moov
    // before shifting A; otherwise every relocated media chunk points at stale data.
    MoovOffsetCheck moov_check;
    const char *rewrite_why = nullptr;
    if (!rewrite_moov_chunk_offsets(moov_data, delta, &moov_check, &rewrite_why))
        PRF_FS_FAIL_NOERR(rewrite_why ? rewrite_why : "rewrite-moov");

    const int64_t kChunk = 4 << 20;
    const int64_t chunk_sz = (kChunk < delta) ? kChunk : delta;
    std::vector<uint8_t> chunk((size_t)chunk_sz);
    int64_t pos = a_end;
    while (pos > a_begin) {
        int64_t n = (pos - a_begin > chunk_sz) ? chunk_sz : (pos - a_begin);
        pos -= n;
        if (!pread_exact(oc->fd, chunk.data(), (size_t)n, pos))
            PRF_FS_FAIL("shift-A-read");
        if (!pwrite_exact(oc->fd, chunk.data(), (size_t)n, pos + delta))
            PRF_FS_FAIL("shift-A-write");
    }
    if (!pwrite_exact(oc->fd, moov_data.data(), moov_data.size(), a_begin))
        PRF_FS_FAIL("write-moov");

    // Verify a rewritten chunk offset from the bytes actually stored on disk.
    if (moov_check.have_first) {
        uint8_t actual_bytes[8] = {};
        const size_t n = moov_check.width;
        if (!pread_exact(oc->fd, actual_bytes, n,
                         a_begin + (int64_t)moov_check.relative_offset))
            PRF_FS_FAIL("verify-chunk-offset-io");
        const uint64_t actual = n == 4 ? (uint64_t)be32(actual_bytes) : be64(actual_bytes);
        if (actual != moov_check.expected)
            PRF_FS_FAIL_NOERR("verify-chunk-offset");
    }

    // ---- 搬移后结构自检(P1-03)----
    // 只相信重新读回来的字节:pwrite 返回成功不等于设备上的字节顺序正确,而
    // 半搬移文件与成品的区别只有顶层 box 顺序。重新扫描输出并核对
    // [ftyp][moov](无 ftyp 时为 [moov])、moov 偏移/尺寸与总长度不变,
    // 任一不符即判失败 —— 让成功路径调用方把这种文件按失败任务收尾,
    // 而不是当成「faststart 已完成」的成品。
    std::vector<TopBox> nb;
    const int vr = scan_top_level(oc->fd, size, nb);
    if (vr == 1) PRF_FS_FAIL("verify-rescan-io");
    if (vr == 2) PRF_FS_FAIL_NOERR("verify-rescan-structure");
    const size_t want_moov = (ftyp >= 0) ? 1 : 0;   // 期望 moov 落在第几个 box
    if (nb.size() <= want_moov) PRF_FS_FAIL_NOERR("verify-box-count");
    if (ftyp >= 0 && std::strcmp(nb[0].type, "ftyp") != 0)
        PRF_FS_FAIL_NOERR("verify-box0-not-ftyp");
    if (std::strcmp(nb[want_moov].type, "moov") != 0)
        PRF_FS_FAIL_NOERR("verify-moov-not-first");
    if (nb[want_moov].off != a_begin) PRF_FS_FAIL_NOERR("verify-moov-offset");
    if (nb[want_moov].size != boxes[moov].size) PRF_FS_FAIL_NOERR("verify-moov-size");

    oc->pos = 0;
    return true;
}

#undef PRF_FS_FAIL
#undef PRF_FS_FAIL_NOERR

// ---------------------------------------------------------------------------
// 编码器选择(契约 §3.2 fallback chain)
// ---------------------------------------------------------------------------
struct Family {
    const char *name;      // 契约 vcodec 值
    const char *chain[4];  // avcodec_find_encoder_by_name 顺序,nullptr 结尾
    const char *container; // 输出容器名
};

const Family kFamilies[] = {
    {"h264", {"h264_mediacodec", "libx264", nullptr}, "mp4"},
    {"hevc", {"hevc_mediacodec", "libx265", nullptr}, "mp4"},
    {"vp9", {"libvpx-vp9", nullptr}, "webm"},
    {"prores", {"prores_ks", nullptr}, "mov"},
};

std::string lower(const std::string &s)
{
    std::string o;
    o.reserve(s.size());
    for (size_t i = 0; i < s.size(); i++) o += (char)tolower((unsigned char)s[i]);
    return o;
}

// 契约 vcodec 常见写法归一到上面四个家族;nullptr = 未知
const Family *family_of(const std::string &vcodec)
{
    std::string v = lower(vcodec);
    if (v == "h264" || v == "h.264" || v == "avc" || v == "libx264" || v == "x264" ||
        v == "h264_mediacodec")
        return &kFamilies[0];
    if (v == "hevc" || v == "h.265" || v == "h265" || v == "libx265" || v == "x265" ||
        v == "hevc_mediacodec")
        return &kFamilies[1];
    if (v == "vp9" || v == "libvpx-vp9" || v == "libvpx") return &kFamilies[2];
    if (v == "prores" || v == "prores_ks" || v == "proresks") return &kFamilies[3];
    return nullptr;
}

// 用户显式写了某个编码器名时,把它排到链首(尊重显式选择)
std::vector<std::string> build_chain(const Family *f, const std::string &vcodec)
{
    std::vector<std::string> chain;
    std::string v = lower(vcodec);
    for (int i = 0; f->chain[i]; i++) {
        std::string n(f->chain[i]);
        if (n == v && (chain.empty() || chain[0] != v)) chain.insert(chain.begin(), v);
        else chain.push_back(n);
    }
    if (chain.empty()) chain.push_back(f->chain[0]);
    return chain;
}

bool codec_supports(const AVCodec *c, enum AVPixelFormat f)
{
    if (!c->pix_fmts) return true; // 未声明则信任
    for (const enum AVPixelFormat *p = c->pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == f) return true;
    }
    return false;
}

enum AVPixelFormat codec_best_fmt(const AVCodec *c)
{
    static const enum AVPixelFormat pri[] = {
        AV_PIX_FMT_YUV420P,     AV_PIX_FMT_YUV420P10LE, AV_PIX_FMT_YUV422P,
        AV_PIX_FMT_YUV422P10LE, AV_PIX_FMT_YUV444P10LE, AV_PIX_FMT_NV12,
        AV_PIX_FMT_YUVJ420P,
    };
    if (!c->pix_fmts) return AV_PIX_FMT_YUV420P;
    for (size_t i = 0; i < sizeof(pri) / sizeof(pri[0]); i++) {
        if (codec_supports(c, pri[i])) return pri[i];
    }
    return AV_PIX_FMT_NONE;
}

// 依 fallback chain 找编码器,实际像素格式写回 *fmt
const AVCodec *pick_video_encoder(const std::vector<std::string> &chain,
                                  enum AVPixelFormat want, enum AVPixelFormat *fmt)
{
    *fmt = AV_PIX_FMT_NONE;
    // 第一轮:优先满足请求的 pixfmt
    for (size_t i = 0; i < chain.size(); i++) {
        const AVCodec *c = avcodec_find_encoder_by_name(chain[i].c_str());
        if (!c) continue;
        if (want != AV_PIX_FMT_NONE && codec_supports(c, want)) {
            *fmt = want;
            return c;
        }
    }
    // 第二轮:允许降到该编码器支持的格式(保证出片)
    for (size_t i = 0; i < chain.size(); i++) {
        const AVCodec *c = avcodec_find_encoder_by_name(chain[i].c_str());
        if (!c) continue;
        enum AVPixelFormat f = codec_best_fmt(c);
        if (f != AV_PIX_FMT_NONE) {
            *fmt = f;
            return c;
        }
    }
    return nullptr;
}

// crf → mediacodec 目标码率(契约 §3.2:18→0.35 / 23→0.18 / 28→0.10 线性插值)
int64_t estimate_mc_bitrate(int64_t src_bps, int crf, int w, int h, int fps)
{
    return hw_estimate_bitrate(src_bps, crf, w, h, fps);
}

// ---------------------------------------------------------------------------
// filtergraph 描述串(契约 §7)
//   buffer → [autorotate transpose] → scale → setsar → format → [lut3d | split+blend] → [fps]
//   → buffersink
// ---------------------------------------------------------------------------
std::string build_descr(const proresforge::Spec &spec, int fps_num, int fps_den,
                        enum AVPixelFormat out_fmt, int rotation,
                        bool need_scale, int out_w, int out_h,
                        bool skip_lut = false,
                        const PfEditSpec *edit = nullptr,
                        int pre_straighten_w = 0,
                        int pre_straighten_h = 0)
{
    // [in]/[out] 标签把解析出的链连到手动创建的 buffersrc("in")/buffersink("out"):
    // 没有标签时 parse_ptr 不会自动连线,avfilter_graph_config 会报 pad 未连接。
    const char *pf = av_get_pix_fmt_name(out_fmt);
    const std::string pfname = (pf && *pf) ? pf : "yuv420p";
#if LIBAVFILTER_VERSION_MAJOR >= 10
    const bool use_bt2020_short_name = true;
#else
    const bool use_bt2020_short_name = false;
#endif
    return pf_build_transcode_filter_descr(
        spec.get(SpecKeys::kSource),
        spec.get(SpecKeys::kDngMap),
        spec.get(SpecKeys::kScaleFlags),
        spec.get(SpecKeys::kLut),
        spec.get_d(SpecKeys::kLutIntensity, 1.0),
        fps_num,
        fps_den,
        pfname,
        pix_depth(out_fmt),
        rotation,
        need_scale,
        out_w,
        out_h,
        skip_lut,
        use_bt2020_short_name,
        edit,
        pre_straighten_w,
        pre_straighten_h);
}

bool container_takes_audio(const AVOutputFormat *ofmt, enum AVCodecID id)
{
    if (!ofmt) return false;
    return avformat_query_codec(ofmt, id, FF_COMPLIANCE_NORMAL) == 1;
}

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
static int32_t resolve_rs_color_space(enum AVColorSpace cs)
{
    switch (cs) {
        case AVCOL_SPC_BT2020_NCL:
        case AVCOL_SPC_BT2020_CL:
            return PRF_RS_CS_BT2020;
        case AVCOL_SPC_BT470BG:
        case AVCOL_SPC_SMPTE170M:
            return PRF_RS_CS_BT601;
        default:
            return PRF_RS_CS_BT709;
    }
}
#endif

// ---------------------------------------------------------------------------
// 管线上下文(把解码→filter→编码→写盘这段收拢成小函数,冲刷与常规路径复用)
// ---------------------------------------------------------------------------
struct Pipe {
    AVFormatContext *oc = nullptr;
    AVFormatContext *ic = nullptr;
    AVCodecContext *dec = nullptr;
    AVCodecContext *enc = nullptr;
    AVFilterGraph *g = nullptr;
    AVFilterContext *fsrc = nullptr;
    AVFilterContext *fsink = nullptr;
    AVRational sink_tb{0, 1};
    AVRational enc_tb{1, 25};
    AVStream *vost = nullptr;
    AVFrame *dframe = nullptr;
    AVFrame *sframe = nullptr;
    AVPacket *pkt = nullptr; // 视频编码输出
    int64_t last_pts = AV_NOPTS_VALUE; // 编码器 time_base 下上一帧 pts(见 encode_out 注释)
    int64_t synth_pts = 0;   // 源缺 pts 时的合成帧号
    int64_t frames = 0;
    int64_t total = -1;
    int64_t duration_us = 0;
    int fps_num = 25;
    int fps_den = 1;
    bool trim_active = false;
    int64_t trim_start_us = 0;
    int64_t trim_end_us = 0;
    bool trim_done = false;
    bool tonemap_active = false;
    HdrTransferRef src_hdr_trc = HdrTransferRef::kNone;
    PfFx fx;
    AVRational src_vtb{1, 25};
    Reporter rep;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    PrfRsLut *rs_lut = nullptr;
    int32_t rs_lut_pix_fmt = PRF_RS_PIXFMT_YUV420P;
    int32_t rs_lut_default_cs = PRF_RS_CS_BT709;
    PrfRsSession *rs_prores_sess = nullptr;
    int32_t rs_prores_pix_fmt = PRF_RS_PIXFMT_YUV422P10LE;
    uint8_t rs_prores_cprim = 2;
    uint8_t rs_prores_ctrc = 2;
    uint8_t rs_prores_cspace = 2;
#endif
};

// ---------------------------------------------------------------------------
// HDR -> SDR Hable Tonemap 与 FilmFx（暗角 / 胶片颗粒 / 轻度 3x3 锐化）YUV 平面实现
// 支持 YUV420P / YUVJ420P / YUV422P / NV12 / YUV420P10LE / YUV422P10LE / YUV444P10LE
// ---------------------------------------------------------------------------
static inline bool pf_supports_yuv_post_fx(int fmt)
{
    return fmt == AV_PIX_FMT_YUV420P || fmt == AV_PIX_FMT_YUVJ420P ||
           fmt == AV_PIX_FMT_YUV422P || fmt == AV_PIX_FMT_NV12 ||
           fmt == AV_PIX_FMT_YUV420P10LE || fmt == AV_PIX_FMT_YUV422P10LE ||
           fmt == AV_PIX_FMT_YUV444P10LE;
}

static void pf_apply_tonemap_hable_frame(AVFrame *f, HdrTransferRef trc)
{
    if (!f || trc == HdrTransferRef::kNone || f->width <= 0 || f->height <= 0) return;
    const int w = f->width;
    const int h = f->height;
    const int fmt = f->format;
    const bool is_10bit = (fmt == AV_PIX_FMT_YUV420P10LE || fmt == AV_PIX_FMT_YUV422P10LE ||
                           fmt == AV_PIX_FMT_YUV444P10LE);
    const bool is_422 = (fmt == AV_PIX_FMT_YUV422P || fmt == AV_PIX_FMT_YUV422P10LE);
    const bool is_444 = (fmt == AV_PIX_FMT_YUV444P10LE);
    const bool is_nv12 = (fmt == AV_PIX_FMT_NV12);
    const bool is_8bit_planar = (fmt == AV_PIX_FMT_YUV420P || fmt == AV_PIX_FMT_YUVJ420P || fmt == AV_PIX_FMT_YUV422P);
    if (!is_10bit && !is_nv12 && !is_8bit_planar) return;

    const bool full = (f->color_range == AVCOL_RANGE_JPEG || fmt == AV_PIX_FMT_YUVJ420P);
    const float max_v = is_10bit ? 1023.0f : 255.0f;
    const float y_off = full ? 0.0f : (is_10bit ? 64.0f : 16.0f);
    const float y_rng = full ? max_v : (is_10bit ? 876.0f : 219.0f);
    const float c_mid = is_10bit ? 512.0f : 128.0f;
    const float c_rng = full ? max_v : (is_10bit ? 896.0f : 224.0f);
    const int sx = is_444 ? 1 : 2;
    const int sy = (is_422 || is_444) ? 1 : 2;
    const int cw = is_444 ? w : (w + 1) / 2;
    const int ch = (is_422 || is_444) ? h : (h + 1) / 2;

    auto read_y = [&](int x, int y) -> float {
        if (is_10bit) {
            const uint16_t *row = reinterpret_cast<const uint16_t *>(f->data[0] + (size_t)y * (size_t)f->linesize[0]);
            return std::clamp(((float)row[x] - y_off) / y_rng, 0.0f, 1.0f);
        }
        return std::clamp(((float)f->data[0][(size_t)y * (size_t)f->linesize[0] + x] - y_off) / y_rng, 0.0f, 1.0f);
    };
    auto write_y = [&](int x, int y, float v) {
        const float raw = std::clamp(v * y_rng + y_off, 0.0f, max_v);
        if (is_10bit) {
            uint16_t *row = reinterpret_cast<uint16_t *>(f->data[0] + (size_t)y * (size_t)f->linesize[0]);
            row[x] = (uint16_t)std::lround(raw);
        } else {
            f->data[0][(size_t)y * (size_t)f->linesize[0] + x] = (uint8_t)std::lround(raw);
        }
    };
    auto read_uv = [&](int cx, int cy, float &u, float &v) {
        if (is_10bit) {
            const uint16_t *ur = reinterpret_cast<const uint16_t *>(f->data[1] + (size_t)cy * (size_t)f->linesize[1]);
            const uint16_t *vr = reinterpret_cast<const uint16_t *>(f->data[2] + (size_t)cy * (size_t)f->linesize[2]);
            u = ((float)ur[cx] - c_mid) / c_rng;
            v = ((float)vr[cx] - c_mid) / c_rng;
        } else if (is_nv12) {
            const uint8_t *uvr = f->data[1] + (size_t)cy * (size_t)f->linesize[1];
            u = ((float)uvr[cx * 2] - c_mid) / c_rng;
            v = ((float)uvr[cx * 2 + 1] - c_mid) / c_rng;
        } else {
            u = ((float)f->data[1][(size_t)cy * (size_t)f->linesize[1] + cx] - c_mid) / c_rng;
            v = ((float)f->data[2][(size_t)cy * (size_t)f->linesize[2] + cx] - c_mid) / c_rng;
        }
    };
    auto write_uv = [&](int cx, int cy, float u, float v) {
        const float ur = std::clamp(u * c_rng + c_mid, 0.0f, max_v);
        const float vr = std::clamp(v * c_rng + c_mid, 0.0f, max_v);
        if (is_10bit) {
            uint16_t *up = reinterpret_cast<uint16_t *>(f->data[1] + (size_t)cy * (size_t)f->linesize[1]);
            uint16_t *vp = reinterpret_cast<uint16_t *>(f->data[2] + (size_t)cy * (size_t)f->linesize[2]);
            up[cx] = (uint16_t)std::lround(ur);
            vp[cx] = (uint16_t)std::lround(vr);
        } else if (is_nv12) {
            uint8_t *uvp = f->data[1] + (size_t)cy * (size_t)f->linesize[1];
            uvp[cx * 2] = (uint8_t)std::lround(ur);
            uvp[cx * 2 + 1] = (uint8_t)std::lround(vr);
        } else {
            f->data[1][(size_t)cy * (size_t)f->linesize[1] + cx] = (uint8_t)std::lround(ur);
            f->data[2][(size_t)cy * (size_t)f->linesize[2] + cx] = (uint8_t)std::lround(vr);
        }
    };

    // BT.2020nc -> RGB -> Hable -> BT.709
    for (int cy = 0; cy < ch; ++cy) {
        for (int cx = 0; cx < cw; ++cx) {
            float u = 0.0f, v = 0.0f;
            read_uv(cx, cy, u, v);
            float u_acc = 0.0f, v_acc = 0.0f;
            int cnt = 0;
            const int y0 = cy * sy;
            const int x0 = cx * sx;
            for (int dy = 0; dy < sy && (y0 + dy) < h; ++dy) {
                for (int dx = 0; dx < sx && (x0 + dx) < w; ++dx) {
                    const float yv = read_y(x0 + dx, y0 + dy);
                    // BT.2020nc (Kr=0.2627, Kb=0.0593) -> R'G'B'
                    const float r2020 = yv + 1.4746f * v;
                    const float b2020 = yv + 1.8814f * u;
                    const float g2020 = yv - 0.16455f * u - 0.57135f * v;
                    const Rgb3f sdr = ref_tonemap_hable_rgb({r2020, g2020, b2020}, trc);
                    // R'G'B' -> BT.709 (Kr=0.2126, Kb=0.0722)
                    const float y709 = 0.2126f * sdr.r + 0.7152f * sdr.g + 0.0722f * sdr.b;
                    const float u709 = (sdr.b - y709) / 1.8556f;
                    const float v709 = (sdr.r - y709) / 1.5748f;
                    write_y(x0 + dx, y0 + dy, y709);
                    u_acc += u709;
                    v_acc += v709;
                    ++cnt;
                }
            }
            if (cnt > 0) write_uv(cx, cy, u_acc / (float)cnt, v_acc / (float)cnt);
        }
    }
    f->colorspace = AVCOL_SPC_BT709;
    f->color_primaries = AVCOL_PRI_BT709;
    f->color_trc = AVCOL_TRC_BT709;
}

static void pf_apply_fx_frame(AVFrame *f, const PfFx &fx, uint32_t frame_idx)
{
    if (!f || !fx.active || f->width <= 0 || f->height <= 0) return;
    const int w = f->width;
    const int h = f->height;
    const int fmt = f->format;
    const bool is_10bit = (fmt == AV_PIX_FMT_YUV420P10LE || fmt == AV_PIX_FMT_YUV422P10LE ||
                           fmt == AV_PIX_FMT_YUV444P10LE);
    const bool is_422 = (fmt == AV_PIX_FMT_YUV422P || fmt == AV_PIX_FMT_YUV422P10LE);
    const bool is_444 = (fmt == AV_PIX_FMT_YUV444P10LE);
    const bool is_nv12 = (fmt == AV_PIX_FMT_NV12);
    const bool is_8bit_planar = (fmt == AV_PIX_FMT_YUV420P || fmt == AV_PIX_FMT_YUVJ420P || fmt == AV_PIX_FMT_YUV422P);
    if (!is_10bit && !is_nv12 && !is_8bit_planar) return;

    const bool full = (f->color_range == AVCOL_RANGE_JPEG || fmt == AV_PIX_FMT_YUVJ420P);
    const float max_v = is_10bit ? 1023.0f : 255.0f;
    const float y_off = full ? 0.0f : (is_10bit ? 64.0f : 16.0f);
    const float y_rng = full ? max_v : (is_10bit ? 876.0f : 219.0f);
    const float c_mid = is_10bit ? 512.0f : 128.0f;
    const bool do_vig = (std::fabs(fx.vignette) > 1e-4f);
    const bool do_grain = (fx.grain > 1e-4f);
    const bool do_sharp = (fx.sharpen > 1e-4f);

    auto read_y = [&](int x, int y) -> float {
        if (is_10bit) {
            const uint16_t *row = reinterpret_cast<const uint16_t *>(f->data[0] + (size_t)y * (size_t)f->linesize[0]);
            return std::clamp(((float)row[x] - y_off) / y_rng, 0.0f, 1.0f);
        }
        return std::clamp(((float)f->data[0][(size_t)y * (size_t)f->linesize[0] + x] - y_off) / y_rng, 0.0f, 1.0f);
    };
    auto write_y = [&](int x, int y, float v) {
        const float raw = std::clamp(v * y_rng + y_off, 0.0f, max_v);
        if (is_10bit) {
            uint16_t *row = reinterpret_cast<uint16_t *>(f->data[0] + (size_t)y * (size_t)f->linesize[0]);
            row[x] = (uint16_t)std::lround(raw);
        } else {
            f->data[0][(size_t)y * (size_t)f->linesize[0] + x] = (uint8_t)std::lround(raw);
        }
    };

    // 1) 轻度 3x3 锐化（先行缓冲避免原地读写污染）
    if (do_sharp && w >= 3 && h >= 3) {
        std::vector<float> prev_row((size_t)w), cur_row((size_t)w), next_row((size_t)w);
        for (int x = 0; x < w; ++x) prev_row[(size_t)x] = read_y(x, 0);
        for (int x = 0; x < w; ++x) cur_row[(size_t)x] = read_y(x, 0);
        for (int y = 0; y < h; ++y) {
            const int ny = (y + 1 < h) ? (y + 1) : (h - 1);
            for (int x = 0; x < w; ++x) next_row[(size_t)x] = read_y(x, ny);
            for (int x = 0; x < w; ++x) {
                const int lx = (x > 0) ? (x - 1) : 0;
                const int rx = (x + 1 < w) ? (x + 1) : (w - 1);
                const float out = ref_sharpen_luma(
                    cur_row[(size_t)x], cur_row[(size_t)lx], cur_row[(size_t)rx],
                    prev_row[(size_t)x], next_row[(size_t)x], fx.sharpen);
                write_y(x, y, out);
            }
            prev_row.swap(cur_row);
            cur_row.swap(next_row);
        }
    }

    // 2) 暗角 + 胶片颗粒
    if (do_vig || do_grain) {
        const float inv_w = 1.0f / (float)std::max(w - 1, 1);
        const float inv_h = 1.0f / (float)std::max(h - 1, 1);
        for (int y = 0; y < h; ++y) {
            const float vv = (float)y * inv_h;
            for (int x = 0; x < w; ++x) {
                float yv = read_y(x, y);
                if (do_vig) {
                    yv = std::clamp(yv * ref_vignette_gain((float)x * inv_w, vv, fx.vignette), 0.0f, 1.0f);
                }
                if (do_grain) {
                    yv = std::clamp(yv + ref_grain_delta((uint32_t)x, (uint32_t)y, frame_idx, yv, fx.grain), 0.0f, 1.0f);
                }
                write_y(x, y, yv);
            }
        }
        if (do_vig) {
            const int cw = is_444 ? w : (w + 1) / 2;
            const int ch = (is_422 || is_444) ? h : (h + 1) / 2;
            const float inv_cw = 1.0f / (float)std::max(cw - 1, 1);
            const float inv_ch = 1.0f / (float)std::max(ch - 1, 1);
            for (int cy = 0; cy < ch; ++cy) {
                const float vv = (float)cy * inv_ch;
                for (int cx = 0; cx < cw; ++cx) {
                    const float vg = ref_vignette_gain((float)cx * inv_cw, vv, fx.vignette);
                    const float cg = (vg < 1.0f) ? std::sqrt(vg) : 1.0f;
                    if (is_10bit) {
                        uint16_t *up = reinterpret_cast<uint16_t *>(f->data[1] + (size_t)cy * (size_t)f->linesize[1]);
                        uint16_t *vp = reinterpret_cast<uint16_t *>(f->data[2] + (size_t)cy * (size_t)f->linesize[2]);
                        up[cx] = (uint16_t)std::lround(std::clamp(((float)up[cx] - c_mid) * cg + c_mid, 0.0f, max_v));
                        vp[cx] = (uint16_t)std::lround(std::clamp(((float)vp[cx] - c_mid) * cg + c_mid, 0.0f, max_v));
                    } else if (is_nv12) {
                        uint8_t *uvp = f->data[1] + (size_t)cy * (size_t)f->linesize[1];
                        uvp[cx * 2] = (uint8_t)std::lround(std::clamp(((float)uvp[cx * 2] - c_mid) * cg + c_mid, 0.0f, max_v));
                        uvp[cx * 2 + 1] = (uint8_t)std::lround(std::clamp(((float)uvp[cx * 2 + 1] - c_mid) * cg + c_mid, 0.0f, max_v));
                    } else {
                        uint8_t &u = f->data[1][(size_t)cy * (size_t)f->linesize[1] + cx];
                        uint8_t &v = f->data[2][(size_t)cy * (size_t)f->linesize[2] + cx];
                        u = (uint8_t)std::lround(std::clamp(((float)u - c_mid) * cg + c_mid, 0.0f, max_v));
                        v = (uint8_t)std::lround(std::clamp(((float)v - c_mid) * cg + c_mid, 0.0f, max_v));
                    }
                }
            }
        }
    }
}

struct ExtraAudioTrack {
    int ist_idx = -1;
    AVStream *ist = nullptr;
    AVStream *ost = nullptr;
    AVBSFContext *bsf = nullptr;
    bool copy = false;
    bool aac = false;
    APipe ap;
};

static void extra_audio_track_free(ExtraAudioTrack &t)
{
    if (t.bsf) { av_bsf_free(&t.bsf); t.bsf = nullptr; }
    if (t.ap.dec) { avcodec_free_context(&t.ap.dec); t.ap.dec = nullptr; }
    if (t.ap.enc) { avcodec_free_context(&t.ap.enc); t.ap.enc = nullptr; }
    if (t.ap.swr) { swr_free(&t.ap.swr); t.ap.swr = nullptr; }
    if (t.ap.fin) { av_frame_free(&t.ap.fin); t.ap.fin = nullptr; }
    if (t.ap.fout) { av_frame_free(&t.ap.fout); t.ap.fout = nullptr; }
    if (t.ap.ffilt) { av_frame_free(&t.ap.ffilt); t.ap.ffilt = nullptr; }
    if (t.ap.afg) { avfilter_graph_free(&t.ap.afg); t.ap.afg = nullptr; }
    if (t.ap.afifo) { av_audio_fifo_free(t.ap.afifo); t.ap.afifo = nullptr; }
    if (t.ap.pkt) { av_packet_free(&t.ap.pkt); t.ap.pkt = nullptr; }
}

// sframe 里的帧 → 编码 → 写盘(内含 pts 单调化;泵控核心见 pf_encpump.h)
int encode_out(Pipe *p)
{
    AVFrame *f = p->sframe;
    // pts 兜底:last_pts 初值 AV_NOPTS_VALUE(见 Pipe 定义处)。首帧 NOPTS 退回 0,
    // 之后沿用“上一帧 + 1”;首帧 pts=0 不会再被误判成 1。
    int64_t pts = f->pts;
    if (pts == AV_NOPTS_VALUE ||
        (p->last_pts != AV_NOPTS_VALUE && pts <= p->last_pts)) {
        pts = (p->last_pts == AV_NOPTS_VALUE) ? 0 : p->last_pts + 1;
    }
    p->last_pts = pts;
    f->pts = pts;

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    if (p->rs_prores_sess) {
        const uint8_t *rs_ptr = nullptr;
        size_t rs_len = 0;
        char rerr[256] = {0};
        const int32_t erc = prf_rs_encode_yuv_prores(
            p->rs_prores_sess, p->rs_prores_pix_fmt,
            (uint32_t)f->width, (uint32_t)f->height,
            p->rs_prores_cprim, p->rs_prores_ctrc, p->rs_prores_cspace,
            f->data[0], (size_t)f->linesize[0],
            f->data[1], (size_t)f->linesize[1],
            f->data[2], (size_t)f->linesize[2],
            &rs_ptr, &rs_len, nullptr, rerr, sizeof(rerr));
        if (erc != PRF_RS_OK || !rs_ptr || rs_len == 0) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: Rust video->ProRes encode failed (rc=%d): %s\n",
                   erc, rerr[0] ? rerr : "unknown");
            return AVERROR(EINVAL);
        }
        av_packet_unref(p->pkt);
        int ret = av_new_packet(p->pkt, (int)rs_len);
        if (ret < 0) return ret;
        std::memcpy(p->pkt->data, rs_ptr, rs_len);
        p->pkt->stream_index = p->vost->index;
        p->pkt->flags = AV_PKT_FLAG_KEY;
        p->pkt->pts = av_rescale_q(pts, p->enc_tb, p->vost->time_base);
        p->pkt->dts = p->pkt->pts;
        p->pkt->duration = av_rescale_q(1, p->enc_tb, p->vost->time_base);
        ret = av_interleaved_write_frame(p->oc, p->pkt);
        av_packet_unref(p->pkt);
        if (ret < 0) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: video mux write failed ret=%d (%s)\n", ret, err_str(ret));
        }
        return ret;
    }
#endif

    f->time_base = p->enc->time_base;

    const char *codec_name = (p->enc->codec && p->enc->codec->name)
                                 ? p->enc->codec->name : "unknown";
    const char *pix_name = av_get_pix_fmt_name(p->enc->pix_fmt);
    auto log_encode_error = [&](const char *stage, int error) {
        if (error != AVERROR(EAGAIN) && error != AVERROR_EOF) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: video encode %s failed codec=%s pix_fmt=%s size=%dx%d "
                   "pts=%lld ret=%d (%s)\n",
                   stage, codec_name, pix_name ? pix_name : "unknown", p->enc->width,
                   p->enc->height, (long long)pts, error, err_str(error));
        }
        return error;
    };

    // R12-3:send 被拒不再一轮判死 —— 与收尾 flush 同一套零进展上限(不变量见
    // enc_send_retry 注释):每轮 drain,有产出即收,连续超 kFlushStallLimit 轮
    // 零进展才以真实负错误失败。硬件编码器编码中段「输入缓冲全满 + 输出未就绪」
    // 的瞬态由此吸收,健康文件不再中途报错。
    int err = 0;
    switch (enc_send_retry(p->enc, p->oc, p->vost, f, p->pkt, nullptr, &err)) {
    case kPumpOk: break;
    case kPumpEof: return AVERROR_EOF;
    case kPumpSendErr: return log_encode_error("send_frame", err);
    case kPumpRecvErr: return log_encode_error("receive-after-send-eagain", err);
    case kPumpWriteErr:
        av_log(nullptr, AV_LOG_ERROR,
               "transcode: video mux write failed ret=%d (%s)\n", err, err_str(err));
        return err;
    case kPumpStall: return err; // AVERROR(EAGAIN):log_encode_error 对其静默
    case kPumpCancel: break;     // cancel_check=false 不可达;按可继续处理
    }

    bool wr_failed = false;
    int ret = enc_drain_write(p->enc, p->oc, p->vost, p->pkt, nullptr, &wr_failed);
    if (ret == AVERROR(EAGAIN)) return 0;
    if (ret == AVERROR_EOF) return ret;
    if (ret < 0) {
        if (!wr_failed) return log_encode_error("receive_packet", ret);
        av_log(nullptr, AV_LOG_ERROR,
               "transcode: video mux write failed ret=%d (%s)\n", ret, err_str(ret));
        return ret;
    }
    return 0;
}

// filtergraph 能出多少帧就编码写多少
int drain_graph(Pipe *p)
{
    while (true) {
        int ret = av_buffersink_get_frame(p->fsink, p->sframe);
        if (ret == AVERROR(EAGAIN)) break;
        if (ret == AVERROR_EOF) break;
        if (ret < 0) return ret;

        // 进度:优先按帧 pts 与总时长比,退回按已处理帧数比。
        // 必须用 pts——滤镜图只重定时 pts;best_effort_timestamp 仍是输入侧时基,
        // 按 sink_tb 换算会算出天文数字,进度直接顶到 100%。
        double pct = -1.0;
        int64_t t = p->sframe->pts;
        if (t != AV_NOPTS_VALUE && p->duration_us > 0) {
            int64_t us = av_rescale_q(t, p->sink_tb, (AVRational){1, AV_TIME_BASE});
            if (us >= 0) pct = 100.0 * (double)us / (double)p->duration_us;
        }
        if (pct < 0.0 && p->total > 0) {
            pct = 100.0 * (double)p->frames / (double)p->total;
        }
        if (pct < 0.0) pct = 0.0;
        if (pct > 100.0) pct = 100.0;

        if (p->tonemap_active && p->src_hdr_trc != HdrTransferRef::kNone) {
            ret = av_frame_make_writable(p->sframe);
            if (ret < 0) {
                av_frame_unref(p->sframe);
                return ret;
            }
            pf_apply_tonemap_hable_frame(p->sframe, p->src_hdr_trc);
        }

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (p->rs_lut) {
            ret = av_frame_make_writable(p->sframe);
            if (ret < 0) {
                av_frame_unref(p->sframe);
                return ret;
            }
            const int32_t fcs = (p->sframe->colorspace != AVCOL_SPC_UNSPECIFIED)
                                    ? resolve_rs_color_space(p->sframe->colorspace)
                                    : p->rs_lut_default_cs;
            const int32_t ffull = (p->sframe->color_range == AVCOL_RANGE_JPEG ||
                                   p->sframe->format == AV_PIX_FMT_YUVJ420P) ? 1 : 0;
            char lerr[256] = {0};
            const int32_t lrc = prf_rs_lut_apply_yuv(
                p->rs_lut, p->rs_lut_pix_fmt,
                (uint32_t)p->sframe->width, (uint32_t)p->sframe->height,
                fcs, ffull,
                p->sframe->data[0], (size_t)p->sframe->linesize[0],
                p->sframe->data[1], (size_t)p->sframe->linesize[1],
                p->sframe->data[2], (size_t)p->sframe->linesize[2],
                lerr, sizeof(lerr));
            if (lrc != PRF_RS_OK) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: Rust NEON video LUT failed (rc=%d): %s\n",
                       lrc, lerr[0] ? lerr : "unknown");
                av_frame_unref(p->sframe);
                return AVERROR(EINVAL);
            }
        }
#endif

        if (p->fx.active) {
            ret = av_frame_make_writable(p->sframe);
            if (ret < 0) {
                av_frame_unref(p->sframe);
                return ret;
            }
            // push_frame 已提前 p->frames++，这里减 1 与 Rust YUV 直出路径首帧索引 0 对齐
            const uint32_t fx_idx = (p->frames > 0) ? (uint32_t)(p->frames - 1) : 0u;
            pf_apply_fx_frame(p->sframe, p->fx, fx_idx);
        }

        // sink 输出的 pts 已在 sink_tb,转成编码器 time_base
        const AVRational dst_tb = p->enc ? p->enc->time_base : p->enc_tb;
        p->sframe->pts = av_rescale_q(p->sframe->pts, p->sink_tb, dst_tb);
        ret = encode_out(p);
        av_frame_unref(p->sframe);
        if (ret < 0) return ret;

        p->rep((int)(pct + 0.5), "decode", p->frames);
    }
    return 0;
}

// 一帧解码输出 → filtergraph。
// keep=true 时用 AV_BUFFERSRC_FLAG_KEEP_REF 推帧且不 unref:帧的 buffer 归调用方
// 继续持有(DNG zip 零拷贝直写槽位专用);keep=false 是常规容器路径
// (flags=0,move 之后 unref 是 no-op,仅兜底)。
static int push_frame(Pipe *p, AVFrame *f, bool keep)
{
    if (f->pts == AV_NOPTS_VALUE) {
        // 源没有 pts:按帧率合成,保证单调递增
        f->pts = av_rescale_q(p->synth_pts, (AVRational){p->fps_den, p->fps_num},
                              p->fsrc->inputs[0]->time_base);
        p->synth_pts++;
    }
    int ret = av_buffersrc_add_frame_flags(p->fsrc, f,
                                           keep ? AV_BUFFERSRC_FLAG_KEEP_REF : 0);
    if (!keep) av_frame_unref(f);
    if (ret < 0) return ret;
    // 进度帧数按「已处理的源帧」计(与 totalFrames 同口径):fps 滤镜会复制/丢帧,
    // 若按输出帧计,CFR 化时会出现 119/112 这类越过总数的显示
    p->frames++;
    return drain_graph(p);
}

int push_decoded(Pipe *p)
{
    if (p->trim_active) {
        const AVRational utb{1, AV_TIME_BASE};
        const int64_t raw_ts = (p->dframe->best_effort_timestamp != AV_NOPTS_VALUE)
                                   ? p->dframe->best_effort_timestamp
                                   : p->dframe->pts;
        const int64_t frame_us = (raw_ts != AV_NOPTS_VALUE)
                                     ? av_rescale_q(raw_ts, p->src_vtb, utb)
                                     : 0;
        if (frame_us < p->trim_start_us) {
            av_frame_unref(p->dframe);
            return 0;
        }
        if (p->trim_end_us > 0 && frame_us >= p->trim_end_us) {
            p->trim_done = true;
            av_frame_unref(p->dframe);
            return 0;
        }
        if (raw_ts != AV_NOPTS_VALUE) {
            const int64_t start_ts = av_rescale_q(p->trim_start_us, utb, p->src_vtb);
            p->dframe->pts = (raw_ts > start_ts) ? (raw_ts - start_ts) : 0;
        }
    }
    return push_frame(p, p->dframe, false);
}

// 把解码器里缓存的帧全部排空
int pump_decoder(Pipe *p)
{
    while (true) {
        int ret = avcodec_receive_frame(p->dec, p->dframe);
        if (ret == AVERROR(EAGAIN)) break;
        if (ret == AVERROR_EOF) break;
        if (ret < 0) return ret;
        ret = push_decoded(p);
        if (ret < 0) return ret;
        if (p->trim_done) break;
    }
    return 0;
}

// ---------------------------------------------------------------------------
// 音频(aac 路径)
// ---------------------------------------------------------------------------
struct APipe {
    AVFormatContext *oc = nullptr;
    AVCodecContext *dec = nullptr;
    AVCodecContext *enc = nullptr;
    SwrContext *swr = nullptr;
    AVAudioFifo *afifo = nullptr; // 重采样样本缓冲:AAC 只收整帧,靠它攒样本
    AVStream *ost = nullptr;
    AVStream *ist = nullptr;
    AVFrame *fin = nullptr;
    AVFrame *fout = nullptr;
    AVPacket *pkt = nullptr;
    int64_t last_out_pts = 0;
    bool pts_init = false;
    bool trim_active = false;
    int64_t trim_start_us = 0;
    int64_t trim_end_us = 0;
    bool trim_done = false;
    AVFilterGraph *afg = nullptr;
    AVFilterContext *afsrc = nullptr;
    AVFilterContext *afsink = nullptr;
    AVFrame *ffilt = nullptr;
};

int aac_init_audio_filter(APipe *a, const std::string &af_descr)
{
    if (af_descr.empty() || !a->dec || !a->enc) return 0;
    const AVFilter *abuf = avfilter_get_by_name("abuffer");
    const AVFilter *asnk = avfilter_get_by_name("abuffersink");
    if (!abuf || !asnk) return AVERROR_FILTER_NOT_FOUND;

    a->afg = avfilter_graph_alloc();
    a->ffilt = av_frame_alloc();
    if (!a->afg || !a->ffilt) return AVERROR(ENOMEM);

    char ch_buf[64] = {0};
    if (a->dec->ch_layout.order == AV_CHANNEL_ORDER_UNSPEC) {
        AVChannelLayout def_layout;
        av_channel_layout_default(&def_layout, std::max(1, a->dec->ch_layout.nb_channels));
        av_channel_layout_describe(&def_layout, ch_buf, sizeof(ch_buf));
        av_channel_layout_uninit(&def_layout);
    } else {
        av_channel_layout_describe(&a->dec->ch_layout, ch_buf, sizeof(ch_buf));
    }
    const char *sfmt = av_get_sample_fmt_name(a->dec->sample_fmt);
    char args[256];
    std::snprintf(args, sizeof(args),
                  "time_base=%d/%d:sample_rate=%d:sample_fmt=%s:channel_layout=%s",
                  a->ist ? a->ist->time_base.num : 1,
                  a->ist ? a->ist->time_base.den : a->dec->sample_rate,
                  a->dec->sample_rate,
                  sfmt ? sfmt : "fltp",
                  ch_buf[0] ? ch_buf : "stereo");
    int ret = avfilter_graph_create_filter(&a->afsrc, abuf, "in", args, nullptr, a->afg);
    if (ret < 0) return ret;
    ret = avfilter_graph_create_filter(&a->afsink, asnk, "out", nullptr, nullptr, a->afg);
    if (ret < 0) return ret;

    const char *out_fmt = av_get_sample_fmt_name(a->enc->sample_fmt);
    char fmt_tail[128];
    std::snprintf(fmt_tail, sizeof(fmt_tail),
                  ",aformat=sample_fmts=%s:sample_rates=%d:channel_layouts=stereo[out]",
                  out_fmt ? out_fmt : "fltp", a->enc->sample_rate);
    const std::string tail = "[in]" + af_descr + fmt_tail;

    AVFilterInOut *outputs = avfilter_inout_alloc();
    AVFilterInOut *inputs = avfilter_inout_alloc();
    if (!outputs || !inputs) {
        avfilter_inout_free(&outputs);
        avfilter_inout_free(&inputs);
        return AVERROR(ENOMEM);
    }
    outputs->name = av_strdup("in");
    outputs->filter_ctx = a->afsrc;
    outputs->pad_idx = 0;
    outputs->next = nullptr;
    inputs->name = av_strdup("out");
    inputs->filter_ctx = a->afsink;
    inputs->pad_idx = 0;
    inputs->next = nullptr;
    ret = avfilter_graph_parse_ptr(a->afg, tail.c_str(), &inputs, &outputs, nullptr);
    avfilter_inout_free(&inputs);
    avfilter_inout_free(&outputs);
    if (ret < 0) return ret;
    return avfilter_graph_config(a->afg, nullptr);
}

// 从 fifo 取样本喂编码器并写出包;allow_partial=true 仅用于结尾最后一帧
// (AAC 除最后一帧外必须恰好 frame_size 个样本,否则编码器报 EINVAL)
int aac_emit_fifo(APipe *a, bool allow_partial)
{
    const int frame_size = a->enc->frame_size > 0 ? a->enc->frame_size : 1024;
    while (true) {
        const int have = av_audio_fifo_size(a->afifo);
        int take = 0;
        if (have >= frame_size) take = frame_size;
        else if (allow_partial) take = have;
        if (take <= 0) break;

        AVFrame *fout = a->fout;
        av_frame_unref(fout);
        fout->format = a->enc->sample_fmt;
        fout->ch_layout = a->enc->ch_layout;
        fout->sample_rate = a->enc->sample_rate;
        fout->nb_samples = take;
        int ret = av_frame_get_buffer(fout, 0);
        if (ret < 0) return ret;
        if (av_audio_fifo_read(a->afifo, (void **)fout->data, take) < take)
            return AVERROR(EINVAL);
        fout->pts = a->last_out_pts;
        a->last_out_pts += take;
        int send_err = 0;
        // 音频重采样发射沿用 enc_send_retry 的有限次 EAGAIN 排空;取消已在包边界检查,
        // 这里传 nullptr 保持 aac_emit_fifo/pump_audio_dec 返回契约严格为 0 或 <0(AVERROR)。
        switch (enc_send_retry(a->enc, a->oc, a->ost, fout, a->pkt, nullptr, &send_err)) {
        case kPumpOk: break;
        case kPumpCancel: return AVERROR_EXIT;
        case kPumpEof: return AVERROR_EOF;
        case kPumpSendErr:
        case kPumpRecvErr:
        case kPumpWriteErr:
        case kPumpStall: return send_err;
        }
        ret = enc_drain_write(a->enc, a->oc, a->ost, a->pkt, nullptr, nullptr);
        if (ret < 0 && ret != AVERROR(EAGAIN)) return ret;
    }
    return 0;
}

// 解码出一帧:重采样进 fifo,攒满整帧就喂编码器
int aac_encode_frame(APipe *a, AVFrame *f)
{
    int out_samples = (int)av_rescale_rnd(swr_get_delay(a->swr, a->dec->sample_rate) +
                                              f->nb_samples,
                                          a->enc->sample_rate, a->dec->sample_rate, AV_ROUND_UP);
    if (out_samples > 0) {
        if (av_audio_fifo_space(a->afifo) < out_samples) {
            // realloc 只扩 fifo 缓冲,真失败会在紧随的 av_audio_fifo_write 上暴露
            // (返回 <0 的日志),这里留个 warning 便于定位(旧代码裸调,warn_unused_result)。
            if (av_audio_fifo_realloc(a->afifo, av_audio_fifo_size(a->afifo) + out_samples) < 0)
                av_log(nullptr, AV_LOG_WARNING, "transcode: audio fifo realloc(%d) failed\n", out_samples);
        }
        av_frame_unref(a->fout);
        a->fout->format = a->enc->sample_fmt;
        a->fout->ch_layout = a->enc->ch_layout;
        a->fout->sample_rate = a->enc->sample_rate;
        a->fout->nb_samples = out_samples;
        int ret = av_frame_get_buffer(a->fout, 0);
        if (ret < 0) return ret;
        ret = swr_convert(a->swr, a->fout->data, out_samples,
                          (const uint8_t **)f->data, f->nb_samples);
        if (ret < 0) return ret;
        if (ret > 0) {
            if (!a->pts_init) {
                // 输出 pts 用样本计数(起点取首帧 pts),避免逐帧 rescale 漂移
                a->last_out_pts = (f->pts != AV_NOPTS_VALUE)
                                      ? av_rescale_q(f->pts, a->ist->time_base, a->enc->time_base)
                                      : 0;
                a->pts_init = true;
            }
            int w = av_audio_fifo_write(a->afifo, (void **)a->fout->data, ret);
            // 返回值之前没人看:写入不足/失败会让这几毫秒样本凭空消失(尾部静默丢数据)
            if (w < ret) return w < 0 ? w : AVERROR(EINVAL);
        }
    }
    return aac_emit_fifo(a, false);
}

// swr 内部残样冲进 fifo(EOF 时调用一次)
int aac_flush_resample(APipe *a)
{
    while (true) {
        int n = (int)swr_get_delay(a->swr, a->enc->sample_rate) + 16;
        if (av_audio_fifo_space(a->afifo) < n) {
            // 同上:realloc 失败最终由 fifo_write 暴露,这里只记 warning
            if (av_audio_fifo_realloc(a->afifo, av_audio_fifo_size(a->afifo) + n) < 0)
                av_log(nullptr, AV_LOG_WARNING, "transcode: audio fifo realloc(flush %d) failed\n", n);
        }
        av_frame_unref(a->fout);
        a->fout->format = a->enc->sample_fmt;
        a->fout->ch_layout = a->enc->ch_layout;
        a->fout->sample_rate = a->enc->sample_rate;
        a->fout->nb_samples = n;
        int ret = av_frame_get_buffer(a->fout, 0);
        if (ret < 0) return ret;
        ret = swr_convert(a->swr, a->fout->data, n, nullptr, 0);
        if (ret < 0) return ret;
        if (ret <= 0) break;
        int w = av_audio_fifo_write(a->afifo, (void **)a->fout->data, ret);
        if (w < ret) return w < 0 ? w : AVERROR(EINVAL);
    }
    return 0;
}

int aac_drain_audio_filter(APipe *a, bool allow_partial)
{
    if (!a->afsink || !a->ffilt) return 0;
    while (true) {
        int ret = av_buffersink_get_frame(a->afsink, a->ffilt);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) break;
        if (ret < 0) return ret;
        const int n = a->ffilt->nb_samples;
        if (n > 0) {
            if (av_audio_fifo_space(a->afifo) < n) {
                if (av_audio_fifo_realloc(a->afifo, av_audio_fifo_size(a->afifo) + n) < 0)
                    av_log(nullptr, AV_LOG_WARNING, "transcode: audio fifo realloc(af %d) failed\n", n);
            }
            if (!a->pts_init) {
                a->last_out_pts = 0;
                a->pts_init = true;
            }
            const int w = av_audio_fifo_write(a->afifo, (void **)a->ffilt->data, n);
            av_frame_unref(a->ffilt);
            if (w < n) return w < 0 ? w : AVERROR(EINVAL);
        } else {
            av_frame_unref(a->ffilt);
        }
        ret = aac_emit_fifo(a, false);
        if (ret < 0) return ret;
    }
    return allow_partial ? aac_emit_fifo(a, true) : 0;
}

// 把音频解码器里缓存的帧全部重采样编码写盘
int pump_audio_dec(APipe *a)
{
    while (true) {
        int ret = avcodec_receive_frame(a->dec, a->fin);
        if (ret == AVERROR(EAGAIN)) break;
        if (ret == AVERROR_EOF) {
            if (a->afsrc) {
                av_buffersrc_add_frame_flags(a->afsrc, nullptr, 0);
                return aac_drain_audio_filter(a, true);
            }
            ret = aac_flush_resample(a);
            if (ret < 0) return ret;
            return aac_emit_fifo(a, true); // 最后一帧允许不足 frame_size
        }
        if (ret < 0) return ret;
        if (a->trim_active) {
            const AVRational utb{1, AV_TIME_BASE};
            const int64_t raw_ts = (a->fin->best_effort_timestamp != AV_NOPTS_VALUE)
                                       ? a->fin->best_effort_timestamp
                                       : a->fin->pts;
            const int64_t aus = (raw_ts != AV_NOPTS_VALUE && a->ist)
                                    ? av_rescale_q(raw_ts, a->ist->time_base, utb)
                                    : 0;
            if (aus < a->trim_start_us) {
                av_frame_unref(a->fin);
                continue;
            }
            if (a->trim_end_us > 0 && aus >= a->trim_end_us) {
                a->trim_done = true;
                av_frame_unref(a->fin);
                continue;
            }
            if (raw_ts != AV_NOPTS_VALUE && a->ist) {
                const int64_t st = av_rescale_q(a->trim_start_us, utb, a->ist->time_base);
                a->fin->pts = (raw_ts > st) ? (raw_ts - st) : 0;
            }
        }
        if (a->fin->pts == AV_NOPTS_VALUE) a->fin->pts = a->last_out_pts;
        if (a->afsrc) {
            ret = av_buffersrc_add_frame_flags(a->afsrc, a->fin, 0);
            av_frame_unref(a->fin);
            if (ret < 0) return ret;
            ret = aac_drain_audio_filter(a, false);
        } else {
            ret = aac_encode_frame(a, a->fin);
            av_frame_unref(a->fin);
        }
        if (ret != 0) return ret;
    }
    return 0;
}

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
struct PrfRsGuard {
    PrfRsSession *sess = nullptr;
    ~PrfRsGuard() { reset(); }
    void reset() {
        if (sess) {
            prf_rs_session_destroy(sess);
            sess = nullptr;
        }
    }
};

struct PrfRsMcrawGuard {
    PrfRsMcraw *mc = nullptr;
    ~PrfRsMcrawGuard() { reset(); }
    void reset() {
        if (mc) {
            prf_rs_mcraw_close(mc);
            mc = nullptr;
        }
    }
};

struct PrfRsLutGuard {
    PrfRsLut *lut = nullptr;
    ~PrfRsLutGuard() { reset(); }
    void reset() {
        if (lut) {
            prf_rs_lut_destroy(lut);
            lut = nullptr;
        }
    }
};

static int mcraw_read_frame_blob(const PrfRsMcraw *mc, size_t idx,
                                 std::vector<uint8_t> &out, std::string &err)
{
    size_t sz = 0;
    char merr[256] = {0};
    if (prf_rs_mcraw_frame_blob_size(mc, idx, &sz, merr, sizeof(merr)) != PRF_RS_OK || sz == 0) {
        err = merr[0] ? merr : "mcraw frame blob size failed";
        return -1;
    }
    out.resize(sz);
    size_t written = 0;
    if (prf_rs_mcraw_read_frame_blob_into(mc, idx, out.data(), out.size(),
                                          &written, merr, sizeof(merr)) != PRF_RS_OK) {
        err = merr[0] ? merr : "mcraw frame blob read failed";
        return -1;
    }
    out.resize(written);
    return 0;
}

static int dng_decode_to_gbrp16_frame_rs(PrfRsSession *sess,
                                         const uint8_t *dng_bytes, size_t dng_len,
                                         DngQuality dngq, AVFrame *avf,
                                         int &out_w, int &out_h, std::string &err,
                                         std::atomic<int64_t> *pool_hits,
                                         std::atomic<int64_t> *pool_misses)
{
    char derr[256] = {0};
    PrfRsFrameMeta pmeta{};
    if (prf_rs_probe_dng(sess, dng_bytes, dng_len, &pmeta, derr, sizeof(derr)) != PRF_RS_OK) {
        err = derr[0] ? derr : "dng probe failed";
        return -1;
    }
    const int dw = (dngq == DngQuality::FAST)
                       ? (int)std::max<uint32_t>(2, pmeta.raw_w / 2)
                       : (int)pmeta.raw_w;
    const int dh = (dngq == DngQuality::FAST)
                       ? (int)std::max<uint32_t>(2, pmeta.raw_h / 2)
                       : (int)pmeta.raw_h;
    if (avf->buf[0] && av_frame_is_writable(avf) &&
        avf->format == AV_PIX_FMT_GBRP16LE && avf->width == dw && avf->height == dh) {
        if (pool_hits) pool_hits->fetch_add(1, std::memory_order_relaxed);
    } else {
        av_frame_unref(avf);
        avf->format = AV_PIX_FMT_GBRP16LE;
        avf->width = dw;
        avf->height = dh;
        if (av_frame_get_buffer(avf, 32) < 0) {
            err = "dng: av_frame_get_buffer failed";
            return -1;
        }
        if (pool_misses) pool_misses->fetch_add(1, std::memory_order_relaxed);
    }
    PrfRsFrameMeta dmeta{};
    if (prf_rs_decode_dng_gbrp16(
            sess, dng_bytes, dng_len, 0,
            avf->data[0], (size_t)avf->linesize[0],
            avf->data[1], (size_t)avf->linesize[1],
            avf->data[2], (size_t)avf->linesize[2],
            &dmeta, derr, sizeof(derr)) != PRF_RS_OK) {
        err = derr[0] ? derr : "dng gbrp16 decode failed";
        return -1;
    }
    out_w = (int)dmeta.out_w;
    out_h = (int)dmeta.out_h;
    return 0;
}

static int mcraw_decode_to_gbrp16_frame(PrfRsSession *sess, const PrfRsMcraw *mc,
                                        const uint8_t *blob, size_t blob_len,
                                        DngQuality dngq, AVFrame *avf,
                                        int &out_w, int &out_h, std::string &err,
                                        std::atomic<int64_t> *pool_hits,
                                        std::atomic<int64_t> *pool_misses)
{
    char merr[256] = {0};
    PrfRsFrameMeta pmeta{};
    if (prf_rs_probe_mcraw(sess, mc, blob, blob_len, &pmeta, merr, sizeof(merr)) != PRF_RS_OK) {
        err = merr[0] ? merr : "mcraw probe failed";
        return -1;
    }
    const int dw = (dngq == DngQuality::FAST)
                       ? (int)std::max<uint32_t>(2, pmeta.raw_w / 2)
                       : (int)pmeta.raw_w;
    const int dh = (dngq == DngQuality::FAST)
                       ? (int)std::max<uint32_t>(2, pmeta.raw_h / 2)
                       : (int)pmeta.raw_h;
    if (avf->buf[0] && av_frame_is_writable(avf) &&
        avf->format == AV_PIX_FMT_GBRP16LE && avf->width == dw && avf->height == dh) {
        if (pool_hits) pool_hits->fetch_add(1, std::memory_order_relaxed);
    } else {
        av_frame_unref(avf);
        avf->format = AV_PIX_FMT_GBRP16LE;
        avf->width = dw;
        avf->height = dh;
        if (av_frame_get_buffer(avf, 32) < 0) {
            err = "mcraw: av_frame_get_buffer failed";
            return -1;
        }
        if (pool_misses) pool_misses->fetch_add(1, std::memory_order_relaxed);
    }
    PrfRsFrameMeta dmeta{};
    if (prf_rs_decode_mcraw_gbrp16(
            sess, mc, blob, blob_len, 0,
            avf->data[0], (size_t)avf->linesize[0],
            avf->data[1], (size_t)avf->linesize[1],
            avf->data[2], (size_t)avf->linesize[2],
            &dmeta, merr, sizeof(merr)) != PRF_RS_OK) {
        err = merr[0] ? merr : "mcraw gbrp16 decode failed";
        return -1;
    }
    out_w = (int)dmeta.out_w;
    out_h = (int)dmeta.out_h;
    return 0;
}

static bool map_rust_prores_profile(const std::string &profile,
                                    enum AVPixelFormat want_fmt,
                                    int32_t &rs_profile,
                                    int &av_profile)
{
    // Rust 条带融合引擎处理 ProRes 422(Proxy/LT/Standard/HQ) 与 ProRes 4444(ap4h 无 Alpha);
    // 仅带 Alpha 通道的 yuva444p10le 或 4444 XQ 回退 FFmpeg prores_ks。
    if (want_fmt == AV_PIX_FMT_YUVA444P10LE) {
        return false;
    }
    if (profile == "4444" || profile == "4" ||
        (profile.empty() && want_fmt == AV_PIX_FMT_YUV444P10LE)) {
        rs_profile = PRF_RS_PRORES_4444;
        av_profile = 4;
        return true;
    }
    if (profile.empty() || profile == "hq" || profile == "3") {
        rs_profile = PRF_RS_PRORES_HQ;
        av_profile = 3;
        return true;
    }
    if (profile == "standard" || profile == "2") {
        rs_profile = PRF_RS_PRORES_STANDARD;
        av_profile = 2;
        return true;
    }
    if (profile == "lt" || profile == "1") {
        rs_profile = PRF_RS_PRORES_LT;
        av_profile = 1;
        return true;
    }
    if (profile == "proxy" || profile == "0") {
        rs_profile = PRF_RS_PRORES_PROXY;
        av_profile = 0;
        return true;
    }
    return false;
}

static bool map_rust_pix_fmt(enum AVPixelFormat fmt, int32_t &out_rs_fmt)
{
    switch (fmt) {
        case AV_PIX_FMT_YUV420P:     out_rs_fmt = PRF_RS_PIXFMT_YUV420P; return true;
        case AV_PIX_FMT_NV12:        out_rs_fmt = PRF_RS_PIXFMT_NV12; return true;
        case AV_PIX_FMT_YUV420P10LE: out_rs_fmt = PRF_RS_PIXFMT_YUV420P10LE; return true;
        case AV_PIX_FMT_YUV422P10LE: out_rs_fmt = PRF_RS_PIXFMT_YUV422P10LE; return true;
        case AV_PIX_FMT_YUV444P10LE: out_rs_fmt = PRF_RS_PIXFMT_YUV444P10LE; return true;
        default: return false;
    }
}
#endif

} // namespace

// ---------------------------------------------------------------------------
// 主入口
// ---------------------------------------------------------------------------
int run_transcode(const TranscodeParams &params)
{
    const bool owns_lifecycle = begin_transcode();

    // 返回值语义:0 成功 / 1 取消 / 2 输出格式或编码器不支持 /
    // 3 输入文件损坏或无法解码 / <0 = -AVERROR
    int result = 0;
    int ret = 0;

    // fd 契约 §2:两个 fd 的所有权已从 Kotlin 移交进来,done: 标签统一 close。
    // 但 spec.parse / build_chain / 分配等任何 bad_alloc 会跳过 done: 的 close
    // (JNI 入口的 catch 只能收成返回码,无法安全补 close —— 不知道这里关没关)。
    // FdGuard 兜住异常出口:正常路径 close 后置 -1(守卫变 no-op),两者互斥。
    // 注意 out_ctx.fd 与 fd_out_owned 是同一个数字:fd_out_owned 置 -1 后
    // fd_io_write 对已关 fd 的写会返回负错误码,不会再有副作用。
    int fd_in_owned = params.fd_in;
    int fd_out_owned = params.fd_out;
    FdGuard fd_in_guard{ &fd_in_owned };
    FdGuard fd_out_guard{ &fd_out_owned };

    // 输入
    AVFormatContext *ic = nullptr;
    FdIoCtx *in_ctx = nullptr;
    AVIOContext *in_pb = nullptr;
    uint8_t *in_buf = nullptr;

    // 输出
    AVFormatContext *oc = nullptr;
    FdIoCtx out_ctx;
    out_ctx.fd = params.fd_out;
    out_ctx.pos = 0;
    out_ctx.size = 0;
    AVIOContext *out_pb = nullptr;
    uint8_t *out_buf = nullptr;
    // av_write_trailer 调用过的标记(P1-03):faststart 移动 moov 的前提就是
    // moov 已由 trailer 写入,因此只允许在「trailer 已写过(且仅此一次,
    // 绝不重复 av_write_trailer)」之后跑;成功路径与 loop_error 路径共用。
    bool trailer_written = false;
    // 阶段 2 单遍 faststart:若 muxer 接受了 moov_size 预留,trailer 会直接回填头部,
    // 不再执行 faststart_move_moov 的全文件平移 IO。
    // 注意:reserved_moov 必须在首个 goto done 之前声明,避免跨越初始化编译报错。
    bool used_reserved_moov = false;
    int64_t reserved_moov = 0;

    // 视频
    int vstream = -1;
    AVStream *v_ist = nullptr;
    AVCodecContext *dec = nullptr;
    Pipe vp;
    AVCodecContext *enc = nullptr;
    AVStream *v_ost = nullptr;
    AVPacket *pkt = nullptr;
    AVFrame *dframe = nullptr;
    AVFrame *sframe = nullptr;

    // 音频
    int astream = -1;
    AVFormatContext *audio_ic = nullptr; // 普通容器复用 ic,DNG ZIP 指向内存 WAV context
    MemIoCtx *audio_in_ctx = nullptr;
    AVIOContext *audio_in_pb = nullptr;
    uint8_t *audio_in_buf = nullptr;
    std::vector<uint8_t> dng_audio_buf;
    AVStream *a_ist = nullptr;
    AVCodecContext *adec = nullptr;
    AVCodecContext *aenc = nullptr;
    SwrContext *swr = nullptr;
    AVBSFContext *bsf = nullptr;
    AVStream *a_ost = nullptr;
    APipe ap;
    AVPacket *apkt = nullptr;
    AVPacket *zip_audio_pkt = nullptr;
    AVFrame *aframe_in = nullptr;
    AVFrame *aframe_out = nullptr;
    AVDictionary *mux_opts = nullptr;
    bool mov_muxer = false;
    bool audio_copy = false; // true = 直通;false = 不处理或 aac
    std::vector<ExtraAudioTrack> extra_tracks;
    bool audio_aac = false;
    std::string audio_mode;

    // DNG 序列 zip / MotionCam .mcraw(契约 §10/§12):不走 FFmpeg 视频 demuxer，
    // 全程由 Rust 引擎负责 ZIP64/mcraw 容器读取 + Bayer/LinearRaw 解码。
    DngZip dngzip;
    size_t raw_frame_count = 0;
    size_t raw_start_frame = 0;
    size_t raw_end_frame = 0;
    int zip_w = 0, zip_h = 0;
    bool raw_gbrp_has_lut = false;
    // init 段首帧解码产物:zip/mcraw 路径直接 seed 进 FrameQueue<DngAvFrame>(见下方主循环),
    // 非 zip/mcraw 路径保持空,零影响。
    DngAvFrame seed_frame;
    bool have_seed = false;
    std::atomic<int64_t> dng_pool_hits{0};
    std::atomic<int64_t> dng_pool_misses{0};
    DngQuality dngq = DngQuality::BALANCED;
    DngColorMode dngcm = DngColorMode::CAMERA;
    DngMap dngmap = DngMap::NONE;
    bool use_rust_prores = false;
    bool use_rust_yuv = false;
    bool use_rust_video_prores = false;
    bool use_rust_video_lut = false;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    PrfRsGuard rs_guard;
    PrfRsGuard raw_gbrp_guard;
    PrfRsMcrawGuard mcraw_guard;
    PrfRsLutGuard rs_lut_guard;
    PrfRsMcrawInfo mcraw_info{};
    PrfRsFrameMeta rs_meta{};
    std::vector<uint8_t> seed_rs_pkt;
    int rs_av_profile = 3;
    int32_t rs_prores_profile = PRF_RS_PRORES_HQ;
    bool rs_yuv_candidate = false;
    int32_t rs_pix_fmt = PRF_RS_PIXFMT_YUV420P;
    int32_t rs_lut_pix_fmt = PRF_RS_PIXFMT_YUV420P;
#endif

    // ---------------- spec ----------------
    proresforge::Spec spec;
    spec.parse(params.spec_text);

    std::string vcodec = spec.get(SpecKeys::kVideoCodec);
    if (vcodec.empty()) vcodec = "h264";
    const Family *fam = family_of(vcodec);
    if (!fam) fam = &kFamilies[0]; // 未知 → 退回 h264
    std::vector<std::string> chain = build_chain(fam, vcodec);

    enum AVPixelFormat want_fmt = parse_pix_fmt(spec.get(SpecKeys::kPixFmt));
    // 注意第二参用 0LL/1LL:字面量 0 同时可转 long long 与 long long*,会造成重载歧义
    int out_w = (int)spec.get_i(SpecKeys::kWidth, 0LL);
    int out_h = (int)spec.get_i(SpecKeys::kHeight, 0LL);
    int fps_num = (int)spec.get_i(SpecKeys::kFpsNum, 0LL);
    int fps_den = (int)spec.get_i(SpecKeys::kFpsDen, 0LL);
    std::string rc = spec.get(SpecKeys::kRateControl);
    int crf = (int)spec.get_i(SpecKeys::kCrf, 20);
    int64_t bitrate = spec.get_l(SpecKeys::kBitrate, 0LL);
    int gop_seconds = (int)spec.get_i(SpecKeys::kGopSeconds, 0LL);
    std::string profile = spec.get(SpecKeys::kProfile);
    audio_mode = spec.get(SpecKeys::kAudio);
    if (audio_mode.empty()) audio_mode = "copy";
    int faststart = (int)spec.get_i(SpecKeys::kFastStart, 1LL);

    // Studio 剪辑与调色扩展键（trim / crop / xform / speed / grade / again）
    PfEditSpec edit;
    edit.trim = pf_parse_trim(spec.get(SpecKeys::kTrim));
    edit.crop = pf_parse_crop(spec.get(SpecKeys::kCrop));
    edit.xform = pf_parse_xform(spec.get(SpecKeys::kTransform));
    edit.speed = pf_parse_speed(spec.get(SpecKeys::kSpeed));
    edit.audio_gain = pf_parse_audio_gain(spec.get(SpecKeys::kAudioGain));
    edit.tonemap_hable = pf_parse_tonemap_hable(spec.get(SpecKeys::kTonemap));
    edit.fx = pf_parse_fx(spec.get(SpecKeys::kFx));
    const std::vector<int> req_audio_map = pf_parse_audio_map(spec.get(SpecKeys::kAudioMap));
    const std::string grade_spec = spec.get(SpecKeys::kGrade);
    const bool has_grade = !grade_spec.empty();
    const bool raw_has_geom =
        edit.crop.active || edit.xform.active || edit.fx.active ||
        (edit.speed.active && !edit.speed.conform);

    // DNG zip / MotionCam .mcraw 开关先于 avformat_open_input 判定(契约 §10.3 / §12)
    const std::string src_mode = spec.get(SpecKeys::kSource);
    const bool mcraw_no_shade = (src_mode == "mcraw_noshade");
    const bool mcraw_src = (src_mode == "mcraw") || mcraw_no_shade;
    const bool zip_src = pf_is_raw_source(src_mode);
    if (zip_src) {
        {
            long v = spec.get_l(SpecKeys::kDngQuality, 1LL);
            if (v < 0) v = 0;
            if (v > 2) v = 2;
            dngq = (DngQuality)(int)v;
        }
        {
            const std::string c = spec.get(SpecKeys::kDngColor);
            if (c == "auto") dngcm = DngColorMode::AUTO;
            else if (c == "d65") dngcm = DngColorMode::D65;
            else dngcm = DngColorMode::CAMERA;
        }
        dngmap = spec.get(SpecKeys::kDngMap) == "applelog"
                     ? DngMap::APPLE_LOG
                     : DngMap::NONE;
    }

    vp.rep.p = &params;
    // nativeCancel 可以在 JNI 参数准备完成、真正打开输入之前到达。此时直接
    // 返回取消码,避免启动窗口继续创建输出头或消费首帧。
    if (is_cancelled()) {
        result = 1;
        goto done;
    }
    vp.rep(0, "init", 0);

    // ---------------- 打开输入 ----------------
    if (zip_src) {
        // DNG 序列 zip / MotionCam .mcraw(契约 §10.3):不走 FFmpeg 视频 demuxer。
        // 首帧解不开 → 当作「输入损坏/无法解码」(result=3),与 Kotlin 侧的损坏终态一致。
        std::string zerr;
        if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            char merr[256] = {0};
            mcraw_guard.mc = prf_rs_mcraw_open_fd(
                params.fd_in, params.length, &mcraw_info, merr, sizeof(merr));
            if (!mcraw_guard.mc || mcraw_info.nb_frames == 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: mcraw open failed: %s\n",
                       merr[0] ? merr : "empty mcraw");
                result = kTranscodeInvalidInput;
                goto done;
            }
            raw_frame_count = (size_t)mcraw_info.nb_frames;
            // 按 mcraw 源帧率换算 Trim 帧区间 [raw_start_frame, raw_end_frame)，零冗余解码前导帧
            raw_start_frame = 0;
            raw_end_frame = raw_frame_count;
            if (edit.trim.active) {
                const double bfps = (mcraw_info.fps_num > 0 && mcraw_info.fps_den > 0)
                    ? ((double)mcraw_info.fps_num / (double)mcraw_info.fps_den)
                    : ((fps_num > 0 && fps_den > 0) ? ((double)fps_num / (double)fps_den) : 25.0);
                long long sf = std::llround(((double)edit.trim.start_us / 1000000.0) * bfps);
                if (sf < 0) sf = 0;
                if ((size_t)sf >= raw_frame_count) sf = (long long)(raw_frame_count - 1);
                raw_start_frame = (size_t)sf;
                if (edit.trim.end_us > 0) {
                    long long ef = std::llround(((double)edit.trim.end_us / 1000000.0) * bfps);
                    if (ef <= sf) ef = sf + 1;
                    if ((size_t)ef > raw_frame_count) ef = (long long)raw_frame_count;
                    raw_end_frame = (size_t)ef;
                }
            }
            if (mcraw_read_frame_blob(mcraw_guard.mc, raw_start_frame, seed_frame.raw, zerr) != 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: mcraw 首帧读取失败: %s\n",
                       zerr.c_str());
                result = kTranscodeInvalidInput;
                goto done;
            }
#else
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: mcraw 需要 Rust 引擎(当前构包未启用 PRF_HAS_RUST_DNG_ENGINE)\n");
            result = kTranscodeInvalidInput;
            goto done;
#endif
        } else {
            if (dngzip.open(params.fd_in, params.length, zerr) != 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: dngzip open failed: %s\n", zerr.c_str());
                result = kTranscodeInvalidInput;
                goto done;
            }
            raw_frame_count = dngzip.frame_count();
            if (raw_frame_count == 0) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: dngzip 里没有 frame-NNNNN.dng 帧(不是 MotionCam 序列 zip)\n");
                result = kTranscodeInvalidInput;
                goto done;
            }
            raw_start_frame = 0;
            raw_end_frame = raw_frame_count;
            if (edit.trim.active) {
                const double bfps = (fps_num > 0 && fps_den > 0)
                    ? ((double)fps_num / (double)fps_den) : 25.0;
                long long sf = std::llround(((double)edit.trim.start_us / 1000000.0) * bfps);
                if (sf < 0) sf = 0;
                if ((size_t)sf >= raw_frame_count) sf = (long long)(raw_frame_count - 1);
                raw_start_frame = (size_t)sf;
                if (edit.trim.end_us > 0) {
                    long long ef = std::llround(((double)edit.trim.end_us / 1000000.0) * bfps);
                    if (ef <= sf) ef = sf + 1;
                    if ((size_t)ef > raw_frame_count) ef = (long long)raw_frame_count;
                    raw_end_frame = (size_t)ef;
                }
            }
            if (dngzip.read_frame(raw_start_frame, seed_frame.raw, zerr) != 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: dngzip 首帧读取失败: %s\n", zerr.c_str());
                result = kTranscodeInvalidInput;
                goto done;
            }
        }

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        // 优先尝试 Rust 条带融合引擎(端到端零大帧中间缓冲):
        //   * ProRes 422(Proxy/LT/Standard/HQ)与 4444:首帧完整试编并缓存 seed_rs_pkt,直出 icpf 包;
        //   * H.265/H.264/VP9 等其他编码家族:先探首帧几何与格式兼容性(rs_yuv_candidate),
        //     编码器选定 pix_fmt 后再对首帧试解 YUV(use_rust_yuv),直喂硬编/软编、跳过 filtergraph。
        // 启用裁切/旋转/翻转/非 conform 变速(raw_has_geom)时，转走 Rust 16-bit GBRP16(含完整
        // 线性 EV/WB + 一级调色 + .cube LUT) → AVFilterGraph 几何变换，保持像素级精确。
        if (!raw_has_geom) {
            const bool want_rs_prores =
                fam && fam->name && std::strcmp(fam->name, "prores") == 0 &&
                map_rust_prores_profile(profile, want_fmt, rs_prores_profile, rs_av_profile);
            int rs_req_w = 0;
            int rs_req_h = 0;
            if (out_w > 0 && out_h > 0) {
                rs_req_w = round_down_even(out_w);
                rs_req_h = round_down_even(out_h);
                if (rs_req_w < 2) rs_req_w = 2;
                if (rs_req_h < 2) rs_req_h = 2;
                if (rs_req_w > 8192) rs_req_w = 8192;
                if (rs_req_h > 8192) rs_req_h = 8192;
            }
            const std::string rs_lut = spec.get(SpecKeys::kLut);
            const double rs_lut_int = spec.get_d(SpecKeys::kLutIntensity, 1.0);
            const bool rs_use_lut = !rs_lut.empty() && rs_lut_int > 0.0;
            int rs_threads = (int)spec.get_l(SpecKeys::kDngThreads, 0LL);
            if (rs_threads < 0) rs_threads = 0;

            PrfRsConfig rs_cfg{};
            rs_cfg.out_w = (uint32_t)rs_req_w;
            rs_cfg.out_h = (uint32_t)rs_req_h;
            rs_cfg.prores_profile = want_rs_prores ? rs_prores_profile : PRF_RS_PRORES_HQ;
            rs_cfg.dng_quality = (int32_t)dngq;
            rs_cfg.dng_color = (int32_t)dngcm;
            rs_cfg.dng_map = (dngmap == DngMap::APPLE_LOG)
                                 ? PRF_RS_DNGMAP_APPLE_LOG
                                 : PRF_RS_DNGMAP_NONE;
            rs_cfg.lut_path = rs_use_lut ? rs_lut.c_str() : nullptr;
            rs_cfg.lut_intensity = rs_use_lut
                ? (float)(rs_lut_int > 1.0 ? 1.0 : (rs_lut_int < 0.0 ? 0.0 : rs_lut_int))
                : 0.0f;
            rs_cfg.threads = (uint32_t)rs_threads;
            rs_cfg.disable_lens_shading = mcraw_no_shade ? 1 : 0;

            char rs_err[256] = {0};
            rs_guard.sess = prf_rs_session_create(&rs_cfg, rs_err, sizeof(rs_err));
            if (rs_guard.sess && has_grade) {
                if (prf_rs_session_set_grade(rs_guard.sess, grade_spec.c_str(),
                                             rs_err, sizeof(rs_err)) != PRF_RS_OK) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: RAW grade 参数非法: %s\n",
                           rs_err[0] ? rs_err : "invalid grade");
                    rs_guard.reset();
                    result = AVERROR(EINVAL);
                    goto done;
                }
            }
            if (rs_guard.sess) {
                if (want_rs_prores) {
                    const uint8_t *rs_pkt_ptr = nullptr;
                    size_t rs_pkt_len = 0;
                    const int32_t rc = mcraw_src
                        ? prf_rs_encode_mcraw(
                              rs_guard.sess, mcraw_guard.mc,
                              seed_frame.raw.data(), seed_frame.raw.size(),
                              &rs_pkt_ptr, &rs_pkt_len, &rs_meta, rs_err, sizeof(rs_err))
                        : prf_rs_encode_dng(
                              rs_guard.sess, seed_frame.raw.data(), seed_frame.raw.size(),
                              &rs_pkt_ptr, &rs_pkt_len, &rs_meta, rs_err, sizeof(rs_err));
                    if (rc == PRF_RS_OK && rs_pkt_ptr && rs_pkt_len > 0 &&
                        rs_meta.out_w >= 2 && rs_meta.out_h >= 2 &&
                        rs_meta.out_w <= 8192 && rs_meta.out_h <= 8192) {
                        seed_rs_pkt.assign(rs_pkt_ptr, rs_pkt_ptr + rs_pkt_len);
                        use_rust_prores = true;
                        zip_w = (int)rs_meta.out_w;
                        zip_h = (int)rs_meta.out_h;
                        seed_frame.raw.clear();
                        seed_frame.raw.shrink_to_fit();
                        av_log(nullptr, AV_LOG_INFO,
                               "transcode: Rust strip-fused %s->ProRes %s enabled "
                               "(ver=%s fourcc=%.4s profile=%d raw=%ux%u out=%ux%u map=%s pkt=%zuB)\n",
                               mcraw_src ? "MCRAW" : "DNG",
                               rs_prores_profile == PRF_RS_PRORES_4444 ? "4444" : "422",
                               prf_rs_version(), rs_meta.fourcc, rs_av_profile,
                               rs_meta.raw_w, rs_meta.raw_h, rs_meta.out_w, rs_meta.out_h,
                               dngmap == DngMap::APPLE_LOG ? "applelog" : "none",
                               seed_rs_pkt.size());
                    } else {
                        av_log(nullptr, AV_LOG_INFO,
                               "transcode: Rust %s->ProRes fallback (rc=%d: %s)\n",
                               mcraw_src ? "MCRAW" : "DNG",
                               rc, rs_err[0] ? rs_err : "unsupported");
                        rs_guard.reset();
                    }
                } else {
                    const int32_t rc = mcraw_src
                        ? prf_rs_probe_mcraw(
                              rs_guard.sess, mcraw_guard.mc,
                              seed_frame.raw.data(), seed_frame.raw.size(),
                              &rs_meta, rs_err, sizeof(rs_err))
                        : prf_rs_probe_dng(
                              rs_guard.sess, seed_frame.raw.data(), seed_frame.raw.size(),
                              &rs_meta, rs_err, sizeof(rs_err));
                    if (rc == PRF_RS_OK &&
                        rs_meta.out_w >= 2 && rs_meta.out_h >= 2 &&
                        rs_meta.out_w <= 8192 && rs_meta.out_h <= 8192) {
                        rs_yuv_candidate = true;
                        zip_w = (int)((dngq == DngQuality::FAST)
                                          ? std::max<uint32_t>(2, rs_meta.raw_w / 2)
                                          : rs_meta.raw_w);
                        zip_h = (int)((dngq == DngQuality::FAST)
                                          ? std::max<uint32_t>(2, rs_meta.raw_h / 2)
                                          : rs_meta.raw_h);
                    } else {
                        av_log(nullptr, AV_LOG_INFO,
                               "transcode: Rust %s->YUV probe fallback (rc=%d: %s)\n",
                               mcraw_src ? "MCRAW" : "DNG",
                               rc, rs_err[0] ? rs_err : "unsupported");
                        rs_guard.reset();
                    }
                }
            } else {
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: Rust %s session fallback (%s)\n",
                       mcraw_src ? "MCRAW" : "DNG",
                       rs_err[0] ? rs_err : "init failed");
            }
        }
#endif

        if (!use_rust_prores
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            && !rs_yuv_candidate
#endif
        ) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            seed_frame.avf = av_frame_alloc();
            if (!seed_frame.avf) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            int rs_threads = (int)spec.get_l(SpecKeys::kDngThreads, 0LL);
            if (rs_threads < 0) rs_threads = 0;
            PrfRsConfig gcfg{};
            gcfg.out_w = 0;
            gcfg.out_h = 0;
            gcfg.prores_profile = PRF_RS_PRORES_HQ;
            gcfg.dng_quality = (int32_t)dngq;
            gcfg.dng_color = (int32_t)dngcm;
            gcfg.dng_map = (dngmap == DngMap::APPLE_LOG)
                               ? PRF_RS_DNGMAP_APPLE_LOG
                               : PRF_RS_DNGMAP_NONE;
            const std::string gl_lut = spec.get(SpecKeys::kLut);
            const double gl_lut_int = spec.get_d(SpecKeys::kLutIntensity, 1.0);
            const bool gl_try_cube = !gl_lut.empty() && gl_lut_int > 0.0;
            gcfg.lut_path = gl_try_cube ? gl_lut.c_str() : nullptr;
            gcfg.lut_intensity = gl_try_cube
                ? (float)std::clamp(gl_lut_int, 0.0, 1.0)
                : 0.0f;
            gcfg.threads = (uint32_t)rs_threads;
            gcfg.disable_lens_shading = mcraw_no_shade ? 1 : 0;
            char gerr[256] = {0};
            raw_gbrp_guard.sess = prf_rs_session_create(&gcfg, gerr, sizeof(gerr));
            if (raw_gbrp_guard.sess && gl_try_cube) {
                raw_gbrp_has_lut = true;
            } else if (!raw_gbrp_guard.sess && gl_try_cube) {
                // 非 .cube（例如 .3dl）：退回无 LUT 的 Rust 会话，由 filtergraph 负责 .3dl
                gcfg.lut_path = nullptr;
                gcfg.lut_intensity = 0.0f;
                gerr[0] = '\0';
                raw_gbrp_guard.sess = prf_rs_session_create(&gcfg, gerr, sizeof(gerr));
            }
            if (raw_gbrp_guard.sess && has_grade) {
                if (prf_rs_session_set_grade(raw_gbrp_guard.sess, grade_spec.c_str(),
                                             gerr, sizeof(gerr)) != PRF_RS_OK) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: RAW GBRP16 grade 参数非法: %s\n",
                           gerr[0] ? gerr : "invalid grade");
                    result = AVERROR(EINVAL);
                    goto done;
                }
            }
            const int dec_rc = !raw_gbrp_guard.sess
                ? -1
                : (mcraw_src
                       ? mcraw_decode_to_gbrp16_frame(
                             raw_gbrp_guard.sess, mcraw_guard.mc,
                             seed_frame.raw.data(), seed_frame.raw.size(),
                             dngq, seed_frame.avf, zip_w, zip_h, zerr,
                             &dng_pool_hits, &dng_pool_misses)
                       : dng_decode_to_gbrp16_frame_rs(
                             raw_gbrp_guard.sess,
                             seed_frame.raw.data(), seed_frame.raw.size(),
                             dngq, seed_frame.avf, zip_w, zip_h, zerr,
                             &dng_pool_hits, &dng_pool_misses));
            if (dec_rc != 0) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: %s 首帧 GBRP16 解码失败: %s\n",
                       mcraw_src ? "mcraw" : "dngzip",
                       !zerr.empty() ? zerr.c_str() : gerr);
                zip_w = 0;
                zip_h = 0;
                result = kTranscodeInvalidInput;
                goto done;
            }
            seed_frame.w = zip_w;
            seed_frame.h = zip_h;
            have_seed = true;
#else
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: RAW 解码需要 Rust 引擎(未启用 PRF_HAS_RUST_DNG_ENGINE)\n");
            result = kTranscodeInvalidInput;
            goto done;
#endif
        }
        bool has_raw_audio = false;
        if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            has_raw_audio = (mcraw_info.has_audio != 0);
#endif
        } else {
            has_raw_audio = dngzip.has_audio();
        }
        if (has_raw_audio && audio_mode != "drop") {
            std::string audio_err;
            bool audio_loaded = false;
            if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                uint8_t *wav_ptr = nullptr;
                size_t wav_len = 0;
                char aerr[256] = {0};
                if (prf_rs_mcraw_read_audio_wav(mcraw_guard.mc, &wav_ptr, &wav_len,
                                                aerr, sizeof(aerr)) == PRF_RS_OK &&
                    wav_ptr && wav_len > 44) {
                    dng_audio_buf.assign(wav_ptr, wav_ptr + wav_len);
                    prf_rs_free_bytes(wav_ptr, wav_len);
                    audio_loaded = true;
                } else {
                    if (wav_ptr) prf_rs_free_bytes(wav_ptr, wav_len);
                    audio_err = aerr[0] ? aerr : "mcraw audio wav synthesis failed";
                }
#endif
            } else if (dngzip.read_audio(dng_audio_buf, audio_err) == 0) {
                audio_loaded = true;
            }
            if (!audio_loaded) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: %s 音频读取失败: %s\n",
                       mcraw_src ? "mcraw" : "ZIP audio.wav", audio_err.c_str());
                result = kTranscodeInvalidInput;
                goto done;
            }
            ret = mem_io_open_input(dng_audio_buf.data(), (int64_t)dng_audio_buf.size(),
                                    &audio_ic, &audio_in_ctx, &audio_in_pb, &audio_in_buf);
            if (ret < 0 || !audio_ic || avformat_find_stream_info(audio_ic, nullptr) < 0) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: %s 音频解析失败(ret=%d,%s)\n",
                       mcraw_src ? "mcraw" : "ZIP audio.wav", ret, err_str(ret));
                result = kTranscodeInvalidInput;
                goto done;
            }
            astream = av_find_best_stream(audio_ic, AVMEDIA_TYPE_AUDIO, -1, -1, nullptr, 0);
            if (astream < 0) {
                av_log(nullptr, AV_LOG_WARNING, "transcode: %s 没有可用音频流\n",
                       mcraw_src ? "mcraw" : "ZIP audio.wav");
                mem_io_free_input(&audio_ic, &audio_in_ctx, &audio_in_pb, &audio_in_buf);
            }
        }
    } else {
        ret = fd_io_open_input(params.fd_in, params.length, &ic, &in_ctx, &in_pb, &in_buf);
        if (ret < 0) {
            result = kTranscodeInvalidInput;
            goto done;
        }
        ret = avformat_find_stream_info(ic, nullptr);
        if (ret < 0) {
            result = kTranscodeInvalidInput;
            goto done;
        }
        vstream = av_find_best_stream(ic, AVMEDIA_TYPE_VIDEO, -1, -1, nullptr, 0);
        if (vstream < 0) {
            result = kTranscodeInvalidInput;
            goto done;
        }
        v_ist = ic->streams[vstream];
    }

    // ---------------- 输出容器 + 解码器 + 编码器 + 音频 + filtergraph ----------------
    {
        ret = avformat_alloc_output_context2(&oc, nullptr, fam->container, nullptr);
        if (ret < 0 || !oc) {
            result = ret < 0 ? ret : AVERROR(EINVAL);
            goto done;
        }
        // 2 MiB 输出缓冲:4K ProRes 单帧 3-5 MiB,相比旧 256 KiB 减少 8x SAF/fd write 系统调用
        out_pb = fd_io_new_avio(&out_ctx, 0x200000, true, &out_buf);
        if (!out_pb) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        oc->pb = out_pb;
        oc->flags |= AVFMT_FLAG_CUSTOM_IO;

        // 解码器(RAW 序列分支没有 FFmpeg 视频解码器:帧由 Rust 引擎输出)
        if (!zip_src) {
            const AVCodec *dcodec = avcodec_find_decoder(v_ist->codecpar->codec_id);
            if (!dcodec) {
                result = kTranscodeInvalidInput;
                goto done;
            }
            dec = avcodec_alloc_context3(dcodec);
            if (!dec) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            ret = avcodec_parameters_to_context(dec, v_ist->codecpar);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            dec->thread_count = 4;
            dec->thread_type = FF_THREAD_FRAME | FF_THREAD_SLICE;
            ret = avcodec_open2(dec, dcodec, nullptr);
            if (ret < 0) {
                result = kTranscodeInvalidInput;
                goto done;
            }
            if (dec->pix_fmt == AV_PIX_FMT_NONE) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: input video pixel format is unknown; input may be damaged "
                       "(codec=%s size=%dx%d)\n",
                       dec->codec && dec->codec->name ? dec->codec->name : "unknown",
                       dec->width, dec->height);
                result = kTranscodeInvalidInput;
                goto done;
            }
        }

        int rotation = 0;
        int src_w = 0;
        int src_h = 0;
        if (zip_src) {
            // RAW 帧没有容器旋转信息(传感器方向由相机侧处理),src 即 Rust RAW 解码输出尺寸
            src_w = zip_w;
            src_h = zip_h;
        } else {
            rotation = detect_rotation_deg(v_ist, spec.get(SpecKeys::kRotate));
            src_w = dec->width;
            src_h = dec->height;
        }

        // 旋转/翻转/裁切后的期望显示尺寸
        const int total_rot = ((rotation + edit.xform.extra_rotate_deg) % 360 + 360) % 360;
        const int disp_w = (total_rot == 90 || total_rot == 270) ? src_h : src_w;
        const int disp_h = (total_rot == 90 || total_rot == 270) ? src_w : src_h;
        if (edit.crop.active) {
            if (!pf_compute_crop_rect(disp_w, disp_h, edit.crop,
                                      edit.crop_px_x, edit.crop_px_y,
                                      edit.crop_px_w, edit.crop_px_h)) {
                edit.crop.active = false;
            }
        }
        const int expect_w = edit.crop.active ? edit.crop_px_w : disp_w;
        const int expect_h = edit.crop.active ? edit.crop_px_h : disp_h;

        // 输出尺寸(spec 没给就取旋转+裁切后的显示尺寸)
        if (out_w <= 0 || out_h <= 0) {
            out_w = expect_w;
            out_h = expect_h;
        }
        out_w = round_down_even(out_w);
        out_h = round_down_even(out_h);
        if (out_w < 2) out_w = 2;
        if (out_h < 2) out_h = 2;
        if (out_w > 8192) out_w = 8192;
        if (out_h > 8192) out_h = 8192;

        // 帧率(zip 没有容器帧率,缺 spec 按 25fps 兜底;mcraw 优先用内嵌时间戳帧率)
        if (fps_num <= 0 || fps_den <= 0) {
            bool have = false;
            if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                if (mcraw_info.fps_num > 0 && mcraw_info.fps_den > 0) {
                    fps_num = (int)mcraw_info.fps_num;
                    fps_den = (int)mcraw_info.fps_den;
                    have = true;
                }
#endif
            } else if (!zip_src) {
                if (v_ist->avg_frame_rate.num > 0 && v_ist->avg_frame_rate.den > 0) {
                    fps_num = v_ist->avg_frame_rate.num;
                    fps_den = v_ist->avg_frame_rate.den;
                    have = true;
                } else if (dec->framerate.num > 0 && dec->framerate.den > 0) {
                    fps_num = dec->framerate.num;
                    fps_den = dec->framerate.den;
                    have = true;
                }
            }
            if (!have) {
                fps_num = 25;
                fps_den = 1;
            }
        }
        // 原生帧率重映射慢放(CONFORM_FPS): 保留每一帧 RAW，直接按变速系数缩放输出帧率
        if (zip_src && edit.speed.active && edit.speed.conform &&
            std::fabs(edit.speed.factor - 1.0) > 1e-4) {
            const double target_fps = std::clamp(
                ((double)fps_num / (double)(fps_den > 0 ? fps_den : 1)) * edit.speed.factor,
                1.0, 240.0);
            const double rounded_int = std::round(target_fps);
            if (std::fabs(target_fps - rounded_int) < 0.01) {
                fps_num = (int)rounded_int;
                fps_den = 1;
            } else {
                fps_num = (int)std::llround(target_fps * 1000.0);
                fps_den = 1000;
            }
        }

        // 是否需要 scale(旋转+裁切后的期望尺寸与目标一致就不加,省一次缩放)
        bool need_scale = (out_w != expect_w || out_h != expect_h);

        // M3.4 零拷贝 Vulkan + HwSurfaceEncoder 预检与回退接缝（默认 PRF_ENABLE_GPU_ZERO_COPY=0）：
        //   * 未开启 opt-in 时不触碰 libvulkan.so / vkCreateInstance，保持现有稳定管线零开销；
        //   * 开启 opt-in 时按序校验 SPV、编码家族、.cube 3D LUT、偶数尺寸、GPU 能力与
        //     API 33+ 10-bit 约束，任一预检失败均在写出任何容器字节前安全回退 FFmpeg/CPU 管线。
        {
#if PRF_ENABLE_GPU_ZERO_COPY
            const GpuCaps &gcaps = probe_gpu_caps();
            const std::string lut_path = spec.get(SpecKeys::kLut);
            const bool is_hw_fam = fam && fam->name &&
                                   (std::strcmp(fam->name, "h264") == 0 ||
                                    std::strcmp(fam->name, "hevc") == 0);
            const bool ten_bit_req = (want_fmt == AV_PIX_FMT_YUV420P10LE ||
                                      want_fmt == AV_PIX_FMT_YUV422P10LE);
            GpuPathRequest greq;
            greq.opt_in = true;
            greq.has_spv = has_compiled_color_fused_spv();
            greq.is_h264_or_hevc = is_hw_fam;
            greq.ten_bit = ten_bit_req;
            greq.has_lut = !lut_path.empty();
            greq.lut_is_cube_3d = lut_path.empty() || hw_is_cube_lut_path(lut_path);
            greq.width = out_w;
            greq.height = out_h;

            const GpuPathDecision gd = decide_gpu_hw_path(gcaps, greq);
            if (!gd.enabled) {
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: M3.4 gpu/hw fallback (%s; %s)\n",
                       gd.reason, gcaps.summary().c_str());
            } else {
                CubeLut3D cube_lut;
                const CubeLut3D *cube_ptr = nullptr;
                std::string gerr;
                bool lut_parse_ok = true;
                if (!lut_path.empty()) {
                    constexpr size_t kMaxGpuLutBytes = 16u * 1024u * 1024u;
                    FILE *lf = std::fopen(lut_path.c_str(), "rb");
                    if (!lf) {
                        gerr = "无法打开 LUT 文件";
                        lut_parse_ok = false;
                    } else {
                        std::string text;
                        char chunk[4096];
                        size_t n = 0;
                        bool size_exceeded = false;
                        while ((n = std::fread(chunk, 1, sizeof(chunk), lf)) > 0) {
                            if (n > kMaxGpuLutBytes - text.size()) {
                                size_exceeded = true;
                                break;
                            }
                            text.append(chunk, n);
                        }
                        const bool read_err = std::ferror(lf) != 0;
                        std::fclose(lf);
                        if (size_exceeded) {
                            gerr = "LUT 文件超过 16 MiB 上限";
                            lut_parse_ok = false;
                        } else if (read_err) {
                            gerr = "读取 LUT 文件失败";
                            lut_parse_ok = false;
                        } else if (!parse_cube_lut_text(text, cube_lut, gerr)) {
                            lut_parse_ok = false;
                        } else {
                            cube_ptr = &cube_lut;
                        }
                    }
                }
                if (!lut_parse_ok) {
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: M3.4 LUT 解析拒绝 (%s), falling back to FFmpeg/CPU\n",
                           gerr.c_str());
                } else if (!try_init_vulkan_color_backend(gcaps, greq, cube_ptr, gerr)) {
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: M3.4 Vulkan backend unavailable (%s), falling back to FFmpeg/CPU\n",
                           gerr.c_str());
                } else {
                    const HwVideoCodec hw_codec =
                        (std::strcmp(fam->name, "hevc") == 0) ? HwVideoCodec::kHevc : HwVideoCodec::kAvc;
                    int64_t src_bps = (v_ist && v_ist->codecpar) ? v_ist->codecpar->bit_rate : 0;
                    if (src_bps <= 0 && ic) src_bps = ic->bit_rate;
                    const HwColorSpace hw_cs = hw_resolve_color_space(
                        zip_src && dngmap == DngMap::APPLE_LOG,
                        spec.get(SpecKeys::kColorSpace),
                        spec.get(SpecKeys::kColorTrc));
                    const HwEncoderConfig hw_cfg = hw_build_encoder_config(
                        hw_codec, out_w, out_h, fps_num, fps_den, src_bps,
                        rc, crf, bitrate, gop_seconds, ten_bit_req, hw_cs);
                    HwSurfaceEncoder hw_enc;
                    EglWindowBridge egl_bridge;
                    std::string hw_err;
                    if (!hw_enc.start(hw_cfg, HwEncoderCallbacks{}, hw_err) ||
                        !egl_bridge.attach(hw_enc.input_window(), ten_bit_req, hw_err)) {
                        egl_bridge.release();
                        std::string ignored;
                        hw_enc.finish(/*cancel=*/true, ignored);
                        av_log(nullptr, AV_LOG_WARNING,
                               "transcode: M3.4 HwSurfaceEncoder/EGL preflight failed (%s), falling back to FFmpeg/CPU\n",
                               hw_err.c_str());
                    }
                    // M3.5 在 Vulkan Dispatch 接入后，在此处挂载 HwMuxBridge 驱动主循环。
                }
            }
#else
            av_log(nullptr, AV_LOG_DEBUG,
                   "transcode: M3.4 gpu/hw zero-copy opt-in disabled (PRF_ENABLE_GPU_ZERO_COPY=0)\n");
#endif
        }

        // 编码器(fallback chain)或 Rust Strip-Fused ProRes 422/4444 直通流配置
        enum AVPixelFormat enc_fmt = AV_PIX_FMT_NONE;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (!use_rust_prores &&
            fam && fam->name && std::strcmp(fam->name, "prores") == 0 &&
            out_w >= 2 && out_h >= 2 && out_w <= 8192 && out_h <= 8192 &&
            map_rust_prores_profile(profile, want_fmt, rs_prores_profile, rs_av_profile) &&
            (((out_w & 1) == 0) || rs_prores_profile == PRF_RS_PRORES_4444)) {
            PrfRsConfig rcfg{};
            rcfg.out_w = (uint32_t)out_w;
            rcfg.out_h = (uint32_t)out_h;
            rcfg.prores_profile = rs_prores_profile;
            rcfg.dng_quality = PRF_RS_DNGQ_BALANCED;
            rcfg.dng_color = PRF_RS_DNGCOLOR_CAMERA;
            rcfg.dng_map = PRF_RS_DNGMAP_NONE;
            rcfg.lut_path = nullptr;
            rcfg.lut_intensity = 0.0f;
            rcfg.threads = 0;
            rcfg.disable_lens_shading = 0;
            char rerr[256] = {0};
            rs_guard.sess = prf_rs_session_create(&rcfg, rerr, sizeof(rerr));
            if (rs_guard.sess) {
                use_rust_video_prores = true;
                static const uint8_t kFourccs[5][4] = {
                    {'a','p','c','o'}, {'a','p','c','s'}, {'a','p','c','n'},
                    {'a','p','c','h'}, {'a','p','4','h'}
                };
                const int idx = (rs_prores_profile >= 0 && rs_prores_profile <= 4)
                                    ? rs_prores_profile : 3;
                std::memcpy(rs_meta.fourcc, kFourccs[idx], 4);
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: Rust NEON video->ProRes %s enabled "
                       "(ver=%s fourcc=%.4s profile=%d out=%dx%d)\n",
                       rs_prores_profile == PRF_RS_PRORES_4444 ? "4444" : "422",
                       prf_rs_version(), rs_meta.fourcc, rs_av_profile, out_w, out_h);
            } else {
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: Rust video->ProRes fallback (%s)\n",
                       rerr[0] ? rerr : "init failed");
            }
        }
#endif
        if (use_rust_prores || use_rust_video_prores) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            enc_fmt = (rs_prores_profile == PRF_RS_PRORES_4444)
                          ? AV_PIX_FMT_YUV444P10LE
                          : AV_PIX_FMT_YUV422P10LE;
            v_ost = avformat_new_stream(oc, nullptr);
            if (!v_ost) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            v_ost->codecpar->codec_type = AVMEDIA_TYPE_VIDEO;
            v_ost->codecpar->codec_id = AV_CODEC_ID_PRORES;
            v_ost->codecpar->codec_tag = MKTAG(rs_meta.fourcc[0], rs_meta.fourcc[1],
                                               rs_meta.fourcc[2], rs_meta.fourcc[3]);
            v_ost->codecpar->format = enc_fmt;
            v_ost->codecpar->profile = rs_av_profile;
            v_ost->codecpar->width = out_w;
            v_ost->codecpar->height = out_h;
            v_ost->codecpar->sample_aspect_ratio = (AVRational){1, 1};
            v_ost->codecpar->color_range = AVCOL_RANGE_MPEG;
            v_ost->codecpar->field_order = AV_FIELD_PROGRESSIVE;
            v_ost->codecpar->bits_per_coded_sample = 24;
            v_ost->time_base = (AVRational){fps_den, fps_num};
            v_ost->avg_frame_rate = (AVRational){fps_num, fps_den};
            if (use_rust_video_prores && v_ist && v_ist->codecpar) {
                v_ost->codecpar->color_space = v_ist->codecpar->color_space;
                v_ost->codecpar->color_primaries = v_ist->codecpar->color_primaries;
                v_ost->codecpar->color_trc = v_ist->codecpar->color_trc;
            }
#endif
        } else {
        // 候选顺序保持契约语义：先满足请求像素格式，
        // 再允许降级到各编码器的首选格式；每个候选都必须完成 open2 才算可用。
        // MediaCodec 在部分设备上会在 open2 阶段以 EINVAL 拒绝分辨率/码率/位深，
        // 不能只按 avcodec_find_encoder 的结果认定它可用。
        std::vector<std::pair<const AVCodec *, enum AVPixelFormat>> candidates;
        auto add_candidate = [&](const AVCodec *c, enum AVPixelFormat fmt) {
            if (!c || fmt == AV_PIX_FMT_NONE) return;
            for (size_t i = 0; i < candidates.size(); i++) {
                if (candidates[i].first == c) return;
            }
            candidates.push_back({c, fmt});
        };
        if (want_fmt != AV_PIX_FMT_NONE) {
            for (size_t i = 0; i < chain.size(); i++) {
                const AVCodec *c = avcodec_find_encoder_by_name(chain[i].c_str());
                if (c && codec_supports(c, want_fmt)) add_candidate(c, want_fmt);
            }
        }
        for (size_t i = 0; i < chain.size(); i++) {
            const AVCodec *c = avcodec_find_encoder_by_name(chain[i].c_str());
            if (c) add_candidate(c, codec_best_fmt(c));
        }
        if (candidates.empty()) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: no output encoder available for requested codec family=%s\n",
                   fam && fam->name ? fam->name : "unknown");
            result = 2;
            goto done;
        }

        const AVCodec *ecodec = nullptr;
        std::string enc_name;
        bool is_mc = false;
        bool is_x264 = false;
        bool is_x265 = false;
        bool is_vp9 = false;
        bool is_prores = false;
        int last_open_ret = AVERROR(EINVAL);

        // 把候选参数集中到一个函数,这样 MediaCodec 预检和正式编码器使用完全相同
        // 的 width/height/pix_fmt/fps/码率选项。预检不能复用正式上下文:send_frame
        // 会改变编码器状态,必须在临时上下文上验证后再重新 open 正式上下文。
        auto configure_encoder = [&](AVCodecContext *ctx, const AVCodec *codec,
                                     enum AVPixelFormat fmt, AVDictionary **opts) {
            const std::string name = (codec && codec->name) ? codec->name : "unknown";
            const bool mc = name.find("mediacodec") != std::string::npos;
            const bool x264 = name == "libx264";
            const bool x265 = name == "libx265";
            const bool vp9 = name == "libvpx-vp9";
            const bool prores = name == "prores_ks";

            ctx->width = out_w;
            ctx->height = out_h;
            ctx->pix_fmt = fmt;
            ctx->sample_aspect_ratio = (AVRational){1, 1};
            ctx->framerate = (AVRational){fps_num, fps_den};
            ctx->time_base = (AVRational){fps_den, fps_num}; // 统一 1/fps
            // 分数帧率(如 30000/1001)必须先除以 fps_den,否则 gop_size 与码率估算会放大 ~1001 倍
            const double eff_fps = (fps_den > 0)
                                       ? (static_cast<double>(fps_num) / static_cast<double>(fps_den))
                                       : static_cast<double>(fps_num);
            const int gop_fps = std::max(1, static_cast<int>(std::llround(eff_fps)));
            // mediacodec 没有默认关键帧间隔(gop_size/fps == 0 会变成每帧关键帧),故给 2 秒
            ctx->gop_size = (gop_seconds > 0 || mc)
                                ? std::max(1, static_cast<int>(std::llround(
                                      eff_fps * static_cast<double>(gop_seconds > 0 ? gop_seconds : 2))))
                                : 0;
            ctx->max_b_frames = (x264 || x265) ? 2 : 0;

            // 码率控制(契约 §3.2)
            if (x264) {
                av_dict_set(opts, "preset", "medium", 0);
                if (!profile.empty()) av_dict_set(opts, "profile", profile.c_str(), 0);
                if (rc == "bitrate" && bitrate > 0) ctx->bit_rate = bitrate;
                else av_dict_set_int(opts, "crf", crf, 0);
            } else if (x265) {
                if (rc == "bitrate" && bitrate > 0) ctx->bit_rate = bitrate;
                else av_dict_set_int(opts, "crf", crf, 0);
                if (!profile.empty()) av_dict_set(opts, "profile", profile.c_str(), 0);
                else if (pix_depth(fmt) >= 10) av_dict_set(opts, "profile", "main10", 0);
                av_dict_set(opts, "log-level", "error", 0);
            } else if (vp9) {
                int cq = crf;
                if (cq < 0) cq = 0;
                if (cq > 63) cq = 63;
                if (rc == "bitrate" && bitrate > 0) {
                    ctx->bit_rate = bitrate;
                    av_dict_set_int(opts, "b", bitrate, 0);
                } else {
                    // FFmpeg libvpxenc.c constant-quality mode requires bit_rate=0 + crf=<0..63>
                    // ("cq-level" is not a libvpx-vp9 AVOption and was silently ignored).
                    ctx->bit_rate = 0;
                    av_dict_set_int(opts, "crf", cq, 0);
                }
                av_dict_set(opts, "deadline", "good", 0);
                av_dict_set(opts, "cpu-used", "5", 0);
                av_dict_set(opts, "row-mt", "1", 0);
                // Tile columns are required so row-mt=1 scales across threads on 2K/4K.
                const int tile_cols = (out_w >= 2048) ? 2 : (out_w >= 1024 ? 1 : 0);
                av_dict_set_int(opts, "tile-columns", tile_cols, 0);
                const long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
                ctx->thread_count = (int)std::clamp<long>(ncpu > 0 ? ncpu : 4, 2, 6);
            } else if (prores) {
                const char *p = "hq"; // 422 HQ
                if (!profile.empty()) p = profile.c_str();
                else if (fmt == AV_PIX_FMT_YUV444P10 || fmt == AV_PIX_FMT_YUVA444P10) p = "4444";
                av_opt_set(ctx->priv_data, "profile", p, 0);
#if defined(PRF_PRORES_THREADS) && PRF_PRORES_THREADS > 1
                ctx->thread_count = PRF_PRORES_THREADS;
                ctx->thread_type  = FF_THREAD_FRAME;
#endif
            } else if (mc) {
                int64_t src_bps = (v_ist && v_ist->codecpar) ? v_ist->codecpar->bit_rate : 0;
                if (src_bps <= 0 && ic) src_bps = ic->bit_rate;
                const int64_t bps = (rc == "bitrate" && bitrate > 0)
                                        ? bitrate
                                        : estimate_mc_bitrate(src_bps, crf, out_w, out_h, gop_fps);
                ctx->bit_rate = bps;
                if (av_opt_set_int(ctx->priv_data, "bitrate_mode", 1, 0) < 0) {
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: bitrate_mode set failed for %s\n", name.c_str());
                }
            } else if (rc == "bitrate" && bitrate > 0) {
                ctx->bit_rate = bitrate;
            }
        };

        bool preflight_fatal = false;
        auto preflight_mediacodec = [&](const AVCodec *codec, enum AVPixelFormat fmt) -> int {
            const char *name = (codec && codec->name) ? codec->name : "unknown";
            const char *pf = av_get_pix_fmt_name(fmt);
            AVCodecContext *probe = avcodec_alloc_context3(codec);
            if (!probe) {
                preflight_fatal = true;
                return AVERROR(ENOMEM);
            }

            auto fail_probe = [&](const char *stage, int error, AVFrame *frame, AVPacket *packet) -> int {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: video encoder preflight failed codec=%s pix_fmt=%s "
                       "size=%dx%d fps=%d/%d stage=%s ret=%d (%s)\n",
                       name, pf ? pf : "unknown", out_w, out_h, fps_num, fps_den,
                       stage, error, err_str(error));
                av_packet_free(&packet);
                av_frame_free(&frame);
                avcodec_free_context(&probe);
                return error;
            };

            AVDictionary *probe_opts = nullptr;
            configure_encoder(probe, codec, fmt, &probe_opts);
            int probe_ret = avcodec_open2(probe, codec, &probe_opts);
            av_dict_free(&probe_opts);
            if (probe_ret < 0)
                return fail_probe("open", probe_ret, nullptr, nullptr);

            AVFrame *frame = av_frame_alloc();
            AVPacket *packet = av_packet_alloc();
            if (!frame || !packet) {
                preflight_fatal = true;
                return fail_probe("alloc", AVERROR(ENOMEM), frame, packet);
            }
            frame->format = fmt;
            frame->width = out_w;
            frame->height = out_h;
            frame->pts = 0;
            probe_ret = av_frame_get_buffer(frame, 32);
            if (probe_ret < 0) {
                if (probe_ret == AVERROR(ENOMEM)) preflight_fatal = true;
                return fail_probe("frame-buffer", probe_ret, frame, packet);
            }

            auto drain_probe = [&]() -> int {
                while (true) {
                    int r = avcodec_receive_packet(probe, packet);
                    if (r == AVERROR(EAGAIN) || r == AVERROR_EOF) return 0;
                    if (r < 0) return r;
                    av_packet_unref(packet);
                }
            };

            // 空白但尺寸/格式正确的帧足以触发 MediaCodec 的输入协商;临时上下文
            // 只用于探测,绝不把这一个测试包写入输出文件。
            probe_ret = avcodec_send_frame(probe, frame);
            if (probe_ret == AVERROR(EAGAIN)) {
                int r = drain_probe();
                if (r < 0) return fail_probe("receive-after-send-eagain", r, frame, packet);
                probe_ret = avcodec_send_frame(probe, frame);
            }
            if (probe_ret < 0 && probe_ret != AVERROR(EAGAIN) && probe_ret != AVERROR_EOF)
                return fail_probe("send-frame", probe_ret, frame, packet);
            if (probe_ret == 0) {
                int r = drain_probe();
                if (r < 0) return fail_probe("receive-packet", r, frame, packet);
            }

            av_log(nullptr, AV_LOG_INFO,
                   "transcode: video encoder preflight ok codec=%s pix_fmt=%s size=%dx%d fps=%d/%d\n",
                   name, pf ? pf : "unknown", out_w, out_h, fps_num, fps_den);
            av_packet_free(&packet);
            av_frame_free(&frame);
            avcodec_free_context(&probe);
            return 0;
        };

        for (size_t candidate_i = 0; candidate_i < candidates.size(); candidate_i++) {
            const AVCodec *candidate_codec = candidates[candidate_i].first;
            const enum AVPixelFormat candidate_fmt = candidates[candidate_i].second;
            const char *candidate_pf = av_get_pix_fmt_name(candidate_fmt);
            enc = avcodec_alloc_context3(candidate_codec);
            if (!enc) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            enc_fmt = candidate_fmt;
            enc_name = candidate_codec->name ? candidate_codec->name : "unknown";
            is_mc = enc_name.find("mediacodec") != std::string::npos;
            is_x264 = enc_name == "libx264";
            is_x265 = enc_name == "libx265";
            is_vp9 = enc_name == "libvpx-vp9";
            is_prores = enc_name == "prores_ks";

            AVDictionary *enc_opts = nullptr;
            configure_encoder(enc, candidate_codec, candidate_fmt, &enc_opts);
            if (is_mc) {
                ret = preflight_mediacodec(candidate_codec, candidate_fmt);
                if (ret < 0) {
                    av_dict_free(&enc_opts);
                    last_open_ret = ret;
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: video encoder preflight rejected codec=%s pix_fmt=%s "
                           "ret=%d (%s)%s\n",
                           enc_name.c_str(), candidate_pf ? candidate_pf : "unknown", ret,
                           err_str(ret), candidate_i + 1 < candidates.size()
                           ? "; trying fallback" : "; no fallback available");
                    avcodec_free_context(&enc);
                    if (preflight_fatal) {
                        result = ret;
                        goto done;
                    }
                    continue;
                }
            }

            ret = avcodec_open2(enc, candidate_codec, &enc_opts);
            av_dict_free(&enc_opts);
            if (ret == 0) {
                ecodec = candidate_codec;
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: video encoder selected=%s pix_fmt=%s size=%dx%d fps=%d/%d\n",
                       enc_name.c_str(), candidate_pf ? candidate_pf : "unknown",
                       out_w, out_h, fps_num, fps_den);
                break;
            }

            last_open_ret = ret;
            av_log(nullptr, AV_LOG_WARNING,
                   "transcode: video encoder open failed codec=%s pix_fmt=%s size=%dx%d fps=%d/%d "
                   "ret=%d (%s)%s\n",
                   enc_name.c_str(), candidate_pf ? candidate_pf : "unknown", out_w, out_h,
                   fps_num, fps_den, ret, err_str(ret), candidate_i + 1 < candidates.size()
                   ? "; trying fallback" : "; no fallback available");
            avcodec_free_context(&enc);
        }
        if (!enc || !ecodec) {
            av_log(nullptr, AV_LOG_ERROR,
                   "transcode: no usable output video encoder for requested format (last_ret=%d, %s)\n",
                   last_open_ret, err_str(last_open_ret));
            result = 2;
            goto done;
        }

        // 输出视频流
        v_ost = avformat_new_stream(oc, nullptr);
        if (!v_ost) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        ret = avcodec_parameters_from_context(v_ost->codecpar, enc);
        if (ret < 0) {
            result = ret;
            goto done;
        }
        v_ost->time_base = enc->time_base;
        v_ost->avg_frame_rate = (AVRational){fps_num, fps_den};
        } // end if (use_rust_prores) ... else FFmpeg encoder

        // 输出色彩标签(契约 §3:cspace/cprim/ctrc 记入流 metadata,不做任何转换;
        // mp4/mov muxer 会据此写 colr box;不认识的标签解析成 UNSPECIFIED,等于没写)
        {
            const std::string cs = spec.get(SpecKeys::kColorSpace);
            const std::string cp = spec.get(SpecKeys::kColorPrimaries);
            const std::string ct = spec.get(SpecKeys::kColorTrc);
            if (!cs.empty()) v_ost->codecpar->color_space = (enum AVColorSpace)av_color_space_from_name(cs.c_str());
            if (!cp.empty()) v_ost->codecpar->color_primaries = (enum AVColorPrimaries)av_color_primaries_from_name(cp.c_str());
            if (!ct.empty()) v_ost->codecpar->color_trc = (enum AVColorTransferCharacteristic)av_color_transfer_from_name(ct.c_str());
        }
        if (zip_src) {
            if (dngmap == DngMap::APPLE_LOG) {
                // Apple Log 没有 H.273 transfer 枚举;保持 unknown,避免被 bt709 误读。
                v_ost->codecpar->color_space = AVCOL_SPC_BT2020_NCL;
                v_ost->codecpar->color_primaries = AVCOL_PRI_BT2020;
                v_ost->codecpar->color_trc = AVCOL_TRC_UNSPECIFIED;
            } else {
                // 契约 §10.3 / §12:Rust 线性模式输出 sRGB,按 bt709 primaries/trc 打标
                if (v_ost->codecpar->color_primaries == AVCOL_PRI_UNSPECIFIED)
                    v_ost->codecpar->color_primaries = AVCOL_PRI_BT709;
                if (v_ost->codecpar->color_trc == AVCOL_TRC_UNSPECIFIED)
                    v_ost->codecpar->color_trc = AVCOL_TRC_BT709;
                if (v_ost->codecpar->color_space == AVCOL_SPC_UNSPECIFIED)
                    v_ost->codecpar->color_space = AVCOL_SPC_BT709;
            }
        }
        if (edit.tonemap_hable && !zip_src && v_ist && v_ist->codecpar &&
            pf_supports_yuv_post_fx(enc_fmt) &&
            (v_ist->codecpar->color_trc == AVCOL_TRC_SMPTE2084 ||
             v_ist->codecpar->color_trc == AVCOL_TRC_ARIB_STD_B67)) {
            v_ost->codecpar->color_space = AVCOL_SPC_BT709;
            v_ost->codecpar->color_primaries = AVCOL_PRI_BT709;
            v_ost->codecpar->color_trc = AVCOL_TRC_BT709;
        }
        // 容器级 title 元数据(契约 §3:可空)
        {
            const std::string ttl = spec.get(SpecKeys::kTitle);
            if (!ttl.empty()) av_dict_set(&oc->metadata, "title", ttl.c_str(), 0);
        }

        // ---------------- 音频 ----------------
        // 普通容器从 ic 取音频;DNG zip 从同一个 ZIP 解出的 WAV context 取音频。
        if (zip_src) {
            // astream 已在 zip 初始化阶段设置;audio_ic 可能因没有可用流被释放。
            if (audio_ic && astream >= 0) a_ist = audio_ic->streams[astream];
        } else if (!req_audio_map.empty()) {
            for (int idx : req_audio_map) {
                if (idx >= 0 && (unsigned int)idx < ic->nb_streams &&
                    ic->streams[idx] && ic->streams[idx]->codecpar &&
                    ic->streams[idx]->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
                    if (astream < 0) {
                        astream = idx;
                        a_ist = ic->streams[idx];
                    } else {
                        ExtraAudioTrack et;
                        et.ist_idx = idx;
                        et.ist = ic->streams[idx];
                        extra_tracks.push_back(et);
                    }
                }
            }
            if (astream < 0) {
                av_log(nullptr, AV_LOG_WARNING,
                       "transcode: amap 无有效音轨索引，回退为静音/忽略\n");
            }
        } else {
            astream = av_find_best_stream(ic, AVMEDIA_TYPE_AUDIO, -1, vstream, nullptr, 0);
            if (astream >= 0) a_ist = ic->streams[astream];
        }
        if (astream >= 0 && a_ist && audio_mode != "drop") {
            enum AVCodecID aid = a_ist->codecpar->codec_id;
            const char *cname = (oc->oformat && oc->oformat->name) ? oc->oformat->name : "unknown";
            const char *aname = avcodec_get_name(aid);
            const bool need_audio_dsp =
                edit.trim.active || edit.audio_gain.active ||
                (edit.speed.active && std::fabs(edit.speed.factor - 1.0) > 1e-4);
            if (need_audio_dsp && audio_mode == "copy") {
                if (container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) {
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: Trim/变速/音频增益生效，音轨由 copy 自动切换为 AAC 重编码\n");
                    audio_mode = "aac";
                } else {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: container '%s' does not support AAC re-encoding required by "
                           "Trim/Speed/Audio gain; select 'drop' audio or use MP4/MOV\n",
                           cname);
                    result = 2;
                    goto done;
                }
            }

            if (audio_mode == "copy" && !container_takes_audio(oc->oformat, aid)) {
                if (container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) {
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: audio codec '%s' cannot copy into '%s', auto fallback to AAC\n",
                           aname ? aname : "unknown", cname);
                    audio_mode = "aac"; // 容器支持 AAC 时自动降级
                } else {
                    // 例如 WebM 仅接受 Opus/Vorbis，当前构建未内置 Opus/Vorbis 编码器；
                    // 拒绝静默丢弃用户请求的音轨，明确返回不支持(RC_UNSUPPORTED=2)。
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: container '%s' does not accept audio codec '%s' for copy "
                           "and does not support AAC fallback; select 'drop' audio or use MP4/MOV\n",
                           cname, aname ? aname : "unknown");
                    result = 2;
                    goto done;
                }
            }

            // PCM 族不能 copy 进 MP4(sowt/in24/in32 等是 MOV tag,MP4 只认压缩音频)
            // N11-1:上界原来是 PCM_F16LE,漏掉同块的 F24LE/VIDC/SGA(0x10803–0x10805);
            // PCM 块占满 0x10000–0x10FFF,ADPCM_IMA_QT(0x11000)起是下一个块,用 <
            // 覆盖整个 PCM 块。
            if (audio_mode == "copy") {
                bool is_pcm = (aid >= AV_CODEC_ID_FIRST_AUDIO && aid < AV_CODEC_ID_ADPCM_IMA_QT);
                bool is_mp4 = (std::strcmp(oc->oformat->name, "mp4") == 0 ||
                              std::strcmp(oc->oformat->name, "ipod") == 0 ||
                              std::strcmp(oc->oformat->name, "m4v") == 0);
                if (is_pcm && is_mp4) {
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: PCM audio cannot copy to MP4, auto fallback to AAC\n");
                    audio_mode = "aac";
                }
            }

            if (audio_mode == "aac" && !container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) {
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: container '%s' does not support AAC audio; "
                       "select 'copy' (Opus/Vorbis source) or 'drop' audio\n",
                       cname);
                result = 2;
                goto done;
            }

            if (audio_mode == "copy") {
                a_ost = avformat_new_stream(oc, nullptr);
                if (!a_ost) {
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                ret = avcodec_parameters_copy(a_ost->codecpar, a_ist->codecpar);
                if (ret < 0) {
                    result = ret;
                    goto done;
                }
                if (zip_src) {
                    // WAV 的 codec_tag=1 是 RIFF/WAVE 格式码,不能原样带进
                    // MOV/MP4;清零让目标 muxer 按 codec_id 选择 sowt 等合法 tag。
                    a_ost->codecpar->codec_tag = 0;
                }
                a_ost->time_base = a_ist->time_base;
                // AAC ADTS → mp4/mov 需要 aac_adtstoasc。
                // R12-8:bsf 拿不到/分配/init 失败绝不能静默降级成无 bsf 直通 ——
                // copy 循环对无 bsf 只有裸 mux,ADTS 帧会原样写进 MP4/MOV 音轨,
                // trailer 照走、rc=0 报 done,产出音轨不可播放。按「不做隐式回退」
                // 哲学硬失败;失败出口不在此释放 bsf(统一留给 done: 的
                // av_bsf_free,杜绝双重释放)。
                if (aid == AV_CODEC_ID_AAC) {
                    const char *cn = fam->container;
                    if (std::strcmp(cn, "mp4") == 0 || std::strcmp(cn, "mov") == 0 ||
                        std::strcmp(cn, "ipod") == 0 || std::strcmp(cn, "m4v") == 0) {
                        const AVBitStreamFilter *f = av_bsf_get_by_name("aac_adtstoasc");
                        if (!f) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: aac_adtstoasc bsf not available in this "
                                   "build, cannot copy AAC into %s\n", cn);
                            result = AVERROR_BSF_NOT_FOUND;
                            goto done;
                        }
                        ret = av_bsf_alloc(f, &bsf);
                        if (ret < 0) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: aac_adtstoasc bsf alloc failed ret=%d (%s)\n",
                                   ret, err_str(ret));
                            result = ret;
                            goto done;
                        }
                        ret = avcodec_parameters_copy(bsf->par_in, a_ist->codecpar);
                        if (ret == 0) ret = av_bsf_init(bsf);
                        if (ret == 0 && bsf->par_out) {
                            ret = avcodec_parameters_copy(a_ost->codecpar, bsf->par_out);
                        }
                        if (ret < 0) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: aac_adtstoasc bsf init failed ret=%d (%s)\n",
                                   ret, err_str(ret));
                            result = ret;
                            goto done;
                        }
                    }
                }
                audio_copy = true;
            } else if (audio_mode == "aac") {
                const AVCodec *ac = avcodec_find_encoder(AV_CODEC_ID_AAC);
                const AVCodec *ad = avcodec_find_decoder(aid);
                if (ac && ad) {
                    adec = avcodec_alloc_context3(ad);
                    if (adec) {
                        ret = avcodec_parameters_to_context(adec, a_ist->codecpar);
                        if (ret == 0) ret = avcodec_open2(adec, ad, nullptr);
                        if (ret < 0) {
                            avcodec_free_context(&adec);
                        }
                    }
                }
                if (adec && ac) {
                    aenc = avcodec_alloc_context3(ac);
                    if (aenc) {
                        // 原生 AAC 编码器首选 fltp,显式挑出来比直接取 [0] 稳
                        aenc->sample_fmt = AV_SAMPLE_FMT_NONE;
                        for (int i = 0; ac->sample_fmts && ac->sample_fmts[i] != AV_SAMPLE_FMT_NONE; i++) {
                            if (ac->sample_fmts[i] == AV_SAMPLE_FMT_FLTP) {
                                aenc->sample_fmt = AV_SAMPLE_FMT_FLTP;
                                break;
                            }
                        }
                        // 没挑到 fltp:退回列表首项。若列表本身就是空的(理论上 AAC 一定
                        // 有,自定义 build 未必),用 NONE 而不是解引用空数组。
                        if (aenc->sample_fmt == AV_SAMPLE_FMT_NONE && ac->sample_fmts &&
                            ac->sample_fmts[0] != AV_SAMPLE_FMT_NONE) {
                            aenc->sample_fmt = ac->sample_fmts[0];
                        }
                        aenc->sample_rate = 48000;
                        av_channel_layout_default(&aenc->ch_layout, 2);
                        aenc->time_base = (AVRational){1, 48000};
                        aenc->bit_rate = 160000;
                        if (avcodec_open2(aenc, ac, nullptr) == 0) {
                            // 先完成 swr 初始化再向 oc 注册输出音轨:避免 swr_alloc/swr_init
                            // 失败后在 oc->streams 留下无配置的孤立空音轨,并杜绝 swr==nullptr
                            // 却置 audio_aac=true 导致后续空指针解引用崩溃。
                            swr = swr_alloc();
                            bool swr_ok = false;
                            if (swr) {
                                ret = av_opt_set_chlayout(swr, "in_chlayout", &adec->ch_layout, 0);
                                ret |= av_opt_set_int(swr, "in_sample_rate", adec->sample_rate, 0);
                                ret |= av_opt_set_sample_fmt(swr, "in_sample_fmt", adec->sample_fmt, 0);
                                ret |= av_opt_set_chlayout(swr, "out_chlayout", &aenc->ch_layout, 0);
                                ret |= av_opt_set_int(swr, "out_sample_rate", aenc->sample_rate, 0);
                                ret |= av_opt_set_sample_fmt(swr, "out_sample_fmt", aenc->sample_fmt, 0);
                                if (ret == 0 && swr_init(swr) >= 0) {
                                    swr_ok = true;
                                } else {
                                    swr_free(&swr);
                                }
                            }
                            if (swr_ok) {
                                a_ost = avformat_new_stream(oc, nullptr);
                                if (a_ost &&
                                    avcodec_parameters_from_context(a_ost->codecpar, aenc) == 0) {
                                    a_ost->time_base = aenc->time_base;
                                    audio_aac = true;
                                } else {
                                    swr_free(&swr);
                                    avcodec_free_context(&aenc);
                                    avcodec_free_context(&adec);
                                    audio_mode = "drop";
                                }
                            } else {
                                avcodec_free_context(&aenc);
                                avcodec_free_context(&adec);
                                audio_mode = "drop";
                            }
                        } else {
                            avcodec_free_context(&aenc);
                            avcodec_free_context(&adec);
                            audio_mode = "drop";
                        }
                    } else {
                        avcodec_free_context(&adec);
                        audio_mode = "drop";
                    }
                }
                // 上面任一步不可用(找不到 aac 编码器/解码器、打开失败)就丢轨,
                // 别把半成品状态带进主循环
                if (audio_mode == "aac" && !audio_aac) audio_mode = "drop";
            }
        }

        // ---------------- 分配帧/包 + 建 filtergraph ----------------
        pkt = av_packet_alloc();
        dframe = av_frame_alloc();
        sframe = av_frame_alloc();
        apkt = av_packet_alloc();
        if (zip_src && audio_ic && astream >= 0) zip_audio_pkt = av_packet_alloc();
        if (audio_aac) {
            aframe_in = av_frame_alloc();
            aframe_out = av_frame_alloc();
        }
        if (!pkt || !dframe || !sframe || !apkt ||
            (zip_src && audio_ic && astream >= 0 && !zip_audio_pkt)) {
            result = AVERROR(ENOMEM);
            goto done;
        }
        if (audio_aac && (!aframe_in || !aframe_out)) {
            result = AVERROR(ENOMEM);
            goto done;
        }

#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        // 编码器已选定目标像素格式 enc_fmt:若此前探针认为可走 Rust YUV 直出,
        // 此处对首帧执行完整试解直写 seed_frame.avf,成功则彻底跳过 AVFilterGraph;
        // 失败(或编码器选了非支持格式如 yuv422p)则无感回退 Rust GBRP16 + filtergraph 首帧解码。
        if (zip_src && !use_rust_prores && rs_yuv_candidate) {
            if (rs_guard.sess && map_rust_pix_fmt(enc_fmt, rs_pix_fmt)) {
                seed_frame.avf = av_frame_alloc();
                if (!seed_frame.avf) {
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                seed_frame.avf->format = enc_fmt;
                seed_frame.avf->width = out_w;
                seed_frame.avf->height = out_h;
                ret = av_frame_get_buffer(seed_frame.avf, 32);
                if (ret < 0) {
                    result = ret;
                    goto done;
                }
                char rs_err[256] = {0};
                const int32_t yrc = mcraw_src
                    ? prf_rs_decode_mcraw_yuv(
                          rs_guard.sess, mcraw_guard.mc,
                          seed_frame.raw.data(), seed_frame.raw.size(),
                          rs_pix_fmt,
                          seed_frame.avf->data[0], (size_t)seed_frame.avf->linesize[0],
                          seed_frame.avf->data[1], (size_t)seed_frame.avf->linesize[1],
                          seed_frame.avf->data[2], (size_t)seed_frame.avf->linesize[2],
                          &rs_meta, rs_err, sizeof(rs_err))
                    : prf_rs_decode_dng_yuv(
                          rs_guard.sess, seed_frame.raw.data(), seed_frame.raw.size(),
                          rs_pix_fmt,
                          seed_frame.avf->data[0], (size_t)seed_frame.avf->linesize[0],
                          seed_frame.avf->data[1], (size_t)seed_frame.avf->linesize[1],
                          seed_frame.avf->data[2], (size_t)seed_frame.avf->linesize[2],
                          &rs_meta, rs_err, sizeof(rs_err));
                if (yrc == PRF_RS_OK &&
                    (int)rs_meta.out_w == out_w && (int)rs_meta.out_h == out_h) {
                    seed_frame.avf->color_range = AVCOL_RANGE_MPEG;
                    seed_frame.avf->colorspace = v_ost->codecpar->color_space;
                    seed_frame.avf->color_primaries = v_ost->codecpar->color_primaries;
                    seed_frame.avf->color_trc = v_ost->codecpar->color_trc;
                    use_rust_yuv = true;
                    have_seed = true;
                    seed_frame.raw.clear();
                    seed_frame.raw.shrink_to_fit();
                    const char *epf = av_get_pix_fmt_name(enc_fmt);
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: Rust strip-fused %s->YUV enabled "
                           "(ver=%s codec=%s pix_fmt=%s raw=%ux%u out=%ux%u map=%s)\n",
                           mcraw_src ? "MCRAW" : "DNG",
                           prf_rs_version(),
                           (enc && enc->codec && enc->codec->name) ? enc->codec->name : "unknown",
                           epf ? epf : "unknown",
                           rs_meta.raw_w, rs_meta.raw_h, rs_meta.out_w, rs_meta.out_h,
                           dngmap == DngMap::APPLE_LOG ? "applelog" : "none");
                } else {
                    av_log(nullptr, AV_LOG_INFO,
                           "transcode: Rust %s->YUV fallback (rc=%d: %s)\n",
                           mcraw_src ? "MCRAW" : "DNG",
                           yrc, rs_err[0] ? rs_err : "unsupported");
                    av_frame_free(&seed_frame.avf);
                    rs_guard.reset();
                    rs_yuv_candidate = false;
                }
            } else {
                const char *epf = av_get_pix_fmt_name(enc_fmt);
                av_log(nullptr, AV_LOG_INFO,
                       "transcode: Rust %s->YUV fallback (pix_fmt=%s)\n",
                       mcraw_src ? "MCRAW" : "DNG",
                       epf ? epf : "unknown");
                rs_guard.reset();
                rs_yuv_candidate = false;
            }
            if (!use_rust_yuv && !have_seed) {
                seed_frame.avf = av_frame_alloc();
                if (!seed_frame.avf) {
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                std::string zerr;
                int rs_threads = (int)spec.get_l(SpecKeys::kDngThreads, 0LL);
                if (rs_threads < 0) rs_threads = 0;
                PrfRsConfig gcfg{};
                gcfg.out_w = 0;
                gcfg.out_h = 0;
                gcfg.prores_profile = PRF_RS_PRORES_HQ;
                gcfg.dng_quality = (int32_t)dngq;
                gcfg.dng_color = (int32_t)dngcm;
                gcfg.dng_map = (dngmap == DngMap::APPLE_LOG)
                                   ? PRF_RS_DNGMAP_APPLE_LOG
                                   : PRF_RS_DNGMAP_NONE;
                gcfg.lut_path = nullptr;
                gcfg.lut_intensity = 0.0f;
                gcfg.threads = (uint32_t)rs_threads;
                gcfg.disable_lens_shading = mcraw_no_shade ? 1 : 0;
                char gerr[256] = {0};
                raw_gbrp_guard.sess = prf_rs_session_create(&gcfg, gerr, sizeof(gerr));
                if (raw_gbrp_guard.sess && has_grade) {
                    if (prf_rs_session_set_grade(raw_gbrp_guard.sess, grade_spec.c_str(),
                                                 gerr, sizeof(gerr)) != PRF_RS_OK) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: RAW GBRP16 fallback grade 参数非法: %s\n",
                               gerr[0] ? gerr : "invalid grade");
                        result = AVERROR(EINVAL);
                        goto done;
                    }
                }
                const int dec_rc = !raw_gbrp_guard.sess
                    ? -1
                    : (mcraw_src
                           ? mcraw_decode_to_gbrp16_frame(
                                 raw_gbrp_guard.sess, mcraw_guard.mc,
                                 seed_frame.raw.data(), seed_frame.raw.size(),
                                 dngq, seed_frame.avf, zip_w, zip_h, zerr,
                                 &dng_pool_hits, &dng_pool_misses)
                           : dng_decode_to_gbrp16_frame_rs(
                                 raw_gbrp_guard.sess,
                                 seed_frame.raw.data(), seed_frame.raw.size(),
                                 dngq, seed_frame.avf, zip_w, zip_h, zerr,
                                 &dng_pool_hits, &dng_pool_misses));
                if (dec_rc != 0) {
                    av_log(nullptr, AV_LOG_ERROR, "transcode: %s 首帧 GBRP16 解码失败: %s\n",
                           mcraw_src ? "mcraw" : "dngzip",
                           !zerr.empty() ? zerr.c_str() : gerr);
                    result = kTranscodeInvalidInput;
                    goto done;
                }
                seed_frame.w = zip_w;
                seed_frame.h = zip_h;
                have_seed = true;
                need_scale = (out_w != zip_w || out_h != zip_h);
            }
        }
#endif

        if (!use_rust_prores && !use_rust_yuv) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
            if (!zip_src) {
                const std::string lut_path = spec.get(SpecKeys::kLut);
                double lut_int = spec.get_d(SpecKeys::kLutIntensity, 1.0);
                if (lut_int < 0.0) lut_int = 0.0;
                if (lut_int > 1.0) lut_int = 1.0;
                const bool want_vlut = !lut_path.empty() && lut_int > 0.0;
                bool fmt_ok = map_rust_pix_fmt(enc_fmt, rs_lut_pix_fmt);
                if (!fmt_ok && enc_fmt == AV_PIX_FMT_YUVJ420P) {
                    rs_lut_pix_fmt = PRF_RS_PIXFMT_YUV420P;
                    fmt_ok = true;
                }
                if ((want_vlut || has_grade) && fmt_ok) {
                    char lerr[256] = {0};
                    if (has_grade) {
                        rs_lut_guard.lut = prf_rs_lut_create_graded(
                            grade_spec.c_str(),
                            want_vlut ? lut_path.c_str() : nullptr,
                            (float)lut_int,
                            PRF_RS_GRADE_SPACE_SRGB,
                            0, lerr, sizeof(lerr));
                        if (rs_lut_guard.lut) {
                            use_rust_video_lut = want_vlut;
                            const char *epf = av_get_pix_fmt_name(enc_fmt);
                            av_log(nullptr, AV_LOG_INFO,
                                   "transcode: Rust NEON composite grade%s enabled (pix_fmt=%s)\n",
                                   want_vlut ? " + .cube LUT" : "",
                                   epf ? epf : "unknown");
                        } else if (want_vlut) {
                            // 可能是 .3dl LUT：先在 Rust 烘焙纯一级调色，.3dl 交由 filtergraph
                            lerr[0] = '\0';
                            rs_lut_guard.lut = prf_rs_lut_create_graded(
                                grade_spec.c_str(), nullptr, 0.0f,
                                PRF_RS_GRADE_SPACE_SRGB, 0, lerr, sizeof(lerr));
                            if (!rs_lut_guard.lut) {
                                av_log(nullptr, AV_LOG_ERROR,
                                       "transcode: grade 参数非法: %s\n",
                                       lerr[0] ? lerr : "invalid grade");
                                result = AVERROR(EINVAL);
                                goto done;
                            }
                        } else {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: grade 参数非法: %s\n",
                                   lerr[0] ? lerr : "invalid grade");
                            result = AVERROR(EINVAL);
                            goto done;
                        }
                    } else if (want_vlut) {
                        rs_lut_guard.lut = prf_rs_lut_create(
                            lut_path.c_str(), (float)lut_int, 0, lerr, sizeof(lerr));
                        if (rs_lut_guard.lut) {
                            use_rust_video_lut = true;
                            const char *epf = av_get_pix_fmt_name(enc_fmt);
                            av_log(nullptr, AV_LOG_INFO,
                                   "transcode: Rust NEON video .cube LUT enabled "
                                   "(pix_fmt=%s intensity=%.3f)\n",
                                   epf ? epf : "unknown", lut_int);
                        } else {
                            av_log(nullptr, AV_LOG_INFO,
                                   "transcode: Rust video LUT fallback to FFmpeg lut3d (%s)\n",
                                   lerr[0] ? lerr : "unsupported");
                        }
                    }
                }
            }
#endif
            const AVFilter *buffersrc = avfilter_get_by_name("buffer");
            const AVFilter *buffersink = avfilter_get_by_name("buffersink");
            if (!buffersrc || !buffersink) {
                result = AVERROR_UNKNOWN;
                goto done;
            }
            vp.g = avfilter_graph_alloc();
            if (!vp.g) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            char bargs[512];
            if (zip_src) {
                // Rust RAW 引擎直写 gbrp16le(applelog 与一级调色已在解包时烘焙),time_base=fps_den/fps_num,sar=1
                std::snprintf(bargs, sizeof(bargs),
                              "video_size=%dx%d:pix_fmt=%d:time_base=%d/%d:pixel_aspect=%d/%d",
                              zip_w, zip_h, (int)AV_PIX_FMT_GBRP16LE, fps_den, fps_num, 1, 1);
            } else {
                std::snprintf(bargs, sizeof(bargs),
                              "video_size=%dx%d:pix_fmt=%d:time_base=%d/%d:pixel_aspect=%d/%d",
                              dec->width, dec->height, (int)dec->pix_fmt, v_ist->time_base.num,
                              v_ist->time_base.den, dec->sample_aspect_ratio.num,
                              dec->sample_aspect_ratio.den);
            }
            ret = avfilter_graph_create_filter(&vp.fsrc, buffersrc, "in", bargs, nullptr, vp.g);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            ret = avfilter_graph_create_filter(&vp.fsink, buffersink, "out", nullptr, nullptr, vp.g);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            const bool skip_fg_lut = zip_src ? raw_gbrp_has_lut : use_rust_video_lut;
            const int fg_total_rot = ((rotation + edit.xform.extra_rotate_deg) % 360 + 360) % 360;
            const int fg_disp_w = (fg_total_rot == 90 || fg_total_rot == 270) ? src_h : src_w;
            const int fg_disp_h = (fg_total_rot == 90 || fg_total_rot == 270) ? src_w : src_h;
            std::string descr = build_descr(spec, fps_num, fps_den, enc_fmt, rotation, need_scale,
                                            out_w, out_h, skip_fg_lut, &edit, fg_disp_w, fg_disp_h);
            AVFilterInOut *inputs = avfilter_inout_alloc();
            AVFilterInOut *outputs = avfilter_inout_alloc();
            if (!inputs || !outputs) {
                if (inputs) avfilter_inout_free(&inputs);
                if (outputs) avfilter_inout_free(&outputs);
                result = AVERROR(ENOMEM);
                goto done;
            }
            inputs->name = av_strdup("out");
            inputs->filter_ctx = vp.fsink;
            inputs->pad_idx = 0;
            inputs->next = nullptr;
            outputs->name = av_strdup("in");
            outputs->filter_ctx = vp.fsrc;
            outputs->pad_idx = 0;
            outputs->next = nullptr;
            ret = avfilter_graph_parse_ptr(vp.g, descr.c_str(), &inputs, &outputs, nullptr);
            avfilter_inout_free(&inputs);
            avfilter_inout_free(&outputs);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            ret = avfilter_graph_config(vp.g, nullptr);
            if (ret < 0) {
                result = ret;
                goto done;
            }
            vp.sink_tb = av_buffersink_get_time_base(vp.fsink);
        }

        // 总帧数/总时长估算
        vp.oc = oc;
        vp.ic = ic;
        vp.dec = dec;
        vp.enc = enc;
        vp.vost = v_ost;
        vp.dframe = dframe;
        vp.sframe = sframe;
        vp.pkt = pkt;
        vp.enc_tb = (AVRational){fps_den, fps_num};
        vp.fx = edit.fx;
        if (edit.tonemap_hable && !zip_src && v_ist && v_ist->codecpar &&
            pf_supports_yuv_post_fx(enc_fmt)) {
            if (v_ist->codecpar->color_trc == AVCOL_TRC_SMPTE2084) {
                vp.tonemap_active = true;
                vp.src_hdr_trc = HdrTransferRef::kPqSmpte2084;
            } else if (v_ist->codecpar->color_trc == AVCOL_TRC_ARIB_STD_B67) {
                vp.tonemap_active = true;
                vp.src_hdr_trc = HdrTransferRef::kHlgAribB67;
            }
        }
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
        if (rs_lut_guard.lut) {
            vp.rs_lut = rs_lut_guard.lut;
            vp.rs_lut_pix_fmt = rs_lut_pix_fmt;
            const enum AVColorSpace dcs =
                (dec && dec->colorspace != AVCOL_SPC_UNSPECIFIED)
                    ? dec->colorspace
                    : v_ost->codecpar->color_space;
            vp.rs_lut_default_cs = resolve_rs_color_space(dcs);
        }
        if (use_rust_video_prores) {
            vp.rs_prores_sess = rs_guard.sess;
            vp.rs_prores_pix_fmt = (rs_prores_profile == PRF_RS_PRORES_4444)
                                       ? PRF_RS_PIXFMT_YUV444P10LE
                                       : PRF_RS_PIXFMT_YUV422P10LE;
            auto h273_or_unspec = [](int v) -> uint8_t {
                return (v > 0 && v < 255) ? (uint8_t)v : (uint8_t)2;
            };
            vp.rs_prores_cprim = h273_or_unspec((int)v_ost->codecpar->color_primaries);
            vp.rs_prores_ctrc = h273_or_unspec((int)v_ost->codecpar->color_trc);
            vp.rs_prores_cspace = h273_or_unspec((int)v_ost->codecpar->color_space);
        }
#endif
        vp.duration_us = (ic && ic->duration > 0) ? ic->duration : 0;
        vp.fps_num = fps_num;
        vp.fps_den = fps_den;
        if (zip_src) {
            const size_t trimmed_raw = (raw_end_frame > raw_start_frame)
                ? (raw_end_frame - raw_start_frame) : raw_frame_count;
            // 契约 §10.3:进度分母就是实际导出帧数;时长按 trimmed/fps 折算
            // 非 conform 变速(setpts=PTS/factor)会改变输出时长与帧数，同步缩放进度与音频 fade-out 基准
            const bool retime = edit.speed.active && !edit.speed.conform && edit.speed.factor > 0.0;
            const double scaled_frames = retime
                ? ((double)trimmed_raw / edit.speed.factor)
                : (double)trimmed_raw;
            vp.rep.total = std::max<int64_t>(1, (int64_t)std::llround(scaled_frames));
            const int64_t raw_dur_us = av_rescale_q((int64_t)trimmed_raw,
                                                    (AVRational){fps_den, fps_num},
                                                    (AVRational){1, AV_TIME_BASE});
            vp.duration_us = retime
                ? (int64_t)std::llround((double)raw_dur_us / edit.speed.factor)
                : raw_dur_us;
        } else {
            vp.src_vtb = v_ist->time_base;
            if (edit.trim.active) {
                vp.trim_active = true;
                vp.trim_start_us = edit.trim.start_us;
                vp.trim_end_us = edit.trim.end_us;
                const int64_t span_us = (edit.trim.end_us > edit.trim.start_us)
                    ? (edit.trim.end_us - edit.trim.start_us)
                    : ((vp.duration_us > edit.trim.start_us) ? (vp.duration_us - edit.trim.start_us) : 0);
                if (span_us > 0) {
                    vp.duration_us = (edit.speed.active && edit.speed.factor > 0.0)
                        ? (int64_t)((double)span_us / edit.speed.factor)
                        : span_us;
                }
            } else if (edit.speed.active && edit.speed.factor > 0.0 && vp.duration_us > 0) {
                vp.duration_us = (int64_t)((double)vp.duration_us / edit.speed.factor);
            }
            int64_t nb = v_ist->nb_frames;
            if (vp.duration_us > 0) {
                double fps = (double)fps_num / (fps_den > 0 ? fps_den : 1);
                if (fps > 0 && (edit.trim.active || edit.speed.active || nb <= 0)) {
                    nb = (int64_t)((double)vp.duration_us / (double)AV_TIME_BASE * fps + 0.5);
                }
            }
            vp.rep.total = nb > 0 ? nb : -1;
        }

        ap.oc = oc;
        ap.dec = adec;
        ap.enc = aenc;
        ap.swr = swr;
        ap.ost = a_ost;
        ap.ist = a_ist;
        ap.fin = aframe_in;
        ap.fout = aframe_out;
        ap.pkt = apkt;
        if (edit.trim.active) {
            ap.trim_active = true;
            ap.trim_start_us = edit.trim.start_us;
            ap.trim_end_us = edit.trim.end_us;
        }
        if (aenc) {
            ap.afifo = av_audio_fifo_alloc(aenc->sample_fmt, aenc->ch_layout.nb_channels,
                                           (aenc->frame_size > 0 ? aenc->frame_size : 1024) * 4);
            if (!ap.afifo) {
                result = AVERROR(ENOMEM);
                goto done;
            }
            const std::string af_descr =
                pf_build_audio_filter_descr(edit.audio_gain, edit.speed, vp.duration_us);
            if (!af_descr.empty()) {
                ret = aac_init_audio_filter(&ap, af_descr);
                if (ret < 0) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: 音频滤镜初始化失败 (%s): %s\n",
                           af_descr.c_str(), err_str(ret));
                    result = ret;
                    goto done;
                }
                av_log(nullptr, AV_LOG_INFO, "transcode: 音频 DSP 启用: %s\n", af_descr.c_str());
            }
        }
    }

    // 额外映射音轨(amap[1..]): 按主音轨策略独立建立 copy(bsf) 或 swr->AAC 编码上下文
    if (!zip_src && !extra_tracks.empty() && audio_mode != "drop") {
        const std::string extra_af_descr =
            pf_build_audio_filter_descr(edit.audio_gain, edit.speed, vp.duration_us);
        for (size_t ti = 0; ti < extra_tracks.size(); ++ti) {
            ExtraAudioTrack &et = extra_tracks[ti];
            if (!et.ist || !et.ist->codecpar) continue;
            const enum AVCodecID eid = et.ist->codecpar->codec_id;
            std::string emode = spec.get(SpecKeys::kAudio);
            if (emode.empty()) emode = "copy";
            const bool need_dsp =
                edit.trim.active || edit.audio_gain.active ||
                (edit.speed.active && std::fabs(edit.speed.factor - 1.0) > 1e-4);
            if (need_dsp && emode == "copy") {
                if (container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) emode = "aac";
                else { result = 2; goto done; }
            }
            if (emode == "copy" && !container_takes_audio(oc->oformat, eid)) {
                if (container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) emode = "aac";
                else { result = 2; goto done; }
            }
            if (emode == "copy") {
                const bool is_pcm = (eid >= AV_CODEC_ID_FIRST_AUDIO && eid < AV_CODEC_ID_ADPCM_IMA_QT);
                const bool is_mp4 = (std::strcmp(oc->oformat->name, "mp4") == 0 ||
                                     std::strcmp(oc->oformat->name, "ipod") == 0 ||
                                     std::strcmp(oc->oformat->name, "m4v") == 0);
                if (is_pcm && is_mp4) emode = "aac";
            }
            if (emode == "copy") {
                et.ost = avformat_new_stream(oc, nullptr);
                if (!et.ost) { result = AVERROR(ENOMEM); goto done; }
                ret = avcodec_parameters_copy(et.ost->codecpar, et.ist->codecpar);
                if (ret < 0) { result = ret; goto done; }
                et.ost->time_base = et.ist->time_base;
                av_dict_copy(&et.ost->metadata, et.ist->metadata, 0);
                if (eid == AV_CODEC_ID_AAC) {
                    const char *cn = fam->container;
                    if (std::strcmp(cn, "mp4") == 0 || std::strcmp(cn, "mov") == 0 ||
                        std::strcmp(cn, "ipod") == 0 || std::strcmp(cn, "m4v") == 0) {
                        const AVBitStreamFilter *f = av_bsf_get_by_name("aac_adtstoasc");
                        if (!f) { result = AVERROR_BSF_NOT_FOUND; goto done; }
                        ret = av_bsf_alloc(f, &et.bsf);
                        if (ret < 0) { result = ret; goto done; }
                        ret = avcodec_parameters_copy(et.bsf->par_in, et.ist->codecpar);
                        if (ret < 0) { result = ret; goto done; }
                        et.bsf->time_base_in = et.ist->time_base;
                        ret = av_bsf_init(et.bsf);
                        if (ret == 0 && et.bsf->par_out) {
                            ret = avcodec_parameters_copy(et.ost->codecpar, et.bsf->par_out);
                        }
                        if (ret < 0) { result = ret; goto done; }
                    }
                }
                et.ap.pkt = av_packet_alloc();
                if (!et.ap.pkt) { result = AVERROR(ENOMEM); goto done; }
                et.copy = true;
            } else if (emode == "aac" && container_takes_audio(oc->oformat, AV_CODEC_ID_AAC)) {
                const AVCodec *ad = avcodec_find_decoder(eid);
                const AVCodec *ac = avcodec_find_encoder(AV_CODEC_ID_AAC);
                if (!ad || !ac) continue;
                et.ap.dec = avcodec_alloc_context3(ad);
                et.ap.enc = avcodec_alloc_context3(ac);
                if (!et.ap.dec || !et.ap.enc) { result = AVERROR(ENOMEM); goto done; }
                if (avcodec_parameters_to_context(et.ap.dec, et.ist->codecpar) < 0 ||
                    avcodec_open2(et.ap.dec, ad, nullptr) < 0) {
                    extra_audio_track_free(et);
                    continue;
                }
                et.ap.enc->sample_fmt = AV_SAMPLE_FMT_FLTP;
                et.ap.enc->sample_rate = 48000;
                av_channel_layout_default(&et.ap.enc->ch_layout, 2);
                et.ap.enc->time_base = (AVRational){1, 48000};
                et.ap.enc->bit_rate = 160000;
                if (avcodec_open2(et.ap.enc, ac, nullptr) < 0) {
                    extra_audio_track_free(et);
                    continue;
                }
                SwrContext *eswr = nullptr;
                swr_alloc_set_opts2(&eswr,
                    &et.ap.enc->ch_layout, et.ap.enc->sample_fmt, et.ap.enc->sample_rate,
                    &et.ap.dec->ch_layout, et.ap.dec->sample_fmt, et.ap.dec->sample_rate,
                    0, nullptr);
                if (!eswr || swr_init(eswr) < 0) {
                    if (eswr) swr_free(&eswr);
                    extra_audio_track_free(et);
                    continue;
                }
                et.ap.swr = eswr;
                et.ost = avformat_new_stream(oc, nullptr);
                if (!et.ost || avcodec_parameters_from_context(et.ost->codecpar, et.ap.enc) < 0) {
                    extra_audio_track_free(et);
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                et.ost->time_base = et.ap.enc->time_base;
                av_dict_copy(&et.ost->metadata, et.ist->metadata, 0);
                et.ap.oc = oc;
                et.ap.ost = et.ost;
                et.ap.ist = et.ist;
                et.ap.fin = av_frame_alloc();
                et.ap.fout = av_frame_alloc();
                et.ap.pkt = av_packet_alloc();
                et.ap.afifo = av_audio_fifo_alloc(et.ap.enc->sample_fmt, et.ap.enc->ch_layout.nb_channels, 4096);
                if (!et.ap.fin || !et.ap.fout || !et.ap.pkt || !et.ap.afifo) {
                    extra_audio_track_free(et);
                    result = AVERROR(ENOMEM);
                    goto done;
                }
                et.ap.trim_active = edit.trim.active;
                et.ap.trim_start_us = edit.trim.start_us;
                et.ap.trim_end_us = edit.trim.end_us;
                if (!extra_af_descr.empty()) {
                    if (aac_init_audio_filter(&et.ap, extra_af_descr) < 0) {
                        extra_audio_track_free(et);
                        result = AVERROR(EINVAL);
                        goto done;
                    }
                }
                et.aac = true;
            }
        }
    }

    // ---------------- 写文件头 ----------------
    mov_muxer = oc->oformat && oc->oformat->name &&
                (std::strstr(oc->oformat->name, "mov") != nullptr ||
                 std::strstr(oc->oformat->name, "mp4") != nullptr);
    if (zip_src && dngmap == DngMap::APPLE_LOG && mov_muxer) {
        // FFmpeg 6.1 只有 write_colr 才会在 transfer=unknown 时仍写出 nclc。
        av_dict_set(&mux_opts, "movflags", "+write_colr", 0);
    }
    // 单遍 moov_size 预留仅在帧数/时长确定且音频包率可控时启用(DNG zip 恒为定帧率 + 已知 WAV,
    // 普通容器则需 nb_frames>0 && duration_us>0 且非 audio_copy);若估算超出 64 MiB 上限或元信息不可靠,
    // estimate_reserved_moov_size 返回 0,安全回退到 faststart_move_moov,避免 av_write_trailer 报
    // reserved_moov_size is too small 导致已完成编码的任务在收尾失败。
    reserved_moov = 0;
    if (faststart > 0 && extra_tracks.empty() &&
        (zip_src || (v_ist && v_ist->nb_frames > 0 && vp.duration_us > 0 && !audio_copy)) &&
        fam && is_faststart_container(fam->container)) {
        reserved_moov = estimate_reserved_moov_size(
            vp.rep.total, vp.duration_us, fps_num, fps_den, a_ost != nullptr);
        if (reserved_moov > 0) {
            av_dict_set_int(&mux_opts, "moov_size", reserved_moov, 0);
            av_log(nullptr, AV_LOG_INFO,
                   "transcode: faststart 预留 moov_size=%lld 字节(单遍写入,免平移 mdat)\n",
                   (long long)reserved_moov);
        }
    }
    ret = mux_opts ? avformat_write_header(oc, &mux_opts)
                   : avformat_write_header(oc, nullptr);
    if (ret >= 0 && reserved_moov > 0) {
        // 仅当 muxer 真正消费了 moov_size(字典里已被移除)才跳过事后平移兜底
        used_reserved_moov = (av_dict_get(mux_opts, "moov_size", nullptr, 0) == nullptr);
    }
    av_dict_free(&mux_opts);
    if (ret < 0) {
        result = ret;
        goto done;
    }

    // ---------------- 主循环 ----------------
    {
        if (zip_src) {
            // DNG 视频解码和 ZIP 音频读取共享同一输出容器;按音频时间戳
            // 读取 WAV 包,沿用普通容器的 copy/AAC 写包逻辑。
            bool audio_reported = false;
            bool audio_eof = false;
            bool audio_packet_pending = false;
            AVPacket *audio_pkt = zip_audio_pkt;
            auto write_copy_packet = [&](AVPacket *packet) -> int {
                av_packet_rescale_ts(packet, a_ist->time_base, a_ost->time_base);
                packet->stream_index = a_ost->index;
                if (bsf) {
                    return pf_bsf_send_drain(bsf, oc, a_ost, packet, apkt, &g_cancel);
                }
                return av_interleaved_write_frame(oc, packet);
            };
            auto pump_zip_audio = [&](int64_t video_pts, bool drain_all) -> int {
                if (!audio_ic || astream < 0 || audio_mode == "drop") return 0;
                AVPacket *read_pkt = audio_pkt;
                while (!audio_eof) {
                    int r = 0;
                    if (audio_packet_pending) {
                        audio_packet_pending = false;
                    } else {
                        r = av_read_frame(audio_ic, read_pkt);
                        if (r == AVERROR_EOF) {
                            audio_eof = true;
                            break;
                        }
                        if (r < 0) return r;
                    }
                    if (read_pkt->stream_index != astream) {
                        av_packet_unref(read_pkt);
                        continue;
                    }
                    int64_t pts = read_pkt->pts;
                    if (pts == AV_NOPTS_VALUE) pts = read_pkt->dts;
                    const int64_t audio_us = (pts == AV_NOPTS_VALUE)
                        ? 0 : av_rescale_q(pts, a_ist->time_base, (AVRational){1, AV_TIME_BASE});
                    const int64_t video_us = av_rescale_q(video_pts,
                        (AVRational){fps_den, fps_num}, (AVRational){1, AV_TIME_BASE});
                    const double spd = (edit.speed.active && edit.speed.factor > 0.0)
                        ? edit.speed.factor : 1.0;
                    const int64_t target_audio_us =
                        (edit.trim.active ? edit.trim.start_us : 0) +
                        (int64_t)((double)video_us * spd);
                    if (pts != AV_NOPTS_VALUE && audio_us > target_audio_us && !drain_all) {
                        audio_packet_pending = true;
                        break;
                    }
                    if (audio_copy) {
                        r = write_copy_packet(read_pkt);
                        av_packet_unref(read_pkt);
                        if (r == 1) return 1;
                        if (r == AVERROR_EOF) {
                            audio_eof = true;
                            break;
                        }
                        if (r < 0) return r;
                    } else if (audio_aac && adec) {
                        while (true) {
                            r = avcodec_send_packet(adec, read_pkt);
                            if (r != AVERROR(EAGAIN)) break;
                            const int pr = pump_audio_dec(&ap);
                            if (pr < 0) {
                                av_packet_unref(read_pkt);
                                return pr;
                            }
                        }
                        av_packet_unref(read_pkt);
                        if (r < 0 && r != AVERROR_EOF) return r;
                        r = pump_audio_dec(&ap);
                        if (r < 0) return r;
                    } else {
                        av_packet_unref(read_pkt);
                    }
                    if (!audio_reported) {
                        audio_reported = true;
                        vp.rep(-1, "audio", vp.frames);
                    }
                }
                return 0;
            };

            const size_t total_frames = (raw_end_frame > raw_start_frame)
                ? (raw_end_frame - raw_start_frame) : raw_frame_count;
            auto read_raw_frame = [&](size_t frame_idx, std::vector<uint8_t> &out_raw,
                                      std::string &e) -> int {
                const size_t abs_idx = raw_start_frame + frame_idx;
                if (mcraw_src) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                    return mcraw_read_frame_blob(mcraw_guard.mc, abs_idx, out_raw, e);
#else
                    e = "mcraw not built";
                    return -1;
#endif
                }
                return dngzip.read_frame(abs_idx, out_raw, e);
            };
            if (use_rust_prores) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                // Rust 条带融合主循环:
                //   * 首帧(i=0)直接写 init 阶段试编好的 seed_rs_pkt;
                //   * 剩余帧(1..N-1)由轻量 FrameQueue<vector<uint8_t>> 后台预读,
                //     主线程调用 prf_rs_encode_{dng,mcraw} 全核条带融合编码直出 icpf 包。
                const AVRational frame_tb{fps_den, fps_num};
                auto write_rust_video_pkt = [&](size_t frame_idx, const uint8_t *data,
                                                size_t len) -> int {
                    if (!data || len == 0 || len > (size_t)std::numeric_limits<int>::max()) {
                        return AVERROR(EINVAL);
                    }
                    av_packet_unref(pkt);
                    int r = av_new_packet(pkt, (int)len);
                    if (r < 0) return r;
                    std::memcpy(pkt->data, data, len);
                    pkt->stream_index = v_ost->index;
                    pkt->flags = AV_PKT_FLAG_KEY;
                    pkt->pts = av_rescale_q((int64_t)frame_idx, frame_tb, v_ost->time_base);
                    pkt->dts = pkt->pts;
                    pkt->duration = av_rescale_q(1, frame_tb, v_ost->time_base);
                    r = av_interleaved_write_frame(oc, pkt);
                    av_packet_unref(pkt);
                    if (r < 0) return r;
                    vp.frames++;
                    double pct = (vp.rep.total > 0)
                        ? (100.0 * (double)vp.frames / (double)vp.rep.total)
                        : 0.0;
                    if (pct > 100.0) pct = 100.0;
                    vp.rep((int)(pct + 0.5), "decode", vp.frames);
                    return 0;
                };

                proresforge::FrameQueue<std::vector<uint8_t>> raw_pool;
                bool raw_pool_started = false;
                if (total_frames > 1) {
                    auto read_fn = [&](size_t idx, std::vector<uint8_t> &out_raw,
                                       std::string &e) -> int {
                        return read_raw_frame(idx + 1, out_raw, e);
                    };
                    const int io_threads = (total_frames > 3) ? 3 : ((total_frames > 2) ? 2 : 1);
                    const size_t io_depth = (total_frames > 3) ? 3 : 2;
                    if (!raw_pool.start(total_frames - 1, read_fn, io_threads, io_depth)) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: Rust RAW 预读队列启动失败: %s\n",
                               raw_pool.last_error().c_str());
                        result = AVERROR(EIO);
                        goto done;
                    }
                    raw_pool_started = true;
                }

                std::vector<uint8_t> raw_buf;
                for (size_t i = 0; i < total_frames; i++) {
                    if (g_cancel.load(std::memory_order_relaxed)) {
                        if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                        result = 1;
                        goto done;
                    }
                    if (i == 0) {
                        ret = write_rust_video_pkt(0, seed_rs_pkt.data(), seed_rs_pkt.size());
                        seed_rs_pkt.clear();
                        seed_rs_pkt.shrink_to_fit();
                        if (ret < 0) {
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            goto loop_error;
                        }
                    } else {
                        std::string e;
                        int rc = raw_pool.next(raw_buf, e);
                        if (rc != proresforge::FrameQueue<std::vector<uint8_t>>::kNextOk) {
                            if (rc == proresforge::FrameQueue<std::vector<uint8_t>>::kNextCancelled) {
                                raw_pool.cancel();
                                raw_pool.stop();
                                result = 1;
                                goto done;
                            }
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: Rust RAW 序列读取失败(第 %zu 帧): %s\n",
                                   i + 1, e.c_str());
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        const uint8_t *rs_pkt_ptr = nullptr;
                        size_t rs_pkt_len = 0;
                        PrfRsFrameMeta cur_meta{};
                        char rs_err[256] = {0};
                        const int32_t erc = mcraw_src
                            ? prf_rs_encode_mcraw(
                                  rs_guard.sess, mcraw_guard.mc,
                                  raw_buf.data(), raw_buf.size(),
                                  &rs_pkt_ptr, &rs_pkt_len, &cur_meta, rs_err, sizeof(rs_err))
                            : prf_rs_encode_dng(
                                  rs_guard.sess, raw_buf.data(), raw_buf.size(),
                                  &rs_pkt_ptr, &rs_pkt_len, &cur_meta, rs_err, sizeof(rs_err));
                        if (erc != PRF_RS_OK || !rs_pkt_ptr || rs_pkt_len == 0) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: Rust %s->ProRes 编码失败(第 %zu 帧, rc=%d): %s\n",
                                   mcraw_src ? "MCRAW" : "DNG",
                                   i + 1, erc, rs_err[0] ? rs_err : "unknown");
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        if ((int)cur_meta.out_w != out_w || (int)cur_meta.out_h != out_h) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: 第 %zu 帧尺寸与首帧不一致(%ux%u vs %dx%d)\n",
                                   i + 1, cur_meta.out_w, cur_meta.out_h, out_w, out_h);
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        ret = write_rust_video_pkt(i, rs_pkt_ptr, rs_pkt_len);
                        if (ret < 0) {
                            raw_pool.cancel();
                            raw_pool.stop();
                            goto loop_error;
                        }
                    }
                    if (audio_ic && astream >= 0 && audio_mode != "drop") {
                        const int audio_ret = pump_zip_audio((int64_t)i, false);
                        if (audio_ret == 1) {
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            result = 1;
                            goto done;
                        }
                        if (audio_ret < 0) {
                            ret = audio_ret;
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            goto loop_error;
                        }
                    }
                }
                if (raw_pool_started) raw_pool.stop();
#endif
            } else if (use_rust_yuv) {
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                // Rust 条带融合 RAW → YUV 直喂编码器主循环(H.265 / H.264 / VP9):
                //   * 首帧(i=0)直接送 init 阶段已解好的 seed_frame.avf 进 encode_out;
                //   * 剩余帧(1..N-1)由 3 线程 FrameQueue 预读原始字节,
                //     主线程调用 prf_rs_decode_{dng,mcraw}_yuv 并行直写可复用 sframe 后送硬编/软编。
                proresforge::FrameQueue<std::vector<uint8_t>> raw_pool;
                bool raw_pool_started = false;
                if (total_frames > 1) {
                    auto read_fn = [&](size_t idx, std::vector<uint8_t> &out_raw,
                                       std::string &e) -> int {
                        return read_raw_frame(idx + 1, out_raw, e);
                    };
                    const int io_threads = (total_frames > 3) ? 3 : ((total_frames > 2) ? 2 : 1);
                    const size_t io_depth = (total_frames > 3) ? 3 : 2;
                    if (!raw_pool.start(total_frames - 1, read_fn, io_threads, io_depth)) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: Rust RAW->YUV 预读队列启动失败: %s\n",
                               raw_pool.last_error().c_str());
                        result = AVERROR(EIO);
                        goto done;
                    }
                    raw_pool_started = true;
                }

                std::vector<uint8_t> raw_buf;
                for (size_t i = 0; i < total_frames; i++) {
                    if (g_cancel.load(std::memory_order_relaxed)) {
                        if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                        result = 1;
                        goto done;
                    }
                    if (i == 0) {
                        av_frame_unref(vp.sframe);
                        av_frame_move_ref(vp.sframe, seed_frame.avf);
                        av_frame_free(&seed_frame.avf);
                    } else {
                        std::string e;
                        int rc = raw_pool.next(raw_buf, e);
                        if (rc != proresforge::FrameQueue<std::vector<uint8_t>>::kNextOk) {
                            if (rc == proresforge::FrameQueue<std::vector<uint8_t>>::kNextCancelled) {
                                raw_pool.cancel();
                                raw_pool.stop();
                                result = 1;
                                goto done;
                            }
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: Rust RAW->YUV 序列读取失败(第 %zu 帧): %s\n",
                                   i + 1, e.c_str());
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        if (!vp.sframe->buf[0] || !av_frame_is_writable(vp.sframe) ||
                            vp.sframe->format != enc->pix_fmt ||
                            vp.sframe->width != out_w || vp.sframe->height != out_h) {
                            av_frame_unref(vp.sframe);
                            vp.sframe->format = enc->pix_fmt;
                            vp.sframe->width = out_w;
                            vp.sframe->height = out_h;
                            ret = av_frame_get_buffer(vp.sframe, 32);
                            if (ret < 0) {
                                raw_pool.cancel();
                                raw_pool.stop();
                                goto loop_error;
                            }
                        }
                        PrfRsFrameMeta cur_meta{};
                        char rs_err[256] = {0};
                        const int32_t erc = mcraw_src
                            ? prf_rs_decode_mcraw_yuv(
                                  rs_guard.sess, mcraw_guard.mc,
                                  raw_buf.data(), raw_buf.size(),
                                  rs_pix_fmt,
                                  vp.sframe->data[0], (size_t)vp.sframe->linesize[0],
                                  vp.sframe->data[1], (size_t)vp.sframe->linesize[1],
                                  vp.sframe->data[2], (size_t)vp.sframe->linesize[2],
                                  &cur_meta, rs_err, sizeof(rs_err))
                            : prf_rs_decode_dng_yuv(
                                  rs_guard.sess, raw_buf.data(), raw_buf.size(),
                                  rs_pix_fmt,
                                  vp.sframe->data[0], (size_t)vp.sframe->linesize[0],
                                  vp.sframe->data[1], (size_t)vp.sframe->linesize[1],
                                  vp.sframe->data[2], (size_t)vp.sframe->linesize[2],
                                  &cur_meta, rs_err, sizeof(rs_err));
                        if (erc != PRF_RS_OK) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: Rust %s->YUV 解码失败(第 %zu 帧, rc=%d): %s\n",
                                   mcraw_src ? "MCRAW" : "DNG",
                                   i + 1, erc, rs_err[0] ? rs_err : "unknown");
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        if ((int)cur_meta.out_w != out_w || (int)cur_meta.out_h != out_h) {
                            av_log(nullptr, AV_LOG_ERROR,
                                   "transcode: 第 %zu 帧尺寸与首帧不一致(%ux%u vs %dx%d)\n",
                                   i + 1, cur_meta.out_w, cur_meta.out_h, out_w, out_h);
                            raw_pool.cancel();
                            raw_pool.stop();
                            result = kTranscodeInvalidInput;
                            goto loop_error;
                        }
                        vp.sframe->color_range = AVCOL_RANGE_MPEG;
                        vp.sframe->colorspace = v_ost->codecpar->color_space;
                        vp.sframe->color_primaries = v_ost->codecpar->color_primaries;
                        vp.sframe->color_trc = v_ost->codecpar->color_trc;
                    }
                    if (vp.fx.active) {
                        pf_apply_fx_frame(vp.sframe, vp.fx, (uint32_t)vp.frames);
                    }
                    vp.sframe->pts = (int64_t)i;
                    ret = encode_out(&vp);
                    if (ret < 0) {
                        if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                        goto loop_error;
                    }
                    vp.frames++;
                    double pct = (vp.rep.total > 0)
                        ? (100.0 * (double)vp.frames / (double)vp.rep.total)
                        : 0.0;
                    if (pct > 100.0) pct = 100.0;
                    vp.rep((int)(pct + 0.5), "decode", vp.frames);

                    if (audio_ic && astream >= 0 && audio_mode != "drop") {
                        const int audio_ret = pump_zip_audio((int64_t)i, false);
                        if (audio_ret == 1) {
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            result = 1;
                            goto done;
                        }
                        if (audio_ret < 0) {
                            ret = audio_ret;
                            if (raw_pool_started) { raw_pool.cancel(); raw_pool.stop(); }
                            goto loop_error;
                        }
                    }
                }
                if (raw_pool_started) raw_pool.stop();
#endif
            } else {
            int spec_dng_threads = (int)spec.get_l(SpecKeys::kDngThreads, 0LL);
            int spec_dng_depth = (int)spec.get_l(SpecKeys::kDngDepth, 0LL);
            if (spec_dng_threads < 0) spec_dng_threads = 0;
            if (spec_dng_depth < 0) spec_dng_depth = 0;
            const DngParallel par =
                dng_parallel_params(spec_dng_threads, spec_dng_depth, zip_w, zip_h);
            // Rust GBRP16 路径内部已用 Rayon 全核并行，外部 FrameQueue 固定 1 worker 避免争用单 Session。
            const int gbrp_workers = 1;
            av_log(nullptr, AV_LOG_INFO,
                   "transcode: %s Rust GBRP16 解码 %zu 帧:%d 队列线程 / 预取深度 %d(源 %dx%d, MemAvailable=%lldMiB, 预算=%lldMiB, specThreads=%d)",
                   mcraw_src ? "mcraw(GBRP16)" : "dngzip(GBRP16)",
                   total_frames, gbrp_workers, par.depth, zip_w, zip_h,
                   (long long)(par.mem_avail_bytes / (1024LL * 1024LL)),
                   (long long)(par.budget_bytes / (1024LL * 1024LL)),
                   spec_dng_threads);

            auto decode_fn = [&](size_t i, DngAvFrame &out, std::string &e) -> int {
                if (!out.avf) {
                    out.avf = av_frame_alloc();
                    if (!out.avf) {
                        e = "RAW: av_frame_alloc 失败";
                        return -1;
                    }
                }
                if (read_raw_frame(i, out.raw, e) != 0) return -1;
                int fw = 0, fh = 0;
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
                if (!raw_gbrp_guard.sess) {
                    e = "RAW Rust GBRP16 session not initialized";
                    return -1;
                }
                const int rc = mcraw_src
                    ? mcraw_decode_to_gbrp16_frame(
                          raw_gbrp_guard.sess, mcraw_guard.mc,
                          out.raw.data(), out.raw.size(), dngq, out.avf,
                          fw, fh, e, &dng_pool_hits, &dng_pool_misses)
                    : dng_decode_to_gbrp16_frame_rs(
                          raw_gbrp_guard.sess,
                          out.raw.data(), out.raw.size(), dngq, out.avf,
                          fw, fh, e, &dng_pool_hits, &dng_pool_misses);
                if (rc != 0) return -1;
#else
                e = "RAW decoding requires Rust engine (PRF_HAS_RUST_DNG_ENGINE=1)";
                return -1;
#endif
                if (fw != zip_w || fh != zip_h) {
                    e = "第 " + std::to_string(i + 1) + " 帧尺寸与首帧不一致(" +
                        std::to_string(fw) + "x" + std::to_string(fh) + " vs " +
                        std::to_string(zip_w) + "x" + std::to_string(zip_h) + ")";
                    return -1;
                }
                out.w = fw;
                out.h = fh;
                return 0;
            };

            proresforge::FrameQueue<DngAvFrame> pool;
            if (have_seed) {
                if (!pool.seed(std::move(seed_frame))) {
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: RAW 首帧 seed 被拒(已启动/重复 seed?),退回全量解码\n");
                }
            }
            if (!pool.start(total_frames, decode_fn, gbrp_workers, (size_t)par.depth)) {
                av_log(nullptr, AV_LOG_ERROR, "transcode: DNG 解码队列启动失败: %s\n",
                       pool.last_error().c_str());
                result = AVERROR(EIO);
                goto done;
            }

            DngAvFrame df;
            for (size_t i = 0; i < total_frames; i++) {
                if (g_cancel.load(std::memory_order_relaxed)) {
                    pool.cancel();
                    pool.stop();
                    result = 1;
                    goto done;
                }
                std::string e;
                int rc = pool.next(df, e);
                if (rc != proresforge::FrameQueue<DngAvFrame>::kNextOk) {
                    // L-5:区分「取消」/「队列空(正常收尾)」/失败。队列在上面的
                    // 固定 i < total_frames 循环里不可能提前取空;万一出现,那是
                    // 派帧侧的 bug,不能当取消显给用户,按失败报。
                    if (rc == proresforge::FrameQueue<DngAvFrame>::kNextCancelled) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: DNG 序列解码被取消(第 %zu 帧): %s\n", i + 1, e.c_str());
                        pool.cancel();
                        pool.stop();
                        result = 1;
                        goto done;
                    }
                    if (rc == proresforge::FrameQueue<DngAvFrame>::kNextDrained) {
                        av_log(nullptr, AV_LOG_ERROR,
                               "transcode: DNG 序列帧数不足(第 %zu 帧时队列已空): %s\n",
                               i + 1, e.c_str());
                        pool.cancel();
                        pool.stop();
                        result = kTranscodeInvalidInput;   // 不静默跳帧(契约 §10.3)
                        goto loop_error;
                    }
                    av_log(nullptr, AV_LOG_ERROR, "transcode: DNG 序列解码失败(第 %zu 帧): %s\n",
                           i + 1, e.c_str());
                    pool.cancel();
                    pool.stop();
                    result = kTranscodeInvalidInput;   // 不静默跳帧(契约 §10.3)
                    goto loop_error;
                }
                if (!df.avf) {
                    av_log(nullptr, AV_LOG_ERROR,
                           "transcode: DNG 第 %zu 帧 AVFrame 为空\n", i + 1);
                    pool.cancel();
                    pool.stop();
                    result = kTranscodeInvalidInput;
                    goto loop_error;
                }
                // pts 始终由消费端赋(worker 不碰时间轴);keep=true 让 buffersrc 只 clone
                // 引用,帧缓冲随 df 下一轮 swap 回环复用。
                df.avf->pts = (int64_t)i;
                ret = push_frame(&vp, df.avf, true);
                if (ret < 0) {
                    pool.cancel();
                    pool.stop();
                    goto loop_error;
                }
                if (audio_ic && astream >= 0 && audio_mode != "drop") {
                    const int audio_ret = pump_zip_audio((int64_t)i, false);
                    if (audio_ret == 1) {
                        pool.cancel();
                        pool.stop();
                        result = 1;
                        goto done;
                    }
                    if (audio_ret < 0) {
                        ret = audio_ret;
                        pool.cancel();
                        pool.stop();
                        goto loop_error;
                    }
                }
            }
            pool.stop();   // 正常收尾:join 掉还在收尾的工作线程(此时队列应已空)
            av_log(nullptr, AV_LOG_INFO,
                   "transcode: DNG 零拷贝 AVFrame(depth=%d):原地复用 %lld 帧 / 分配 %lld 帧",
                   par.depth, (long long)dng_pool_hits.load(),
                   (long long)dng_pool_misses.load());
            } // end if (use_rust_prores) ... else LibRaw+FFmpeg

            if (!audio_eof && audio_ic && astream >= 0 && audio_mode != "drop") {
                ret = pump_zip_audio((int64_t)total_frames, true);
                if (ret == 1) {
                    result = 1;
                    goto done;
                }
                if (ret < 0) {
                    goto loop_error;
                }
                if (audio_packet_pending) {
                    audio_packet_pending = false;
                }
            }
            if (audio_copy && bsf) {
                ret = pf_bsf_send_drain(bsf, oc, a_ost, nullptr, apkt, &g_cancel);
                if (ret == 1) { result = 1; goto done; }
                if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
            }
            if (audio_aac && adec) {

                while (true) {
                    ret = avcodec_send_packet(adec, nullptr);
                    if (ret != AVERROR(EAGAIN)) break;
                    ret = pump_audio_dec(&ap);
                    if (ret < 0) goto loop_error;
                }
                if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                ret = pump_audio_dec(&ap);
                if (ret < 0) goto loop_error;
            }
        } else {

        // Trim 起点快速 seek（关键帧向后回退，随后由 push_decoded/pump_audio_dec 精确丢弃前置帧）
        if (edit.trim.active && edit.trim.start_us > 0) {
            const AVRational utb{1, AV_TIME_BASE};
            const int64_t seek_ts = av_rescale_q(edit.trim.start_us, utb, v_ist->time_base);
            if (av_seek_frame(ic, vstream, seek_ts, AVSEEK_FLAG_BACKWARD) >= 0) {
                if (dec) avcodec_flush_buffers(dec);
                if (adec) avcodec_flush_buffers(adec);
                for (auto &et : extra_tracks) {
                    if (et.ap.dec) avcodec_flush_buffers(et.ap.dec);
                }
            }
        }

        bool eof_seen = false;
        bool audio_reported = false;
        while (true) {
            if (g_cancel.load(std::memory_order_relaxed)) {
                result = 1;
                goto done;
            }
            const bool trim_all_done = vp.trim_done && (!audio_aac || !adec || ap.trim_done);
            ret = trim_all_done ? AVERROR_EOF : av_read_frame(ic, pkt);
            if (ret < 0) {
                // 只有真正的 EOF 才能进入解码器冲刷；I/O 错误、EAGAIN 等
                // 不能被误当成输入结束，否则会把截断/读失败输入报告成成功。
                if (ret != AVERROR_EOF) goto loop_error;
                if (eof_seen) break; // 第二次读到尾:结束
                eof_seen = true;
                // 冲刷解码器 → filtergraph(注意:滤镜图的 EOF 要等解码器缓帧
                // 全部推入后才能打,否则 push_decoded 会撞上 buffersrc 的 EOF → EINVAL)
                if (dec) {
                    while (true) {
                        ret = avcodec_send_packet(dec, nullptr);
                        if (ret != AVERROR(EAGAIN)) break;
                        const int pump_ret = pump_decoder(&vp);
                        if (pump_ret < 0) { ret = pump_ret; goto loop_error; }
                        // pump 成功只排空已有帧;NULL 仍未被接受,必须重送。
                    }
                    if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                }
                if (audio_aac && adec && aenc && swr && aframe_in) {
                    while (true) {
                        ret = avcodec_send_packet(adec, nullptr);
                        if (ret != AVERROR(EAGAIN)) break;
                        const int pump_ret = pump_audio_dec(&ap);
                        if (pump_ret < 0) { ret = pump_ret; goto loop_error; }
                        // 同上:不要让 pump 的 0 覆盖 send 的 EAGAIN。
                    }
                    if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                }
                if (dec) {
                    ret = pump_decoder(&vp);
                    if (ret < 0) goto loop_error;
                }
                if (audio_aac && adec && aenc && swr && aframe_in) {
                    ret = pump_audio_dec(&ap);
                    if (ret < 0) goto loop_error;
                }
                if (bsf) {
                    ret = pf_bsf_send_drain(bsf, oc, a_ost, nullptr, apkt, &g_cancel);
                    if (ret == 1) { result = 1; goto done; }
                    if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                }
                continue;
            }

            int si = pkt->stream_index;
            if (vstream >= 0 && si == vstream) {
                // ---- 视频 ----
                while (true) {
                    ret = avcodec_send_packet(dec, pkt);
                    if (ret != AVERROR(EAGAIN)) break;
                    const int pump_ret = pump_decoder(&vp);
                    if (pump_ret < 0) {
                        ret = pump_ret;
                        av_packet_unref(pkt);
                        goto loop_error;
                    }
                }
                av_packet_unref(pkt);
                if (ret == AVERROR_EOF) continue;
                if (ret < 0) goto loop_error;
                ret = pump_decoder(&vp);
                if (ret < 0) goto loop_error;
            } else if (astream >= 0 && si == astream && audio_copy && a_ost) {
                // ---- 音频直通 ----
                av_packet_rescale_ts(pkt, a_ist->time_base, a_ost->time_base);
                pkt->stream_index = a_ost->index;
                if (bsf) {
                    ret = pf_bsf_send_drain(bsf, oc, a_ost, pkt, apkt, &g_cancel);
                    av_packet_unref(pkt);
                    if (ret == 1) { result = 1; goto done; }
                    if (ret == AVERROR_EOF) continue;
                    if (ret < 0) goto loop_error;
                } else {
                    ret = av_interleaved_write_frame(oc, pkt);
                    av_packet_unref(pkt);
                    if (ret < 0) goto loop_error;
                }
                if (!audio_reported) {
                    audio_reported = true;
                    vp.rep(-1, "audio", vp.frames);
                }
            } else if (astream >= 0 && si == astream && audio_aac && adec) {
                // ---- 音频转码 ----
                while (true) {
                    ret = avcodec_send_packet(adec, pkt);
                    if (ret != AVERROR(EAGAIN)) break;
                    const int pump_ret = pump_audio_dec(&ap);
                    if (pump_ret < 0) {
                        ret = pump_ret;
                        av_packet_unref(pkt);
                        goto loop_error;
                    }
                }
                av_packet_unref(pkt);
                if (ret == AVERROR_EOF) continue;
                if (ret < 0) goto loop_error;
                ret = pump_audio_dec(&ap);
                if (ret < 0) goto loop_error;
                if (!audio_reported) {
                    audio_reported = true;
                    vp.rep(-1, "audio", vp.frames);
                }
            } else {
                bool handled_extra = false;
                for (auto &et : extra_tracks) {
                    if (si != et.ist_idx) continue;
                    handled_extra = true;
                    if (et.copy && et.ost) {
                        av_packet_rescale_ts(pkt, et.ist->time_base, et.ost->time_base);
                        pkt->stream_index = et.ost->index;
                        if (et.bsf) {
                            ret = pf_bsf_send_drain(et.bsf, oc, et.ost, pkt, et.ap.pkt, &g_cancel);
                            av_packet_unref(pkt);
                            if (ret == 1) { result = 1; goto done; }
                            if (ret == AVERROR_EOF) break;
                            if (ret < 0) goto loop_error;
                        } else {
                            ret = av_interleaved_write_frame(oc, pkt);
                            av_packet_unref(pkt);
                            if (ret < 0) goto loop_error;
                        }
                    } else if (et.aac && et.ap.dec) {
                        while (true) {
                            ret = avcodec_send_packet(et.ap.dec, pkt);
                            if (ret != AVERROR(EAGAIN)) break;
                            const int pump_ret = pump_audio_dec(&et.ap);
                            if (pump_ret < 0) {
                                ret = pump_ret;
                                av_packet_unref(pkt);
                                goto loop_error;
                            }
                        }
                        av_packet_unref(pkt);
                        if (ret == AVERROR_EOF) break;
                        if (ret < 0) goto loop_error;
                        ret = pump_audio_dec(&et.ap);
                        if (ret < 0) goto loop_error;
                    } else {
                        av_packet_unref(pkt);
                    }
                    break;
                }
                if (!handled_extra) av_packet_unref(pkt);
            }
        }

        } // end if (zip_src) ... else 普通容器主循环

        // ---------------- flush 编码器 ----------------
        if (result == 0) vp.rep(100, "decode", vp.frames);
        // 滤镜图 EOF:解码器缓帧已全部推入,现在关掉输入并排空滤镜内部
        // 缓存的帧(fps/scale 等滤镜在 EOF 时才吐出尾帧)。重复 EOF 安全。
        if (vp.fsrc) {
            // EOF:返回值 <0 只是「输入已被关闭/已 EOF 过」,不是致命错误;
            // 真正要判断的是紧接着的 drain_graph(尾帧排空失败才算错)。
            ret = av_buffersrc_add_frame_flags(vp.fsrc, nullptr, 0);
            if (ret < 0 && ret != AVERROR_EOF) {
                result = ret;
                goto done;
            }
            ret = drain_graph(&vp);
            if (ret < 0) {
                result = ret;
                goto done;
            }
        }
        if (enc) {
            // 收尾 flush(视频):send NULL 被拒时排空重试、零进展封顶、取消自看
            // 等不变量收敛在 flush_encoder(R10-5/R12-3,见 enc_send_retry 注释)。
            // 路由与被替换的旧实现逐项对齐:send 失败走 loop_error(尽力写尾),
            // receive/写盘失败与零进展触顶置 result 后直接 done —— 绝不把截断的
            // 音/视频流报成「成功」。
            int ferr = 0;
            switch (flush_encoder(enc, oc, v_ost, pkt, &g_cancel, &ferr)) {
            case kFlushOk: break;
            case kFlushCancel: result = 1; goto done; // 与主循环取消点同一返回码
            case kFlushStall:
            case kFlushDrainErr: result = ferr; goto done;
            case kFlushSendErr: result = ferr; goto loop_error;
            }
        }
        if (audio_aac && aenc) {
            // 收尾 flush(AAC):与视频共用 flush_encoder,差异只在编码器/流/包。
            int ferr = 0;
            switch (flush_encoder(aenc, oc, a_ost, apkt, &g_cancel, &ferr)) {
            case kFlushOk: break;
            case kFlushCancel: result = 1; goto done;
            case kFlushStall:
            case kFlushDrainErr: result = ferr; goto done;
            case kFlushSendErr: result = ferr; goto loop_error;
            }
        }
        for (auto &et : extra_tracks) {
            if (et.copy && et.bsf && et.ost) {
                ret = pf_bsf_send_drain(et.bsf, oc, et.ost, nullptr, et.ap.pkt, &g_cancel);
                if (ret == 1) { result = 1; goto done; }
                if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
            }
            if (et.aac && et.ap.dec && et.ap.enc) {
                while (true) {
                    ret = avcodec_send_packet(et.ap.dec, nullptr);
                    if (ret != AVERROR(EAGAIN)) break;
                    ret = pump_audio_dec(&et.ap);
                    if (ret < 0) goto loop_error;
                }
                if (ret < 0 && ret != AVERROR_EOF) goto loop_error;
                ret = pump_audio_dec(&et.ap);
                if (ret < 0) goto loop_error;
                int ferr = 0;
                switch (flush_encoder(et.ap.enc, oc, et.ost, et.ap.pkt, &g_cancel, &ferr)) {
                case kFlushOk: break;
                case kFlushCancel: result = 1; goto done;
                case kFlushStall:
                case kFlushDrainErr: result = ferr; goto done;
                case kFlushSendErr: result = ferr; goto loop_error;
                }
            }
        }
        if (result == 0) vp.rep(100, "audio", vp.frames);
    }

    // ---------------- 写文件尾 + faststart ----------------
    if (!oc) {
        result = AVERROR(EINVAL);
        goto done;
    }
    ret = av_write_trailer(oc);
    trailer_written = true;   // 已调用(仅此一次;faststart 只在此之后进行)
    if (ret < 0) {
        result = ret;
        goto done;
    }
    // 自定义 AVIO 的残留 buffer 必须手动 flush(avformat 不会替我们 flush)
    if (out_pb) avio_flush(out_pb);
    vp.rep(0, "finalize", vp.frames);

    // 释放输出上下文(自定义 pb 不随之关闭,下面显式释放)
    avformat_free_context(oc);
    oc = nullptr;
    fd_io_free_avio(&out_pb, &out_buf);

    if (faststart > 0 && !used_reserved_moov && fam && trailer_written) {
        const char *cn = fam->container;
        if (is_faststart_container(cn)) {
            // P1-03:faststart 失败必须可观测、可判定,不能伪装成已完成。
            // faststart_move_moov 内部已在「搬移后重新扫描顶层 box」自检
            // ([ftyp][moov]、偏移/尺寸/总长度),这里的职责是把任何失败升级为
            // 任务失败:AV_LOG_ERROR 带阶段/errno/输出长度/失败点,并把 result
            // 置非 0 —— 由下面 done 的既有错误清理 vp.rep(-1, "error") 上报,
            // Kotlin 侧删除输出文件,最终不留下可被误认为成品的半搬移文件。
            // 不补写 trailer(已写过且仅此一次),不改既有清理流程。
            FaststartFail fsf;
            if (!faststart_move_moov(&out_ctx, &fsf)) {
                char ebuf[80];
                if (fsf.err != 0)
                    snprintf(ebuf, sizeof(ebuf), "%d(%s)", fsf.err, std::strerror(fsf.err));
                else
                    snprintf(ebuf, sizeof(ebuf), "n/a");
                av_log(nullptr, AV_LOG_ERROR,
                       "transcode: faststart 失败(stage=moov-move, point=%s, errno=%s, "
                       "out_len=%lld, out_ctx.size=%lld):按失败收尾,不伪装完成\n",
                       fsf.point ? fsf.point : "unknown", ebuf,
                       (long long)out_fd_len(out_ctx.fd), (long long)out_ctx.size);
                if (result == 0) result = AVERROR(EIO);
            }
        }
    }

    if (result == 0) vp.rep(100, "done", vp.frames);
    goto done;

loop_error:
    // 主循环出错:尽量把尾写完,让输出尽量可播,再返回错误码。
    // (旧代码在这里置 loop_error,但变量声明已被删——编译器抓到的漏网点,正好删掉。)
    if (result == 0) result = ret;
    if (enc) {
        // 尽力而为:单次 send + 一轮排空(enc_drain_write),不重试、不看取消;
        // 错误只在 result 意外为 0 时补填(入口已保证 result != 0,守卫按旧代码保留)。
        ret = avcodec_send_frame(enc, nullptr);
        if (ret >= 0 || ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            ret = enc_drain_write(enc, oc, v_ost, pkt, nullptr, nullptr);
            if (ret < 0 && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF &&
                result == 0) {
                result = ret;
            }
        } else if (result == 0) {
            result = ret;
        }
    }
    if (audio_aac && aenc) {
        ret = avcodec_send_frame(aenc, nullptr);
        if (ret >= 0 || ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            ret = enc_drain_write(aenc, oc, a_ost, apkt, nullptr, nullptr);
            if (ret < 0 && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF &&
                result == 0) {
                result = ret;
            }
        } else if (result == 0) {
            result = ret;
        }
    }
    if (oc) {
        if (av_write_trailer(oc) == 0 && out_pb) {
            avio_flush(out_pb);
        }
        // 错误收尾路径也(且仅)在这里调一次 trailer;打标记后 faststart 才允许跑,
        // 调用顺序本身保证 av_write_trailer 绝不会因 faststart 被重复调用。
        trailer_written = true;
        avformat_free_context(oc);
        oc = nullptr;
        fd_io_free_avio(&out_pb, &out_buf);
        // 错误收尾路径的 faststart:保留 best-effort 尝试(此时 trailer 已写过,
        // 上面 trailer_written 为真),让错误输出也尽量可播;但铁律:
        //   * 绝不重复 av_write_trailer(moov 只能来自这唯一一次 trailer);
        //   * 只写 AV_LOG_WARNING(同样带 errno/输出长度/阶段),不改 result
        //     —— 原始错误是任务结果,绝不被 faststart 覆盖;
        //   * 不产生二次异常(纯日志 + 局部栈变量,无分配无抛出)。
        if (faststart > 0 && !used_reserved_moov && fam && trailer_written) {
            const char *cn = fam->container;
            if (is_faststart_container(cn)) {
                FaststartFail fsf;
                if (!faststart_move_moov(&out_ctx, &fsf)) {
                    char ebuf[80];
                    if (fsf.err != 0)
                        snprintf(ebuf, sizeof(ebuf), "%d(%s)", fsf.err, std::strerror(fsf.err));
                    else
                        snprintf(ebuf, sizeof(ebuf), "n/a");
                    av_log(nullptr, AV_LOG_WARNING,
                           "transcode: faststart 失败(stage=moov-move, point=%s, errno=%s, "
                           "out_len=%lld, out_ctx.size=%lld):错误收尾路径仅告警,原始错误不变\n",
                           fsf.point ? fsf.point : "unknown", ebuf,
                           (long long)out_fd_len(out_ctx.fd), (long long)out_ctx.size);
                }
            }
        }
    }

done:
    // ---------------- 统一清理 ----------------
    // 先释放依赖借用 fd_in 的 Rust 句柄(含 DngZip),再 close(fd_in)。
    dngzip.close();
#if defined(PRF_HAS_RUST_DNG_ENGINE) && PRF_HAS_RUST_DNG_ENGINE
    rs_guard.reset();
    raw_gbrp_guard.reset();
    mcraw_guard.reset();
#endif
    // fd 是 Kotlin detachFd() 移交过来的所有权(契约 §2),native 用完必须 close;
    // 此处是正常路径唯一出口:close 后置 -1(函数入口的 FdGuard 随之变 no-op,
    // 异常出口由守卫兜底),绝不 double-close。
    if (fd_in_owned >= 0) { close(fd_in_owned); fd_in_owned = -1; }
    if (fd_out_owned >= 0) { close(fd_out_owned); fd_out_owned = -1; }
    if (oc) avformat_free_context(oc);
    fd_io_free_avio(&out_pb, &out_buf);
    fd_io_free_input(&ic, &in_ctx, &in_pb, &in_buf);
    if (audio_ic && audio_ic != ic) {
        mem_io_free_input(&audio_ic, &audio_in_ctx, &audio_in_pb, &audio_in_buf);
    }
    dng_audio_buf.clear();
    if (vp.g) avfilter_graph_free(&vp.g);
    if (enc) avcodec_free_context(&enc);
    if (dec) avcodec_free_context(&dec);
    if (aenc) avcodec_free_context(&aenc);
    if (adec) avcodec_free_context(&adec);
    if (swr) swr_free(&swr);
    if (bsf) av_bsf_free(&bsf);
    if (pkt) av_packet_free(&pkt);
    if (apkt) av_packet_free(&apkt);
    if (zip_audio_pkt) av_packet_free(&zip_audio_pkt);
    if (dframe) av_frame_free(&dframe);
    if (sframe) av_frame_free(&sframe);
    if (aframe_in) av_frame_free(&aframe_in);
    if (aframe_out) av_frame_free(&aframe_out);
    if (ap.ffilt) av_frame_free(&ap.ffilt);
    if (ap.afg) avfilter_graph_free(&ap.afg);
    if (ap.afifo) av_audio_fifo_free(ap.afifo);
    for (auto &et : extra_tracks) extra_audio_track_free(et);
    extra_tracks.clear();

    if (result != 0 && result != 1) {
        vp.rep(-1, "error", vp.frames);
    }
    if (owns_lifecycle) end_transcode();
    return result;
}

} // namespace proresforge
