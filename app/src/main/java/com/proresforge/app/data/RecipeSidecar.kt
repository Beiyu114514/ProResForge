package com.proresforge.app.data

import android.content.ContentResolver
import android.net.Uri
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileInputStream
import java.security.MessageDigest

/** `.cube` 导出元信息（随配方边车一并记录，便于跨设备追溯网格精度与输入色彩空间）。 */
@Serializable
data class RecipeCubeMeta(
    val gridSize: Int = 33,
    val space: String = CubeExportSpace.APPLE_LOG.name,
    val mergedBaseLut: Boolean = false,
)

/**
 * 基础 3D LUT 引用元数据（**绝不包含**本机绝对路径或 `content://` URI，仅保留标题/尺寸/强度/SHA-256 指纹）。
 */
@Serializable
data class RecipeLutRef(
    val title: String? = null,
    val size: Int? = null,
    val intensity: Float = 1f,
    val sha256: String? = null,
)

/** 去 PII 的源素材摘要（仅显示名、编码、尺寸、帧率、RAW 标识与映射空间）。 */
@Serializable
data class RecipeSourceClip(
    val displayName: String = "",
    val codec: String = "",
    val width: Int = 0,
    val height: Int = 0,
    val fps: Double = 0.0,
    val isRaw: Boolean = false,
    val dngMap: String = DngMap.NONE.name,
)

/**
 * ProResForge 无损可编辑配方边车（`.recipe.json`，Schema v1）。
 * 与同名 `.cube` 3D LUT 成对导出，支持跨设备分享、再次编辑与跨片段复用。
 */
@Serializable
data class RecipeSidecar(
    val schemaVersion: Int = CURRENT_SCHEMA_VERSION,
    val appVersion: String = "",
    val createdAt: Long = 0L,
    val name: String = "",
    val cubeFile: String? = null,
    val cubeMeta: RecipeCubeMeta? = null,
    val lut: RecipeLutRef? = null,
    val sourceClip: RecipeSourceClip? = null,
    val recipe: EditRecipe = EditRecipe(),
) {
    /** 边界清洗，确保外部导入的 JSON 不会将 NaN / 越界值传入渲染、转码或 UI。 */
    fun sanitized(): RecipeSidecar = copy(
        name = name.trim().take(MAX_NAME_CHARS),
        cubeFile = cubeFile?.trim()?.takeIf { it.isNotEmpty() }?.substringAfterLast('/')?.substringAfterLast('\\'),
        cubeMeta = cubeMeta?.let {
            it.copy(
                gridSize = if (it.gridSize == 65) 65 else 33,
                space = it.space.trim().ifEmpty { CubeExportSpace.SRGB_GAMMA.name },
            )
        },
        lut = lut?.let {
            it.copy(
                title = it.title?.trim()?.take(MAX_NAME_CHARS)?.takeIf { t -> t.isNotEmpty() },
                size = it.size?.takeIf { sz -> sz in 2..256 },
                intensity = if (it.intensity.isFinite()) it.intensity.coerceIn(0f, 1f) else 1f,
                sha256 = it.sha256?.trim()?.lowercase()?.takeIf { h -> h.length == 64 && h.all { c -> c in '0'..'9' || c in 'a'..'f' } },
            )
        },
        sourceClip = sourceClip?.let {
            it.copy(
                displayName = it.displayName.trim().take(120),
                codec = it.codec.trim().take(32),
                width = it.width.coerceIn(0, 32768),
                height = it.height.coerceIn(0, 32768),
                fps = if (it.fps.isFinite()) it.fps.coerceIn(0.0, 240.0) else 0.0,
            )
        },
        recipe = EditRecipe(
            clip = recipe.clip.sanitized(),
            grade = recipe.grade.sanitized(),
        ),
    )

    companion object {
        const val CURRENT_SCHEMA_VERSION = 1
        const val FILE_EXT = "recipe.json"
        const val CUBE_EXT = "cube"
        const val MAX_JSON_BYTES = 512 * 1024
        private const val MAX_NAME_CHARS = 80
    }
}

/** 跨片段粘贴/导入时的属性选择掩码（默认复制调色 + 构图 + 音频，保留目标片段独立 Trim 与变速）。 */
data class RecipePasteMask(
    val grade: Boolean = true,
    val framing: Boolean = true,
    val audio: Boolean = true,
    val speed: Boolean = false,
    val trim: Boolean = false,
) {
    val isEmpty: Boolean
        get() = !grade && !framing && !audio && !speed && !trim

    /** 按掩码将 [source] 的选定属性安全合并进 [target]。 */
    fun apply(target: EditRecipe, source: EditRecipe): EditRecipe {
        val srcClip = source.clip.sanitized()
        val dstClip = target.clip.sanitized()
        val mergedClip = dstClip.copy(
            trimStartUs = if (trim) srcClip.trimStartUs else dstClip.trimStartUs,
            trimEndUs = if (trim) srcClip.trimEndUs else dstClip.trimEndUs,
            crop = if (framing) srcClip.crop else dstClip.crop,
            aspectPreset = if (framing) srcClip.aspectPreset else dstClip.aspectPreset,
            extraRotateDeg = if (framing) srcClip.extraRotateDeg else dstClip.extraRotateDeg,
            flipH = if (framing) srcClip.flipH else dstClip.flipH,
            flipV = if (framing) srcClip.flipV else dstClip.flipV,
            straightenDeg = if (framing) srcClip.straightenDeg else dstClip.straightenDeg,
            speed = if (speed) srcClip.speed else dstClip.speed,
            speedMode = if (speed) srcClip.speedMode else dstClip.speedMode,
            audioGainDb = if (audio) srcClip.audioGainDb else dstClip.audioGainDb,
            audioMute = if (audio) srcClip.audioMute else dstClip.audioMute,
            fadeInMs = if (audio) srcClip.fadeInMs else dstClip.fadeInMs,
            fadeOutMs = if (audio) srcClip.fadeOutMs else dstClip.fadeOutMs,
            selectedAudioTracks = if (audio) srcClip.selectedAudioTracks else dstClip.selectedAudioTracks,
            tonemapHable = if (grade) srcClip.tonemapHable else dstClip.tonemapHable,
            fxVignette = if (grade) srcClip.fxVignette else dstClip.fxVignette,
            fxGrain = if (grade) srcClip.fxGrain else dstClip.fxGrain,
            fxSharpen = if (grade) srcClip.fxSharpen else dstClip.fxSharpen,
        ).sanitized()
        val mergedGrade = if (grade) source.grade.sanitized() else target.grade.sanitized()
        return EditRecipe(clip = mergedClip, grade = mergedGrade)
    }
}

/** 导入边车时对基础 LUT 匹配状态的检测结果。 */
enum class LutMatchStatus {
    NONE,
    MATCHED,
    MISSING_OR_DIFFERENT,
}

/** 纯 Kotlin 配方边车 JSON 编解码与校验器（零 Android 依赖，可直接 JVM 单测）。 */
object RecipeSidecarCodec {
    private val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
        prettyPrint = true
    }

    fun encode(sidecar: RecipeSidecar): String =
        json.encodeToString(RecipeSidecar.serializer(), sidecar.sanitized())

    fun decode(raw: String): Result<RecipeSidecar> {
        val bytes = raw.toByteArray(Charsets.UTF_8)
        if (bytes.isEmpty()) {
            return Result.failure(IllegalArgumentException("Empty recipe JSON"))
        }
        if (bytes.size > RecipeSidecar.MAX_JSON_BYTES) {
            return Result.failure(IllegalArgumentException("Recipe JSON exceeds size limit"))
        }
        return runCatching {
            val parsed = json.decodeFromString(RecipeSidecar.serializer(), raw)
            if (parsed.schemaVersion !in 1..RecipeSidecar.CURRENT_SCHEMA_VERSION) {
                throw IllegalArgumentException(
                    "Unsupported schemaVersion=${parsed.schemaVersion} (max ${RecipeSidecar.CURRENT_SCHEMA_VERSION})",
                )
            }
            parsed.sanitized()
        }
    }

    fun checkLutMatch(lutRef: RecipeLutRef?, activeLutSha256: String?): LutMatchStatus {
        if (lutRef == null || (lutRef.sha256.isNullOrBlank() && lutRef.title.isNullOrBlank())) {
            return LutMatchStatus.NONE
        }
        if (!lutRef.sha256.isNullOrBlank() && !activeLutSha256.isNullOrBlank()) {
            return if (lutRef.sha256.equals(activeLutSha256, ignoreCase = true)) {
                LutMatchStatus.MATCHED
            } else {
                LutMatchStatus.MISSING_OR_DIFFERENT
            }
        }
        return LutMatchStatus.MISSING_OR_DIFFERENT
    }
}

/** 双文件边车（`.cube` + `.recipe.json`）导出结果。 */
data class SidecarPairExportResult(
    val cubeName: String,
    val jsonName: String,
    val cubeUri: Uri,
    val jsonUri: Uri,
)

/** SAF 配方边车导出与读取助手。 */
object RecipeSidecarExporter {

    /** 计算本地暂存 LUT 的 SHA-256（十六进制小写）；文件不存在或读取失败返回 null。 */
    fun sha256OfFile(path: String?): String? {
        if (path.isNullOrBlank()) return null
        val file = File(path)
        if (!file.isFile) return null
        return runCatching {
            val md = MessageDigest.getInstance("SHA-256")
            FileInputStream(file).use { ins ->
                val buf = ByteArray(16 * 1024)
                while (true) {
                    val n = ins.read(buf)
                    if (n <= 0) break
                    md.update(buf, 0, n)
                }
            }
            buildString(64) {
                for (b in md.digest()) {
                    val v = b.toInt() and 0xFF
                    append("0123456789abcdef"[v ushr 4])
                    append("0123456789abcdef"[v and 0x0F])
                }
            }
        }.getOrNull()
    }

    /** 将独立 `.recipe.json` 写入 SAF 文档 URI。 */
    suspend fun exportJsonToUri(
        resolver: ContentResolver,
        outUri: Uri,
        sidecar: RecipeSidecar,
    ): Result<Unit> = withContext(Dispatchers.IO) {
        val text = runCatching { RecipeSidecarCodec.encode(sidecar) }
            .getOrElse { return@withContext Result.failure(it) }
        runCatching {
            val out = resolver.openOutputStream(outUri, "wt")
                ?: throw IllegalStateException("Cannot open output stream for recipe JSON")
            out.use {
                it.write(text.toByteArray(Charsets.UTF_8))
                it.flush()
            }
        }
    }

    /** 从 SAF 文档 URI 安全读取并校验 `.recipe.json`（带字节上限保护）。 */
    suspend fun readSidecarFromUri(
        resolver: ContentResolver,
        uri: Uri,
    ): Result<RecipeSidecar> = withContext(Dispatchers.IO) {
        val text = runCatching {
            val ins = resolver.openInputStream(uri)
                ?: throw IllegalStateException("Cannot open recipe JSON")
            ins.use { input ->
                val out = ByteArrayOutputStream()
                val buf = ByteArray(8192)
                var total = 0
                while (true) {
                    val n = input.read(buf)
                    if (n <= 0) break
                    total += n
                    if (total > RecipeSidecar.MAX_JSON_BYTES) {
                        throw IllegalArgumentException("Recipe JSON exceeds size limit")
                    }
                    out.write(buf, 0, n)
                }
                out.toString(Charsets.UTF_8.name())
            }
        }.getOrElse { return@withContext Result.failure(it) }
        RecipeSidecarCodec.decode(text)
    }

    /**
     * 成对导出 `<stem>.cube` + `<stem>.recipe.json` 至 [outputDir]（若 [targetTreeUri] 非空则写入指定目录）。
     * 任一步失败或取消时自动回删已创建的文档，保证不残留半套边车文件。
     */
    suspend fun exportPairToDir(
        resolver: ContentResolver,
        outputDir: OutputDir,
        targetTreeUri: Uri?,
        title: String,
        gridSize: Int,
        space: CubeExportSpace,
        mergeBaseLut: Boolean,
        baseLutPath: String?,
        lutTitle: String?,
        lutSize: Int?,
        lutIntensity: Float,
        recipe: EditRecipe,
        sourceClip: RecipeSourceClip?,
        appVersion: String,
    ): Result<SidecarPairExportResult> = withContext(Dispatchers.IO) {
        val exts = listOf(RecipeSidecar.CUBE_EXT, RecipeSidecar.FILE_EXT)
        val docs = if (targetTreeUri != null) {
            outputDir.outputPairedDocsIn(targetTreeUri, title, exts)
        } else {
            outputDir.outputPairedDocsFor(title, exts)
        } ?: return@withContext Result.failure(IllegalStateException("Cannot create paired sidecar files"))
        val cubeDoc = docs[0]
        val jsonDoc = docs[1]

        try {
            val cubeRes = CubeLutExporter.exportToUri(
                resolver = resolver,
                outUri = cubeDoc.uri,
                grade = recipe.grade,
                baseLutPath = if (mergeBaseLut) baseLutPath else null,
                lutIntensity = if (mergeBaseLut) lutIntensity else 1f,
                space = space,
                gridSize = gridSize,
                title = title,
            )
            if (cubeRes.isFailure) {
                withContext(NonCancellable) { outputDir.deleteCreated(docs) }
                return@withContext Result.failure(cubeRes.exceptionOrNull() ?: IllegalStateException("Cube export failed"))
            }

            val lutRef = if (!baseLutPath.isNullOrBlank()) {
                RecipeLutRef(
                    title = lutTitle,
                    size = lutSize,
                    intensity = lutIntensity.coerceIn(0f, 1f),
                    sha256 = sha256OfFile(baseLutPath),
                )
            } else {
                null
            }
            val sidecar = RecipeSidecar(
                schemaVersion = RecipeSidecar.CURRENT_SCHEMA_VERSION,
                appVersion = appVersion,
                createdAt = System.currentTimeMillis(),
                name = title.trim().ifEmpty { "ProResForge_Look" },
                cubeFile = cubeDoc.name,
                cubeMeta = RecipeCubeMeta(
                    gridSize = if (gridSize == 65) 65 else 33,
                    space = space.name,
                    mergedBaseLut = mergeBaseLut && !baseLutPath.isNullOrBlank(),
                ),
                lut = lutRef,
                sourceClip = sourceClip,
                recipe = recipe,
            )
            val jsonRes = exportJsonToUri(resolver, jsonDoc.uri, sidecar)
            if (jsonRes.isFailure) {
                withContext(NonCancellable) { outputDir.deleteCreated(docs) }
                return@withContext Result.failure(jsonRes.exceptionOrNull() ?: IllegalStateException("JSON export failed"))
            }
            Result.success(
                SidecarPairExportResult(
                    cubeName = cubeDoc.name,
                    jsonName = jsonDoc.name,
                    cubeUri = cubeDoc.uri,
                    jsonUri = jsonDoc.uri,
                ),
            )
        } catch (ce: CancellationException) {
            withContext(NonCancellable) { outputDir.deleteCreated(docs) }
            throw ce
        } catch (t: Throwable) {
            withContext(NonCancellable) { outputDir.deleteCreated(docs) }
            Result.failure(t)
        }
    }
}
