package com.proresforge.app.data

import android.content.Context
import com.proresforge.app.engine.AppLog
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.Json
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * 历史记录持久化(契约 §8.2):filesDir/jobs.json,最多 [MAX_ITEMS] 条,新的在前。
 *
 * 说明:
 * - 复用 model.kt 的 [HistoryItem](已标注 @Serializable),不重复定义。
 * - 首次读取在 IO 协程里做(init 里触发,不阻塞调用线程);[recordFinish] 与首次加载
 *   用同一把 Mutex 串起来,避免「加载尚未完成就写入」把旧数据又盖回去。
 * - 写盘用临时文件 + rename,防止进程被杀留下半截 JSON。
 * - **坏档不清空**(S-3):解析失败时把原文件备份成 jobs.json.corrupt-<时间戳>,
 *   打日志后从空历史继续;不备份的话,下一次 recordFinish 会把空列表原子写回,
 *   用户历史连人工恢复的机会都没有(触发条件见 HistoryItem 的枚举改名说明)。
 * - **必须**用 [get] 拿进程内唯一实例:历史是进程共享状态,多实例各持一把 Mutex
 *   读同一文件会互相覆盖丢更新(UI 与 Service 各 new 一个就是这么丢的)。
 */
class JobStore internal constructor(private val file: File) {

    internal constructor(context: Context) :
        this(File(context.applicationContext.filesDir, "jobs.json"))

    private val json = Json {
        ignoreUnknownKeys = true   // 旧版本字段也能读
        encodeDefaults = true
    }
    private val listSerializer = ListSerializer(HistoryItem.serializer())

    private val mutex = Mutex()
    private var loaded = false

    // ---- 待执行队列持久化(P2 队列恢复):filesDir/pending_jobs.json ----
    // 与历史文件 jobs.json 同目录不同文件:历史是追加型终态记录,待执行快照是可被
    // 覆盖/清空的运行态数据,分开存避免互相影响格式与损坏恢复。
    private val pendingFile = File(file.parentFile, PENDING_FILE_NAME)
    private val pendingSerializer = ListSerializer(PendingJob.serializer())
    private val pendingMutex = Mutex()
    private val pendingLock = Any()
    private var pendingLatest: List<PendingJob>? = null
    private var pendingWorkerActive = false

    private val _history = MutableStateFlow<List<HistoryItem>>(emptyList())

    /** 历史列表(新的在前);Service 写完立刻可见,UI 直接 collect。 */
    val history: StateFlow<List<HistoryItem>> = _history.asStateFlow()

    private val _lastWriteFailed = MutableStateFlow(false)

    /** 最近一次落盘是否失败(供诊断/UI 观测，避免磁盘满/权限错误完全静默)。 */
    val lastWriteFailed: StateFlow<Boolean> = _lastWriteFailed.asStateFlow()

    init {
        // 首加载异步进行:job 完成时会立刻拿到最新列表,UI 则在下一次 emit 时刷新
        JobStoreIoScope.scope.launch {
            mutex.withLock { loadLocked() }
        }
    }

    /** 完成/失败/取消都写;重跑同 id 覆盖(按 id 去重后插到最前)。返回是否成功落盘。 */
    suspend fun recordFinish(record: JobRecord): Boolean = withContext(Dispatchers.IO) {
        val item = HistoryItem(
            id = record.id,
            ts = if (record.endedAt > 0L) record.endedAt else System.currentTimeMillis(),
            inputName = record.spec.inputName,
            outputName = record.spec.outputName,
            format = record.spec.format,
            state = record.state,
            error = record.error,
            lutName = record.spec.lutName,
            lutIntensity = record.spec.lutIntensity,
            inSize = record.inSize,
            outSize = record.outSize,
            durationMs = record.durationMs,
            outputUriString = record.spec.outputUri.toString(),
            frames = record.totalFrames,
            fps = record.spec.fps.fps,
            tier = record.spec.tier,
            tenBit = record.spec.tenBit,
            scale = record.spec.scale,
            audio = record.spec.audio,
            dngQuality = record.spec.dngQuality,
            dngColor = record.spec.dngColor,
            dngMap = record.spec.dngMap,
            editRecipe = record.spec.editRecipe
        )
        mutex.withLock {
            if (!loaded) loadLocked()
            val next = (listOf(item) + _history.value.filterNot { it.id == item.id })
                .take(MAX_ITEMS)
            val ok = writeLocked(next)
            _lastWriteFailed.value = !ok
            if (ok) _history.value = next
            ok
        }
    }

    /** 清空历史。返回是否成功落盘。 */
    suspend fun clear(): Boolean = withContext(Dispatchers.IO) {
        mutex.withLock {
            loaded = true
            val ok = writeLocked(emptyList())
            _lastWriteFailed.value = !ok
            if (ok) _history.value = emptyList()
            ok
        }
    }

    // ------------------------------------------------------------------ 待执行队列持久化(P2)

    /**
     * 提交最新待执行快照并异步落盘(合并连续更新:同一时刻至多一个写 worker,
     * 写盘期间到达的新快照只覆盖 [pendingLatest],由下一轮写出最新值)。
     *
     * 由 [com.proresforge.app.engine.JobBus] 的持久化监听在入队/开始/取消/恢复时调用;
     * 本方法立即返回,不做 IO(调用线程可能是主线程)。
     */
    fun updatePending(items: List<PendingJob>) {
        val startWorker: Boolean
        synchronized(pendingLock) {
            pendingLatest = items
            startWorker = !pendingWorkerActive
            if (startWorker) pendingWorkerActive = true
        }
        if (!startWorker) return
        JobStoreIoScope.scope.launch {
            while (true) {
                val snapshot: List<PendingJob>
                synchronized(pendingLock) {
                    val next = pendingLatest
                    if (next == null) {
                        pendingWorkerActive = false
                        return@launch
                    }
                    snapshot = next
                    pendingLatest = null
                }
                pendingMutex.withLock { writePendingLocked(snapshot) }
            }
        }
    }

    /**
     * 读取持久化的待执行任务(应用启动时的队列恢复入口)。
     *
     * - 文件不存在 / 损坏:返回空列表;损坏文件按 S-3 语义备份为
     *   `pending_jobs.json.corrupt-<时间戳>` 并打日志,绝不静默丢弃证据;
     * - 未知字段忽略,缺失字段用 [PendingJob] 默认值补全(向后兼容旧版文件)。
     */
    suspend fun loadPending(): List<PendingJob> = withContext(Dispatchers.IO) {
        pendingMutex.withLock {
            if (!pendingFile.isFile) return@withLock emptyList()
            try {
                json.decodeFromString(pendingSerializer, pendingFile.readText())
            } catch (e: Exception) {
                backupCorruptFile(e, pendingFile)
                emptyList()
            }
        }
    }

    /** 落盘待执行快照(原子替换:tmp + rename,失败打日志并清理 tmp);调用方必须持有 [pendingMutex]。 */
    private fun writePendingLocked(list: List<PendingJob>): Boolean {
        val tmp = File(pendingFile.parentFile, pendingFile.name + ".tmp")
        return try {
            pendingFile.parentFile?.let { parent -> if (!parent.exists()) parent.mkdirs() }
            tmp.writeText(json.encodeToString(pendingSerializer, list))
            if (tmp.renameTo(pendingFile)) {
                true
            } else if (pendingFile.exists() && pendingFile.delete() && tmp.renameTo(pendingFile)) {
                true
            } else {
                AppLog.e(TAG, "${pendingFile.name} 落盘失败: renameTo 返回 false")
                runCatching { if (tmp.exists()) tmp.delete() }
                false
            }
        } catch (e: Exception) {
            AppLog.e(TAG, "${pendingFile.name} 落盘失败: ${e.javaClass.simpleName}: ${e.message}", e)
            runCatching { if (tmp.exists()) tmp.delete() }
            false
        }
    }

    // ------------------------------------------------------------------ 内部实现

    /** 读盘;调用方必须已持有 [mutex]。 */
    private fun loadLocked() {
        if (loaded) return
        loaded = true
        if (!file.isFile) return
        val parsed = try {
            json.decodeFromString(listSerializer, file.readText())
        } catch (e: Exception) {
            // S-3:文件损坏/旧格式不阻塞使用,但**不能静默** —— 备份原文件再从空
            // 历史开始,并打日志。否则下次 recordFinish 把空列表写回,坏档彻底消失。
            backupCorruptFile(e)
            emptyList()
        }
        _history.value = parsed.sortedByDescending { it.ts }.take(MAX_ITEMS)
    }

    /** 坏档备份:target → target.corrupt-<时间戳>;备份失败也只记日志,不抛。 */
    private fun backupCorruptFile(cause: Exception, target: File = file) {
        val stamp = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US).format(Date())
        val backup = File(target.parentFile, "${target.name}.corrupt-$stamp")
        val copied = runCatching { target.copyTo(backup, overwrite = true).isFile }
            .getOrDefault(false)
        AppLog.w(
            TAG,
            "${target.name} 解析失败(${cause.javaClass.simpleName}: ${cause.message});" +
                (if (copied) "已备份到 ${backup.name}" else "备份失败(不阻塞使用)") +
                ",从空列表重建"
        )
    }

    /** 落盘;成功返回 true。异常路径打日志并清理 .tmp，不静默失败。调用方必须已持有 [mutex]。 */
    private fun writeLocked(list: List<HistoryItem>): Boolean {
        val tmp = File(file.parentFile, file.name + ".tmp")
        return try {
            file.parentFile?.let { parent -> if (!parent.exists()) parent.mkdirs() }
            tmp.writeText(json.encodeToString(listSerializer, list))
            // rename 本身就是原子替换,不需要先 delete:先删反而把「删除成功、
            // rename 失败」变成真丢数据,窗口更大。Windows 的 File.renameTo 不允许
            // 覆盖已有目标,仅在原子替换失败且目标存在时做兼容回退。
            if (tmp.renameTo(file)) {
                true
            } else if (file.exists() && file.delete() && tmp.renameTo(file)) {
                true
            } else {
                AppLog.e(TAG, "jobs.json 落盘失败: renameTo(${file.name}) 返回 false")
                runCatching { if (tmp.exists()) tmp.delete() }
                false
            }
        } catch (e: Exception) {
            AppLog.e(TAG, "jobs.json 落盘失败: ${e.javaClass.simpleName}: ${e.message}", e)
            runCatching { if (tmp.exists()) tmp.delete() }
            false
        }
    }

    companion object {
        private const val TAG = "JobStore"

        /** 历史上限(契约 §8.2)。 */
        const val MAX_ITEMS: Int = 200

        /** 待执行队列快照文件名(与 jobs.json 同目录)。 */
        const val PENDING_FILE_NAME: String = "pending_jobs.json"

        @Volatile
        private var instance: JobStore? = null

        /** 进程内唯一实例(应用 Context,不泄漏 Activity)。 */
        fun get(context: Context): JobStore =
            instance ?: synchronized(this) {
                instance ?: JobStore(context.applicationContext).also { instance = it }
            }
    }
}

/**
 * JobStore 首加载用的进程内共享 IO 作用域。
 * 只干一次小文件读,不随 JobStore 实例生命周期取消(实例可能被反复创建)。
 */
private object JobStoreIoScope {
    val scope: CoroutineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
}
