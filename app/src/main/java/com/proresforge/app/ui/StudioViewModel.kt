package com.proresforge.app.ui

import android.app.Application
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.view.Surface
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.proresforge.app.R
import com.proresforge.app.data.AspectPreset
import com.proresforge.app.data.ClipEdit
import com.proresforge.app.data.ColorGrade
import com.proresforge.app.data.CropRect
import com.proresforge.app.data.CubeExportSpace
import com.proresforge.app.data.CubeLutExporter
import com.proresforge.app.data.DngColorMode
import com.proresforge.app.data.DngMap
import com.proresforge.app.data.DngQuality
import com.proresforge.app.data.EditHistoryStack
import com.proresforge.app.data.EditRecipe
import com.proresforge.app.data.GradePreset
import com.proresforge.app.data.GradePresetStore
import com.proresforge.app.data.LutMatchStatus
import com.proresforge.app.data.PresetLutStatus
import com.proresforge.app.data.MediaFacts
import com.proresforge.app.data.MediaProbe
import com.proresforge.app.data.OutputDir
import com.proresforge.app.data.RecipeLutRef
import com.proresforge.app.data.RecipePasteMask
import com.proresforge.app.data.RecipeSidecar
import com.proresforge.app.data.RecipeSidecarCodec
import com.proresforge.app.data.RecipeSidecarExporter
import com.proresforge.app.data.RecipeSourceClip
import com.proresforge.app.data.SpeedMode
import com.proresforge.app.data.StagedLut
import com.proresforge.app.engine.AppLog
import com.proresforge.app.studio.AudioWaveformExtractor
import com.proresforge.app.studio.HwVideoPlayer
import com.proresforge.app.studio.NativeRawPlayer
import com.proresforge.app.studio.ScopeCalculator
import com.proresforge.app.studio.ScopeData
import com.proresforge.app.studio.ScopeMode
import com.proresforge.app.studio.StudioGlRenderer
import com.proresforge.app.studio.StudioRenderParams
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import java.util.LinkedHashMap
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.roundToLong

enum class StudioToolTab {
    RAW,
    TONE,
    COLOR,
    WHEELS,
    CURVES,
    LUT,
    TRIM,
    CROP,
    AUDIO,
}

data class StudioUiState(
    val activeUri: Uri? = null,
    val activeName: String = "",
    val facts: MediaFacts? = null,
    val recipe: EditRecipe = EditRecipe(),
    val canUndo: Boolean = false,
    val canRedo: Boolean = false,
    val isPlaying: Boolean = false,
    val positionUs: Long = 0L,
    val durationUs: Long = 0L,
    val fps: Double = 25.0,
    val backendLabel: String = "",
    val activeTab: StudioToolTab = StudioToolTab.TONE,
    val scopeMode: ScopeMode = ScopeMode.OFF,
    val scopeData: ScopeData = ScopeCalculator.empty(),
    val zebraEnabled: Boolean = false,
    val falseColorEnabled: Boolean = false,
    val splitCompare: Boolean = false,
    val splitX: Float = 0.5f,
    val bypassGrade: Boolean = false,
    val previewCrop: Boolean = false,
    val filmstrip: List<Bitmap?> = emptyList(),
    val audioWaveform: FloatArray? = null,
    val isOpening: Boolean = false,
    val isExportingCube: Boolean = false,
    val isExportingSidecar: Boolean = false,
    val clipboardRecipe: EditRecipe? = null,
    val clipboardSourceName: String = "",
    val pendingImportedSidecar: RecipeSidecar? = null,
    val pendingImportedLutMatch: LutMatchStatus = LutMatchStatus.NONE,
    val toastMessage: String? = null,
    val toastSeq: Long = 0L,
) {
    val isRawSource: Boolean
        get() = facts?.isDngZip == true

    val hasAudio: Boolean
        get() = !facts?.audioCodec.isNullOrBlank()
}

/**
 * Studio 剪辑与调色工作台状态引擎（Activity scope）：
 * - 协调 [StudioGlRenderer]、[HwVideoPlayer]（60fps 硬解 OES）与 [NativeRawPlayer]（.mcraw / DNG ZIP / ProRes 常驻 RGBA16F 会话）；
 * - 维护按素材隔离的 [EditHistoryStack] Undo/Redo、胶片缩略图条、实时示波器、[GradePresetStore] 预设库与 `.cube` 3D LUT 导出。
 */
class StudioViewModel(app: Application) : AndroidViewModel(app) {

    private val context: Application = app
    private val mediaProbe = MediaProbe(app)
    private val presetStore = GradePresetStore(app)

    val presets: StateFlow<List<GradePreset>> = presetStore.presets

    private val _state = MutableStateFlow(StudioUiState())
    val state: StateFlow<StudioUiState> = _state.asStateFlow()

    val renderer: StudioGlRenderer

    private val hwPlayer: HwVideoPlayer
    private val rawPlayer: NativeRawPlayer

    @Volatile private var oesSurface: Surface? = null
    @Volatile private var usingHwBackend = false

    private val historyByUri = HashMap<Uri, EditHistoryStack>()
    private var dragBeforeSnapshot: EditRecipe? = null
    private var externalRecipeSink: ((Uri, EditRecipe) -> Unit)? = null

    private data class DngKey(
        val quality: DngQuality,
        val color: DngColorMode,
        val lensShading: Boolean,
    )

    @Volatile private var lastDngKey: DngKey? = null
    @Volatile private var lastDngMap: DngMap = DngMap.NONE
    @Volatile private var lastDngFallbackFps: Double = 25.0
    private var lastLutPath: String? = null
    private var lastLutIntensity: Float = 1f
    @Volatile private var pendingOpenUri: Uri? = null
    @Volatile private var pendingOpenFacts: MediaFacts? = null

    private var openJob: Job? = null
    private var lutLoadJob: Job? = null
    private val lutLoadGen = AtomicLong(0L)
    private var filmstripJob: Job? = null
    private var waveformJob: Job? = null
    private val openGen = AtomicLong(0L)
    private val playerMutex = Mutex()
    private val toastCounter = AtomicLong(0L)

    private val waveformCache = object : LinkedHashMap<Uri, FloatArray?>(4, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<Uri, FloatArray?>?): Boolean {
            return size > MAX_FILMSTRIP_CACHE && eldest?.key != _state.value.activeUri
        }
    }

    // LRU 胶片缩略图缓存（最多保留 4 个片段，淘汰时回收 Bitmap）
    private val filmstripCache = object : LinkedHashMap<Uri, List<Bitmap?>>(4, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<Uri, List<Bitmap?>>?): Boolean {
            if (size > MAX_FILMSTRIP_CACHE && eldest?.key != _state.value.activeUri) {
                eldest?.value?.forEach { bmp ->
                    if (bmp != null && !bmp.isRecycled) bmp.recycle()
                }
                return true
            }
            return false
        }
    }

    init {
        renderer = StudioGlRenderer(
            onScopeUpdated = { data ->
                _state.update { it.copy(scopeData = data) }
            },
            onOesSurfaceReady = { surface ->
                oesSurface = surface
                viewModelScope.launch(Dispatchers.Main.immediate) {
                    val uri = pendingOpenUri
                    val facts = pendingOpenFacts
                    if (uri != null && facts != null &&
                        _state.value.activeUri == uri &&
                        !usingHwBackend && !facts.isDngZip && !isProRes(facts)
                    ) {
                        openActiveClip(
                            uri = uri,
                            facts = facts,
                            dngKey = lastDngKey ?: DngKey(DngQuality.BALANCED, DngColorMode.CAMERA, true),
                            dngMap = lastDngMap,
                            seekToUs = _state.value.positionUs,
                        )
                    }
                }
            },
        )
        hwPlayer = HwVideoPlayer(
            context = app,
            onPositionUs = { pos -> _state.update { it.copy(positionUs = pos) } },
            onPlayingChanged = { playing -> _state.update { it.copy(isPlaying = playing) } },
        )
        rawPlayer = NativeRawPlayer(
            resolver = app.contentResolver,
            renderer = renderer,
            onPositionUs = { pos -> _state.update { it.copy(positionUs = pos) } },
            onPlayingChanged = { playing -> _state.update { it.copy(isPlaying = playing) } },
        )
        viewModelScope.launch { presetStore.load() }
    }

    fun bindRecipeSink(sink: (Uri, EditRecipe) -> Unit) {
        externalRecipeSink = sink
    }

    /**
     * 与 [HomeViewModel] 共享选片、外部配方、DNG 解码管线及基础 LUT 同步。
     */
    fun syncExternalState(
        picked: HomeViewModel.PickedFile?,
        externalRecipe: EditRecipe,
        dngQuality: DngQuality,
        dngColor: DngColorMode,
        dngMap: DngMap,
        lensShading: Boolean,
        lut: StagedLut?,
        lutIntensity: Float,
        dngFallbackFps: Double = 25.0,
    ) {
        val dngKey = DngKey(dngQuality, dngColor, lensShading)
        val dngMapChanged = lastDngMap != dngMap
        lastDngMap = dngMap
        val cleanFallbackFps = dngFallbackFps.coerceIn(1.0, 120.0)
        val fallbackFpsChanged = kotlin.math.abs(lastDngFallbackFps - cleanFallbackFps) > 1e-4
        lastDngFallbackFps = cleanFallbackFps
        rawPlayer.setFallbackFps(cleanFallbackFps)
        val lutIntChanged = kotlin.math.abs(lastLutIntensity - lutIntensity) > 1e-4f
        lastLutIntensity = lutIntensity

        // 1. 同步 3D LUT 到 GL 纹理
        val nextLutPath = lut?.path
        if (nextLutPath != lastLutPath) {
            lastLutPath = nextLutPath
            loadLutToGl(nextLutPath)
        }

        // 2. 空素材时释放播放会话
        if (picked == null || picked.facts == null) {
            if (_state.value.activeUri != null) {
                releasePlayers()
                pendingOpenUri = null
                pendingOpenFacts = null
                filmstripJob?.cancel()
                waveformJob?.cancel()
                _state.update {
                    it.copy(
                        activeUri = null,
                        activeName = picked?.name.orEmpty(),
                        facts = null,
                        recipe = EditRecipe(),
                        canUndo = false,
                        canRedo = false,
                        isPlaying = false,
                        positionUs = 0L,
                        durationUs = 0L,
                        backendLabel = "",
                        filmstrip = emptyList(),
                        audioWaveform = null,
                        isOpening = false,
                    )
                }
            }
            return
        }

        val uri = picked.uri
        val facts = picked.facts
        val prevUri = _state.value.activeUri
        val uriChanged = prevUri != uri
        val dngDecodeChanged = !uriChanged && facts.isDngZip && lastDngKey != null && lastDngKey != dngKey
        lastDngKey = dngKey

        if (uriChanged) {
            dragBeforeSnapshot = null
            val stack = historyByUri.getOrPut(uri) { EditHistoryStack(externalRecipe) }
            if (stack.current != externalRecipe) {
                stack.reset(externalRecipe)
            }
            val fps = resolveFps(facts, cleanFallbackFps)
            val durUs = resolveDurationUs(facts, fps)
            val nextTab = when {
                facts.isDngZip -> StudioToolTab.RAW
                _state.value.activeTab == StudioToolTab.RAW -> StudioToolTab.TONE
                else -> _state.value.activeTab
            }
            _state.update {
                it.copy(
                    activeUri = uri,
                    activeName = picked.name,
                    facts = facts,
                    recipe = stack.current,
                    canUndo = stack.canUndo,
                    canRedo = stack.canRedo,
                    isPlaying = false,
                    positionUs = stack.current.clip.trimStartUs.coerceIn(0L, durUs),
                    durationUs = durUs,
                    fps = fps,
                    activeTab = nextTab,
                    previewCrop = false,
                    filmstrip = filmstripCache[uri] ?: List(FILMSTRIP_COUNT) { null },
                    audioWaveform = waveformCache[uri],
                )
            }
            pendingOpenUri = uri
            pendingOpenFacts = facts
            pushRenderParams()
            openActiveClip(uri, facts, dngKey, dngMap, seekToUs = stack.current.clip.trimStartUs)
            ensureFilmstrip(uri, facts, dngColor, dngMap, lensShading)
            ensureWaveform(uri, facts)
        } else {
            // 同步外部可能被「批量同步」或「复用历史」改写的配方
            val stack = historyByUri.getOrPut(uri) { EditHistoryStack(externalRecipe) }
            val recipeSynced = stack.current != externalRecipe && dragBeforeSnapshot == null
            if (recipeSynced) {
                stack.commit(externalRecipe)
                _state.update {
                    it.copy(
                        recipe = stack.current,
                        canUndo = stack.canUndo,
                        canRedo = stack.canRedo,
                    )
                }
                syncPlayerPlaybackParams(stack.current)
            }
            if (fallbackFpsChanged && facts.isDngZip && !facts.isMcraw) {
                val fps = resolveFps(facts, cleanFallbackFps)
                val durUs = resolveDurationUs(facts, fps)
                _state.update {
                    it.copy(
                        fps = fps,
                        durationUs = durUs,
                        positionUs = it.positionUs.coerceIn(0L, durUs),
                    )
                }
            }
            if (dngDecodeChanged) {
                openActiveClip(uri, facts, dngKey, dngMap, seekToUs = _state.value.positionUs)
            }
            if (dngMapChanged || lutIntChanged || recipeSynced) {
                pushRenderParams()
            }
        }
    }

    private fun openActiveClip(
        uri: Uri,
        facts: MediaFacts,
        dngKey: DngKey,
        dngMap: DngMap,
        seekToUs: Long = 0L,
    ) {
        val gen = openGen.incrementAndGet()
        openJob?.cancel()
        openJob = viewModelScope.launch(Dispatchers.IO) {
            playerMutex.withLock {
                if (openGen.get() != gen) return@withLock
                _state.update { it.copy(isOpening = true) }
                releasePlayers()
                if (openGen.get() != gen) return@withLock

                val recipe = _state.value.recipe
                val preferNative = facts.isDngZip || isProRes(facts)
                var openedHw = false
                val surf = oesSurface
                if (!preferNative && surf != null) {
                    openedHw = hwPlayer.open(uri, surf)
                    if (openGen.get() != gen) {
                        if (openedHw) hwPlayer.release()
                        return@withLock
                    }
                    if (openedHw) {
                        val (vw, vh) = hwPlayer.videoDimensions()
                        renderer.setOesVideoDimensions(
                            if (vw > 0) vw else facts.width,
                            if (vh > 0) vh else facts.height,
                        )
                        hwPlayer.setTrimRange(recipe.clip.trimStartUs, recipe.clip.trimEndUs)
                        hwPlayer.setSpeed(recipe.clip.speed)
                        hwPlayer.setAudioAdjust(
                            recipe.clip.audioGainDb,
                            recipe.clip.audioMute,
                            recipe.clip.fadeInMs,
                            recipe.clip.fadeOutMs,
                            recipe.clip.selectedAudioTracks?.firstOrNull() ?: -1,
                        )
                        if (seekToUs > 0L) hwPlayer.seekToUs(seekToUs)
                        usingHwBackend = true
                        _state.update { it.copy(backendLabel = "HW 60fps", isOpening = false) }
                        pushRenderParams()
                        return@withLock
                    }
                }

                // 回退 / 专属路径：常驻 NativeRawPlayer（.mcraw / DNG ZIP / Apple ProRes / 非标准视频）
                usingHwBackend = false
                rawPlayer.setTrimRange(recipe.clip.trimStartUs, recipe.clip.trimEndUs)
                rawPlayer.setSpeed(recipe.clip.speed)
                val openedNative = rawPlayer.open(
                    uri = uri,
                    facts = facts,
                    dngQuality = dngKey.quality,
                    dngColor = dngKey.color,
                    dngMap = dngMap,
                    lensShading = dngKey.lensShading,
                )
                if (openGen.get() != gen) {
                    if (openedNative) rawPlayer.release()
                    return@withLock
                }
                if (openedNative && seekToUs > 0L) {
                    rawPlayer.seekToUs(seekToUs, upgradeHiRes = true)
                }
                val label = when {
                    !openedNative -> ""
                    facts.isMcraw -> "MCRAW 16F"
                    facts.isDngZip -> "DNG 16F"
                    isProRes(facts) -> "ProRes 16F"
                    else -> "CPU 16F"
                }
                _state.update { it.copy(backendLabel = label, isOpening = false) }
                pushRenderParams()
            }
        }
    }

    private fun loadLutToGl(path: String?) {
        val gen = lutLoadGen.incrementAndGet()
        lutLoadJob?.cancel()
        if (path.isNullOrBlank()) {
            renderer.setCubeLut(null)
            return
        }
        lutLoadJob = viewModelScope.launch(Dispatchers.IO) {
            val parsed = try {
                ScopeCalculator.parseCubeLutForGl(path)
            } catch (ce: CancellationException) {
                throw ce
            } catch (t: Throwable) {
                AppLog.w(TAG, "LUT 解析异常: ${t.message}")
                null
            }
            if (lutLoadGen.get() != gen) return@launch
            renderer.setCubeLut(parsed)
        }
    }

    private fun ensureFilmstrip(
        uri: Uri,
        facts: MediaFacts,
        dngColor: DngColorMode,
        dngMap: DngMap,
        lensShading: Boolean,
    ) {
        if (filmstripCache.containsKey(uri)) {
            _state.update { it.copy(filmstrip = filmstripCache[uri].orEmpty()) }
            return
        }
        filmstripJob?.cancel()
        filmstripJob = viewModelScope.launch(Dispatchers.IO) {
            val slots = MutableList<Bitmap?>(FILMSTRIP_COUNT) { null }
            val fps = resolveFps(facts, lastDngFallbackFps)
            val durUs = resolveDurationUs(facts, fps)
            val previewDngMap = dngMap.ordinal or (if (facts.isMcraw && !lensShading) 0x100 else 0)
            try {
                for (i in 0 until FILMSTRIP_COUNT) {
                    coroutineContext.ensureActive()
                    val frac = (i + 0.5) / FILMSTRIP_COUNT.toDouble()
                    val atArg = if (facts.isDngZip && !facts.isMcraw) {
                        val totalF = if (facts.frames > 0) facts.frames else facts.nbFrames.coerceAtLeast(1L)
                        ((totalF - 1).coerceAtLeast(0L) * frac).roundToLong()
                    } else {
                        (durUs * frac).roundToLong()
                    }
                    val bytes = try {
                        mediaProbe.previewJpeg(
                            uri = uri,
                            atUs = atArg,
                            lutPath = null,
                            intensity = 0.0,
                            graded = false,
                            maxW = FILMSTRIP_THUMB_W,
                            dngQuality = DngQuality.FAST.ordinal,
                            dngColor = dngColor.ordinal,
                            dngMap = previewDngMap,
                        )
                    } catch (ce: CancellationException) {
                        throw ce
                    } catch (_: Throwable) {
                        null
                    }
                    coroutineContext.ensureActive()
                    if (bytes != null) {
                        slots[i] = BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                        if (_state.value.activeUri == uri) {
                            _state.update { it.copy(filmstrip = slots.toList()) }
                        }
                    }
                }
                filmstripCache[uri] = slots.toList()
            } catch (ce: CancellationException) {
                slots.forEach { bmp -> if (bmp != null && !bmp.isRecycled) bmp.recycle() }
                throw ce
            } catch (t: Throwable) {
                slots.forEach { bmp -> if (bmp != null && !bmp.isRecycled) bmp.recycle() }
                AppLog.w(TAG, "胶片缩略图生成中止: ${t.message}")
            }
        }
    }

    private fun ensureWaveform(uri: Uri, facts: MediaFacts) {
        waveformJob?.cancel()
        if (facts.audioCodec.isNullOrBlank() || facts.isDngZip) {
            _state.update { if (it.activeUri == uri) it.copy(audioWaveform = null) else it }
            return
        }
        if (waveformCache.containsKey(uri)) {
            _state.update { if (it.activeUri == uri) it.copy(audioWaveform = waveformCache[uri]) else it }
            return
        }
        waveformJob = viewModelScope.launch {
            val peaks = AudioWaveformExtractor.extractPeaks(context, uri)
            waveformCache[uri] = peaks
            if (_state.value.activeUri == uri) {
                _state.update { it.copy(audioWaveform = peaks) }
            }
        }
    }

    // ------------------------------------------------------------------ 播放与帧步进

    fun togglePlayPause() {
        val st = _state.value
        if (st.activeUri == null) return
        if (st.isPlaying) {
            pausePlayback()
        } else {
            val endBound = effectiveTrimEndUs(st)
            if (st.positionUs >= endBound - 30_000L || st.positionUs < st.recipe.clip.trimStartUs) {
                seekToUs(st.recipe.clip.trimStartUs)
            }
            if (usingHwBackend) hwPlayer.play() else rawPlayer.play()
        }
    }

    fun onMonitorSurfaceAvailable() {
        val st = _state.value
        if (st.activeUri != null) {
            pushRenderParams()
            if (!usingHwBackend) {
                rawPlayer.seekToUs(st.positionUs, upgradeHiRes = !st.isPlaying)
            }
        }
    }

    fun pausePlayback() {
        if (usingHwBackend) hwPlayer.pause() else rawPlayer.pause()
        _state.update { it.copy(isPlaying = false) }
    }

    fun seekToUs(us: Long, upgradeHiRes: Boolean = true) {
        val dur = _state.value.durationUs
        val clamped = if (dur > 0L) us.coerceIn(0L, dur) else us.coerceAtLeast(0L)
        _state.update { it.copy(positionUs = clamped) }
        if (usingHwBackend) {
            hwPlayer.seekToUs(clamped)
        } else {
            rawPlayer.seekToUs(clamped, upgradeHiRes = upgradeHiRes)
        }
    }

    fun stepFrames(deltaFrames: Int) {
        pausePlayback()
        val st = _state.value
        val stepUs = (1_000_000.0 / st.fps.coerceIn(1.0, 120.0)).roundToLong()
        seekToUs(st.positionUs + deltaFrames * stepUs, upgradeHiRes = true)
    }

    // ------------------------------------------------------------------ 调色 & 剪辑配方更新

    fun beginSliderDrag() {
        if (dragBeforeSnapshot == null) {
            dragBeforeSnapshot = _state.value.recipe
        }
    }

    fun previewGrade(transform: (ColorGrade) -> ColorGrade) {
        val uri = _state.value.activeUri ?: return
        val stack = historyByUri.getOrPut(uri) { EditHistoryStack(_state.value.recipe) }
        val next = _state.value.recipe.copy(grade = transform(_state.value.recipe.grade).sanitized())
        stack.preview(next)
        _state.update { it.copy(recipe = next) }
        pushRenderParams()
    }

    fun previewClip(transform: (ClipEdit) -> ClipEdit) {
        val uri = _state.value.activeUri ?: return
        val stack = historyByUri.getOrPut(uri) { EditHistoryStack(_state.value.recipe) }
        val next = _state.value.recipe.copy(clip = transform(_state.value.recipe.clip))
        stack.preview(next)
        _state.update { it.copy(recipe = next) }
        syncPlayerPlaybackParams(next)
        pushRenderParams()
    }

    fun commitSliderDrag() {
        val uri = _state.value.activeUri ?: return
        val before = dragBeforeSnapshot ?: return
        dragBeforeSnapshot = null
        val after = _state.value.recipe
        val stack = historyByUri.getOrPut(uri) { EditHistoryStack(before) }
        stack.commitFromSnapshot(before, after)
        _state.update {
            it.copy(
                recipe = stack.current,
                canUndo = stack.canUndo,
                canRedo = stack.canRedo,
            )
        }
        externalRecipeSink?.invoke(uri, stack.current)
        syncPlayerPlaybackParams(stack.current)
        pushRenderParams()
    }

    fun commitGrade(transform: (ColorGrade) -> ColorGrade) {
        commitRecipe { it.copy(grade = transform(it.grade).sanitized()) }
    }

    fun commitClip(transform: (ClipEdit) -> ClipEdit) {
        commitRecipe { it.copy(clip = transform(it.clip)) }
    }

    private fun commitRecipe(transform: (EditRecipe) -> EditRecipe) {
        val uri = _state.value.activeUri ?: return
        dragBeforeSnapshot = null
        val stack = historyByUri.getOrPut(uri) { EditHistoryStack(_state.value.recipe) }
        val next = transform(stack.current)
        stack.commit(next)
        _state.update {
            it.copy(
                recipe = stack.current,
                canUndo = stack.canUndo,
                canRedo = stack.canRedo,
            )
        }
        externalRecipeSink?.invoke(uri, stack.current)
        syncPlayerPlaybackParams(stack.current)
        pushRenderParams()
    }

    fun undo() {
        val uri = _state.value.activeUri ?: return
        val stack = historyByUri[uri] ?: return
        if (!stack.canUndo) return
        val prev = stack.undo()
        _state.update {
            it.copy(recipe = prev, canUndo = stack.canUndo, canRedo = stack.canRedo)
        }
        externalRecipeSink?.invoke(uri, prev)
        syncPlayerPlaybackParams(prev)
        pushRenderParams()
    }

    fun redo() {
        val uri = _state.value.activeUri ?: return
        val stack = historyByUri[uri] ?: return
        if (!stack.canRedo) return
        val next = stack.redo()
        _state.update {
            it.copy(recipe = next, canUndo = stack.canUndo, canRedo = stack.canRedo)
        }
        externalRecipeSink?.invoke(uri, next)
        syncPlayerPlaybackParams(next)
        pushRenderParams()
    }

    fun resetGrade() {
        commitGrade { ColorGrade() }
    }

    fun resetFraming() {
        commitClip {
            it.copy(
                crop = CropRect(),
                aspectPreset = AspectPreset.FREE,
                extraRotateDeg = 0,
                flipH = false,
                flipV = false,
                straightenDeg = 0f,
            )
        }
        _state.update { it.copy(previewCrop = false) }
        pushRenderParams()
    }

    fun setTrimInAtPlayhead() {
        val st = _state.value
        val cur = st.positionUs
        val end = effectiveTrimEndUs(st)
        val clampedIn = cur.coerceIn(0L, (end - MIN_TRIM_GAP_US).coerceAtLeast(0L))
        commitClip { it.copy(trimStartUs = clampedIn) }
    }

    fun setTrimOutAtPlayhead() {
        val st = _state.value
        val cur = st.positionUs
        val start = st.recipe.clip.trimStartUs
        val dur = st.durationUs
        val clampedOut = cur.coerceIn((start + MIN_TRIM_GAP_US).coerceAtMost(dur), dur)
        val storedOut = if (dur > 0L && clampedOut >= dur - 20_000L) -1L else clampedOut
        commitClip { it.copy(trimEndUs = storedOut) }
    }

    fun clearTrim() {
        commitClip { it.copy(trimStartUs = 0L, trimEndUs = -1L) }
    }

    fun setAspectPreset(preset: AspectPreset) {
        val st = _state.value
        val facts = st.facts
        val ratio = preset.ratio
        if (ratio == null || facts == null) {
            commitClip { it.copy(aspectPreset = preset, crop = if (preset == AspectPreset.FREE) it.crop else CropRect()) }
            return
        }
        val totalRot = (((facts.rotation + st.recipe.clip.normalizedRotateDeg) % 360) + 360) % 360
        val rotSwap = (totalRot == 90 || totalRot == 270)
        val dispW = (if (rotSwap) facts.height else facts.width).toFloat().coerceAtLeast(1f)
        val dispH = (if (rotSwap) facts.width else facts.height).toFloat().coerceAtLeast(1f)
        val centered = CropRect.centeredForAspect(dispW / dispH, ratio)
        commitClip { it.copy(aspectPreset = preset, crop = centered) }
    }

    fun rotate90() {
        commitClip { it.copy(extraRotateDeg = (it.normalizedRotateDeg + 90) % 360) }
    }

    fun toggleFlipH() {
        commitClip { it.copy(flipH = !it.flipH) }
    }

    fun toggleFlipV() {
        commitClip { it.copy(flipV = !it.flipV) }
    }

    fun setSpeed(speed: Float) {
        commitClip { it.copy(speed = speed.coerceIn(0.25f, 4f)) }
    }

    fun setSpeedMode(mode: SpeedMode) {
        commitClip { it.copy(speedMode = mode) }
    }

    // ------------------------------------------------------------------ 视口与工具切换

    fun setToolTab(tab: StudioToolTab) {
        _state.update {
            it.copy(
                activeTab = tab,
                previewCrop = if (tab == StudioToolTab.CROP) false else true,
            )
        }
        pushRenderParams()
    }

    fun cycleScopeMode() {
        val next = when (_state.value.scopeMode) {
            ScopeMode.OFF -> ScopeMode.HISTOGRAM
            ScopeMode.HISTOGRAM -> ScopeMode.WAVEFORM
            ScopeMode.WAVEFORM -> ScopeMode.RGB_PARADE
            ScopeMode.RGB_PARADE -> ScopeMode.VECTORSCOPE
            ScopeMode.VECTORSCOPE -> ScopeMode.OFF
        }
        _state.update { it.copy(scopeMode = next) }
        pushRenderParams()
    }

    fun toggleZebra() {
        _state.update { it.copy(zebraEnabled = !it.zebraEnabled, falseColorEnabled = if (!it.zebraEnabled) false else it.falseColorEnabled) }
        pushRenderParams()
    }

    fun toggleFalseColor() {
        _state.update { it.copy(falseColorEnabled = !it.falseColorEnabled, zebraEnabled = if (!it.falseColorEnabled) false else it.zebraEnabled) }
        pushRenderParams()
    }

    fun toggleSplitCompare() {
        _state.update { it.copy(splitCompare = !it.splitCompare) }
        pushRenderParams()
    }

    fun setSplitX(x: Float) {
        _state.update { it.copy(splitX = x.coerceIn(0.06f, 0.94f)) }
        pushRenderParams()
    }

    fun setBypassGrade(bypass: Boolean) {
        if (_state.value.bypassGrade == bypass) return
        _state.update { it.copy(bypassGrade = bypass) }
        pushRenderParams()
    }

    fun togglePreviewCrop() {
        _state.update { it.copy(previewCrop = !it.previewCrop) }
        pushRenderParams()
    }

    // ------------------------------------------------------------------ 调色预设 & 导出 .cube

    fun applyPreset(
        preset: GradePreset,
        onRestoreLut: ((lutPath: String?, lutName: String?, intensity: Float, onResult: (PresetLutStatus) -> Unit) -> Unit)? = null,
    ) {
        commitGrade { preset.grade }
        val hasLutRef = !preset.lutName.isNullOrBlank() || !preset.lutPath.isNullOrBlank()
        if (!hasLutRef || onRestoreLut == null) {
            postToast(context.getString(R.string.studio_preset_applied, preset.name))
            return
        }
        onRestoreLut(preset.lutPath, preset.lutName, preset.lutIntensity) { status ->
            val msg = when (status) {
                PresetLutStatus.AVAILABLE -> context.getString(
                    R.string.studio_preset_applied_with_lut,
                    preset.name,
                    preset.lutName ?: "LUT",
                )
                PresetLutStatus.MISSING -> context.getString(
                    R.string.studio_preset_applied_lut_missing,
                    preset.name,
                    preset.lutName ?: "LUT",
                )
                PresetLutStatus.NONE -> context.getString(R.string.studio_preset_applied, preset.name)
            }
            postToast(msg)
        }
    }

    fun saveUserPreset(name: String, lutName: String?, lutPath: String?, lutIntensity: Float) {
        val grade = _state.value.recipe.grade
        viewModelScope.launch {
            runCatching { presetStore.saveUserPreset(name, grade, lutName, lutPath, lutIntensity) }
                .onSuccess { saved -> postToast(context.getString(R.string.studio_preset_saved, saved.name)) }
                .onFailure { AppLog.w(TAG, "保存预设失败: ${it.message}") }
        }
    }

    fun deleteUserPreset(preset: GradePreset, onDeleted: (() -> Unit)? = null) {
        if (preset.builtIn) return
        viewModelScope.launch {
            val ok = presetStore.deleteUserPreset(preset.id)
            if (ok) {
                onDeleted?.invoke()
                postToast(context.getString(R.string.studio_preset_deleted, preset.name))
            } else {
                AppLog.w(TAG, "删除预设写盘失败: ${preset.id}")
            }
        }
    }

    fun exportCubeLut(
        outUri: Uri,
        title: String,
        gridSize: Int,
        space: CubeExportSpace,
        mergeBaseLut: Boolean,
        baseLutPath: String?,
        lutIntensity: Float,
    ) {
        val grade = _state.value.recipe.grade
        val cleanTitle = title.trim().ifEmpty { "ProResForge_Grade" }
        viewModelScope.launch {
            _state.update { it.copy(isExportingCube = true) }
            val result = CubeLutExporter.exportToUri(
                resolver = context.contentResolver,
                outUri = outUri,
                grade = grade,
                baseLutPath = if (mergeBaseLut) baseLutPath else null,
                lutIntensity = if (mergeBaseLut) lutIntensity else 1f,
                space = space,
                gridSize = gridSize,
                title = cleanTitle,
            )
            _state.update { it.copy(isExportingCube = false) }
            result.onSuccess {
                postToast(context.getString(R.string.studio_cube_export_ok, cleanTitle))
            }.onFailure { err ->
                postToast(context.getString(R.string.studio_cube_export_fail, err.message ?: "error"))
            }
        }
    }

    // ------------------------------------------------------------------ Recipe Sidecar 导出/导入 & 跨片段复制粘贴

    fun exportRecipeSidecarPair(
        outputDir: OutputDir,
        targetTreeUri: Uri?,
        title: String,
        gridSize: Int,
        space: CubeExportSpace,
        mergeBaseLut: Boolean,
        lut: StagedLut?,
        lutIntensity: Float,
    ) {
        val recipe = _state.value.recipe
        val srcClip = buildCurrentSourceClip()
        val cleanTitle = title.trim().ifEmpty { "ProResForge_Look" }
        viewModelScope.launch {
            _state.update { it.copy(isExportingCube = true, isExportingSidecar = true) }
            val result = RecipeSidecarExporter.exportPairToDir(
                resolver = context.contentResolver,
                outputDir = outputDir,
                targetTreeUri = targetTreeUri,
                title = cleanTitle,
                gridSize = gridSize,
                space = space,
                mergeBaseLut = mergeBaseLut,
                baseLutPath = lut?.path,
                lutTitle = lut?.title,
                lutSize = lut?.size,
                lutIntensity = lutIntensity,
                recipe = recipe,
                sourceClip = srcClip,
                appVersion = appVersionName(),
            )
            _state.update { it.copy(isExportingCube = false, isExportingSidecar = false) }
            result.onSuccess { pair ->
                postToast(context.getString(R.string.studio_sidecar_export_ok, pair.cubeName, pair.jsonName))
            }.onFailure { err ->
                postToast(context.getString(R.string.studio_sidecar_export_fail, err.message ?: "error"))
            }
        }
    }

    fun exportRecipeJsonOnly(
        outUri: Uri,
        title: String,
        lut: StagedLut?,
        lutIntensity: Float,
    ) {
        val recipe = _state.value.recipe
        val srcClip = buildCurrentSourceClip()
        val cleanTitle = title.trim().ifEmpty { "ProResForge_Look" }
        viewModelScope.launch {
            _state.update { it.copy(isExportingSidecar = true) }
            val lutRef = if (lut != null) {
                RecipeLutRef(
                    title = lut.title,
                    size = lut.size,
                    intensity = lutIntensity.coerceIn(0f, 1f),
                    sha256 = withContext(Dispatchers.IO) { RecipeSidecarExporter.sha256OfFile(lut.path) },
                )
            } else {
                null
            }
            val sidecar = RecipeSidecar(
                schemaVersion = RecipeSidecar.CURRENT_SCHEMA_VERSION,
                appVersion = appVersionName(),
                createdAt = System.currentTimeMillis(),
                name = cleanTitle,
                lut = lutRef,
                sourceClip = srcClip,
                recipe = recipe,
            )
            val result = RecipeSidecarExporter.exportJsonToUri(context.contentResolver, outUri, sidecar)
            _state.update { it.copy(isExportingSidecar = false) }
            result.onSuccess {
                postToast(context.getString(R.string.studio_recipe_json_export_ok, cleanTitle))
            }.onFailure { err ->
                postToast(context.getString(R.string.studio_recipe_json_export_fail, err.message ?: "error"))
            }
        }
    }

    fun importRecipeJson(uri: Uri, activeLutPath: String?) {
        viewModelScope.launch {
            val res = RecipeSidecarExporter.readSidecarFromUri(context.contentResolver, uri)
            res.onSuccess { sidecar ->
                val activeSha = withContext(Dispatchers.IO) { RecipeSidecarExporter.sha256OfFile(activeLutPath) }
                val match = RecipeSidecarCodec.checkLutMatch(sidecar.lut, activeSha)
                _state.update {
                    it.copy(
                        pendingImportedSidecar = sidecar,
                        pendingImportedLutMatch = match,
                    )
                }
            }.onFailure { err ->
                postToast(context.getString(R.string.studio_recipe_import_fail, err.message ?: "error"))
            }
        }
    }

    fun dismissImportedSidecar() {
        _state.update {
            it.copy(
                pendingImportedSidecar = null,
                pendingImportedLutMatch = LutMatchStatus.NONE,
            )
        }
    }

    fun applyImportedSidecarToCurrent(mask: RecipePasteMask) {
        val sidecar = _state.value.pendingImportedSidecar ?: return
        if (mask.isEmpty) {
            dismissImportedSidecar()
            return
        }
        commitRecipe { current -> mask.apply(current, sidecar.recipe) }
        val display = sidecar.name.ifBlank { context.getString(R.string.studio_recipe_unnamed) }
        dismissImportedSidecar()
        postToast(context.getString(R.string.studio_recipe_applied_current, display))
    }

    fun saveImportedSidecarAsPreset(name: String) {
        val st = _state.value
        val sidecar = st.pendingImportedSidecar ?: return
        val cleanName = name.trim().ifEmpty { sidecar.name }.ifEmpty { "Imported Preset" }
        val matchedLutPath = if (st.pendingImportedLutMatch == LutMatchStatus.MATCHED) {
            lastLutPath?.takeIf(String::isNotBlank)
        } else {
            null
        }
        val effectiveLutName = if (matchedLutPath != null) sidecar.lut?.title else null
        viewModelScope.launch {
            runCatching {
                presetStore.saveUserPreset(
                    name = cleanName,
                    grade = sidecar.recipe.grade,
                    lutName = effectiveLutName,
                    lutPath = matchedLutPath,
                    lutIntensity = sidecar.lut?.intensity ?: 1f,
                )
            }.onSuccess { saved ->
                dismissImportedSidecar()
                postToast(context.getString(R.string.studio_preset_saved, saved.name))
            }.onFailure {
                AppLog.w(TAG, "导入边车另存预设失败: ${it.message}")
            }
        }
    }

    fun copyActiveRecipe() {
        val st = _state.value
        if (st.activeUri == null) return
        _state.update {
            it.copy(
                clipboardRecipe = st.recipe,
                clipboardSourceName = st.activeName,
            )
        }
        postToast(context.getString(R.string.studio_recipe_copied, st.activeName))
    }

    fun pasteClipboardRecipe(mask: RecipePasteMask) {
        val copied = _state.value.clipboardRecipe ?: return
        if (mask.isEmpty) return
        commitRecipe { current -> mask.apply(current, copied) }
        postToast(context.getString(R.string.studio_recipe_pasted))
    }

    private fun buildCurrentSourceClip(): RecipeSourceClip? {
        val st = _state.value
        val facts = st.facts ?: return null
        return RecipeSourceClip(
            displayName = st.activeName,
            codec = facts.codec,
            width = facts.width,
            height = facts.height,
            fps = st.fps,
            isRaw = st.isRawSource,
            dngMap = lastDngMap.name,
        )
    }

    @Suppress("DEPRECATION")
    private fun appVersionName(): String =
        runCatching {
            context.packageManager.getPackageInfo(context.packageName, 0).versionName
        }.getOrNull().orEmpty()

    fun consumeToast() {
        _state.update { it.copy(toastMessage = null) }
    }

    // ------------------------------------------------------------------ 内部同步与资源清理

    private fun pushRenderParams() {
        val st = _state.value
        val showCropWindow = st.activeTab != StudioToolTab.CROP || st.previewCrop
        renderer.updateParams(
            StudioRenderParams(
                grade = st.recipe.grade,
                clip = st.recipe.clip,
                containerRotationDeg = st.facts?.rotation ?: 0,
                dngMap = lastDngMap,
                lutIntensity = lastLutIntensity,
                previewCrop = showCropWindow,
                splitCompare = st.splitCompare,
                splitX = st.splitX,
                bypassGrade = st.bypassGrade,
                zebraEnabled = st.zebraEnabled,
                falseColorEnabled = st.falseColorEnabled,
                scopeMode = st.scopeMode,
                hdrTransferCode = when {
                    st.facts?.ctrc.equals("smpte2084", true) -> 1
                    st.facts?.ctrc.equals("arib-std-b67", true) -> 2
                    else -> 0
                },
            ),
        )
    }

    private fun syncPlayerPlaybackParams(recipe: EditRecipe) {
        hwPlayer.setTrimRange(recipe.clip.trimStartUs, recipe.clip.trimEndUs)
        hwPlayer.setSpeed(recipe.clip.speed)
        hwPlayer.setAudioAdjust(
            recipe.clip.audioGainDb,
            recipe.clip.audioMute,
            recipe.clip.fadeInMs,
            recipe.clip.fadeOutMs,
            recipe.clip.selectedAudioTracks?.firstOrNull() ?: -1,
        )
        rawPlayer.setTrimRange(recipe.clip.trimStartUs, recipe.clip.trimEndUs)
        rawPlayer.setSpeed(recipe.clip.speed)
    }

    private fun releasePlayers() {
        hwPlayer.release()
        rawPlayer.release()
        usingHwBackend = false
    }

    private fun postToast(msg: String) {
        _state.update {
            it.copy(toastMessage = msg, toastSeq = toastCounter.incrementAndGet())
        }
    }

    override fun onCleared() {
        openJob?.cancel()
        lutLoadJob?.cancel()
        filmstripJob?.cancel()
        waveformJob?.cancel()
        releasePlayers()
        renderer.release()
        filmstripCache.values.forEach { list ->
            list.forEach { bmp -> if (bmp != null && !bmp.isRecycled) bmp.recycle() }
        }
        filmstripCache.clear()
        waveformCache.clear()
        super.onCleared()
    }

    companion object {
        private const val TAG = "StudioVM"
        private const val FILMSTRIP_COUNT = 8
        private const val FILMSTRIP_THUMB_W = 160
        private const val MAX_FILMSTRIP_CACHE = 4
        private const val MIN_TRIM_GAP_US = 200_000L

        private fun isProRes(facts: MediaFacts): Boolean =
            facts.codec.contains("prores", ignoreCase = true)

        fun resolveFps(facts: MediaFacts, fallbackFps: Double = 25.0): Double =
            if (facts.fpsNum > 0 && facts.fpsDen > 0) {
                (facts.fpsNum.toDouble() / facts.fpsDen.toDouble()).coerceIn(1.0, 120.0)
            } else {
                fallbackFps.coerceIn(1.0, 120.0)
            }

        fun resolveDurationUs(facts: MediaFacts, fps: Double): Long {
            if (facts.durationUs > 0L) return facts.durationUs
            val frames = if (facts.frames > 0L) facts.frames else facts.nbFrames
            if (frames > 0L) return ((frames.toDouble() / fps) * 1_000_000.0).roundToLong()
            return 0L
        }

        fun effectiveTrimEndUs(st: StudioUiState): Long {
            val end = st.recipe.clip.trimEndUs
            return if (end > st.recipe.clip.trimStartUs) end else st.durationUs
        }
    }
}
