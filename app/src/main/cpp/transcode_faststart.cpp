// transcode_faststart.cpp —— 由 transcode.cpp 按职责拆出的编译单元(内部声明见 transcode_internal.h)

#include "transcode_internal.h"

namespace proresforge {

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
int64_t out_fd_len(int fd)
{
    if (fd < 0) return -1;
    off64_t e = lseek64(fd, 0, SEEK_END);
    return (e < 0) ? (int64_t)-1 : (int64_t)e;
}

// faststart 失败点(P1-03 可观测性):point = 阶段内的具体步骤;
// err != 0 = 相关 errno(IO 类失败点),0 = 不适用(参数/结构/自检类)。

// 置失败点并返回 false。IO 类失败点(刚刚 pread/pwrite 失败,errno 必定是新的)
// 用 PRF_FS_FAIL;参数/结构/自检类失败点 errno 不适用,用 PRF_FS_FAIL_NOERR,
// 避免把陈旧 errno 当成失败原因上报。
#define PRF_FS_FAIL(msg)       do { if (fail) { fail->point = (msg); fail->err = errno; } return false; } while (0)
#define PRF_FS_FAIL_NOERR(msg) do { if (fail) { fail->point = (msg); fail->err = 0; } return false; } while (0)

bool faststart_move_moov(FdIoCtx *oc, FaststartFail *fail)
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

} // namespace proresforge
