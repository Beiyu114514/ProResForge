// StudioPanelsColor — 由 StudioScreen.kt 按界面职责拆分的 Studio 组件(同一包 ui,跨文件符号为 internal)。
package com.proresforge.app.ui

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import com.proresforge.app.R
import com.proresforge.app.data.CurvePoint
import com.proresforge.app.data.DngColorMode
import com.proresforge.app.data.DngMap
import com.proresforge.app.data.DngQuality
import com.proresforge.app.data.ToneCurve
import com.proresforge.app.data.ToneCurves
import com.proresforge.app.data.WheelValue
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import java.util.Locale
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.min

@Composable
internal fun RawDevelopPanel(
    state: StudioUiState,
    homeState: HomeViewModel.HomeUiState,
    studioVm: StudioViewModel,
    homeVm: HomeViewModel,
) {
    val g = state.recipe.grade
    InlineAlertBanner(
        message = stringResource(R.string.studio_raw_linear_hint),
        tone = BadgeTone.INFO,
        iconRes = R.drawable.ic_raw_dng,
    )

    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_exposure),
        value = g.exposureEv,
        defaultValue = 0f,
        valueRange = -4f..4f,
        valueText = String.format(Locale.US, "%+.2f EV", g.exposureEv),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(exposureEv = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(exposureEv = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_temp),
        value = g.temperature,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.temperature),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(temperature = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(temperature = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_tint),
        value = g.tint,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.tint),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(tint = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(tint = 0f) } },
    )

    // Color mapping (Linear / Apple Log)
    StudioSectionLabel(stringResource(R.string.dngmap_title))
    DarkroomSegmentedBar(
        options = listOf(
            stringResource(R.string.dngmap_none),
            stringResource(R.string.dngmap_applelog),
        ),
        selectedIndex = homeState.dngMap.ordinal,
        onSelect = { homeVm.setDngMap(DngMap.entries[it]) },
    )

    // Demosaic quality
    StudioSectionLabel(stringResource(R.string.dng_quality_title))
    DarkroomSegmentedBar(
        options = listOf(
            stringResource(R.string.dngq_fast),
            stringResource(R.string.dngq_balanced),
            stringResource(R.string.dngq_fine),
        ),
        selectedIndex = homeState.dngQuality.ordinal,
        onSelect = { homeVm.setDngQuality(DngQuality.entries[it]) },
    )

    // Base WB mode
    StudioSectionLabel(stringResource(R.string.dng_color_title))
    DarkroomSegmentedBar(
        options = listOf(
            stringResource(R.string.dngcolor_camera),
            stringResource(R.string.dngcolor_auto),
            stringResource(R.string.dngcolor_d65),
        ),
        selectedIndex = homeState.dngColor.ordinal,
        onSelect = { homeVm.setDngColor(DngColorMode.entries[it]) },
    )

    if (state.facts?.isMcraw == true) {
        StudioSwitchRow(
            title = stringResource(R.string.mcraw_lens_shading_title),
            subtitle = stringResource(R.string.mcraw_lens_shading_sub),
            checked = homeState.mcrawLensShading,
            onCheckedChange = homeVm::setMcrawLensShading,
        )
    }
}

@Composable
internal fun TonePanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val g = state.recipe.grade
    val cs = MaterialTheme.colorScheme
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = stringResource(R.string.studio_slider_reset_hint),
            style = MaterialTheme.typography.labelSmall,
            color = DarkroomTheme.colors.textMuted,
        )
        if (!g.isIdentity) {
            TextButton(
                onClick = studioVm::resetGrade,
                contentPadding = PaddingValues(horizontal = 8.dp, vertical = 2.dp),
            ) {
                Text(stringResource(R.string.studio_reset_grade), color = cs.primary, style = MaterialTheme.typography.labelMedium)
            }
        }
    }

    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_exposure),
        value = g.exposureEv,
        defaultValue = 0f,
        valueRange = -4f..4f,
        valueText = String.format(Locale.US, "%+.2f EV", g.exposureEv),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(exposureEv = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(exposureEv = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_contrast),
        value = g.contrast,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.contrast),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(contrast = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(contrast = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_pivot),
        value = g.pivot,
        defaultValue = 0.435f,
        valueRange = 0.10f..0.90f,
        valueText = String.format(Locale.US, "%.3f", g.pivot),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(pivot = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(pivot = 0.435f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_highlights),
        value = g.highlights,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.highlights),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(highlights = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(highlights = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_shadows),
        value = g.shadows,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.shadows),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(shadows = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(shadows = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_whites),
        value = g.whites,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.whites),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(whites = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(whites = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_blacks),
        value = g.blacks,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.blacks),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(blacks = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(blacks = 0f) } },
    )
}

@Composable
internal fun ColorPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val g = state.recipe.grade
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_temp),
        value = g.temperature,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.temperature),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(temperature = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(temperature = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_tint),
        value = g.tint,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.tint),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(tint = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(tint = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_saturation),
        value = g.saturation,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.saturation),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(saturation = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(saturation = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_grade_vibrance),
        value = g.vibrance,
        defaultValue = 0f,
        valueRange = -100f..100f,
        valueText = String.format(Locale.US, "%+.0f", g.vibrance),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewGrade { it.copy(vibrance = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitGrade { it.copy(vibrance = 0f) } },
    )
    if (state.facts?.isHdr == true && !state.isRawSource) {
        HorizontalDivider(thickness = 1.dp, color = DarkroomTheme.colors.hairline)
        StudioSwitchRow(
            title = stringResource(R.string.studio_tonemap_hable_title),
            subtitle = stringResource(R.string.studio_tonemap_hable_desc),
            checked = state.recipe.clip.tonemapHable,
            onCheckedChange = { enabled -> studioVm.commitClip { it.copy(tonemapHable = enabled) } },
        )
    }
    HorizontalDivider(thickness = 1.dp, color = DarkroomTheme.colors.hairline)
    StudioSectionLabel(stringResource(R.string.studio_fx_section))
    val clip = state.recipe.clip
    StudioGradeSlider(
        label = stringResource(R.string.studio_fx_vignette),
        value = clip.fxVignette,
        defaultValue = 0f,
        valueRange = -1f..1f,
        valueText = String.format(Locale.US, "%+.0f%%", clip.fxVignette * 100f),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fxVignette = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fxVignette = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_fx_grain),
        value = clip.fxGrain,
        defaultValue = 0f,
        valueRange = 0f..1f,
        valueText = String.format(Locale.US, "%.0f%%", clip.fxGrain * 100f),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fxGrain = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fxGrain = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_fx_sharpen),
        value = clip.fxSharpen,
        defaultValue = 0f,
        valueRange = 0f..1f,
        valueText = String.format(Locale.US, "%.0f%%", clip.fxSharpen * 100f),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fxSharpen = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fxSharpen = 0f) } },
    )
}

// =========================================================================
// ColorGrade v2: Single Large Precision Color Wheel (Lift / Gamma / Gain)
// =========================================================================

internal enum class ActiveWheel { LIFT, GAMMA, GAIN }

@Composable
internal fun WheelsPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val g = state.recipe.grade
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    var active by rememberSaveable { mutableStateOf(ActiveWheel.GAMMA) }
    val haptic = LocalHapticFeedback.current

    val wheel = when (active) {
        ActiveWheel.LIFT -> g.lift
        ActiveWheel.GAMMA -> g.gamma
        ActiveWheel.GAIN -> g.gain
    }

    fun updateWheel(previewOnly: Boolean, next: WheelValue) {
        val transform: (com.proresforge.app.data.ColorGrade) -> com.proresforge.app.data.ColorGrade = { cg ->
            when (active) {
                ActiveWheel.LIFT -> cg.copy(lift = next)
                ActiveWheel.GAMMA -> cg.copy(gamma = next)
                ActiveWheel.GAIN -> cg.copy(gain = next)
            }
        }
        if (previewOnly) studioVm.previewGrade(transform) else studioVm.commitGrade(transform)
    }

    // Segmented wheel switcher with modified dots
    val wheelEntries = listOf(
        Triple(ActiveWheel.LIFT, R.string.studio_wheel_lift, !g.lift.isIdentity),
        Triple(ActiveWheel.GAMMA, R.string.studio_wheel_gamma, !g.gamma.isIdentity),
        Triple(ActiveWheel.GAIN, R.string.studio_wheel_gain, !g.gain.isIdentity),
    )
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(10.dp))
            .background(cs.background)
            .border(1.dp, ext.hairline, RoundedCornerShape(10.dp))
            .padding(3.dp),
        horizontalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        wheelEntries.forEach { (id, labelRes, modified) ->
            val selected = id == active
            Row(
                modifier = Modifier
                    .weight(1f)
                    .clip(RoundedCornerShape(7.dp))
                    .background(if (selected) cs.surfaceContainerHighest else Color.Transparent)
                    .clickable { active = id }
                    .padding(horizontal = 6.dp, vertical = 8.dp),
                horizontalArrangement = Arrangement.Center,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = stringResource(labelRes),
                    style = MaterialTheme.typography.labelLarge,
                    color = if (selected) cs.onSurface else cs.onSurfaceVariant,
                    maxLines = 1,
                )
                if (modified) {
                    Spacer(Modifier.width(4.dp))
                    Box(
                        modifier = Modifier
                            .size(5.dp)
                            .clip(CircleShape)
                            .background(cs.primary),
                    )
                }
            }
        }
    }

    // Single large chromaticity disc (196dp) + live RGB readout
    val (puckDx, puckDy) = WheelValue.toWheelOffset(wheel)
    var wheelSizePx by remember { mutableIntStateOf(1) }

    Column(
        modifier = Modifier.fillMaxWidth(),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Box(
            modifier = Modifier
                .size(196.dp)
                .onSizeChanged { wheelSizePx = min(it.width, it.height).coerceAtLeast(1) }
                .pointerInput(active, wheel.y, wheelSizePx) {
                    detectTapGestures(
                        onDoubleTap = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            updateWheel(previewOnly = false, WheelValue(0f, 0f, 0f, wheel.y))
                        },
                    )
                }
                .pointerInput(active, wheel.y, wheelSizePx) {
                    detectDragGestures(
                        onDragStart = { studioVm.beginSliderDrag() },
                        onDragEnd = { studioVm.commitSliderDrag() },
                        onDragCancel = { studioVm.commitSliderDrag() },
                    ) { change, _ ->
                        change.consume()
                        val r = wheelSizePx * 0.5f
                        val dx = (change.position.x - r) / r
                        val dy = (change.position.y - r) / r
                        val next = WheelValue.fromWheelOffset(dx, dy, wheel.y)
                        updateWheel(previewOnly = true, next)
                    }
                },
            contentAlignment = Alignment.Center,
        ) {
            val accent = cs.primary
            Canvas(Modifier.fillMaxSize()) {
                val radius = min(size.width, size.height) * 0.48f
                val center = Offset(size.width * 0.5f, size.height * 0.5f)
                // Sweep gradient aligned to Rec.709 Cb/Cr orientation (Cb right -> Blue, -Cr top -> Red)
                drawCircle(
                    brush = Brush.sweepGradient(
                        colors = listOf(
                            Color(0xFF4F8DFF), // 0° (+Cb, Blue)
                            Color(0xFF39D0B8), // 60° (Cyan/Green)
                            Color(0xFF43D166), // 120° (Green)
                            Color(0xFFF3D849), // 180° (-Cb, Yellow)
                            Color(0xFFFF5C5C), // 240° (+Cr, Red)
                            Color(0xFFD95BFF), // 300° (Magenta)
                            Color(0xFF4F8DFF), // 360°
                        ),
                        center = center,
                    ),
                    radius = radius,
                    center = center,
                )
                // Soft neutral center fade so fine shifts near white stay legible
                drawCircle(
                    brush = Brush.radialGradient(
                        colors = listOf(Color(0xFFECEFF4), Color(0x55ECEFF4), Color.Transparent),
                        center = center,
                        radius = radius,
                    ),
                    radius = radius,
                    center = center,
                )
                // Outer ring & subtle crosshairs
                drawCircle(Color(0x55FFFFFF), radius = radius, center = center, style = Stroke(width = 1.4f))
                drawCircle(Color(0x28000000), radius = radius * 0.5f, center = center, style = Stroke(width = 1f))
                drawLine(Color(0x38000000), Offset(center.x - radius, center.y), Offset(center.x + radius, center.y), 1f)
                drawLine(Color(0x38000000), Offset(center.x, center.y - radius), Offset(center.x, center.y + radius), 1f)

                // Draggable puck
                val px = center.x + puckDx * radius
                val py = center.y + puckDy * radius
                drawCircle(Color(0xD80A0B0E), radius = 10.dp.toPx(), center = Offset(px, py))
                drawCircle(
                    color = if (wheel.isIdentity) Color.White else accent,
                    radius = 10.dp.toPx(),
                    center = Offset(px, py),
                    style = Stroke(width = 2.4.dp.toPx()),
                )
                drawCircle(Color.White, radius = 2.2.dp.toPx(), center = Offset(px, py))
            }
        }

        // Compact numeric readout & reset row
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = String.format(Locale.US, "R%+.2f  G%+.2f  B%+.2f", wheel.r, wheel.g, wheel.b),
                style = MonoSpecStyle,
                color = cs.onSurfaceVariant,
            )
            if (!wheel.isIdentity) {
                TextButton(
                    onClick = { updateWheel(previewOnly = false, WheelValue()) },
                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 2.dp),
                ) {
                    Text(stringResource(R.string.studio_wheel_reset), color = cs.primary, style = MaterialTheme.typography.labelMedium)
                }
            }
        }

        StudioGradeSlider(
            label = stringResource(R.string.studio_wheel_master_y),
            value = wheel.y,
            defaultValue = 0f,
            valueRange = -1f..1f,
            valueText = String.format(Locale.US, "%+.2f", wheel.y),
            onDragStart = studioVm::beginSliderDrag,
            onValueChange = { y -> updateWheel(previewOnly = true, wheel.copy(y = y)) },
            onDragFinish = studioVm::commitSliderDrag,
            onReset = { updateWheel(previewOnly = false, wheel.copy(y = 0f)) },
        )

        if (g.hasWheels) {
            TextButton(
                onClick = {
                    studioVm.commitGrade {
                        it.copy(lift = WheelValue(), gamma = WheelValue(), gain = WheelValue())
                    }
                },
            ) {
                Text(stringResource(R.string.studio_wheels_reset_all), color = cs.onSurfaceVariant, style = MaterialTheme.typography.labelMedium)
            }
        }
    }
}

// =========================================================================
// ColorGrade v2: Interactive RGB / Luma Monotone Cubic Hermite Curve Editor
// =========================================================================

internal enum class ActiveCurveChannel(val color: Color) {
    MASTER(Color(0xFFF2F4F8)),
    RED(Color(0xFFF87171)),
    GREEN(Color(0xFF34D399)),
    BLUE(Color(0xFF60A5FA)),
}

@Composable
internal fun CurvesPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val curves = state.recipe.grade.curves
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val haptic = LocalHapticFeedback.current
    var channel by rememberSaveable { mutableStateOf(ActiveCurveChannel.MASTER) }

    val activeCurve = when (channel) {
        ActiveCurveChannel.MASTER -> curves.master
        ActiveCurveChannel.RED -> curves.red
        ActiveCurveChannel.GREEN -> curves.green
        ActiveCurveChannel.BLUE -> curves.blue
    }

    fun applyCurve(previewOnly: Boolean, next: ToneCurve) {
        val transform: (com.proresforge.app.data.ColorGrade) -> com.proresforge.app.data.ColorGrade = { cg ->
            val updated = when (channel) {
                ActiveCurveChannel.MASTER -> cg.curves.copy(master = next.normalized())
                ActiveCurveChannel.RED -> cg.curves.copy(red = next.normalized())
                ActiveCurveChannel.GREEN -> cg.curves.copy(green = next.normalized())
                ActiveCurveChannel.BLUE -> cg.curves.copy(blue = next.normalized())
            }
            cg.copy(curves = updated)
        }
        if (previewOnly) studioVm.previewGrade(transform) else studioVm.commitGrade(transform)
    }

    // Channel tabs
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        val entries = listOf(
            Triple(ActiveCurveChannel.MASTER, R.string.studio_curve_master, !curves.master.isIdentity),
            Triple(ActiveCurveChannel.RED, R.string.studio_curve_red, !curves.red.isIdentity),
            Triple(ActiveCurveChannel.GREEN, R.string.studio_curve_green, !curves.green.isIdentity),
            Triple(ActiveCurveChannel.BLUE, R.string.studio_curve_blue, !curves.blue.isIdentity),
        )
        entries.forEach { (ch, labelRes, modified) ->
            val selected = ch == channel
            Row(
                modifier = Modifier
                    .weight(1f)
                    .clip(RoundedCornerShape(9.dp))
                    .background(if (selected) cs.surfaceVariant else cs.surface)
                    .border(
                        width = 1.dp,
                        color = if (selected) ch.color.copy(alpha = 0.85f) else ext.hairline,
                        shape = RoundedCornerShape(9.dp),
                    )
                    .clickable { channel = ch }
                    .padding(vertical = 7.dp),
                horizontalArrangement = Arrangement.Center,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Box(
                    modifier = Modifier
                        .size(7.dp)
                        .clip(CircleShape)
                        .background(ch.color),
                )
                Spacer(Modifier.width(5.dp))
                Text(
                    text = stringResource(labelRes),
                    style = MaterialTheme.typography.labelMedium,
                    color = if (selected || modified) cs.onSurface else cs.onSurfaceVariant,
                    maxLines = 1,
                )
            }
        }
    }

    // Interactive curve editor canvas with live background luma histogram
    var boxW by remember { mutableIntStateOf(1) }
    var boxH by remember { mutableIntStateOf(1) }
    var dragIdx by remember { mutableIntStateOf(-1) }
    val hist = state.scopeData.histLuma
    val histMax = state.scopeData.histMax.coerceAtLeast(1).toFloat()
    val latestActiveCurve by rememberUpdatedState(activeCurve)
    val latestCurveW by rememberUpdatedState(boxW)
    val latestCurveH by rememberUpdatedState(boxH)
    val latestApplyCurve by rememberUpdatedState<(Boolean, ToneCurve) -> Unit> { preview, curve ->
        applyCurve(previewOnly = preview, curve)
    }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .height(212.dp)
            .clip(RoundedCornerShape(12.dp))
            .background(Color(0xFF0D0F14))
            .border(1.dp, ext.borderStrong, RoundedCornerShape(12.dp))
            .onSizeChanged {
                boxW = it.width.coerceAtLeast(1)
                boxH = it.height.coerceAtLeast(1)
            }
            .pointerInput(channel) {
                detectTapGestures(
                    onDoubleTap = { pos ->
                        val pts = latestActiveCurve.points
                        val bw = latestCurveW
                        val bh = latestCurveH
                        val hitIdx = pts.indexOfFirst { p ->
                            hypot(pos.x - p.x * bw, pos.y - (1f - p.y) * bh) <= 36f
                        }
                        if (hitIdx in 1 until pts.lastIndex) {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            latestApplyCurve(false, ToneCurve(pts.filterIndexed { i, _ -> i != hitIdx }))
                        }
                    },
                    onTap = { pos ->
                        val pts = latestActiveCurve.points
                        if (pts.size >= 8) return@detectTapGestures
                        val bw = latestCurveW
                        val bh = latestCurveH
                        val hit = pts.any { p ->
                            hypot(pos.x - p.x * bw, pos.y - (1f - p.y) * bh) <= 34f
                        }
                        if (!hit) {
                            val nx = (pos.x / bw).coerceIn(0.02f, 0.98f)
                            val ny = (1f - pos.y / bh).coerceIn(0f, 1f)
                            if (pts.none { abs(it.x - nx) < 0.03f }) {
                                latestApplyCurve(false, ToneCurve(pts + CurvePoint(nx, ny)))
                            }
                        }
                    },
                )
            }
            .pointerInput(channel) {
                detectDragGestures(
                    onDragStart = { start ->
                        val pts = latestActiveCurve.points
                        val bw = latestCurveW
                        val bh = latestCurveH
                        dragIdx = pts.indexOfFirst { p ->
                            hypot(start.x - p.x * bw, start.y - (1f - p.y) * bh) <= 42f
                        }
                        if (dragIdx >= 0) studioVm.beginSliderDrag()
                    },
                    onDragEnd = {
                        if (dragIdx >= 0) studioVm.commitSliderDrag()
                        dragIdx = -1
                    },
                    onDragCancel = {
                        if (dragIdx >= 0) studioVm.commitSliderDrag()
                        dragIdx = -1
                    },
                ) { change, _ ->
                    if (dragIdx < 0) return@detectDragGestures
                    change.consume()
                    val pts = latestActiveCurve.points.toMutableList()
                    if (dragIdx >= pts.size) return@detectDragGestures
                    val cur = pts[dragIdx]
                    val ny = (1f - change.position.y / latestCurveH).coerceIn(0f, 1f)
                    val nx = when (dragIdx) {
                        0 -> cur.x
                        pts.lastIndex -> cur.x
                        else -> (change.position.x / latestCurveW).coerceIn(
                            pts[dragIdx - 1].x + 0.03f,
                            pts[dragIdx + 1].x - 0.03f,
                        )
                    }
                    pts[dragIdx] = CurvePoint(nx, ny)
                    latestApplyCurve(true, ToneCurve(pts))
                }
            },
    ) {
        val curveColor = channel.color
        val table = remember(activeCurve) { activeCurve.sampleTable256() }
        Canvas(Modifier.fillMaxSize()) {
            val w = size.width
            val h = size.height

            // Subtle background luma histogram (skip when scope readback has no data yet)
            if (state.scopeData.histMax > 0) {
                val histPath = Path().apply {
                    moveTo(0f, h)
                    for (i in 0 until 256 step 2) {
                        val x = (i / 255f) * w
                        val y = h - (hist[i] / histMax).coerceIn(0f, 1f) * h * 0.85f
                        lineTo(x, y)
                    }
                    lineTo(w, h)
                    close()
                }
                drawPath(histPath, color = Color(0x1CFFFFFF))
            }

            // 4x4 grid + identity diagonal
            for (i in 1..3) {
                val f = i / 4f
                drawLine(Color(0x1EFFFFFF), Offset(w * f, 0f), Offset(w * f, h), 1f)
                drawLine(Color(0x1EFFFFFF), Offset(0f, h * f), Offset(w, h * f), 1f)
            }
            drawLine(Color(0x32FFFFFF), Offset(0f, h), Offset(w, 0f), 1.2f)

            // Monotone Hermite curve stroke
            val path = Path()
            for (i in 0..255 step 2) {
                val x = (i / 255f) * w
                val y = (1f - table[i]) * h
                if (i == 0) path.moveTo(x, y) else path.lineTo(x, y)
            }
            drawPath(path, color = curveColor, style = Stroke(width = 2.4.dp.toPx()))

            // Control points
            activeCurve.points.forEach { p ->
                val cx = p.x * w
                val cy = (1f - p.y) * h
                drawCircle(Color(0xFF0D0F14), radius = 6.dp.toPx(), center = Offset(cx, cy))
                drawCircle(curveColor, radius = 6.dp.toPx(), center = Offset(cx, cy), style = Stroke(width = 2.dp.toPx()))
            }
        }
    }

    Text(
        text = stringResource(R.string.studio_curve_hint),
        style = MaterialTheme.typography.labelSmall,
        color = ext.textMuted,
    )

    // Quick curve presets
    val presets = listOf(
        R.string.studio_curve_preset_linear to ToneCurve(),
        R.string.studio_curve_preset_film_s to ToneCurve.FILM_S,
        R.string.studio_curve_preset_fade to ToneCurve.FADED_LIFT,
        R.string.studio_curve_preset_soft_hi to ToneCurve.SOFT_HIGH,
    )
    DarkroomChipFlow(
        options = presets.map { stringResource(it.first) },
        selectedIndex = presets.indexOfFirst { it.second == activeCurve },
        onSelect = { applyCurve(previewOnly = false, presets[it].second) },
    )

    if (!curves.isIdentity) {
        TextButton(
            onClick = { studioVm.commitGrade { it.copy(curves = ToneCurves()) } },
        ) {
            Text(stringResource(R.string.studio_curves_reset_all), color = cs.onSurfaceVariant, style = MaterialTheme.typography.labelMedium)
        }
    }
}
