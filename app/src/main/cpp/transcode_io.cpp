// transcode_io.cpp —— 由 transcode.cpp 按职责拆出的编译单元(内部声明见 transcode_internal.h)

#include "transcode_internal.h"

namespace proresforge {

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

} // namespace proresforge
