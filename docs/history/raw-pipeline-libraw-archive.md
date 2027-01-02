# 历史归档：DNG 序列 zip 的 LibRaw / `dngzip.cpp` 管线（已退役）

> 本文件保存 `docs/INTERFACES.md` §10 的历史原文（2026-12 文档分层迁移），**不描述当前实现**。
> 现行 RAW 管线（ZIP64/DEFLATE、Bayer/LinearRaw、Apple Log、`.cube` LUT、ProRes 422/4444）由内置
> Rust 引擎 `crates/prf-dng-engine` 承担，见 `docs/INTERFACES.md` §12；现行专项契约见 §10.4–§10.8。
> 代码注释中出现的 §10.1–§10.3 / §10.7.x 均指向本文件；小节编号与历史原文保持一致。

## 原 §10 引言、否决路线与 §10.1–§10.3

（以下为历史原文；当时实现为 `dngzip.cpp` + zlib + LibRaw 0.21 → `AVFilterGraph` → `prores_ks`，现已全部移除。）

### 原 §10 引言：MotionCam DNG 序列 zip 与设计取舍


> **架构演进说明(§12 取代历史 LibRaw/`dngzip.cpp` 实现)**:本节原记录初代「`dngzip.cpp` +
> zlib + LibRaw 0.21 → `AVFilterGraph` → `prores_ks`」的设计与实测归档。当前代码已将
> ZIP64/DEFLATE 容器读取、Bayer CFA & LinearRaw 解码、Apple Log OETF、`.cube` 3D LUT 与
> ProRes 422/4444 编码**全面迁入内置 Rust 静态库 `crates/prf-dng-engine`(见 §12)**,
> `LibRaw` 与 `dngzip.cpp` 已彻底移除。以下 §10.1–§10.7 中的 LibRaw / `dngzip.cpp` 细节保留为
> 历史架构与基准证据;当前有效行为(如条目匹配规则、Apple Log OETF 常数与锚点、并发队列与
> `faststart` 契约)请以 §12 及代码实现为准。

输入是 MotionCam 拍完导出的 `.zip`(以及现已原生支持的 `.mcraw`,见 §12.4): 里面有 ~900 个
`frame-00001.dng`(零填充 5 位),单帧 4K/4444XQ 无压缩 DNG ~10MB+ 量级。整条链不落临时文件、
不解压到 cacheDir,全程内存(早期为 SAF fd → `dngzip.cpp` + zlib → LibRaw → filtergraph →
`prores_ks`;现行见 §12 纯 Rust 条带融合引擎)。设计取舍(已否决路线的完整分析曾记录于过程文档,
其结论浓缩如下):
- **否决「FFmpeg 自带 demuxer」**(§10.1):无 demosaic/WB/色彩矩阵,输出必然偏色;
- **否决「升 FFmpeg 7.1 用 libraw demuxer」**:破坏 §6 的 6.1 pin,配套(--enable-mediacodec
  等)全得重验,收益只是少写 ~600 行 glue,zip 容器仍要自己解;
- **否决「解 zip 到 cacheDir 再交 image2」**:多占一倍磁盘(4K chunk 可达 10GB)、多一次
  全量 IO,违背 SAF 零拷贝 fd 的立意;
- **风险预案**:若 MotionCam 新格式 `.mcraw` 成为主要输入,届时再把 dngzip 抽象成
  内部 FrameSource 接口(open / next_frame / close)接入,transcode.cpp 主流程不动。

### 10.1 为什么不用 FFmpeg 自带 demuxer
- FFmpeg 6.1 的 `tiff.c` 对 DNG 只能给 CFA Bayer 帧(`AV_PIX_FMT_BAYER_*16`),没有解马赛克、
  没有相机 WB、没有色彩矩阵、不跑 DNG opcodes;DNG tiled 路径直接 `AVERROR_PATCHWELCOME`。
- FFmpeg 7.1 才有 `libraw` demuxer,但会违反 §6 的 6.1 锁定 → 自己链 LibRaw 0.21.x(§6)。

### 10.2 `dngzip.h` / `dngzip.cpp`（历史归档；现已由 §12.2 纯 Rust `dngzip.rs` + header-only `dngzip.h` 取代）
```cpp
namespace proresforge {
struct DngZipEntry { std::string name; uint16_t method; uint64_t csize, usize, lho; };
class DngZip {
public:
    static bool is_zip(const uint8_t *head, size_t n);   // 头 4 字节 PK\x03\x04
    int  open(int fd, int64_t len, std::string &err);    // 解析中央目录,按帧序号自然排序
    size_t frame_count() const;                          // ^frame[_-]?\d+\.dng$ 或回退的全部 .dng
    const DngZipEntry &entry(size_t i) const;            // 已按自然序排好(不是字典序、不是 lho 序)
    int  read_frame(size_t i, std::vector<uint8_t> &out, std::string &err); // 单帧解压到内存
    bool has_audio() const;                              // basename=audio.wav 时为真
    const DngZipEntry &audio_entry() const;
    int  read_audio(std::vector<uint8_t> &out, std::string &err); // audio.wav 解压到内存
private:
    int m_fd = -1; int64_t m_len = 0;
    std::vector<DngZipEntry> m_frames;
    DngZipEntry m_audio;
    bool m_have_audio = false;
};
}
```
字节级规则: 尾部 64KB 窗口扫 EOCD(`0x06054b50`,总条目@10,CD 偏移@16);
ZIP64 sentinel `0xFFFFFFFF` 时读 ZIP64 EOCD locator(`0x07064b50`,EOCD 前 20 字节)→
ZIP64 EOCD(`0x06064b50`,条目数在 locator+32)。中央目录项 `0x02014b50`: method@10,
csize@20/usize@24(8B ZIP64 走 extra id 0x0001,字段顺序不保证)、name_len@28/extra_len@30/
comment_len@32、lho@42。本地头 `0x04034b50`: name_len@26/extra_len@28,
数据起点 = lho + 30 + name_len(**本地** extra_len)(本地 extra 可能与中央目录不同,必须按本地算)。
inflate 用 `inflateInit2(&strm, -15)` 裸 deflate,按 1MB pread 喂,`inflateReset` 复用同一个 z_stream;
解出长度必须 == usize。**不许** mmap 整个 zip、**不许**写临时文件。

**条目匹配与回退(2026-10-04 真机反馈「导入 zip 后无法解析」后修订)**:
1. 主规则 `^frame[_-]?\d+\.dng$`(大小写不敏感)—— 位数**不写死**。
   历史约定是 `frame-#####.dng`(连字符 5 位),但不同导出工具/版本会给
   `frame_000000.dng`(下划线 6 位)、`frame-1.dng`(1 位)、`raw/frame-00001.dng`(带目录)。
2. 一个 `frame-*` 都没命中时,**回退成 zip 内所有 `.dng` 条目**(usize>0 或 csize>0
   或 method==8),仍按自然序。别的 `.dng` 不被误掺进来:只要命中过 `frame-*`,就只用它们。
3. 非 `.dng` 的条目(readme/元数据)一律忽略; basename 为 `audio.wav` 的成员单独保留为音频输入。
4. 全链路诊断走 `av_log`(native-lib 的 `pf_av_log` 落 logcat + app.log,用户点「日志」可见):
   `open()` 失败、0 帧(附前 8 个条目名)、命中帧数、回退帧数都会打印。
   **禁止**再出现「探测失败却一条日志都没有」的状态。
5. 单帧解压失败仍是 `AVERROR_INVALIDDATA` + 明确帧号(见 §10.3),不静默跳帧。

### 10.3 转码管线(`transcode.cpp`)
- `run_transcode` 读 spec `src=dngzip`(在读 `src` 之前就要判断),是 zip 就跳过 avformat_open_input:
  `DngZip::open(fd,length)` → 解出首帧 `LibRaw::open_buffer` → `unpack()` + `dcraw_process()`,
  用 `imgdata.sizes.width/height`、`imgdata.colors`、`imgdata.params` 建 filtergraph。
- source buffer 参数改为 `buffer=video_size=WxH:pix_fmt=rgb48le:time_base=1/fps:sar=1`
  (DNG 无旋转,不做 autorotate);`fpsnum/fpsden` 必须由 spec 给(zip 没有容器帧率,Kotlin 强制用户选,默认 25)。
- 每帧: `open_buffer` → `unpack` → `dcraw_process` → 把 `imgdata.image[i][0..2]`
  (每像素 4 个 ushort 交错,取前 3 通道)逐行拷进 `AV_PIX_FMT_RGB48LE` 帧(`av_frame_get_buffer`),
  `pts=i`(time_base 1/fps)→ `av_buffersrc_write_frame` → 既有 `drain_graph`/`encode_out`;
  每帧结束 `recycle()`(不 recycle 会按帧累积内存)。
- **并行解码**(2026-10-05,见 §10.7):解码占整条链 ~86% 耗时,所以每帧的
  `read_frame + dng_decode_to_rgb48` 搬到 `DngFrameQueue` 的 N 条工作线程里做,
  主线程只按帧号顺序 `next()` 取帧 → 滤镜图 → 编码 → 写盘。帧号严格有序交付,
  失败/取消语义与串行版完全一致(不静默跳帧、错误带帧号)。
- 音频:ZIP 内嵌 `audio.wav` 会先解压到受限内存缓冲,再通过 seekable memory AVIO 交给 FFmpeg WAV demuxer;不写临时文件。
- 色彩标签: 输出 `cprim=bt709` + `ctrc=bt709`(sRGB 的 transfer 名字就是 `bt709`)、
  `cspace=bt709`,与 Kotlin 侧普通路径一致。
- `dngmap=applelog`:LibRaw 使用 `output_color=8` 生成 Rec.2020 线性 RGB,filtergraph 应用 Apple Log OETF 后以
  `bt2020nc` 矩阵转 YUV;流标记为 `primaries=bt2020`、`colorspace=bt2020nc`、`transfer=unknown`。
  MOV/MP4 muxer 使用 `+write_colr` 写 `nclc 9-2-9`。
- 取消沿用 `g_cancel`(每帧边界检查);进度 `total_frames = DngZip::frame_count()`;
  faststart/STAGES/on_progress 全部复用,不新建第二套。
- 单帧解压失败: 返回 `AVERROR_INVALIDDATA`,错误消息明确 `zip 第 N 帧(frame-NNNNN.dng)解压失败`,
  **不许**静默跳帧。
- 16bit → 10bit 交给既有 scale/format 链,native 不做手工量化。


## 原 §10.7 并行解码：动机、实测、死锁复盘与方案矩阵（含 §10.7.1–§10.7.4）

（以下为历史原文；当前 `DngFrameQueue` 现行契约摘要见 `docs/INTERFACES.md` §10.7。）

### 10.7 并行解码(`dngframeq.h`)
**动机**:2026-10-05 真机反馈「dng 序列转码吃不满线程,arm 设备只能看到单核在跑」。
实测(4096x3072 Apple Log DNG,BALANCED):读帧 0.056s + 解码 0.351s = **0.407s/帧**,
解码占 86%;串行时主线程被 decode 独占,只剩滤镜/编码那 14% 能用第二个核。

**结构**:`DngFrameQueue`(仅头文件,app/src/main/cpp/dngframeq.h)。
- 生产者是 N 条工作线程,派号 `m_assigned++`,解完按 `seq % depth` 挂进环形槽位并
  `notify` 消费者;消费者(主线程)`next()` 只认队首 `m_consumed` —— **帧号严格有序**,
  等价于串行版的输出(progress/时间戳/写盘顺序都不变)。
- 槽位占用判定用「未完成帧数 `assigned - consumed < depth`」而不是 ready 数:解码中的帧也占槽。
- 失败:任一帧解不开 → `m_failed` + 错误信息,`next()` 立刻返回 -1(不死等、不跳帧),
  主线程按 §10.3 老规矩 `AVERROR_INVALIDDATA` + 帧号失败。
- 取消:`cancel()` 置标志并唤醒两侧 cv,`next()` 返回 `kNextCancelled`;`stop()` 先 cancel 再 join,
  所以**不存在调用方忘了 cancel 就 join 卡死**的路径。析构函数也调 stop(双保险)。
- **返回值契约(2026-10-06,L-5/L-8)**:`next()` 返回 `int` —— `0`(kNextOk)成功取到帧;
  `1`(kNextCancelled)已取消(err="已取消");`2`(kNextDrained)队列已取空
  (err="队列已取空(正常收尾)");`<0` 失败(err 有原因)。区分 cancelled 与 drained 是必须的:
  调用方(transcode.cpp:1781-1800)按码分流,drained 只应出现在固定 `i < total_frames` 循环之外
  (属派帧侧 bug,直接报 AVERROR_INVALIDDATA),正常收尾**不会**被误显成「已取消」。
  `start()` 返回 `bool`:false = 没起来(原因走 `last_error()`),调用方置 result=2 后结束;
  `next()` 开头有 `m_started` 守卫:`stop()` 之后/`start()` 之前调用返回 -1(否则 `m_slots`
  已 clear,按下标访问空 vector = UB)。
- 线程栈:pthread 显式创建 + **8MB 栈**。不能用 `std::thread`(拿不到栈大小)——
  Android bionic 给新建原生线程的默认栈只有 **1MB**,而 `dng_decode_to_rgb48()` 里的
  `LibRaw lr;` 实测 `sizeof` = 767,320 字节,同一帧解码实测 **768KB 栈就 SIGSEGV、850KB 才跑通**
  → 1MB 默认只剩 ~15% 余量,NDK Release 的 arm64/armv7 编法稍一变就可能翻过去。
  `pthread_attr_init/setstacksize/setdetachstate` 任一失败都 **fail-fast**(2026-10-06 L-6):
  `start()` 记 `m_err` 并返回 false,调用方 result=2 结束 —— 拒绝「静默退回默认 1MB 栈跑
  LibRaw」,那正好落在实测会 SIGSEGV 的区间里。

**定参(dngthreads/dngdepth,默认 0 = 自动)**:
- 内存优先:LibRaw 解一帧的 `VmHWM` ≈ rgb48le 字节数 × 2.95 + 16MB
  (4096x3072 → 72MB rgb → 213MB 峰值)。N 路并行要 N 份,所以线程数由 **1GB 预算** 反推,
  封顶 4,再封顶 `cores-1`(给主线程的滤镜+编码+写盘留一个核)。实测 4096x3072 开 4 线程
  `VmHWM` ~500MB(bionic/scudo 的 malloc 复用率比 glibc 还高),预算里已留一倍余量给
  编码器/IO buffer;`dngthreads>0` 可强制指定(调参/绕过低内存机型)。
- depth 固定 2:depth=1 会退化成串行(帧 i+1 必须等帧 i 被取走才开始解,实测 433ms→424ms
  没有重叠);depth=3/4 相对 2 几乎没有收益,却每帧多占 72MB。2026-10-06 P1-1 用 60 帧矩阵
  复核「默认 depth 是否随线程数联动(clamp(nthreads,2,cap))」,**结论:不联动**,默认仍 2
  —— 实测定量见 §10.7.2。
- 单核设备降级成 1 线程(仍正确,只是没并行);`dngdepth<2` 被抬到 2。

**实测(主机 x86_64,12 核,WSL 9p 读盘会低估并行收益;下表数字 2026-10-05 修掉死锁后
用仓库现版本头文件重测,与修前一致)**:

| 配置 | 每帧耗时 | 内存 VmHWM |
|---|---|---|
| 1 线程(串行基线) | 419 ms | 213 MB |
| 2 线程 / depth 2 | 235 ms(1.78×) | 421 MB |
| 3 线程 / depth 2 | 247 ms | 460 MB |
| 4 线程 / depth 2 | 239 ms | 496 MB |
| 2 线程 / depth 1 | 424 ms(**没有重叠,别用**) | 253 MB |

纯 LibRaw 解码(同一份内存帧,排除 IO)扩展性更好:368ms → 212ms(2T) → 124ms(4T) → 117ms(8T),
也就是说**上限不在 LibRaw 而在主机 9p 读盘**;真机是本地 fd 直读,应按更接近纯解码的曲线走。

**buffer 复用(重要,别改回 move)**:槽位里的 `raw`(15.7MB)与 `rgb`(72MB)capacity 跨轮复用,
`next()` 用 **swap** 而不是 move 把 buffer 还给槽位 —— 335 帧少 670 次大块 mmap/munmap,
峰值内存也更稳。

**验证**:单测 `~/dzwork/harness/src/test_frameq.cpp`(host,不依赖 FFmpeg/LibRaw):
顺序交付 300 帧无错位 / 3 线程 >1.6×加速 / 第 7 帧失败后消费端停在 7 且错误信息原样带回 /
失败态再次 next 不死等 / cancel 立即生效 / total=3 depth=16 边界 / 不调 stop 直接析构不卡死 /
**§6 慢解码(150ms)× 2/3/4/8 线程 40 帧全交付、看门狗未触发**(§10.7.1 死锁的回归)/
**§7 `thread_count()` 在 start 后为真实线程数、stop 后为 0**。
**TSan 全绿**(`setarch -R` 绕开 WSL 的 TSan 映射问题)。
停滞诊断(`dngframeq: 等第 N 帧已 Xs 无进展...`)由 `test_stalllog.cpp` 单独验证会打。

#### 10.7.1 真机「卡在转码中(初始化)」死锁 —— 根因与教训(2026-10-05)
**症状**:交付并行化 APK 后真机转码**零进度**停在 `stage_init`(`transcode.cpp:1086 vp.rep(0,"init",0)`
之后,唯一的 `"decode"` 进度要等 `push_decoded` 推进,所以 init = **一帧都没进滤镜图**)。
主机的单测/bench 全绿,真机必现 —— 典型的 interleaving 依赖 bug。

**根因(一个 `size()` 数错了容器)**:
- `dngframeq.h:118-124 int thread_count() const { return (int)(m_workers.size() + m_threads.size()); }`
   —— 修复前只写 `return (int)m_workers.size();`,POSIX 路径下线程全 push 进 `m_threads`,
   `m_workers`(std::thread 退路)永远空,所以那时 `thread_count()` **恒为 0**。
- `start():190 if (thread_count() == 0) m_no_workers = true;` 于是**恒真**,
  `next()` 开头每次都先在自己(消费)线程上跑 `produce_one()`:
  环满(`assigned - consumed == depth`)时它阻塞在 `m_cv_prod` 等空位,
  而 ready 的队首帧应该由它去 `m_cv_cons` 取;worker 也都在等空位
  → **全部线程睡在 `cv_prod`,`cv_cons` 无人问津 = 死锁**。
- 为什么 bench/单测没抓到:单测 decode 只要几 ms(消费线程几乎总能立刻拿到空位),
  真机一帧 350ms,`start()` 返回后 worker 先把两个槽占满,消费线程第一次 `next()`
  就进 `produce_one()` 等空位 → 立刻死锁。**bench 用的还是老版本头文件**
  (WSL 侧 `/mnt/c/.../dzwork` 的副本没跟着仓库更新),所以连《实测》表都是旧代码的数据。

**修法(3 处,`app/src/main/cpp/dngframeq.h`)**:
1. `thread_count()` 改成 `m_workers.size() + m_threads.size()`(POSIX) —— 真实线程数,
   `m_no_workers` 只在**真的**一条线程都没起来时才置位。
2. depth 钳制补回 `if (m_total && m_depth > m_total) m_depth = m_total;`
   (原来那行 `m_depth = m_total ? m_depth : 1;` 是 no-op,等于没钳)。
3. `next()` 的等待由 `wait` 改 `wait_for(15s)` + 谓词循环:语义不变,但万一再出
   「没人唤醒」的回归,每 15s 打一条带现场数据的诊断
   (`dngframeq: 等第 N 帧已 Xs 无进展(线程/depth/已派/已取/失败)`),不会静默挂死。

**复现与验证**(host,`~/dzwork/harness/src/test_deadlock.cpp` / `test_deadlock2.cpp`):
- 修前:nt ∈ {2,3,4,8} × 2 次 = **8/8 全挂**,`consumed=0`、两条 ready 帧无人取、
  看门狗 3s 打印 `thread_count()=0`(明知 4 条 pthread 活着)。
- 修后:nt ∈ {1,2,3,4,8} 全部 `DONE consumed=300`;12 次重复 nt=2/depth=2 零挂;
  depth=8 也正常;单测 + TSan 全绿;真实 5.22GiB zip bench 与修前一致
  (1T 418ms / 2T 235ms / 4T 239ms,VmHWM 213/421/496MB)。
- **教训**:① 头文件里「数线程」这种小函数必须同时覆盖 pthread 与 std::thread 两条路径,
  否则降级分支会被永久打开;② host 测试通过 ≠ 真机通过,慢 IO/慢解码会暴露只在
  特定 interleaving 下出现的死锁;③ 测试用的头文件要和仓库保持同步(本次差点用旧副本下结论)。

#### 10.7.2 P1-1/P1-3:depth 不联动 + AVFrame 跨帧池化(2026-10-06,方案 P1-1 / P1-3)

**P1-1 取证矩阵(host x86_64,AMD Ryzen 5 7500F 6C/12T,WSL 12 vCPU,24GB RAM;输入 60 帧
4096×3072 zip,每帧 DNG 15.7MB;`/usr/bin/time -v` 报 Elapsed 与 MaxRSS;负载 2.4–3.1,
单次跑有噪声,定论以「受控 round-robin 重复」为准)**:

| dngthreads | depth | Elapsed(s) | user(s) | CPU% | MaxRSS |
|---|---|---|---|---|---|
| 2 | 2 | 137.08 | 318.52 | 238% | 935,552 KB |
| 2 | 3 | 103.49 | 275.68 | 274% | 1,064,956 KB |
| 2 | 4 | 118.92 | 306.16 | 264% | 1,207,480 KB |
| 2 | 6 | 131.98 | 355.35 | 275% | 1,379,640 KB |
| 4 | 2 | 48.14 | 141.90 | 309% | 969,428 KB |
| 4 | 3 | 39.18 | 140.01 | 375% | 1,047,016 KB |
| 4 | 4 | 107.75 | 250.84 | 240% | 1,335,332 KB |
| 4 | 6 | 146.00 | 372.39 | 260% | 1,515,160 KB |

12 帧受控 round-robin 4 轮(同一二进制,交替跑,噪声影响互相抵消):T=2 下 depth=2 为
18.5/16.3/23.5/23.7s,而 depth=3 为 40.7/39.1/37.2/37.1s(**d3 慢 ~2×,user CPU 同步涨**);
T=4 下 depth=2 23.9/15.7/25.1/23.1s vs depth=4 30.0/33.5/30.0/33.5s。
**结论:d 越大一致地更慢,瓶颈不在解码 worker(线程级采样:多出的 CPU 100% 在 `prores_ks`
帧线程编码内部,主线程 + 4 worker 各自只 ~4.5s),且每个深度槽位 +130~160MB RSS。**
表中 T=2/T=4 的 d3「更快」是单次负载噪声,与受控重复方向相反,**不满足 ≥10% 门槛 →
`dng_parallel_params` 不改,默认 depth 仍 2**;`dngdepth>0` 强制优先、`<2` 抬到 2、`>8` 钳到 8
的语义不变。host 全管线下 2+ 解码 worker 反而比 1 worker 慢 ~3×(12 帧 sweep:T=1 7.5s →
T=2 17.6~24.3s),user CPU 同步涨 2.3×,判定为宿主 SMT 拥挤 + 9p 读盘,不是 decode bug
(decode-only 微基准 1T 419ms → 2T 235ms 健康)。

**P1-3 第一步(AVFrame 跨帧小池,历史方案)**:旧编译宏 `PRF_AVFRAME_POOL` 与 `AvFramePool`
已在阶段 1 被统一单池零拷贝 `FrameQueue<DngAvFrame>`(`dng_decode_to_gbrp16_frame()` 直写
`gbrp16le` `AVFrame`)取代并移除;下方保留原 host A/B 实验数据与 2026-10-06 整改口径作历史证据:
> **当前默认值口径(2026-10-06 整改)**:发布默认已由 1 改为 **0**
> (`app/src/main/cpp/transcode.cpp:216-218`)。依据即下方 host A/B 负收益证据原文
> (墙钟慢 1.4~1.7×、RSS +220MB)与 arm64 真机证据缺失;开启(=1)准入条件见本节末尾真机协议。
> 宿主(A/B)证据一律按「历史/宿主证据」保留,不外推真机。
- *所有权结论*(`libavfilter/buffersrc.h` 对 `AV_BUFFERSRC_FLAG_KEEP_REF` 的文档 + 反推):
  flags=0 时 `av_buffersrc_add_frame_flags` 走 `av_frame_move_ref`,**buffer 所有权整体交给
  滤镜图**,我们的壳被 `get_frame_defaults` 重置(老路径里随后的 `av_frame_unref` 是 no-op);
  flags=`AV_BUFFERSRC_FLAG_KEEP_REF`(8) 时走 `av_frame_ref` 建一份新引用(计数 +1),
  **壳继续持有 buffer**,池化才成立。
- *安全复用判据*:`av_buffer_get_ref_count(f->buf[0]) == 1`(只有池持有)才原地覆盖写;
  推帧后计数 2,`drain_graph` 消费完回到 1。计数仍 >1 时该壳退化成
  `av_frame_unref` + `av_frame_get_buffer` 重新分配(正确回退,不写滤镜图还在引用的 buffer)。
  `av_frame_get_buffer` 不检查壳上已有 buffer,所以判据必须自己先做。
- *池大小*:N = depth+2(4096×3072 ≈ 72MB/槽,按 1GB 预算的 1/4 封顶 → N=3;1080p N=4;
  8K N=1),帧数比 N 少时按帧数收。N 不是正确性条件(引用计数兜底),只是余量。
- *host A/B 实测*(60 帧,interleaved 2 轮):nopool 74.01s/183.29user/975,980KB 与
  38.93s/130.47user/963,792KB;pool 126.33s/337.97user/1,207,160KB 与
  132.99s/349.90user/1,202,952KB;池计数「原地复用 57 / 重新分配 3」。minor page faults
  -22%(572k vs 737k),但墙钟慢 1.6~1.7×、RSS +220MB —— **总 user CPU 与 nopool 持平甚至更少,
  墙钟却更长**,线程级采样显示多出的 CPU 全在编码线程内部。
  「KEEP_REF clone vs move」对照实验(xmove:池壳轮转但 push 前 `av_frame_unref` 让 buffersrc
  走 move)与 pool 同档且都差于 nopool,说明负收益来自镜像 A/B 的拓扑(编码线程主导),
  不是 memcpy 侧;内存微基准:每帧 72MB alloc+首触边际仅 ~39.6ms(60 帧 ≈ 2.4s 理论收益),
  撑不起观察到的差(默认值判定依据见下一条)。
- *默认值 = 1 的判定依据*(host 证据全为负,仍保留默认 1 的理由):① host 5 个独立口径
  (60 帧 2 轮 interleaved、12 帧 3 轮 A/B/C、12 帧受控 depth round-robin 8 组)一致显示
  池化墙钟慢 1.4~1.7×、RSS +220MB,而收益(省 72MB alloc)理论上限只有 2.4s/60 帧;
  ② 线程级归因表明多出的 CPU 在 `prores_ks` 编码线程内,与 memcpy/acquire 无关;
  ③ 但 host 拓扑(12 vCPU WSL + 9p 读盘 + SMT 拥挤)与真机 arm64 差异大,且
  `#if/#else` 两路径输出帧数一致(59 packets)、只有性能差异;
  ④ 任务契约要求默认 1 便于真机 A/B 与快速回退,**默认保持 1**。
  真机证据(见下方协议)若确认负收益,把宏改成 0 即回到原行为,两侧代码都在。

> **2026-10-06 整改口径(醒目)**:已按上述 host 负收益把**发布默认改为 0**
> (`app/src/main/cpp/transcode.cpp:216-218`)——宿主证据不足以支撑默认 1;
> 重新开启(=1)见下方真机协议(准入:同设备同负载 ≥10% 吞吐提升且 `VmHWM` 不增、
> interleaved 4 轮方向一致),默认 1 的两侧代码都保留,回退只改一个宏。
> 上一条 bullet 的「默认保持 1」是整改前的历史决定,原文保留作历史证据。
- **验证(全部 host)**:
  - 功能:4 帧 zip(`src=dngzip faststart=0 dngthreads=2 dngdepth=2`)rc=0,`duration=0.120s`,
    prores/yuv422p10le,4096×3072,Elapsed 11.66s / MaxRSS 927,156KB,池 N=3。
  - Soak:60 帧 zip,pool/nopool 各 2 轮 rc=0、输出帧数一致(见上表)。
  - ASan:`-fsanitize=address -g -O1`,detect_leaks=0,pool/nopool 各跑 60 帧 ——
    **零报告**(log_path 与 inline 双查),帧数一致 → 无 use-after-free / heap-overflow,
    「refcount==1 才覆盖写」判据成立。
  - 泄漏口径降级说明(如实):本进程混合静态 libav,**LeakSanitizer 不工作** —— 注入
    「静态不可达 malloc(8KB)」探针(只在 WSL 副本,未动仓库)rc=0 且无任何
    LeakSanitizer 段,`__lsan_do_recoverable_leak_check()` 返回 0,LD_PRELOAD libasan 同样
    静默。因此「ASan 验证」只覆盖内存错误类,**不等于零泄漏证据**;`AvFramePool` 的释放靠
    RAII 析构(取消/fail 路径是 `goto` 跳出作用域,析构兜底 `av_frame_free`)。
  - 既有问题(只记录,不属于本段):容器 `counted_video_packets` 比输入帧数少 1
    (4→3、12→11、60→59,harness 进度 4/4 vs 容器 3);同二进制同输入每轮输出字节不同
    (prores 量化/线程排布非确定性)。
  - 偶发 I/O:受控 depth 第 4 轮出现 rc=183
    `DNG: LibRaw unpack 失败: Input/output error`(宿主负载 2.5+);截断帧专用输入
    (bad5,pool/nopool 同错同码)证明错误在 LibRaw 读盘层,非池化引入。
- **第二步(worker 直写目标 buffer 的零拷贝)延后**:方案自称生命周期风险最高(worker 线程
  的生命周期跨帧,与滤镜图/Sink 的所有权交织),无真机 soak 前不落地。
- **真机复测协议**(池化默认值与第二步能否解除延后的判定口径):arm64 **Release** 构建,
  60 帧真机 DNG zip 子集(帧数 ≥ 4×N),负载 <1.0,**interleaved 4 轮**交替跑
  `PRF_AVFRAME_POOL=1/0`,记 `VmHWM`(procstat)与墙钟。判定:池化墙钟优于 nopool ≥10%
  且 `VmHWM` 不高于 nopool 才保留默认 1;否则把宏改成 0(即原行为,回退只改一行)
  ——**「把宏改成 0」这一步已于 2026-10-06 整改执行**(当前发布默认即 0);该协议现在用于
  判定是否值得把默认改回 1。真机 A/B 结果:**未验证/待真机**。

#### 10.7.3 P2:faststart 0/1 实测取证 + 首帧 seed(2026-10-06,方案 P2 段)

> 本节三部分:A = `faststart` 默认值取证(不改默认);B = `DngFrameQueue::seed()` 首帧去重解码
> (已实现,含实测);C = Kotlin `HomeViewModel` 默认值评估(只评估,不改值)。

**A. `faststart` 0/1 实测(host x86_64,WSL,本地 NVMe `/dev/sdd`,页缓存热)**

代码锚点:`faststart_move_moov()` 在 `transcode.cpp:616-693`(proresforge 匿名 namespace,
扫顶层 box → 读 moov(>256MB 放弃)→ 把 `[ftyp 尾, moov 前)` 区域 A 按
`kChunk=4MB, chunk_sz=min(kChunk, moov.size)` 从尾部向前 `pread`+`pwrite` 右移,moov 写到
`a_begin`);调用点 `transcode.cpp:2361`(正常收尾,`// best effort`)与 `transcode.cpp:2425`
(`loop_error` 补救);默认 `faststart=1` 来自 `spec.get_i(SpecKeys::kFastStart, 1LL)`
(`transcode.cpp:1322`,`strspec.h:290`);Kotlin 侧 `HomeUiState.faststart` 默认 true
(`HomeViewModel.kt:62`,从 SettingsStore 恢复 `:108`;VP9 恒写 0,`FFmpeg.kt:228`)。

> **行锚点口径更新(2026-10-06 整改)**:C 段改动后函数体在
> `transcode.cpp:621-754`(新增搬移后顶层 box 自检与具名失败点),调用点为
> 正常收尾 `transcode.cpp:2449-2475`、`loop_error` 收尾 `transcode.cpp:2542-2561`;
> 上文的 `:616-693`/`:2361`/`:2425` 是整改前锚点,原文保留作历史证据;
> `largesize` 支持由 `:632-636` 随函数体顺移(见下方失败处理口径)。

- **4 帧真实转码**(`/tmp/prf_p1_4f.zip`,4096×3072,输出 17.6MB,instrumented interleaved 3 轮):
  `faststart` 阶段 **0.041 / 0.041 / 0.042s**;墙钟 A/B(同一二进制,interleaved 4 轮)
  fs=0 `13.43/11.56/11.64/11.60` vs fs=1 `11.74/13.26/11.62/11.91`(中位 11.62 vs 11.83,
  **噪声内,无显著差**);MaxRSS 两侧一致(~927MB);输出大小区间重叠
  (fs=0 17,592,479–17,596,287;fs=1 17,594,241–17,597,647,符合 prores 非确定 ±0.5% 容差,
  字节重排不改大小)。
- **box 结构**(自写 probe dump):fs=0 = `[ftyp(20)][wide(8)][mdat(17,591,785)][moov(734)]`;
  fs=1 = `[ftyp(20)][moov(734)][wide(8)][mdat(17,587,205)]` → **moov 确实被前置且结构完整**。
- **合成大文件**(probe `gen/move` 模式,支持 `size=1 + 64 位 largesize`;真实 FFmpeg muxer
  写 >4GB mdat 也走 largesize,`faststart_move_moov :632-636` 已支持;口径 = 读+写合计):

  | 成品大小 | moov 大小 | 实测耗时(2 轮) | 折算读+写吞吐 |
  |---|---|---|---|
  | 512 MB | 512 KB | 0.098 / 0.101 s | ~5.1–5.2 GB/s |
  | 1 GB | 512 KB | 0.175 / 0.180 s | ~5.7–5.8 GB/s |
  | 2 GB | 512 KB | 0.378 / 0.397 s | — |
  | 4 GB | 512 KB | 1.083 / 1.164 s | ~3.5–3.8 GB/s |
  | 5 GB | 512 KB | 1.201 / 1.216 s | — |
  | 8 GB | 512 KB | 2.065 / 2.069 s | — |
  | 8 GB | 2 MB | 2.206 / 2.240 s | — |

  **moov 大小几乎不影响耗时**(chunk 已是 512KB,系统调用数不是瓶颈);
  成本 ≈ **2×成品字节 / 盘速**(有效吞吐 ~2–2.9 GB/s)。**5GB ≈ 1.2s、8GB ≈ 2.1s**。
- 既有实现细节(只记录,非 bug):moov 只有 734B 时 `chunk_sz=min(4MB, 734)`,
  17.6MB 被切成 ~24k 个 734B 小 IO(预读失效),实测仍只 0.041s;真实 moov 通常 ≫ 4MB,
  chunk=4MB 正常。
- **结论与产品建议(不改代码默认)**:`faststart` 默认 1 **保留**。理由:① Web 播放 /
  DASH / HLS 兼容性(moov 前置 = 边下边播)是确定的收益;② 实测成本极低(5GB 1.2s、
  8GB 2.1s,页缓存热口径;Android 闪存冷启动会更贵,但同为 1~2s 量级),相对 4K 900 帧
  < 90min 的任务可忽略;③ 关掉只省 1~2s,却让所有云端/Web 消费场景失去流式播放。
  **不建议按成品大小阈值自动关**:数据里没有「>X GB 就显著」的拐点(8GB 也仅 2.1s)。
  若将来真机证据显示某档位成本占比过高,阈值口径应按「成品预估字节 ×2 / 目标盘速
  < 任务总时长 2%」判定,**不要用固定 GB 数**(盘速与任务时长差两个数量级)。

**A′. 当前实现口径(2026-10-06 整改:C 段 faststart 失败可观测)**

> 本节为 faststart 失败处理的**当前有效契约**(对照上文 A 的取证与默认值结论;默认
> `faststart=1` 不变,变的是失败路径的可观测性与任务结果)。

- **成功路径失败 = 任务显式失败**(不再 best-effort 静默):`faststart_move_moov()` 失败时
  写 `AV_LOG_ERROR`,带 `stage=moov-move` / `point`(具名失败点)/ `errno` / `out_len` /
  `out_ctx.size`,并把 `result` 置非 0(`AVERROR(EIO)`)→ 任务显式失败,由既有 done
  错误清理 `vp.rep(-1, "error")` 上报,Kotlin 侧 `deleteOutputDocument` 删除输出文件
  —— 不留下可被误认为完整成品的半搬移文件,也不补写 trailer(`trailer_written` 守卫,
  已写过且仅此一次)。锚点:`transcode.cpp:2449-2475`。
- **错误收尾路径(`loop_error`)只告警、不覆盖原始错误**:仅写 `AV_LOG_WARNING`
  (同样带 `stage=moov-move` / point / errno / out_len / out_ctx.size),**不改 result**、
  不重复 `av_write_trailer`。锚点:`transcode.cpp:2542-2561`。
- **搬移后有顶层 box 自检**:`faststart_move_moov()` 在搬移完成后重新扫描顶层 box,
  校验 `[ftyp][moov]`、moov 偏移 = 搬移起点、尺寸不变、box 数/总长度;失败点具名为
  `FaststartFail.point` / `err`。锚点:`transcode.cpp:621-754`。
- **第二步(staging/临时 fd 上 faststart 后验证再提交)未实施**:它需要输出层契约变更
  (Kotlin `createFile`/`detachFd` 流程提供可回滚的临时输出),**列为后续项**。因此当前
  第一步语义是:原地搬移若中途失败,文件可能停在部分搬移状态,但任务会显式失败并删除输出。
- **未验证/待真机**:真机 faststart 失败注入测试未做(建议注入 `ENOSPC`/`EBADF` 或破坏
  staging 副本 moov),运行时 log 与 `result` 联动未在设备验证;host 侧仅完成 NDK Release
  arm64-v8a 编译验证(编译通过不等于功能验证)。

**B. 首帧 seed:`DngFrameQueue::seed()`(已实现,仅 `src=dngzip` 路径生效)**

动机:zip init 段(`transcode.cpp:1369-1377`)已经 `read_frame(0)+dng_decode_to_rgb48` 解过
seq=0 拿 `zip_w/zip_h`(~0.4s/帧 @4096×3072 BALANCED),worker 随后又会从 seq=0 重解同一帧。

- **接口**:`bool seed(DngFrame &&f)`(`dngframeq.h:113-129` 声明、`:208-214` 实现)。
  仅 `start()` 前调用一次;已 seed 过或 start 后调用返回 false(调用方 bug,忽略)。
  `start()` 内 `m_slots.resize(m_depth)` 之后落地(`:235-247`):帧 move 进 slot0,
  `seq=0`、`ready=true`,`m_assigned` 置 1 → worker 只会碰到 seq≥1。
  `stop()` 复位 `m_seed_frame`/`m_seeded`(`:445-453`),同一对象可再 start。
- **不变式(逐条对照过)**:帧号严格有序(`next()` 谓词 `s.seq==m_consumed`);
  `total_frames==1` 时 worker 见 `m_assigned(1)>=m_total(1)`,`produce_one()` 立即返回
  false 退出,`next()` 第一轮即消费 seed 帧(**不卡**);`depth==1` 时空位判定
  `(assigned-consumed)<1` 在首帧被取走后才放行 seq=1,同样正确;
  取消(`kNextCancelled`)/失败(`m_failed` 扩散,`next()` 返回 -1)/`kNextDrained` 语义不变;
  `thread_count()` 未动(仍覆盖 `m_workers`+`m_threads`,见 §10.7.1);**无新增栈大户**
  (seed 只 move 两个 vector,8MB 工作线程栈不受影响);`~DngFrameQueue()` 仍 `stop()` 兜底。
- **调用方**(`transcode.cpp`):`:1291-1294` 声明 `DngFrame seed_frame; bool have_seed=false;`
  (非 zip 路径恒 false → 零影响);`:1378-1386` init 段首帧解码成功后
  `seed_frame.rgb.swap(dng_rgb); seed_frame.raw.swap(dng_buf);` + 记 w/h
  (swap 转移所有权,避免 72MB 拷贝;`dng_buf`/`dng_rgb` 之后不再使用);
  `:1975-1985` 在 `pool.start()` 前 `pool.seed(std::move(seed_frame))`,被拒只告警不失败。
- **pts 语义**:`DngFrame` 没有 pts 字段,pts 由消费端按循环 `i` 给
  (`AvFramePool::acquire(..., (int64_t)i, ...)`,`transcode.cpp:2054`),
  **seed 不改时间戳**。容器层实证:stts run-length 展开 pts 序列 `[0, 512, 1024]`、
  每帧 dur=512 tick、首 chunk offset `36 == 36`,seed 前后**完全一致**。
- **功能/边界实测(host,4 帧 `/tmp/prf_p1_4f.zip`,帧数/duration 与 seed 前一致)**:
  `dngthreads=1 dngdepth=1` 配置下输出与 base **逐字节相同**(md5 `e6d99d883ceeb75c760aa3f3c4e02524`,
  该参数 prores_ks 确定);单帧 `/tmp/prf_p1_1f.zip`(`total_frames==1`)rc=0、0.43–0.53s、
  输出 185B(`[ftyp][moov(149)][wide][mdat(8)]`),**不卡**。
- **取消路径**(自建探针:run_transcode 跑在 std::thread,main 到点 `request_cancel()`):
  4 帧 delay `0/50/200/500ms` → rc=1 且分别 0.03/0.89/0.82/2.42s 内退出;
  delay `1500/3000ms` → rc=0(4 帧在 ~1.5s 内已完成,取消来得晚,与 base 同行为);
  单帧 delay `0/50/200ms` → rc=1,均秒退不卡。
- **A/B 性能(interleaved,同一对二进制 `tcharness_fbase`/`tcharness_fseed`)**:

  | 配置 | base 墙钟 | seed 墙钟 | 差异 | MaxRSS base→seed |
  |---|---|---|---|---|
  | 默认(自动 4 线程 / depth 2) | 11.74 / 11.81 s | 11.53 / 11.17 s | ~2–5%(噪声内) | 927,068/927,132 → 843,156/837,368 KB |
  | `dngthreads=1 dngdepth=1` | 3.61 / 3.65 / 3.57 s | 3.12 / 3.18 / 3.14 s | **-0.46s,12.5%** | 890,384–890,756 → 801,444–801,572 KB |

  默认参数下差异落在 host SMT 噪声内,`dngthreads=1` 下显著;**MaxRSS 两侧一致降 ~87MB**
  (= 一份 72MB rgb + 一份 15.7MB raw:未 seed 时 init 解码帧与 worker 首帧两份同时驻留)。
- **为何默认参数下收益不明显(如实,含对后续优化的指向)**:4 帧端到端阶段时间线
  init `0.000` → decode 100% `1.372` →(视频编码器 flush ~10.1s)→ audio 100% `11.515`
  → finalize/done `11.559`。**编码阶段占 ~86%,解码只占 ~12%**;seed 省掉的那次 seq=0 解码
  在 4 线程并行余量里被吸收。host 上 `dngthreads=1` 反而整体快 3× 是 §10.7.2 记录的
  宿主 SMT 拥挤效应(解码 worker 抢 prores_ks 帧线程),不是可移植结论。
  → **后续性能工作应优先看编码侧(`PRF_PRORES_THREADS`/prores_ks 参数),解码侧已接近下限。**

**C. `HomeViewModel` 默认值评估(只评估,未改任何 Kotlin 文件)**

- `faststart` 默认 true:**保留**。依据见 A(小文件无感,5GB 才 1.2s)+ 流式播放收益确定;
  VP9 已由 `FFmpeg.kt:228` 强制 0,路径自洽。**建议不加「按大小自动关」**,避免 UI 文案
  与实测(成本与任务时长强相关、与文件大小弱相关)脱节。
- `dngthreads` / `dngdepth` **不建议暴露到 UI**:① Kotlin spec 构造(`FFmpeg.kt:234-241`)
  根本不发这两个键,C 侧默认 `0=自动`(`dng_parallel_params` 按 1GB 内存预算反推、封顶 4 且
  `≤cores-1`,depth 固定 2),自动策略已被 §10.7.2 host 矩阵证实不劣于手工拍值;
  ② 暴露需要新增 SettingsStore 键 + HomeScreen 控件 + JobSpec 字段,而 §3 的 27 键契约
  由 `scripts/check-contracts.sh` 校验(键变量 ≡ `kAll[]` ≡ 注释「共 N 个」,每键登记 §3),
  **不能新增键**(只能复用现有键),把一个「0=自动 / 1–8」的专家旋钮交给普通用户,风险大于收益;
  ③ 若真机证据表明自动值不合适,该改的是 `dng_parallel_params` 的定参,而不是让用户兜底。
- 未发现 `HomeViewModel.kt` 的 bug:`faststart` 从 SettingsStore 恢复(`:108`/`:489`),
  data class 默认值 true(`:62`)与 C 侧默认 1 一致;VP9 的 0 覆盖在 spec 构造处,不在 UI 层。

**本节验证命令(WSL Ubuntu-24.04,host FFmpeg `/home/ubuntu/ffx86/inst`,LibRaw
`/home/ubuntu/dzwork/libraw_host`;host 无 ffprobe,容器结构用自写 python/probe box 解析)**:
4 帧 / 单帧功能 + 取消矩阵 + A/B 全部 rc=0/秒退,未见卡死;`probe_faststart stats|dump`
解 moov→trak→mdia→minf→stbl 的 stts/stsz/stco 做帧数与 pts 取证。

#### 10.7.4 DNG→ProRes 编码侧加速:`prores_ks` 快速帧级码控补丁(2026-12-29)

**背景**:§10.7.3 B 的端到端时间线已指出「编码阶段占 ~86%」;进一步对 FFmpeg 6.1.6
`libavcodec/proresenc_kostya.c` 取证:默认 `prores_ks` 对**每个 slice** 跑 trellis 码控
——先把 `min_quant..max_quant` 每档各做一遍 DCT/熵估算,噪声帧还要从 `max_quant+1`
起逐档线性扫到能塞进 `bits_per_mb` 为止(4K 噪声帧常见 20~40 档),最后才做一次真正
的 `encode_slice`。所以编码耗时远高于实际编码本身,且 DNG 原始帧噪声越大越慢。

**做法(构建期补丁,不改 JNI/spec 契约)**:`scripts/patches/ffmpeg-6.1.6-prores-fast-rc.patch`
由 `scripts/build-ffmpeg-android.sh` 在 FFmpeg clone+pin 校验后幂等 `git apply`:
- 从画面均匀抽 16 个满宽 slice 做探测;**先测 `min_quant`**(干净/简单帧 1 轮即命中),
  否则在 `[min_quant+1, 128]` 上二分最小 q 使抽样平均 bits/MB ≤ profile 的 `bits_per_mb`;
- 整帧统一用该 q 编码,跳过逐 slice trellis / overquant 线性扫描;码率预算口径仍是
  prores_ks 自己的 `bits_per_mb`(hq 4K 950 bits/MB),按帧内容自适应;
- `global_quality`(用户/上层强制固定码化)路径保持原语义(`force_quant` 优先,不受影响);
- 旧 prebuilt 缓存没有 `${prefix}/prf-prores-fast-rc` 标记会强制重编;BUILDINFO 记录补丁 sha256。

**宿主实测**(x86_64 4 vCPU,自编 FFmpeg 6.1.6 minimal,`-c:v prores_ks -profile:v hq
-thread_type frame -threads 3`,原始 yuv422p10le 喂入,不是 DNG 端到端):

| 素材 | 默认耗时 | 补丁耗时 | 加速 | 输出大小(默认→补丁) |
|---|---|---|---|---|
| 4096×3072 4 帧 testsrc2 | 5.23 s | 0.62–0.92 s | ~6–8× | 6.80 MB → 6.85 MB(+0.8%) |
| 4096×3072 2 帧 testsrc2+noise40 | 18.0 s | 0.93–1.01 s | ~18–19× | 11.63 MB → 11.53 MB(−0.8%) |
| 1920×1080 30 帧 testsrc2 | 5.36 s | 0.58 s | ~9× | 9.65 MB → 12.07 MB(仍远低于档位预算) |
| 1920×1080 30 帧 testsrc2+noise30 | 24.4 s | 1.17 s | ~21× | 28.82 MB → 27.20 MB(−5.6%) |

解码后与未打补丁输出逐样本对比(合成片):PSNR 4K clean 105.0 dB / 4K noise 78.6 dB /
1080p clean 89.0 dB / 1080p noise 77.9 dB;噪声片相对源码 PSNR 与默认档基本持平
(73.43 vs 73.73 dB)。**未验证/待真机**:arm64 真机 DNG 端到端耗时与 VmHWM 未测;补丁
只改 FFmpeg 源码,需按 §10.7 既有协议做真机 A/B(若异常,删补丁/标记重编即回退)。
