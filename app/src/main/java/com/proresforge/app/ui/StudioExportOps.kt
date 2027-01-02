// StudioExportOps.kt — 由 StudioViewModel.kt 拆出的 .cube / Recipe Sidecar 导出与导入扩展函数。
package com.proresforge.app.ui

import android.net.Uri
import androidx.lifecycle.viewModelScope
import com.proresforge.app.R
import com.proresforge.app.data.CubeExportSpace
import com.proresforge.app.data.CubeLutExporter
import com.proresforge.app.data.LutMatchStatus
import com.proresforge.app.data.OutputDir
import com.proresforge.app.data.RecipeLutRef
import com.proresforge.app.data.RecipePasteMask
import com.proresforge.app.data.RecipeSidecar
import com.proresforge.app.data.RecipeSidecarCodec
import com.proresforge.app.data.RecipeSidecarExporter
import com.proresforge.app.data.RecipeSourceClip
import com.proresforge.app.data.StagedLut
import com.proresforge.app.engine.AppLog
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

internal fun StudioViewModel.exportCubeLut(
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

internal fun StudioViewModel.exportRecipeSidecarPair(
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

internal fun StudioViewModel.exportRecipeJsonOnly(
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

internal fun StudioViewModel.importRecipeJson(uri: Uri, activeLutPath: String?) {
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

internal fun StudioViewModel.dismissImportedSidecar() {
    _state.update {
        it.copy(
            pendingImportedSidecar = null,
            pendingImportedLutMatch = LutMatchStatus.NONE,
        )
    }
}

internal fun StudioViewModel.applyImportedSidecarToCurrent(mask: RecipePasteMask) {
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

internal fun StudioViewModel.saveImportedSidecarAsPreset(name: String) {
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
            AppLog.w(StudioViewModel.TAG, "导入边车另存预设失败: ${it.message}")
        }
    }
}


private fun StudioViewModel.buildCurrentSourceClip(): RecipeSourceClip? {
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
private fun StudioViewModel.appVersionName(): String =
    runCatching {
        context.packageManager.getPackageInfo(context.packageName, 0).versionName
    }.getOrNull().orEmpty()
