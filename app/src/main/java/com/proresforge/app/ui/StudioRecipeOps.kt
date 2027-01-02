// StudioRecipeOps.kt — 由 StudioViewModel.kt 拆出的配方编辑/历史/预设扩展函数。
// 同包扩展函数通过 internal 成员访问 ViewModel 状态(模块内可见),调用方式不变:vm.toggleFlipH()。
package com.proresforge.app.ui

import androidx.lifecycle.viewModelScope
import com.proresforge.app.R
import com.proresforge.app.data.AspectPreset
import com.proresforge.app.data.ClipEdit
import com.proresforge.app.data.ColorGrade
import com.proresforge.app.data.CropRect
import com.proresforge.app.data.EditHistoryStack
import com.proresforge.app.data.EditRecipe
import com.proresforge.app.data.GradePreset
import com.proresforge.app.data.PresetLutStatus
import com.proresforge.app.data.RecipePasteMask
import com.proresforge.app.data.SpeedMode
import com.proresforge.app.engine.AppLog
import com.proresforge.app.studio.ScopeMode
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

// ------------------------------------------------------------------ 调色 & 剪辑配方更新

internal fun StudioViewModel.beginSliderDrag() {
    if (dragBeforeSnapshot == null) {
        dragBeforeSnapshot = _state.value.recipe
    }
}

internal fun StudioViewModel.previewGrade(transform: (ColorGrade) -> ColorGrade) {
    val uri = _state.value.activeUri ?: return
    val stack = historyByUri.getOrPut(uri) { EditHistoryStack(_state.value.recipe) }
    val next = _state.value.recipe.copy(grade = transform(_state.value.recipe.grade).sanitized())
    stack.preview(next)
    _state.update { it.copy(recipe = next) }
    pushRenderParams()
}

internal fun StudioViewModel.previewClip(transform: (ClipEdit) -> ClipEdit) {
    val uri = _state.value.activeUri ?: return
    val stack = historyByUri.getOrPut(uri) { EditHistoryStack(_state.value.recipe) }
    val next = _state.value.recipe.copy(clip = transform(_state.value.recipe.clip))
    stack.preview(next)
    _state.update { it.copy(recipe = next) }
    syncPlayerPlaybackParams(next)
    pushRenderParams()
}

internal fun StudioViewModel.commitSliderDrag() {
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

internal fun StudioViewModel.commitGrade(transform: (ColorGrade) -> ColorGrade) {
    commitRecipe { it.copy(grade = transform(it.grade).sanitized()) }
}

internal fun StudioViewModel.commitClip(transform: (ClipEdit) -> ClipEdit) {
    commitRecipe { it.copy(clip = transform(it.clip)) }
}

internal fun StudioViewModel.commitRecipe(transform: (EditRecipe) -> EditRecipe) {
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

internal fun StudioViewModel.undo() {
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

internal fun StudioViewModel.redo() {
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

internal fun StudioViewModel.resetGrade() {
    commitGrade { ColorGrade() }
}

internal fun StudioViewModel.resetFraming() {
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

internal fun StudioViewModel.setTrimInAtPlayhead() {
    val st = _state.value
    val cur = st.positionUs
    val end = StudioViewModel.effectiveTrimEndUs(st)
    val clampedIn = cur.coerceIn(0L, (end - StudioViewModel.MIN_TRIM_GAP_US).coerceAtLeast(0L))
    commitClip { it.copy(trimStartUs = clampedIn) }
}

internal fun StudioViewModel.setTrimOutAtPlayhead() {
    val st = _state.value
    val cur = st.positionUs
    val start = st.recipe.clip.trimStartUs
    val dur = st.durationUs
    val clampedOut = cur.coerceIn((start + StudioViewModel.MIN_TRIM_GAP_US).coerceAtMost(dur), dur)
    val storedOut = if (dur > 0L && clampedOut >= dur - 20_000L) -1L else clampedOut
    commitClip { it.copy(trimEndUs = storedOut) }
}

internal fun StudioViewModel.clearTrim() {
    commitClip { it.copy(trimStartUs = 0L, trimEndUs = -1L) }
}

internal fun StudioViewModel.setAspectPreset(preset: AspectPreset) {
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

internal fun StudioViewModel.rotate90() {
    commitClip { it.copy(extraRotateDeg = (it.normalizedRotateDeg + 90) % 360) }
}

internal fun StudioViewModel.toggleFlipH() {
    commitClip { it.copy(flipH = !it.flipH) }
}

internal fun StudioViewModel.toggleFlipV() {
    commitClip { it.copy(flipV = !it.flipV) }
}

internal fun StudioViewModel.setSpeed(speed: Float) {
    commitClip { it.copy(speed = speed.coerceIn(0.25f, 4f)) }
}

internal fun StudioViewModel.setSpeedMode(mode: SpeedMode) {
    commitClip { it.copy(speedMode = mode) }
}

// ------------------------------------------------------------------ 视口与工具切换

internal fun StudioViewModel.setToolTab(tab: StudioToolTab) {
    _state.update {
        it.copy(
            activeTab = tab,
            previewCrop = if (tab == StudioToolTab.CROP) false else true,
        )
    }
    pushRenderParams()
}

internal fun StudioViewModel.cycleScopeMode() {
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

internal fun StudioViewModel.toggleZebra() {
    _state.update { it.copy(zebraEnabled = !it.zebraEnabled, falseColorEnabled = if (!it.zebraEnabled) false else it.falseColorEnabled) }
    pushRenderParams()
}

internal fun StudioViewModel.toggleFalseColor() {
    _state.update { it.copy(falseColorEnabled = !it.falseColorEnabled, zebraEnabled = if (!it.falseColorEnabled) false else it.zebraEnabled) }
    pushRenderParams()
}

internal fun StudioViewModel.toggleSplitCompare() {
    _state.update { it.copy(splitCompare = !it.splitCompare) }
    pushRenderParams()
}

internal fun StudioViewModel.setSplitX(x: Float) {
    _state.update { it.copy(splitX = x.coerceIn(0.06f, 0.94f)) }
    pushRenderParams()
}

internal fun StudioViewModel.setBypassGrade(bypass: Boolean) {
    if (_state.value.bypassGrade == bypass) return
    _state.update { it.copy(bypassGrade = bypass) }
    pushRenderParams()
}

internal fun StudioViewModel.togglePreviewCrop() {
    _state.update { it.copy(previewCrop = !it.previewCrop) }
    pushRenderParams()
}

// ------------------------------------------------------------------ 调色预设 & 导出 .cube

internal fun StudioViewModel.applyPreset(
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

internal fun StudioViewModel.saveUserPreset(name: String, lutName: String?, lutPath: String?, lutIntensity: Float) {
    val grade = _state.value.recipe.grade
    viewModelScope.launch {
        runCatching { presetStore.saveUserPreset(name, grade, lutName, lutPath, lutIntensity) }
            .onSuccess { saved -> postToast(context.getString(R.string.studio_preset_saved, saved.name)) }
            .onFailure { AppLog.w(StudioViewModel.TAG, "保存预设失败: ${it.message}") }
    }
}

internal fun StudioViewModel.deleteUserPreset(preset: GradePreset, onDeleted: (() -> Unit)? = null) {
    if (preset.builtIn) return
    viewModelScope.launch {
        val ok = presetStore.deleteUserPreset(preset.id)
        if (ok) {
            onDeleted?.invoke()
            postToast(context.getString(R.string.studio_preset_deleted, preset.name))
        } else {
            AppLog.w(StudioViewModel.TAG, "删除预设写盘失败: ${preset.id}")
        }
    }
}


internal fun StudioViewModel.copyActiveRecipe() {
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

internal fun StudioViewModel.pasteClipboardRecipe(mask: RecipePasteMask) {
    val copied = _state.value.clipboardRecipe ?: return
    if (mask.isEmpty) return
    commitRecipe { current -> mask.apply(current, copied) }
    postToast(context.getString(R.string.studio_recipe_pasted))
}


internal fun StudioViewModel.consumeToast() {
    _state.update { it.copy(toastMessage = null) }
}
