package com.proresforge.app.data

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.MediaStore
import com.proresforge.app.engine.AppLog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.withContext

/**
 * SAF 输出目录管理(契约 §8.2)。
 *
 * - 首次使用没有授权目录时,调用方用 [initialTreeUri] 作为 OpenDocumentTree 的初始位置;
 * - 用户在系统选择器授权后调 [persist] 取得持久化读权限(并落盘);
 * - [outputUriFor] 用 DocumentsContract.createDocument 真正建文件,重名自动追加 " (2)"。
 *
 * treeUri 与「最近格式/画质」等设置分开存放:这里的目录写 SharedPreferences("proresforge")
 * 的 output_tree_uri 键(SettingsStore 未占用该键,两者不冲突)。
 */
class OutputDir(context: Context) {

    private val appContext = context.applicationContext
    private val resolver get() = appContext.contentResolver

    private val prefs = appContext.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    private val _treeUri = MutableStateFlow(loadValidatedTreeUri())

    /** 已授权的输出目录;null = 还没选过或持久化授权已失效(用 [initialTreeUri] 提示用户)。 */
    val treeUri: StateFlow<Uri?> = _treeUri.asStateFlow()

    /** 启动时校验已持久化的 tree URI 是否仍具备读写授权；失效则立即清理并回落未选状态。 */
    private fun loadValidatedTreeUri(): Uri? {
        val raw = prefs.getString(KEY_TREE, null) ?: return null
        val uri = runCatching { Uri.parse(raw) }.getOrNull()
        if (uri == null || !hasPersistedReadWriteGrant(uri)) {
            prefs.edit().remove(KEY_TREE).apply()
            AppLog.w(TAG, "已保存的输出目录授权失效，已清除")
            return null
        }
        return uri
    }

    private fun hasPersistedReadWriteGrant(uri: Uri): Boolean = try {
        resolver.persistedUriPermissions.any { perm ->
            perm.uri == uri && perm.isReadPermission && perm.isWritePermission
        }
    } catch (e: Exception) {
        AppLog.w(TAG, "检查输出目录持久化授权失败: ${e.message}")
        false
    }

    /**
     * 本进程已建好的输出文件名(去重用)。目录真实内容靠 existingNames 查询,
     * 但同一批入队同一输入时「查询→createDocument」之间没有新变化,光靠查询会撞名,
     * 所以再记一份进程内集合(persist 换目录时清空)。
     */
    private val pendingNamesByTree = mutableMapOf<String, MutableSet<String>>()

    private fun pendingSetFor(tree: Uri): MutableSet<String> =
        pendingNamesByTree.getOrPut(tree.toString()) { mutableSetOf() }

    private fun pendingSnapshotFor(tree: Uri): Set<String> =
        synchronized(pendingNamesByTree) {
            pendingNamesByTree[tree.toString()]?.toSet().orEmpty()
        }

    /**
     * OpenDocumentTree 的初始目录。
     *
     * 只有「目录真实存在」时初始位置才有意义,否则选择器可能不响应,于是优先用
     * [MediaStore] 的 Movies/ProResForge(不存在则由用户自行导航);都没有时才退回
     * 硬编码的 externalstorage URI(Android 10 及共享卷场景)。
     */
    fun initialTreeUri(): Uri? =
        mediaStoreTreeUri() ?: Uri.parse(
            "content://com.android.externalstorage.documents/document/primary:Movies/ProResForge"
        )

    /**
     * MediaStore.Files / Video 里 Movies/ProResForge 对应的树 URI;表里没有该目录
     * (或查询抛异常)时返回 null。仅用于给选择器一个「已存在的落点」。
     */
    private fun mediaStoreTreeUri(): Uri? {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return null
        return try {
        val rel = "${Environment.DIRECTORY_MOVIES}/ProResForge"
        val projection = arrayOf(MediaStore.MediaColumns.RELATIVE_PATH)
        resolver.query(
            MediaStore.Video.Media.EXTERNAL_CONTENT_URI,
            projection,
            "${MediaStore.MediaColumns.RELATIVE_PATH} LIKE ?",
            arrayOf("$rel%"),
            null
        )?.use { c ->
            if (c.moveToFirst()) c.getString(0)?.trim('/')?.takeIf { it.isNotEmpty() } else null
        }?.let { rel ->
            // EXTERNAL_CONTENT_URI 就是主卷(external_primary):SAF 侧文档 id 即 "primary:<相对路径>"。
            // 目录真实存在(表里有行),选择器才能定位成功;SD 卡卷不落在 EXTERNAL_CONTENT_URI,不会误判。
            DocumentsContract.buildTreeDocumentUri(
                EXTERNAL_STORAGE_AUTHORITY,
                "primary:$rel",
            )
        }
    } catch (e: Exception) {
        AppLog.w(TAG, "initialTreeUri: MediaStore 查询被拒: ${e.message}")
        null
    }
    }

    /**
     * 拿持久化读写权限并存盘；切换目录时释放旧目录持久化授权，避免触发系统持久授权上限。
     * @return true = 授权持久化成功；false = 失败(未改动当前目录)。
     */
    suspend fun persist(uri: Uri): Boolean = withContext(Dispatchers.IO) {
        val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        try {
            resolver.takePersistableUriPermission(uri, flags)
        } catch (e: SecurityException) {
            AppLog.w(TAG, "持久化输出目录授权失败: ${e.message}")
            return@withContext false
        } catch (e: Exception) {
            AppLog.w(TAG, "持久化输出目录授权异常: ${e.message}")
            return@withContext false
        }
        val previous = _treeUri.value
        prefs.edit().putString(KEY_TREE, uri.toString()).apply()
        _treeUri.value = uri
        // 换了目录:仅清理新目录以外的历史占位不影响当前树；按 tree URI 隔离
        synchronized(pendingNamesByTree) { pendingNamesByTree.remove(uri.toString()) }
        // 不再立刻 releasePersistableUriPermission(previous)：排队任务和历史记录
        // 仍依赖旧目录的持久授权进行写入/打开/分享/失败清理。
        if (previous != null && previous != uri) {
            AppLog.i(TAG, "输出目录已切换，保留旧目录持久授权以维持排队任务与历史记录访问")
        }
        true
    }

    /**
     * 在已授权目录里建一个名为 [name] 的文件,返回它 + 「最终生效的名字」。
     * 重名时自动换 [name] 的基名 + " (2)" / " (3)" …(目录里已存在同名文件时)。
     * 没授权目录/建文档失败返回 null。
     *
     * 去重同时看两处:目录里真实存在的文件(existingNames 查询) + 本进程本次会话
     * 已建好的文件(pendingNames)。后者专门堵「同一批入队同一输入」的 TOCTOU:
     * resolveName 与 createDocument 之间 provider 侧不会有新变化,但连入队两次
     * 同一输入时两次查询都读到同一份 existingNames,拿到的名字会撞车。
     */
    suspend fun outputUriFor(name: String): OutputDoc? = withContext(Dispatchers.IO) {
        val tree = _treeUri.value ?: return@withContext null
        createInTree(tree, name, existing = null)
    }

    /**
     * 在已授权输出目录中成对创建共用同一去重基名的文件（如 `Look.cube` + `Look.recipe.json`）。
     * 若任一扩展名冲突，所有文件同步追加 ` (2)` / ` (3)` 以保持边车配对关系；
     * 任一文件创建失败或被取消时自动回删已创建的文档并返回 null。
     */
    suspend fun outputPairedDocsFor(
        baseStem: String,
        extensions: List<String>,
    ): List<OutputDoc>? = withContext(Dispatchers.IO) {
        val tree = _treeUri.value ?: return@withContext null
        createPairedInTree(tree, baseStem, extensions)
    }

    /** 在指定 SAF 目录树 [tree] 中成对创建边车文件（不修改默认转码输出目录）。 */
    suspend fun outputPairedDocsIn(
        tree: Uri,
        baseStem: String,
        extensions: List<String>,
    ): List<OutputDoc>? = withContext(Dispatchers.IO) {
        createPairedInTree(tree, baseStem, extensions)
    }

    /**
     * 批量创建(K-11):目录枚举(existingNames)只做一次,其余行为与逐个调
     * [outputUriFor] 完全一致。批内去重靠 pendingNames 在每次创建成功后累加。
     *
     * R10-11:**第一次创建失败就停**,后面的名字不再创建 —— 继续建只会在 SAF 里
     * 多留一排没人引用的 0 字节文件,而调用方的回删本来就只看它拿到的列表。
     * 返回列表仍与 [names] 等长:失败项及其后未创建的位置都是 null。
     *
     * 调用方义务(回滚):回删**返回列表里每一个非 null 文档**([deleteCreated]),
     * 不是只回删失败点之前的前缀 —— 失败即停之后两者恰好等价,但按列表回删才是
     * 与「已创建」这一事实直接对应的不变量。
     */
    suspend fun outputDocsFor(names: List<String>): List<OutputDoc?> = withContext(Dispatchers.IO) {
        val tree = _treeUri.value ?: return@withContext List(names.size) { null }
        val existing = existingNames(tree)
        val out = ArrayList<OutputDoc?>(names.size)
        try {
            for (name in names) {
                currentCoroutineContext().ensureActive()
                val doc = createInTree(tree, name, existing)
                out += doc
                if (doc == null) break // R10-11:第一次失败即停,后续名字不创建
            }
        } catch (ce: CancellationException) {
            val partial = out.filterNotNull()
            if (partial.isNotEmpty()) {
                withContext(NonCancellable) { deleteCreated(partial) }
            }
            throw ce
        }
        while (out.size < names.size) out += null // 与 names 等长,未创建的位置填 null
        out
    }

    /**
     * 回删本类创建的文档(入队失败/取消回滚,L-新B),并把名字从 pendingNames 撤掉,
     * 不给后续批次留下「幽灵占用」。固定跑在 NonCancellable 中防止取消中途中断清理。
     */
    suspend fun deleteCreated(docs: List<OutputDoc>): Unit = withContext(NonCancellable + Dispatchers.IO) {
        for (doc in docs) {
            try {
                // createDocument 返回的就是 document URI,可直接 deleteDocument
                DocumentsContract.deleteDocument(resolver, doc.uri)
            } catch (e: Exception) {
                AppLog.w(TAG, "回删输出文档失败: ${AppLog.redactName(doc.name)} err=${e.message}")
            }
            synchronized(pendingNamesByTree) {
                pendingNamesByTree.values.forEach { it.remove(doc.name) }
            }
        }
    }

    /** 单个创建;[existing] 非空时复用调用方已取好的目录快照(K-11,不重复枚举)。 */
    private fun createInTree(tree: Uri, name: String, existing: Set<String>?): OutputDoc? {
        val finalName = resolveName(tree, name, existing)
        val created = try {
            // createDocument 的 parent 必须是 document URI:直接传裸 tree URI
            // (…/tree/primary%3AMovies)在新版 Android 会被 provider 的 enforceTree
            // 以 Invalid URI 拒绝,这里先换成树根的 document URI。
            val rootDoc = DocumentsContract.buildDocumentUriUsingTree(
                tree,
                DocumentsContract.getTreeDocumentId(tree),
            )
            DocumentsContract.createDocument(resolver, rootDoc, mimeFor(finalName), finalName)
        } catch (e: Exception) {
            AppLog.w(
                TAG,
                "createDocument 失败: tree=${AppLog.redactUri(tree)} name=${AppLog.redactName(finalName)} err=${e.message}"
            )
            null
        } ?: return null
        // 记下本进程已占用的名字,挡住下一轮同名去重(见 KDoc 的 TOCTOU 说明)
        synchronized(pendingNamesByTree) { pendingSetFor(tree) += finalName }
        // 兜底:个别 provider 会自己改输出名(去重/非法字符),以实际建成的为准,
        // 否则 UI 上显示的文件名与磁盘上的对不上。
        val actual = displayName(created)
        if (actual != null && actual != finalName) {
            AppLog.w(
                TAG,
                "provider 改了输出名: 期望=${AppLog.redactName(finalName)} 实际=${AppLog.redactName(actual)}"
            )
            synchronized(pendingNamesByTree) {
                val set = pendingSetFor(tree)
                set -= finalName
                set += actual
            }
        }
        return OutputDoc(uri = created, name = actual ?: finalName)
    }

    /** 查一个文档的显示名;查询失败返回 null。 */
    private fun displayName(uri: Uri): String? = try {
        resolver.query(
            uri,
            arrayOf(DocumentsContract.Document.COLUMN_DISPLAY_NAME),
            null, null, null
        )?.use { c -> if (c.moveToFirst()) c.getString(0) else null }
    } catch (e: Exception) {
        null
    }

    /** createDocument 的结果(uri + provider 侧最终采用的名字)。 */
    data class OutputDoc(val uri: Uri, val name: String)

    /**
     * 输出文件名:基名 + _PF_<格式标签> + 扩展名。
     * 例:fileName("MVI_0001", OutFormat.H265) → "MVI_0001_PF_h265.mp4"
     *
     * 截断按「字符」做且不切代理对:直接 take(n) 可能把 emoji(代理对)切成两半,
     * 得到一个非法 UTF-16 的文件名(部分 provider 建文件时直接失败或变成 '?')。
     */
    fun fileName(baseNameNoExt: String, format: OutFormat): String {
        val tag = when (format) {
            OutFormat.H264 -> "h264"
            OutFormat.H265 -> "h265"
            OutFormat.VP9 -> "vp9"
            OutFormat.PRORES -> "prores"
        }
        val base = baseNameNoExt.trim().trimEnd('.')
            .replace(ILLEGAL, "_")
            .truncateSafe(MAX_BASE_CHARS)
            .trimEnd()
            .ifEmpty { "output" }
        return base + "_PF_" + tag + "." + format.ext
    }

    /** 截断到 [n] 个字符,且不会把代理对切散。 */
    private fun String.truncateSafe(n: Int): String {
        if (length <= n) return this
        var end = n
        // 第 n - 1 个字符是高代理 → 说明第 n 个是它的低代理,砍到 n - 1
        if (end > 0 && Character.isHighSurrogate(this[end - 1])) end--
        if (end <= 0) return ""
        return substring(0, end)
    }

    // ------------------------------------------------------------------ 内部实现

    /** 目录下已存在的文件显示名集合(用于去重);查询失败按空集合处理。 */
    private fun existingNames(tree: Uri): Set<String> {
        val docId = try {
            DocumentsContract.getTreeDocumentId(tree)
        } catch (e: Exception) {
            return emptySet()
        }
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId)
        return try {
            resolver.query(
                children,
                arrayOf(DocumentsContract.Document.COLUMN_DISPLAY_NAME),
                null, null, null
            )?.use { c ->
                val out = LinkedHashSet<String>()
                while (c.moveToNext()) out.add(c.getString(0) ?: "")
                out
            } ?: emptySet()
        } catch (e: Exception) {
            // K-11 注:吞掉异常按空集合继续(去重退化,不阻断建文件),但要留痕,
            // 否则「输出名怎么带上了 (2)」这类问题无迹可寻。
            AppLog.w(TAG, "existingNames 查询失败,按空集合去重: ${e.message}")
            emptySet()
        }
    }

    /**
     * 重名追加 " (2)" / " (3)" …;极端情况(99 个全占)退化成带时间戳的名字。
     * [existingSnapshot] 传调用方已取好的目录枚举结果(批量创建 K-11 传一份共用,
     * 避免每个文件都全量枚举一次输出目录);传 null 则现场查一次。
     */
    private fun resolveName(tree: Uri, name: String, existingSnapshot: Set<String>?): String {
        val existing = existingSnapshot ?: existingNames(tree)
        // 已存在的 + 本进程已建的,都算「被占用」
        val pending = pendingSnapshotFor(tree)
        val taken = if (pending.isEmpty()) existing else existing + pending
        if (name !in taken) return name
        val dot = name.lastIndexOf('.')
        val base = if (dot > 0) name.substring(0, dot) else name
        val ext = if (dot > 0) name.substring(dot) else ""
        for (i in 2..99) {
            val candidate = "$base ($i)$ext"
            if (candidate !in taken) return candidate
        }
        return base + " (" + (System.currentTimeMillis() % 100000L) + ")" + ext
    }

    private suspend fun createPairedInTree(
        tree: Uri,
        baseStem: String,
        extensions: List<String>,
    ): List<OutputDoc>? {
        if (extensions.isEmpty()) return emptyList()
        val cleanStem = sanitizeBaseStem(baseStem)
        val existing = existingNames(tree)
        val pending = pendingSnapshotFor(tree)
        val taken = if (pending.isEmpty()) existing else existing + pending
        val finalStem = resolvePairedStem(cleanStem, extensions, taken)
        val rootDoc = try {
            DocumentsContract.buildDocumentUriUsingTree(
                tree,
                DocumentsContract.getTreeDocumentId(tree),
            )
        } catch (e: Exception) {
            AppLog.w(TAG, "createPairedInTree: 构建树根 URI 失败 err=${e.message}")
            return null
        }
        val createdDocs = ArrayList<OutputDoc>(extensions.size)
        try {
            for (ext in extensions) {
                currentCoroutineContext().ensureActive()
                val fileName = "$finalStem.$ext"
                val uri = try {
                    DocumentsContract.createDocument(resolver, rootDoc, mimeFor(fileName), fileName)
                } catch (e: Exception) {
                    AppLog.w(
                        TAG,
                        "createPairedInTree 失败: name=${AppLog.redactName(fileName)} err=${e.message}",
                    )
                    null
                }
                if (uri == null) {
                    if (createdDocs.isNotEmpty()) {
                        withContext(NonCancellable) { deleteCreated(createdDocs) }
                    }
                    return null
                }
                val actual = displayName(uri) ?: fileName
                if (actual != fileName) {
                    AppLog.w(
                        TAG,
                        "createPairedInTree: provider 改名 ($fileName -> $actual)，回滚避免配对基名失配",
                    )
                    withContext(NonCancellable) { deleteCreated(createdDocs + OutputDoc(uri = uri, name = actual)) }
                    return null
                }
                synchronized(pendingNamesByTree) { pendingSetFor(tree) += actual }
                createdDocs += OutputDoc(uri = uri, name = actual)
            }
        } catch (ce: CancellationException) {
            if (createdDocs.isNotEmpty()) {
                withContext(NonCancellable) { deleteCreated(createdDocs) }
            }
            throw ce
        }
        return createdDocs
    }

    private fun mimeFor(name: String): String =
        when (name.substringAfterLast('.', "").lowercase()) {
            "mp4" -> "video/mp4"
            "mov" -> "video/quicktime"
            "webm" -> "video/webm"
            "mkv" -> "video/x-matroska"
            "json" -> "application/json"
            "cube" -> "application/octet-stream"
            else -> "application/octet-stream"
        }

    companion object {
        private const val PREFS = "proresforge"
        private const val KEY_TREE = "output_tree_uri"
        private const val TAG = "OutputDir"

        /**
         * 外部存储 SAF provider 的 authority。DocumentsContract 没把它暴露成公开常量
         * (android-35 的 android.jar 里没有),只能写字面量;它自 API 24 起稳定未变。
         */
        private const val EXTERNAL_STORAGE_AUTHORITY = "com.android.externalstorage.documents"

        /** 文件名里不允许出现的字符(FAT/SAF 通用)。 */
        private val ILLEGAL = Regex("[\\\\/:*?\"<>|]")

        /**
         * 输出文件基名上限。留足 "_PF_h265.mp4" 后缀与 EXT4/FAT 255 字节上限
         * (120 个 CJK 字符 = 360 字节,建文件会 ENAMETOOLONG)。
         */
        private const val MAX_BASE_CHARS = 60

        /** 清洗边车/导出文件基名（移除 FAT/SAF 非法字符、尾部点与代理对安全截断）。 */
        internal fun sanitizeBaseStem(raw: String, fallback: String = "ProResForge_Look"): String {
            val s = raw.trim().trimEnd('.')
                .replace(ILLEGAL, "_")
                .replace(Regex("\\s+"), "_")
                .trim('_')
            if (s.isEmpty()) return fallback
            val end = if (s.length <= MAX_BASE_CHARS) s.length else {
                var e = MAX_BASE_CHARS
                if (e > 0 && Character.isHighSurrogate(s[e - 1])) e--
                e
            }
            return if (end <= 0) fallback else s.substring(0, end).trimEnd('.', ' ').ifEmpty { fallback }
        }

        /**
         * 为成对文件解析共用去重基名：只要任意 `stem.<ext>` 已被占用，
         * 所有扩展名统一升到下一个 `stem (i)`，确保 `.cube` 与 `.recipe.json` 名称严格对应。
         */
        internal fun resolvePairedStem(
            cleanStem: String,
            extensions: List<String>,
            taken: Set<String>,
        ): String {
            if (extensions.none { "$cleanStem.$it" in taken }) return cleanStem
            for (i in 2..99) {
                val candidate = "$cleanStem ($i)"
                if (extensions.none { "$candidate.$it" in taken }) return candidate
            }
            return "$cleanStem (${System.currentTimeMillis() % 100000L})"
        }
    }
}
