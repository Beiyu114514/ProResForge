package com.proresforge.app.data

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import com.proresforge.app.engine.AppLog
import com.proresforge.app.engine.FFmpeg
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.Json
import java.io.File
import java.util.Locale
import java.util.UUID
import kotlin.math.abs

/** 画幅裁切比例预设（用于 Studio 构图面板与交互裁切框）。 */
@Serializable
enum class AspectPreset(val ratio: Float?) {
    FREE(null),
    R16_9(16f / 9f),
    R9_16(9f / 16f),
    R4_5(4f / 5f),
    R239_1(2.39f),
    R1_1(1f),
}

/** 归一化裁切框（0..1，位于自动/手动旋转后的显示坐标系）。 */
@Serializable
data class CropRect(
    val x: Float = 0f,
    val y: Float = 0f,
    val w: Float = 1f,
    val h: Float = 1f,
) {
    val isIdentity: Boolean
        get() = x <= 1e-4f && y <= 1e-4f && w >= 1f - 1e-4f && h >= 1f - 1e-4f

    fun normalized(): CropRect {
        val nx = x.coerceIn(0f, 0.95f)
        val ny = y.coerceIn(0f, 0.95f)
        val nw = w.coerceIn(0.05f, 1f - nx)
        val nh = h.coerceIn(0.05f, 1f - ny)
        return CropRect(nx, ny, nw, nh)
    }

    /** 序列化为 strspec.h `crop=x,y,w,h`；恒等返回 null。 */
    fun toSpecValue(): String? {
        val c = normalized()
        if (c.isIdentity) return null
        return String.format(Locale.US, "%.4f,%.4f,%.4f,%.4f", c.x, c.y, c.w, c.h)
    }

    companion object {
        /** 在源画幅 [srcAspect] (w/h) 内居中裁出目标画幅 [targetAspect]。 */
        fun centeredForAspect(srcAspect: Float, targetAspect: Float): CropRect {
            if (srcAspect <= 0f || targetAspect <= 0f) return CropRect()
            return if (srcAspect > targetAspect) {
                val w = (targetAspect / srcAspect).coerceIn(0.05f, 1f)
                CropRect(x = (1f - w) * 0.5f, y = 0f, w = w, h = 1f)
            } else {
                val h = (srcAspect / targetAspect).coerceIn(0.05f, 1f)
                CropRect(x = 0f, y = (1f - h) * 0.5f, w = 1f, h = h)
            }
        }
    }
}

/** 变速模式：RETIME 抽/补帧 + 音频 atempo；CONFORM_FPS 保留全部 RAW 帧直接改写输出帧率（无损慢放）。 */
@Serializable
enum class SpeedMode {
    RETIME,
    CONFORM_FPS,
}

/**
 * 一级调色配方（唯一不可变数据载体；字段顺序与 Rust grade.rs / C++ pf_color_ref.h / GL Shader 一致）。
 *
 * - RAW 源（.mcraw / DNG ZIP）：[exposureEv]/[temperature]/[tint] 在去马赛克后的线性传感器空间
 *   （Apple Log / sRGB OETF 之前）执行，高光拉回还原真实动态范围；
 * - 普通视频（MP4/MOV/ProRes）：经线性化空间 + 工作空间一级调色烘焙为 65^3 复合 LUT。
 */
@Serializable
data class ColorGrade(
    val exposureEv: Float = 0f,   // -4.0 .. +4.0 EV
    val temperature: Float = 0f,  // -100 .. +100
    val tint: Float = 0f,         // -100 .. +100
    val contrast: Float = 0f,     // -100 .. +100
    val pivot: Float = 0.435f,    // 0.10 .. 0.90 (Apple Log 默认 0.435 / Rec.709 0.50)
    val highlights: Float = 0f,   // -100 .. +100
    val shadows: Float = 0f,      // -100 .. +100
    val whites: Float = 0f,       // -100 .. +100
    val blacks: Float = 0f,       // -100 .. +100
    val saturation: Float = 0f,   // -100 .. +100
    val vibrance: Float = 0f,     // -100 .. +100
) {
    val hasLinearPre: Boolean
        get() = abs(exposureEv) > 1e-4f || abs(temperature) > 1e-3f || abs(tint) > 1e-3f

    val hasPrimary: Boolean
        get() = abs(contrast) > 1e-3f ||
            abs(highlights) > 1e-3f ||
            abs(shadows) > 1e-3f ||
            abs(whites) > 1e-3f ||
            abs(blacks) > 1e-3f ||
            abs(saturation) > 1e-3f ||
            abs(vibrance) > 1e-3f

    val isIdentity: Boolean
        get() = !hasLinearPre && !hasPrimary

    fun sanitized(): ColorGrade = ColorGrade(
        exposureEv = clean(exposureEv, -4f, 4f, 0f),
        temperature = clean(temperature, -100f, 100f, 0f),
        tint = clean(tint, -100f, 100f, 0f),
        contrast = clean(contrast, -100f, 100f, 0f),
        pivot = clean(pivot, 0.10f, 0.90f, 0.435f),
        highlights = clean(highlights, -100f, 100f, 0f),
        shadows = clean(shadows, -100f, 100f, 0f),
        whites = clean(whites, -100f, 100f, 0f),
        blacks = clean(blacks, -100f, 100f, 0f),
        saturation = clean(saturation, -100f, 100f, 0f),
        vibrance = clean(vibrance, -100f, 100f, 0f),
    )

    /** 序列化为版本化 `v1,...` spec 串；[includeWhenIdentity]=false 时恒等返回 null。 */
    fun toSpecValue(includeWhenIdentity: Boolean = false): String? {
        val g = sanitized()
        if (!includeWhenIdentity && g.isIdentity) return null
        return String.format(
            Locale.US,
            "v1,%.4f,%.2f,%.2f,%.2f,%.4f,%.2f,%.2f,%.2f,%.2f,%.2f,%.2f",
            g.exposureEv, g.temperature, g.tint,
            g.contrast, g.pivot,
            g.highlights, g.shadows, g.whites, g.blacks,
            g.saturation, g.vibrance
        )
    }

    companion object {
        private fun clean(v: Float, lo: Float, hi: Float, def: Float): Float =
            if (v.isFinite()) v.coerceIn(lo, hi) else def

        fun parseSpec(raw: String?): ColorGrade? {
            if (raw.isNullOrBlank()) return ColorGrade()
            val parts = raw.trim().split(',').map { it.trim() }
            if (parts.size != 12 || parts[0] != "v1") return null
            val vals = FloatArray(11)
            for (i in 0 until 11) {
                val f = parts[i + 1].toFloatOrNull() ?: return null
                if (!f.isFinite()) return null
                vals[i] = f
            }
            return ColorGrade(
                exposureEv = vals[0],
                temperature = vals[1],
                tint = vals[2],
                contrast = vals[3],
                pivot = vals[4],
                highlights = vals[5],
                shadows = vals[6],
                whites = vals[7],
                blacks = vals[8],
                saturation = vals[9],
                vibrance = vals[10],
            ).sanitized()
        }
    }
}

/** 单片段剪辑配方（Trim / 构图裁切旋转拉直 / 变速 / 音频微调）。 */
@Serializable
data class ClipEdit(
    val trimStartUs: Long = 0L,
    val trimEndUs: Long = -1L, // <=0 表示到片尾
    val crop: CropRect = CropRect(),
    val aspectPreset: AspectPreset = AspectPreset.FREE,
    val extraRotateDeg: Int = 0, // 0 / 90 / 180 / 270
    val flipH: Boolean = false,
    val flipV: Boolean = false,
    val straightenDeg: Float = 0f, // -45 .. +45
    val speed: Float = 1f, // 0.25 .. 4.0
    val speedMode: SpeedMode = SpeedMode.RETIME,
    val audioGainDb: Float = 0f, // -24 .. +12
    val audioMute: Boolean = false,
    val fadeInMs: Int = 0,
    val fadeOutMs: Int = 0,
) {
    val normalizedRotateDeg: Int
        get() = (((extraRotateDeg % 360) + 360) % 360).let {
            if (it == 90 || it == 180 || it == 270) it else 0
        }

    val hasTrim: Boolean
        get() = trimStartUs > 0L || trimEndUs > 0L

    val hasCrop: Boolean
        get() = !crop.normalized().isIdentity

    val hasXform: Boolean
        get() = normalizedRotateDeg != 0 || flipH || flipV || abs(straightenDeg) >= 0.01f

    val hasSpeed: Boolean
        get() = abs(speed.coerceIn(0.25f, 4f) - 1f) > 1e-3f

    val hasAudioAdjust: Boolean
        get() = audioMute || abs(audioGainDb) >= 0.05f || fadeInMs > 0 || fadeOutMs > 0

    val isIdentity: Boolean
        get() = !hasTrim && !hasCrop && !hasXform && !hasSpeed && !hasAudioAdjust

    fun trimSpecValue(): String? {
        if (!hasTrim) return null
        val s = trimStartUs.coerceAtLeast(0L)
        val e = if (trimEndUs > s) trimEndUs else 0L
        if (s == 0L && e == 0L) return null
        return "$s,$e"
    }

    fun cropSpecValue(): String? = crop.toSpecValue()

    fun xformSpecValue(): String? {
        if (!hasXform) return null
        val rot = normalizedRotateDeg
        val fh = if (flipH) 1 else 0
        val fv = if (flipV) 1 else 0
        val st = straightenDeg.coerceIn(-45f, 45f)
        return String.format(Locale.US, "%d,%d,%d,%.2f", rot, fh, fv, st)
    }

    fun speedSpecValue(): String? {
        if (!hasSpeed) return null
        val f = speed.coerceIn(0.25f, 4f)
        val mode = if (speedMode == SpeedMode.CONFORM_FPS) "conform" else "retime"
        return String.format(Locale.US, "%.3f,%s", f, mode)
    }

    fun audioGainSpecValue(): String? {
        if (audioMute) return null
        val db = audioGainDb.coerceIn(-24f, 12f)
        val fi = fadeInMs.coerceIn(0, 15_000)
        val fo = fadeOutMs.coerceIn(0, 15_000)
        if (abs(db) < 0.05f && fi == 0 && fo == 0) return null
        return String.format(Locale.US, "%.2f,%d,%d", db, fi, fo)
    }
}

/** 单片段完整编辑 + 调色配方（不可变；可序列化入 HistoryItem 与批量同步）。 */
@Serializable
data class EditRecipe(
    val clip: ClipEdit = ClipEdit(),
    val grade: ColorGrade = ColorGrade(),
) {
    val isIdentity: Boolean
        get() = clip.isIdentity && grade.isIdentity

    /** 批量同步调色与构图到其他片段时，保留目标片段各自的 Trim 区间。 */
    fun applyLookAndFramingFrom(source: EditRecipe): EditRecipe = copy(
        clip = clip.copy(
            crop = source.clip.crop,
            aspectPreset = source.clip.aspectPreset,
            extraRotateDeg = source.clip.extraRotateDeg,
            flipH = source.clip.flipH,
            flipV = source.clip.flipV,
            straightenDeg = source.clip.straightenDeg,
            audioGainDb = source.clip.audioGainDb,
            audioMute = source.clip.audioMute,
            fadeInMs = source.clip.fadeInMs,
            fadeOutMs = source.clip.fadeOutMs,
        ),
        grade = source.grade,
    )
}

/** 轻量不可变 Undo / Redo 历史栈（StudioViewModel 驱动）。 */
class EditHistoryStack(
    initial: EditRecipe = EditRecipe(),
    private val maxDepth: Int = 64,
) {
    private val undoStack = ArrayDeque<EditRecipe>()
    private val redoStack = ArrayDeque<EditRecipe>()
    var current: EditRecipe = initial
        private set

    val canUndo: Boolean get() = undoStack.isNotEmpty()
    val canRedo: Boolean get() = redoStack.isNotEmpty()

    /** 提交一次新状态（与当前相同则忽略；清空 redo 栈）。 */
    fun commit(next: EditRecipe): EditRecipe {
        if (next == current) return current
        undoStack.addLast(current)
        while (undoStack.size > maxDepth) undoStack.removeFirst()
        redoStack.clear()
        current = next
        return current
    }

    /** 连续滑条拖动时原地预览（不刷爆历史栈）；松手后再调 [commitSnapshot]。 */
    fun preview(next: EditRecipe): EditRecipe {
        current = next
        return current
    }

    /** 从拖动前保存的基准快照提交一次撤销节点。 */
    fun commitFromSnapshot(beforeDrag: EditRecipe, afterDrag: EditRecipe): EditRecipe {
        if (beforeDrag == afterDrag) {
            current = afterDrag
            return current
        }
        undoStack.addLast(beforeDrag)
        while (undoStack.size > maxDepth) undoStack.removeFirst()
        redoStack.clear()
        current = afterDrag
        return current
    }

    fun undo(): EditRecipe {
        if (undoStack.isEmpty()) return current
        redoStack.addLast(current)
        current = undoStack.removeLast()
        return current
    }

    fun redo(): EditRecipe {
        if (redoStack.isEmpty()) return current
        undoStack.addLast(current)
        current = redoStack.removeLast()
        return current
    }

    fun reset(recipe: EditRecipe = EditRecipe()) {
        undoStack.clear()
        redoStack.clear()
        current = recipe
    }
}

/** 用户保存或内置的调色预设。 */
@Serializable
data class GradePreset(
    val id: String,
    val name: String,
    val grade: ColorGrade,
    val lutName: String? = null,
    val lutPath: String? = null,
    val lutIntensity: Float = 1f,
    val builtIn: Boolean = false,
    val createdAt: Long = 0L,
)

/**
 * 调色预设持久化仓库（filesDir/grade_presets.json），含内置电影预设与原子落盘。
 */
class GradePresetStore internal constructor(private val file: File) {

    constructor(context: Context) : this(File(context.applicationContext.filesDir, "grade_presets.json"))

    private val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
    }
    private val listSerializer = ListSerializer(GradePreset.serializer())
    private val mutex = Mutex()
    private var loaded = false

    private val _presets = MutableStateFlow<List<GradePreset>>(BUILT_IN_PRESETS)
    val presets: StateFlow<List<GradePreset>> = _presets.asStateFlow()

    suspend fun load(): List<GradePreset> = withContext(Dispatchers.IO) {
        mutex.withLock {
            loadLocked()
            _presets.value
        }
    }

    suspend fun saveUserPreset(
        name: String,
        grade: ColorGrade,
        lutName: String? = null,
        lutPath: String? = null,
        lutIntensity: Float = 1f,
    ): GradePreset = withContext(Dispatchers.IO) {
        val cleanName = name.trim().ifEmpty { "Preset" }.take(40)
        val item = GradePreset(
            id = UUID.randomUUID().toString(),
            name = cleanName,
            grade = grade.sanitized(),
            lutName = lutName,
            lutPath = lutPath,
            lutIntensity = lutIntensity.coerceIn(0f, 1f),
            builtIn = false,
            createdAt = System.currentTimeMillis(),
        )
        mutex.withLock {
            loadLocked()
            val userList = listOf(item) + _presets.value.filterNot { it.builtIn }
            writeLocked(userList.take(MAX_USER_PRESETS))
            _presets.value = userList.take(MAX_USER_PRESETS) + BUILT_IN_PRESETS
        }
        item
    }

    suspend fun deleteUserPreset(id: String) = withContext(Dispatchers.IO) {
        mutex.withLock {
            loadLocked()
            val userList = _presets.value.filterNot { it.builtIn || it.id == id }
            writeLocked(userList)
            _presets.value = userList + BUILT_IN_PRESETS
        }
    }

    private fun loadLocked() {
        if (loaded) return
        loaded = true
        if (!file.isFile) {
            _presets.value = BUILT_IN_PRESETS
            return
        }
        val user = try {
            json.decodeFromString(listSerializer, file.readText())
                .filterNot { it.builtIn }
                .take(MAX_USER_PRESETS)
        } catch (e: Exception) {
            AppLog.w(TAG, "grade_presets.json 解析失败，忽略坏档: ${e.message}")
            emptyList()
        }
        _presets.value = user + BUILT_IN_PRESETS
    }

    private fun writeLocked(userPresets: List<GradePreset>) {
        val tmp = File(file.parentFile, file.name + ".tmp")
        try {
            file.parentFile?.let { if (!it.exists()) it.mkdirs() }
            tmp.writeText(json.encodeToString(listSerializer, userPresets))
            if (!tmp.renameTo(file)) {
                if (file.exists()) file.delete()
                tmp.renameTo(file)
            }
        } catch (e: Exception) {
            AppLog.e(TAG, "grade_presets.json 写入失败: ${e.message}", e)
            runCatching { if (tmp.exists()) tmp.delete() }
        }
    }

    companion object {
        private const val TAG = "GradePresetStore"
        private const val MAX_USER_PRESETS = 64

        val BUILT_IN_PRESETS: List<GradePreset> = listOf(
            GradePreset(
                id = "builtin-raw-filmic",
                name = "MotionCam Filmic",
                grade = ColorGrade(
                    exposureEv = 0.15f,
                    temperature = 6f,
                    contrast = 22f,
                    pivot = 0.435f,
                    highlights = -28f,
                    shadows = 18f,
                    whites = 6f,
                    blacks = -6f,
                    saturation = 8f,
                    vibrance = 14f,
                ),
                builtIn = true,
            ),
            GradePreset(
                id = "builtin-highlight-roll",
                name = "Highlight Recovery",
                grade = ColorGrade(
                    exposureEv = -0.35f,
                    contrast = 10f,
                    pivot = 0.435f,
                    highlights = -55f,
                    shadows = 32f,
                    whites = -10f,
                    vibrance = 10f,
                ),
                builtIn = true,
            ),
            GradePreset(
                id = "builtin-golden-warm",
                name = "Warm Cinema",
                grade = ColorGrade(
                    temperature = 24f,
                    tint = 4f,
                    contrast = 18f,
                    pivot = 0.45f,
                    highlights = -18f,
                    shadows = 12f,
                    saturation = 6f,
                    vibrance = 18f,
                ),
                builtIn = true,
            ),
            GradePreset(
                id = "builtin-noir-bw",
                name = "Noir Monochrome",
                grade = ColorGrade(
                    contrast = 38f,
                    pivot = 0.46f,
                    highlights = -15f,
                    shadows = -12f,
                    whites = 15f,
                    blacks = -18f,
                    saturation = -100f,
                ),
                builtIn = true,
            ),
        )
    }
}

/** 导出 `.cube` 3D LUT 时的输入色彩空间（与 Rust `PrfRsGradeInputSpace` 一一对应）。 */
enum class CubeExportSpace(val nativeCode: Int) {
    /** 仅导出工作空间一级调色 + 基础 LUT（跳过线性 EV/WB）。 */
    WORKING_ONLY(0),
    /** 标准 Rec.709 / sRGB 视频空间。 */
    SRGB_GAMMA(1),
    /** Apple Log 空间（MotionCam RAW / DaVinci Resolve Apple Log 工作流推荐）。 */
    APPLE_LOG(2),
}

/** SAF 自定义 `.cube` LUT 导出助手（经 Rust `prf_rs_bake_cube_lut_to_fd` 直写目标 fd）。 */
object CubeLutExporter {
    suspend fun exportToUri(
        resolver: ContentResolver,
        outUri: Uri,
        grade: ColorGrade,
        baseLutPath: String?,
        lutIntensity: Float,
        space: CubeExportSpace,
        gridSize: Int,
        title: String,
    ): Result<Unit> = withContext(Dispatchers.IO) {
        val outFd = FFmpeg.createOutFd(outUri, resolver)
            ?: return@withContext Result.failure(IllegalStateException("Cannot open output document"))
        val spec = grade.toSpecValue(includeWhenIdentity = true) ?: ""
        try {
            val rc = FFmpeg.nativeBakeCubeLut(
                grade = spec,
                baseLutPath = baseLutPath,
                lutInt = lutIntensity.coerceIn(0f, 1f).toDouble(),
                inputSpace = space.nativeCode,
                gridSize = gridSize,
                title = title,
                outFd = outFd,
            )
            if (rc == 0) {
                Result.success(Unit)
            } else {
                Result.failure(IllegalStateException("nativeBakeCubeLut failed (rc=$rc)"))
            }
        } catch (t: Throwable) {
            if (t is UnsatisfiedLinkError) {
                runCatching { android.os.ParcelFileDescriptor.adoptFd(outFd).close() }
            }
            Result.failure(t)
        }
    }
}
