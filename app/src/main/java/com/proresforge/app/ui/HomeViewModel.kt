// HomeViewModel.kt — 转码工作台状态持有者(activity scope):
// 文件多选/切换检视与探测、快捷预设配方、历史参数复用、LUT 暂存/强度/实时预览、
// 输出目录管理、生成 JobSpec 并入队 TranscodeService;每次调整即时落盘 SettingsStore。
// 依赖契约 §8.2 的 data/engine API(签名逐字匹配,未改名)。
package com.proresforge.app.ui

import android.content.Intent
import android.app.Application
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.proresforge.app.R
import com.proresforge.app.data.AudioMode
import com.proresforge.app.data.DngColorMode
import com.proresforge.app.data.DngMap
import com.proresforge.app.data.DngQuality
import com.proresforge.app.data.EditRecipe
import com.proresforge.app.data.FormatCatalog
import com.proresforge.app.data.FpsMode
import com.proresforge.app.data.HistoryItem
import com.proresforge.app.data.JobSpec
import com.proresforge.app.data.JobState
import com.proresforge.app.data.LutManager
import com.proresforge.app.data.MediaFacts
import com.proresforge.app.data.MediaProbe
import com.proresforge.app.data.OutFormat
import com.proresforge.app.data.OutputDir
import com.proresforge.app.data.QualityTier
import com.proresforge.app.data.ScaleMode
import com.proresforge.app.data.SettingsStore
import com.proresforge.app.data.StagedLut
import com.proresforge.app.engine.AppLog
import com.proresforge.app.engine.JobBus
import com.proresforge.app.engine.TranscodeService
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/** 首页一键快捷配方。 */
enum class TranscodePreset {
    DNG_APPLE_LOG,
    ARCHIVE,
    SOCIAL,
    MASTER,
    PROXY,
}

class HomeViewModel internal constructor(
    app: Application,
    private val mediaProbe: MediaProbe,
    private val lutManager: LutManager,
    private val outputDir: OutputDir,
    private val settings: SettingsStore,
) : AndroidViewModel(app) {

    /** 供 AndroidViewModelFactory / Compose viewModel() 反射调用的默认构造。 */
    constructor(app: Application) : this(
        app = app,
        mediaProbe = MediaProbe(app),
        lutManager = LutManager(app),
        outputDir = OutputDir(app),
        settings = SettingsStore(app),
    )

    /** 已选中的一个输入文件;facts 为 null 且 probed=false 表示还在探测,probed=true 表示探测已结束(含失败)。 */
    data class PickedFile(
        val uri: Uri,
        val name: String,
        val size: Long,
        val facts: MediaFacts?,
        val probed: Boolean = false,
    )

    /** 转码页完整 UI 状态。 */
    data class HomeUiState(
        val files: List<PickedFile> = emptyList(),
        /** 当前正在监视器与规格条里检视的文件 URI(null 时回落首项)。 */
        val inspectedUri: Uri? = null,
        val format: OutFormat = OutFormat.H264,
        val tier: QualityTier = QualityTier.HIGH,
        val scale: ScaleMode = ScaleMode.ORIG,
        val fps: FpsMode = FpsMode.ORIG,
        val audio: AudioMode = AudioMode.COPY,
        val tenBit: Boolean = false,
        val faststart: Boolean = true,
        val lut: StagedLut? = null,
        val lutIntensity: Float = 1f,
        /** DNG 序列 zip:解raw 档位(契约 §10.6)。 */
        val dngQuality: DngQuality = DngQuality.BALANCED,
        /** DNG 序列 zip:白平衡策略(契约 §10.6)。 */
        val dngColor: DngColorMode = DngColorMode.CAMERA,
        val dngMap: DngMap = DngMap.NONE,
        /** MotionCam `.mcraw` 镜头暗角/偏色校正开关(默认开启)。 */
        val mcrawLensShading: Boolean = true,
        val outputDirName: String? = null,
        /** 按操作类型拆分的忙碌状态，避免探测/LUT 加载/入队并发完成时互清 busy。 */
        val isProbing: Boolean = false,
        val isStagingLut: Boolean = false,
        val isEnqueueing: Boolean = false,
        val message: String? = null,
        val messageSeq: Long = 0L,
        /** U-11:本条 [message] 是否来自「入队成功」(Snackbar 带「查看任务」动作)。 */
        val queuedHint: Boolean = false,
        /** Studio 剪辑与调色：按素材 URI 保存的单片段编辑配方（恒等条目不入 map）。 */
        val editRecipes: Map<Uri, EditRecipe> = emptyMap(),
    ) {
        /** 任一异步关键操作进行中时为 true（兼容既有 UI 绑定）。 */
        val busy: Boolean
            get() = isProbing || isStagingLut || isEnqueueing

        /** 当前在预览监视器与媒体信息条中展示的文件。 */
        val inspectedFile: PickedFile?
            get() = files.firstOrNull { it.uri == inspectedUri } ?: files.firstOrNull()

        /** 查询指定素材的剪辑与调色配方（未编辑返回恒等配方）。 */
        fun recipeFor(uri: Uri?): EditRecipe = uri?.let { editRecipes[it] } ?: EditRecipe()

        /** 当前批次中有非恒等剪辑/调色的片段数。 */
        val editedClipCount: Int
            get() = files.count { !(editRecipes[it.uri]?.isIdentity ?: true) }

        /** 批次中是否包含已识别的 DNG zip。 */
        val hasDngZip: Boolean
            get() = files.any { it.facts?.isDngZip == true }

        /** 「开始转码」是否可点:全部探完、均有效、且已授权输出目录。 */
        val canStart: Boolean
            get() = files.isNotEmpty() &&
                files.all { it.probed && it.facts != null } &&
                outputDirName != null
    }

    private val context: Application = getApplication()

    private val _state = MutableStateFlow(
        HomeUiState(
            files = emptyList(),
            inspectedUri = null,
            format = settings.format,
            tier = settings.tier,
            scale = settings.scale,
            fps = settings.fps,
            audio = resolveAudioForFormat(settings.format, settings.audio),
            tenBit = settings.tenBit && FormatCatalog.spec(settings.format).supports10Bit,
            faststart = settings.faststart,
            lut = null,
            lutIntensity = settings.lutIntensity.coerceIn(0f, 1f),
            dngQuality = settings.dngQuality,
            dngColor = settings.dngColor,
            dngMap = settings.dngMap,
            mcrawLensShading = settings.mcrawLensShading,
            outputDirName = outputDir.treeUri.value?.let(::treeDisplayName),
            message = null,
        ),
    )

    val state: StateFlow<HomeUiState> = _state.asStateFlow()

    private val messageCounter = AtomicLong(0L)
    private val lutGeneration = AtomicLong(0L)
    private var lutJob: kotlinx.coroutines.Job? = null
    private fun isCurrentLut(gen: Long): Boolean = lutGeneration.get() == gen

    private fun activeJobLutPaths(): Set<String> =
        JobBus.jobs.value.values
            .filter { it.state == JobState.QUEUED || it.state == JobState.RUNNING }
            .mapNotNull { it.spec.lutPath }
            .toSet()

    /** 返回所有受保护的本地 LUT 路径（活跃/排队任务 + 当前活跃 LUT + 用户调色预设引用）。 */
    private fun protectedLutPaths(): Set<String> = buildSet {
        addAll(activeJobLutPaths())
        _state.value.lut?.path?.let(::add)
        addAll(com.proresforge.app.data.GradePresetStore.readReferencedLutPaths(context))
    }

    /** 清理未被任务/当前会话/用户预设引用的孤儿 LUT 文件。 */
    fun pruneUnusedLuts() {
        viewModelScope.launch(Dispatchers.IO) {
            lutManager.pruneUnused(protectedLutPaths())
        }
    }

    /**
     * 从用户预设恢复关联的基础 LUT 与强度；若预设引用了 LUT 但本地文件已缺失，
     * 返回 [com.proresforge.app.data.PresetLutStatus.MISSING] 且不清除当前活跃 LUT。
     */
    fun restoreLutForPreset(
        lutPath: String?,
        lutName: String?,
        intensity: Float,
        onResult: (com.proresforge.app.data.PresetLutStatus) -> Unit,
    ) {
        val hasRef = !lutName.isNullOrBlank() || !lutPath.isNullOrBlank()
        if (!hasRef) {
            onResult(com.proresforge.app.data.PresetLutStatus.NONE)
            return
        }
        val gen = lutGeneration.incrementAndGet()
        lutJob?.cancel()
        lutJob = viewModelScope.launch(Dispatchers.IO) {
            val staged = if (!lutPath.isNullOrBlank()) {
                runCatching { lutManager.restoreStaged(lutPath) }.getOrNull()
            } else {
                null
            }
            if (!isCurrentLut(gen)) return@launch
            if (staged != null) {
                val clamped = intensity.coerceIn(0f, 1f)
                settings.lastLutPath = staged.path
                settings.lastLutName = staged.title ?: lutName
                settings.lastLutUri = null
                settings.lutIntensity = clamped
                _state.update {
                    if (isCurrentLut(gen)) it.copy(lut = staged, lutIntensity = clamped, isStagingLut = false) else it
                }
                withContext(Dispatchers.Main) { onResult(com.proresforge.app.data.PresetLutStatus.AVAILABLE) }
            } else {
                withContext(Dispatchers.Main) { onResult(com.proresforge.app.data.PresetLutStatus.MISSING) }
            }
        }
    }

    private fun postMessage(text: String, queued: Boolean = false) {
        _state.update {
            it.copy(
                message = text,
                messageSeq = messageCounter.incrementAndGet(),
                queuedHint = queued,
            )
        }
    }

    init {
        viewModelScope.launch {
            outputDir.treeUri.collect { uri ->
                val name = uri?.let(::treeDisplayName)
                _state.update { current ->
                    if (current.outputDirName == name) current
                    else current.copy(outputDirName = name)
                }
            }
        }
        val savedPath = settings.lastLutPath
        val savedUri = settings.lastLutUri
        if (!savedPath.isNullOrBlank() || !savedUri.isNullOrBlank()) {
            val gen = lutGeneration.incrementAndGet()
            lutJob = viewModelScope.launch(Dispatchers.IO) {
                val staged = try {
                    lutManager.restoreStaged(savedPath)
                        ?: savedUri?.let { lutManager.stage(Uri.parse(it), protectedLutPaths()) }
                } catch (ce: kotlinx.coroutines.CancellationException) {
                    throw ce
                } catch (_: Throwable) {
                    null
                }
                if (!isCurrentLut(gen)) return@launch
                if (staged != null) {
                    _state.update { if (isCurrentLut(gen)) it.copy(lut = staged) else it }
                } else if (isCurrentLut(gen)) {
                    // 仅当持久化记录仍是本次尝试恢复的目标时才清空，绝不误擦用户刚选的新 LUT
                    if (settings.lastLutPath == savedPath && settings.lastLutUri == savedUri) {
                        settings.lastLutPath = null
                        settings.lastLutUri = null
                        settings.lastLutName = null
                    }
                }
            }
        }
    }

    // ---------- 文件选择与检视 ----------

    private val probeGeneration = AtomicLong(0L)
    private var probeJob: kotlinx.coroutines.Job? = null
    private fun isCurrentProbe(gen: Long): Boolean = probeGeneration.get() == gen

    fun selectInspectedFile(uri: Uri) {
        _state.update { st ->
            if (st.files.any { it.uri == uri }) st.copy(inspectedUri = uri) else st
        }
    }

    fun onFilesPicked(uris: List<Uri>) {
        val uniqueUris = uris.distinct()
        if (uniqueUris.isEmpty()) return
        val generation = probeGeneration.incrementAndGet()
        probeJob?.cancel()
        viewModelScope.launch(Dispatchers.IO) {
            try {
                // P2 队列恢复:持久化输入 URI 的读权限,进程被杀后恢复 pending_jobs.json
                // 里的任务仍可重新打开输入(部分 provider 不支持持久化授权,忽略失败)。
                uniqueUris.forEach { uri ->
                    runCatching {
                        context.contentResolver.takePersistableUriPermission(
                            uri, Intent.FLAG_GRANT_READ_URI_PERMISSION
                        )
                    }
                }
                _state.update {
                    if (isCurrentProbe(generation)) it.copy(isProbing = true) else it
                }
                val picked = uniqueUris.map { uri ->
                    val (name, size) = queryNameSize(uri)
                    PickedFile(uri = uri, name = name, size = size, facts = null, probed = false)
                }
                if (!isCurrentProbe(generation)) return@launch
                var applied = false
                var fpsReset = false
                _state.update {
                    applied = false
                    fpsReset = false
                    if (!isCurrentProbe(generation)) return@update it
                    applied = true
                    fpsReset = shouldResetFpsForSelection(it.files, picked, it.fps)
                    val pickedSet = picked.map { f -> f.uri }.toSet()
                    it.copy(
                        files = picked,
                        inspectedUri = picked.firstOrNull()?.uri,
                        fps = if (fpsReset) FpsMode.ORIG else it.fps,
                        editRecipes = it.editRecipes.filterKeys { k -> k in pickedSet },
                    )
                }
                if (!applied || !isCurrentProbe(generation)) return@launch
                if (fpsReset) settings.fps = FpsMode.ORIG
                postMessage(context.getString(R.string.msg_files_picked, picked.size))
                for (file in picked) {
                    if (!isCurrentProbe(generation)) return@launch
                    val ext = file.name.substringAfterLast('.', "").lowercase()
                    val facts = if (ext in PROBEABLE_EXTENSIONS) {
                        try {
                            mediaProbe.probe(file.uri)
                        } catch (t: Throwable) {
                            if (t is CancellationException) throw t
                            AppLog.e(TAG, "探测异常: ${AppLog.redactName(file.name)}", t)
                            null
                        }
                    } else {
                        AppLog.i(TAG, "跳过探测(不支持的封装): ${AppLog.redactName(file.name)}")
                        null
                    }
                    if (facts == null) {
                        AppLog.w(TAG, "探测失败: ${AppLog.redactName(file.name)}")
                    }
                    if (!isCurrentProbe(generation)) return@launch
                    _state.update { st ->
                        if (!isCurrentProbe(generation)) return@update st
                        val target = st.files.firstOrNull { it.uri == file.uri }
                            ?: return@update st
                        st.copy(
                            files = st.files.map {
                                if (it.uri == target.uri) it.copy(facts = facts, probed = true) else it
                            },
                        )
                    }
                }
            } finally {
                if (isCurrentProbe(generation)) {
                    _state.update {
                        if (isCurrentProbe(generation)) it.copy(isProbing = false) else it
                    }
                }
            }
        }.also { probeJob = it }
    }

    /** 一键移除批次中全部探测失败的文件,方便直接继续转码。 */
    fun removeUnparseableFiles() {
        var fpsReset = false
        _state.update { st ->
            val remaining = st.files.filterNot { it.probed && it.facts == null }
            fpsReset = shouldResetFpsForSelection(st.files, remaining, st.fps)
            val nextInspected = if (remaining.any { it.uri == st.inspectedUri }) {
                st.inspectedUri
            } else {
                remaining.firstOrNull()?.uri
            }
            val remainingSet = remaining.map { it.uri }.toSet()
            st.copy(
                files = remaining,
                inspectedUri = nextInspected,
                fps = if (fpsReset) FpsMode.ORIG else st.fps,
                editRecipes = st.editRecipes.filterKeys { k -> k in remainingSet },
            )
        }
        if (fpsReset) settings.fps = FpsMode.ORIG
    }

    // ---------- 快捷配方与历史复用 ----------

    fun applyPreset(preset: TranscodePreset) {
        // 使用 _state.update 基于最新状态派生，避免覆盖并发文件探测/LUT 更新
        var persisted: HomeUiState? = null
        _state.update { current ->
            val hasFpslessZip = current.files.any {
                it.facts?.let { f -> f.isDngZip && !f.isMcraw } == true
            }
            val next = when (preset) {
                TranscodePreset.ARCHIVE -> current.copy(
                    format = OutFormat.H265,
                    tier = QualityTier.HIGH,
                    tenBit = true,
                    scale = ScaleMode.ORIG,
                    fps = if (hasFpslessZip) FpsMode.F25 else FpsMode.ORIG,
                    audio = AudioMode.COPY,
                )

                TranscodePreset.SOCIAL -> current.copy(
                    format = OutFormat.H264,
                    tier = QualityTier.MEDIUM,
                    tenBit = false,
                    scale = ScaleMode.P1080,
                    fps = if (hasFpslessZip) FpsMode.F30 else FpsMode.ORIG,
                    audio = AudioMode.AAC,
                )

                TranscodePreset.MASTER -> current.copy(
                    format = OutFormat.PRORES,
                    tier = QualityTier.HIGH,
                    tenBit = false,
                    scale = ScaleMode.ORIG,
                    fps = if (hasFpslessZip) FpsMode.F25 else FpsMode.ORIG,
                    audio = AudioMode.COPY,
                )

                TranscodePreset.PROXY -> current.copy(
                    format = OutFormat.VP9,
                    tier = QualityTier.LOW,
                    tenBit = false,
                    scale = ScaleMode.P720,
                    fps = FpsMode.F30,
                    audio = AudioMode.DROP,
                )

                TranscodePreset.DNG_APPLE_LOG -> current.copy(
                    format = OutFormat.PRORES,
                    tier = QualityTier.HIGH,
                    tenBit = false,
                    scale = ScaleMode.ORIG,
                    fps = if (hasFpslessZip) FpsMode.F25 else FpsMode.ORIG,
                    audio = AudioMode.COPY,
                    dngQuality = DngQuality.BALANCED,
                    dngColor = DngColorMode.CAMERA,
                    dngMap = DngMap.APPLE_LOG,
                )
            }
            persisted = next
            next
        }
        persisted?.let(::persistSettings)
    }

    /** 从历史记录一键复用输出配方(格式/画质/10bit/缩放/帧率/音频/DNG 参数/LUT 强度)。 */
    fun applyHistoryRecipe(item: HistoryItem) {
        val supports10Bit = FormatCatalog.spec(item.format).supports10Bit
        val matchedFps = FpsMode.entries.firstOrNull { it.fps == item.fps } ?: FpsMode.ORIG
        var clearLutNow = false
        var needsLutRepick = false
        var persisted: HomeUiState? = null
        _state.update { current ->
            val hasFpslessZip = current.files.any {
                it.facts?.let { f -> f.isDngZip && !f.isMcraw } == true
            }
            val resolvedFps = when {
                hasFpslessZip && matchedFps == FpsMode.ORIG -> FpsMode.F25
                !hasFpslessZip && matchedFps !in FpsMode.standard -> FpsMode.ORIG
                else -> matchedFps
            }
            needsLutRepick = !item.lutName.isNullOrEmpty() && current.lut?.title != item.lutName
            val nextLut = if (item.lutName.isNullOrEmpty()) null else current.lut
            clearLutNow = nextLut == null && item.lutName.isNullOrEmpty()
            val inspected = current.inspectedFile?.uri
            val nextRecipes = if (inspected != null) {
                if (item.editRecipe.isIdentity) {
                    current.editRecipes - inspected
                } else {
                    current.editRecipes + (inspected to item.editRecipe)
                }
            } else {
                current.editRecipes
            }
            val next = current.copy(
                format = item.format,
                tier = item.tier,
                tenBit = item.tenBit && supports10Bit,
                scale = item.scale,
                fps = resolvedFps,
                audio = resolveAudioForFormat(item.format, item.audio),
                dngQuality = item.dngQuality,
                dngColor = item.dngColor,
                dngMap = item.dngMap,
                lut = nextLut,
                isStagingLut = if (clearLutNow) false else current.isStagingLut,
                lutIntensity = item.lutIntensity.coerceIn(0f, 1f),
                editRecipes = nextRecipes,
            )
            persisted = next
            next
        }
        if (clearLutNow) {
            lutGeneration.incrementAndGet()
            lutJob?.cancel()
            settings.lastLutPath = null
            settings.lastLutUri = null
            settings.lastLutName = null
            viewModelScope.launch(Dispatchers.IO) {
                lutManager.pruneUnused(protectedLutPaths())
            }
        }
        persisted?.let(::persistSettings)
        if (needsLutRepick) {
            postMessage(context.getString(R.string.msg_recipe_reused_lut_hint, item.lutName.orEmpty()))
        } else {
            postMessage(context.getString(R.string.msg_recipe_reused, item.inputName))
        }
    }

    private fun persistSettings(s: HomeUiState) {
        settings.format = s.format
        settings.tier = s.tier
        settings.scale = s.scale
        settings.fps = s.fps
        settings.audio = s.audio
        settings.tenBit = s.tenBit
        settings.faststart = s.faststart
        settings.lutIntensity = s.lutIntensity
        settings.dngQuality = s.dngQuality
        settings.dngColor = s.dngColor
        settings.dngMap = s.dngMap
    }

    // ---------- 输出参数 ----------

    fun setFormat(f: OutFormat) {
        val supports10Bit = FormatCatalog.spec(f).supports10Bit
        val tenBit = _state.value.tenBit && supports10Bit
        val audio = resolveAudioForFormat(f, _state.value.audio)
        _state.update { it.copy(format = f, tenBit = tenBit, audio = audio) }
        settings.format = f
        settings.tenBit = tenBit
        settings.audio = audio
    }

    fun setTier(t: QualityTier) {
        _state.update { it.copy(tier = t) }
        settings.tier = t
    }

    fun setScale(s: ScaleMode) {
        _state.update { it.copy(scale = s) }
        settings.scale = s
    }

    fun setFps(f: FpsMode) {
        _state.update { it.copy(fps = f) }
        settings.fps = f
    }

    fun setAudio(a: AudioMode) {
        val resolved = resolveAudioForFormat(_state.value.format, a)
        _state.update { it.copy(audio = resolved) }
        settings.audio = resolved
    }

    fun setTenBit(v: Boolean) {
        _state.update { it.copy(tenBit = v) }
        settings.tenBit = v
    }

    fun setFaststart(v: Boolean) {
        _state.update { it.copy(faststart = v) }
        settings.faststart = v
    }

    fun setMcrawLensShading(v: Boolean) {
        _state.update { it.copy(mcrawLensShading = v) }
        settings.mcrawLensShading = v
    }

    // ---------- LUT ----------

    fun onLutPicked(uri: Uri) {
        val gen = lutGeneration.incrementAndGet()
        lutJob?.cancel()
        lutJob = viewModelScope.launch(Dispatchers.IO) {
            try {
                _state.update { if (isCurrentLut(gen)) it.copy(isStagingLut = true) else it }
                // LUT 拷贝到 filesDir/luts 持久目录，无需为每次选择申请 SAF 持久 URI 授权（防触及系统上限）
                val staged = runCatching { lutManager.stage(uri, protectedLutPaths()) }.getOrNull()
                if (!isCurrentLut(gen)) return@launch
                if (staged != null) {
                    AppLog.i(TAG, "LUT 暂存: ${AppLog.redactName(staged.title)} size=${staged.size}")
                    _state.update { if (isCurrentLut(gen)) it.copy(lut = staged) else it }
                    postMessage(context.getString(R.string.msg_lut_loaded, staged.title ?: ""))
                } else {
                    AppLog.w(TAG, "LUT 解析失败")
                    postMessage(context.getString(R.string.msg_lut_invalid))
                }
            } finally {
                if (isCurrentLut(gen)) {
                    _state.update { if (isCurrentLut(gen)) it.copy(isStagingLut = false) else it }
                }
            }
        }
    }

    fun clearLut() {
        lutGeneration.incrementAndGet()
        lutJob?.cancel()
        _state.update { it.copy(lut = null, isStagingLut = false) }
        settings.lastLutPath = null
        settings.lastLutUri = null
        settings.lastLutName = null
        viewModelScope.launch(Dispatchers.IO) {
            lutManager.pruneUnused(protectedLutPaths())
        }
    }

    fun setLutIntensity(v: Float) {
        val clamped = v.coerceIn(0f, 1f)
        _state.update { it.copy(lutIntensity = clamped) }
        settings.lutIntensity = clamped
    }

    fun setDngQuality(q: DngQuality) {
        _state.update { it.copy(dngQuality = q) }
        settings.dngQuality = q
    }

    fun setDngColor(c: DngColorMode) {
        _state.update { it.copy(dngColor = c) }
        settings.dngColor = c
    }

    fun setDngMap(m: DngMap) {
        _state.update { it.copy(dngMap = m) }
        settings.dngMap = m
    }

    // ---------- Studio 单片段编辑配方 ----------

    fun updateEditRecipe(uri: Uri, recipe: EditRecipe) {
        _state.update { st ->
            val next = if (recipe.isIdentity) {
                st.editRecipes - uri
            } else {
                st.editRecipes + (uri to recipe)
            }
            if (next == st.editRecipes) st else st.copy(editRecipes = next)
        }
    }

    /** 将源片段的调色与构图（含音频微调）批量同步到本批所有其他素材，保留各自裁剪区间。 */
    fun syncLookAndFramingToAll(sourceUri: Uri) {
        val st = _state.value
        if (st.files.size <= 1) return
        val srcRecipe = st.recipeFor(sourceUri)
        val updated = HashMap<Uri, EditRecipe>(st.editRecipes)
        for (file in st.files) {
            if (file.uri == sourceUri) continue
            val merged = (updated[file.uri] ?: EditRecipe()).applyLookAndFramingFrom(srcRecipe)
            if (merged.isIdentity) updated.remove(file.uri) else updated[file.uri] = merged
        }
        _state.update { it.copy(editRecipes = updated) }
        postMessage(context.getString(R.string.studio_sync_batch_done, st.files.size))
    }

    /** 按属性掩码 [mask] 将指定配方应用到本批全部素材（含当前检视片段）。 */
    fun applyRecipeToAll(sourceRecipe: com.proresforge.app.data.EditRecipe, mask: com.proresforge.app.data.RecipePasteMask) {
        val st = _state.value
        if (st.files.isEmpty() || mask.isEmpty) return
        val updated = HashMap<Uri, EditRecipe>(st.editRecipes)
        for (file in st.files) {
            val base = updated[file.uri] ?: EditRecipe()
            val merged = mask.apply(base, sourceRecipe)
            if (merged.isIdentity) updated.remove(file.uri) else updated[file.uri] = merged
        }
        _state.update { it.copy(editRecipes = updated) }
        postMessage(context.getString(R.string.studio_recipe_applied_all, st.files.size))
    }

    /** 供 Studio 边车导出共享同一 OutputDir 实例（保持 treeUri 与 pendingNames 去重一致）。 */
    val sharedOutputDir: OutputDir get() = outputDir

    // ---------- 输出目录 ----------

    fun onOutputDirPicked(uri: Uri) {
        viewModelScope.launch(Dispatchers.IO) {
            val ok = outputDir.persist(uri)
            if (ok) {
                postMessage(context.getString(R.string.msg_output_dir_updated))
            } else {
                postMessage(context.getString(R.string.err_output_dir_persist_failed))
            }
        }
    }

    fun initialTreeUri(): Uri? = outputDir.initialTreeUri()

    // ---------- 预览(针对当前检视文件 inspectedFile) ----------

    suspend fun previewBefore(): ByteArray? = preview(graded = false, lutPath = null, intensity = 1.0)

    suspend fun previewAfter(intensity: Float = _state.value.lutIntensity): ByteArray? {
        val lut = _state.value.lut ?: return null
        return preview(graded = true, lutPath = lut.path, intensity = intensity.toDouble())
    }

    private suspend fun preview(graded: Boolean, lutPath: String?, intensity: Double): ByteArray? {
        val target = _state.value.inspectedFile ?: return null
        val facts = target.facts ?: return null
        val atUs = if (facts.isDngZip) {
            val frames = if (facts.frames > 0) facts.frames else facts.nbFrames
            if (frames > 1) frames / 2 else 1L
        } else {
            val durationUs = facts.durationUs
            if (durationUs > 0) durationUs * 2 / 5 else 0L
        }
        val previewDngMap = _state.value.dngMap.ordinal or
            (if (facts.isMcraw && !_state.value.mcrawLensShading) 0x100 else 0)
        return runCatching {
            mediaProbe.previewJpeg(
                target.uri, atUs, lutPath, intensity, graded, PREVIEW_MAX_W,
                _state.value.dngQuality.ordinal,
                _state.value.dngColor.ordinal,
                previewDngMap,
            )
        }.getOrNull()
    }

    // ---------- 开始转码 ----------

    private val enqueueGuard = AtomicBoolean(false)

    private fun MutableStateFlow<HomeUiState>.exitStart(
        msgRes: Int? = null,
        arg: Any? = null,
        queued: Boolean = false,
    ) {
        update { it.copy(isEnqueueing = false) }
        if (msgRes != null) postMessage(context.getString(msgRes, arg), queued = queued)
    }

    private fun preflightError(snapshot: HomeUiState): Int? = when {
        outputDir.treeUri.value == null -> R.string.err_no_output_dir
        snapshot.files.any { it.probed && it.facts == null } -> R.string.err_unprobeable
        else -> null
    }

    fun removeFile(uri: Uri) {
        var fpsReset = false
        _state.update {
            val remaining = it.files.filterNot { f -> f.uri == uri }
            fpsReset = shouldResetFpsForSelection(it.files, remaining, it.fps)
            val nextInspected = if (it.inspectedUri == uri) remaining.firstOrNull()?.uri else it.inspectedUri
            it.copy(
                files = remaining,
                inspectedUri = nextInspected,
                fps = if (fpsReset) FpsMode.ORIG else it.fps,
                editRecipes = it.editRecipes - uri,
            )
        }
        if (fpsReset) settings.fps = FpsMode.ORIG
    }

    fun startTranscode(onlyUri: Uri? = null) {
        val snapshot = _state.value
        if (snapshot.busy) return
        val targetFiles = if (onlyUri != null) {
            snapshot.files.filter { it.uri == onlyUri && it.probed && it.facts != null }
        } else {
            if (!snapshot.canStart) return
            snapshot.files
        }
        if (targetFiles.isEmpty()) return
        if (!enqueueGuard.compareAndSet(false, true)) return
        _state.update { it.copy(isEnqueueing = true) }
        viewModelScope.launch(Dispatchers.IO) {
            val createdDocs = ArrayList<OutputDir.OutputDoc>(targetFiles.size)
            try {
                val err = if (outputDir.treeUri.value == null) {
                    R.string.err_no_output_dir
                } else if (onlyUri == null) {
                    preflightError(snapshot)
                } else {
                    null
                }
                if (err != null) {
                    _state.exitStart(err)
                    return@launch
                }
                val names = targetFiles.map { file ->
                    outputDir.fileName(
                        file.name.substringBeforeLast('.', file.name),
                        snapshot.format,
                    )
                }
                val docs = outputDir.outputDocsFor(names)
                val specs = ArrayList<JobSpec>(targetFiles.size)
                for (i in targetFiles.indices) {
                    val doc = docs[i]
                    if (doc == null) {
                        withContext(NonCancellable) {
                            outputDir.deleteCreated(docs.filterNotNull())
                        }
                        _state.exitStart(R.string.msg_out_create_failed, names[i])
                        return@launch
                    }
                    createdDocs += doc
                    val file = targetFiles[i]
                    specs += JobSpec(
                        inputUri = file.uri,
                        inputName = file.name,
                        outputUri = doc.uri,
                        outputName = doc.name,
                        format = snapshot.format,
                        tier = snapshot.tier,
                        scale = snapshot.scale,
                        fps = snapshot.fps,
                        lutPath = snapshot.lut?.path,
                        lutName = snapshot.lut?.title,
                        lutIntensity = snapshot.lutIntensity,
                        audio = snapshot.audio,
                        tenBit = snapshot.tenBit,
                        faststart = snapshot.faststart,
                        dngQuality = snapshot.dngQuality,
                        dngColor = snapshot.dngColor,
                        dngMap = snapshot.dngMap,
                        mcrawLensShading = snapshot.mcrawLensShading,
                        editRecipe = snapshot.editRecipes[file.uri] ?: EditRecipe(),
                    )
                }
                val ids = JobBus.enqueue(specs)
                try {
                    TranscodeService.enqueueStart(context)
                } catch (ce: CancellationException) {
                    JobBus.removeQueued(ids)
                    withContext(NonCancellable) {
                        outputDir.deleteCreated(createdDocs)
                    }
                    createdDocs.clear()
                    throw ce
                } catch (t: Throwable) {
                    AppLog.e(TAG, "启动 TranscodeService 失败,回滚 ${ids.size} 个入队任务", t)
                    JobBus.removeQueued(ids)
                    withContext(NonCancellable) {
                        outputDir.deleteCreated(createdDocs)
                    }
                    createdDocs.clear()
                    _state.exitStart(R.string.err_enqueue_failed)
                    return@launch
                }
                AppLog.i(
                    TAG,
                    "入队 ${specs.size} 个任务: ${specs.joinToString { AppLog.redactName(it.outputName) }}",
                )
                createdDocs.clear()
                _state.exitStart(R.string.msg_queued, specs.size, queued = true)
            } catch (ce: CancellationException) {
                if (createdDocs.isNotEmpty()) {
                    withContext(NonCancellable) {
                        outputDir.deleteCreated(createdDocs)
                    }
                    createdDocs.clear()
                }
                throw ce
            } catch (t: Throwable) {
                AppLog.e(TAG, "入队失败", t)
                if (createdDocs.isNotEmpty()) {
                    withContext(NonCancellable) {
                        outputDir.deleteCreated(createdDocs)
                    }
                    createdDocs.clear()
                }
                _state.exitStart(R.string.err_enqueue_failed)
            } finally {
                _state.update { it.copy(isEnqueueing = false) }
                enqueueGuard.set(false)
            }
        }
    }

    fun consumeMessage() {
        _state.update { it.copy(message = null) }
    }

    override fun onCleared() {
        persistSettings(_state.value)
        super.onCleared()
    }

    // ---------- 内部工具 ----------

    private fun queryNameSize(uri: Uri): Pair<String, Long> {
        val fallbackName = uri.lastPathSegment?.substringAfterLast('/')
            ?: context.getString(R.string.fallback_file_name)
        try {
            context.contentResolver.query(
                uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIndex = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    val sizeIndex = cursor.getColumnIndex(OpenableColumns.SIZE)
                    val name = if (nameIndex >= 0) cursor.getString(nameIndex) else null
                    val size = if (sizeIndex >= 0 && !cursor.isNull(sizeIndex)) {
                        cursor.getLong(sizeIndex)
                    } else {
                        0L
                    }
                    return (name ?: fallbackName) to size
                }
            }
        } catch (_: Exception) {
            // 查询失败用降级值
        }
        return fallbackName to 0L
    }

    private fun treeDisplayName(uri: Uri): String =
        try {
            DocumentsContract.getTreeDocumentId(uri)
                .substringAfterLast('/')
                .substringAfterLast(':')
        } catch (_: Exception) {
            uri.lastPathSegment ?: ""
        }

    private companion object {
        private const val TAG = "HomeVM"

        /** 预览图最大边(缩略图,控制 nativePreview 成本)。 */
        const val PREVIEW_MAX_W = 960

        /** 值得进 native 探测的封装(FFmpeg / DNG ZIP / MotionCam .mcraw)。 */
        val PROBEABLE_EXTENSIONS =
            setOf("mov", "mp4", "mxf", "m4v", "webm", "mkv", "avi", "zip", "mcraw")
    }
}

/** 按输出格式支持的音频模式约束音频选择（如切到 VP9/WebM 时不可选 AAC，回落为 DROP）。 */
internal fun resolveAudioForFormat(format: OutFormat, audio: AudioMode): AudioMode {
    val supported = FormatCatalog.spec(format).audioModes
    return if (audio in supported) audio else AudioMode.DROP
}

/** 文件名是否为 DNG 序列 zip 扩展名(与 HomeViewModel / HomeScreen 共用)。 */
internal fun isZipFileName(name: String): Boolean =
    name.substringAfterLast('.', "").equals("zip", ignoreCase = true)

/** 文件名是否为 MotionCam `.mcraw` 扩展名。 */
internal fun isMcrawFileName(name: String): Boolean =
    name.substringAfterLast('.', "").equals("mcraw", ignoreCase = true)

/** 判断当前参数是否命中某个一键快捷配方(用于高亮快捷配方卡片)。 */
internal fun detectActivePreset(
    state: HomeViewModel.HomeUiState,
    hasDngZip: Boolean = state.hasDngZip,
): TranscodePreset? = when {
    hasDngZip && state.format == OutFormat.PRORES &&
        state.dngMap == DngMap.APPLE_LOG &&
        state.dngQuality == DngQuality.BALANCED &&
        state.dngColor == DngColorMode.CAMERA &&
        state.scale == ScaleMode.ORIG &&
        state.audio == AudioMode.COPY -> TranscodePreset.DNG_APPLE_LOG

    state.format == OutFormat.H265 &&
        state.tenBit &&
        state.tier == QualityTier.HIGH &&
        state.scale == ScaleMode.ORIG &&
        state.audio == AudioMode.COPY -> TranscodePreset.ARCHIVE

    state.format == OutFormat.H264 &&
        state.tier == QualityTier.MEDIUM &&
        state.scale == ScaleMode.P1080 &&
        state.audio == AudioMode.AAC -> TranscodePreset.SOCIAL

    state.format == OutFormat.PRORES &&
        state.scale == ScaleMode.ORIG &&
        state.audio == AudioMode.COPY -> TranscodePreset.MASTER

    state.format == OutFormat.VP9 &&
        state.tier == QualityTier.LOW &&
        state.scale == ScaleMode.P720 &&
        state.fps == FpsMode.F30 -> TranscodePreset.PROXY

    else -> null
}

/**
 * 构成从含 DNG zip(或尚未探完的 .zip)变为不含有效 DNG zip 且当前 fps 不在 standard 中时,需归位 ORIG。
 * 已探完却非有效 DNG zip(facts == null 或 isDngZip == false)的 .zip 不再豁免归位,
 * 与 HomeScreen 的 zipFacts == null 分支保持一致。
 */
internal fun shouldResetFpsForSelection(
    previousFiles: List<HomeViewModel.PickedFile>,
    nextFiles: List<HomeViewModel.PickedFile>,
    currentFps: FpsMode,
): Boolean {
    fun HomeViewModel.PickedFile.isDngZipOrPending(): Boolean =
        (facts?.let { f -> f.isDngZip && !f.isMcraw } == true) || (!probed && isZipFileName(name))
    val prevHasZip = previousFiles.any { it.isDngZipOrPending() }
    val nextHasZip = nextFiles.any { it.isDngZipOrPending() }
    return prevHasZip && !nextHasZip && currentFps !in FpsMode.standard
}
