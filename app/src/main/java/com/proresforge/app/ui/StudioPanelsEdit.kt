// StudioPanelsEdit — 由 StudioScreen.kt 按界面职责拆分的 Studio 组件(同一包 ui,跨文件符号为 internal)。
package com.proresforge.app.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.proresforge.app.R
import com.proresforge.app.data.AspectPreset
import com.proresforge.app.data.GradePreset
import com.proresforge.app.data.PresetLutStatus
import com.proresforge.app.data.SpeedMode
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import java.util.Locale
import kotlin.math.abs
import kotlin.math.roundToInt

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun LutAndPresetsPanel(
    homeState: HomeViewModel.HomeUiState,
    presets: List<GradePreset>,
    isExportingCube: Boolean,
    isExportingSidecar: Boolean,
    onPickLut: () -> Unit,
    onClearLut: () -> Unit,
    onLutIntensityChange: (Float) -> Unit,
    onApplyPreset: (GradePreset) -> Unit,
    onDeletePreset: (GradePreset) -> Unit,
    onRequestSavePreset: () -> Unit,
    onRequestExportCube: () -> Unit,
    onRequestImportRecipe: () -> Unit,
    onRequestExportRecipeJson: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val lut = homeState.lut

    // Active 3D LUT card
    ForgeCard(contentPadding = PaddingValues(12.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(
                    painter = painterResource(R.drawable.ic_lut_wheel),
                    contentDescription = null,
                    tint = cs.primary,
                    modifier = Modifier.size(16.dp),
                )
                Text(stringResource(R.string.pick_lut), style = MaterialTheme.typography.titleSmall)
                lut?.size?.let { StatusBadge("${it}³", BadgeTone.PRIMARY, mono = true) }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                if (lut != null) {
                    TextButton(
                        onClick = onClearLut,
                        contentPadding = PaddingValues(horizontal = 6.dp, vertical = 2.dp),
                    ) {
                        Text(stringResource(R.string.btn_clear_lut_short), color = cs.onSurfaceVariant)
                    }
                }
                CompactTonalActionButton(
                    iconRes = R.drawable.ic_add,
                    label = stringResource(if (lut != null) R.string.lut_switch_action else R.string.lut_pick_action),
                    onClick = onPickLut,
                )
            }
        }
        if (lut != null) {
            Spacer(Modifier.height(6.dp))
            Text(
                text = lut.title.orEmpty(),
                style = MonoSpecStyle,
                color = cs.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            LabeledSlider(
                label = stringResource(R.string.lut_intensity),
                value = homeState.lutIntensity,
                valueRange = 0f..1f,
                steps = 19,
                onChange = onLutIntensityChange,
                valueText = stringResource(R.string.lut_strength, (homeState.lutIntensity * 100).toInt()),
            )
        } else {
            Spacer(Modifier.height(4.dp))
            Text(
                text = stringResource(R.string.lut_format_hint),
                style = MaterialTheme.typography.labelSmall,
                color = ext.textMuted,
            )
        }
    }

    // Export Custom .cube LUT + Save Preset row
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Button(
            onClick = onRequestExportCube,
            enabled = !isExportingCube,
            shape = RoundedCornerShape(10.dp),
            colors = ButtonDefaults.buttonColors(containerColor = cs.primary, contentColor = cs.onPrimary),
            modifier = Modifier.weight(1f),
        ) {
            if (isExportingCube) {
                CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 2.dp, color = cs.onPrimary)
            } else {
                Icon(painterResource(R.drawable.ic_download), null, Modifier.size(15.dp))
            }
            Spacer(Modifier.width(6.dp))
            Text(stringResource(R.string.studio_export_cube), style = MaterialTheme.typography.labelLarge)
        }
        Surface(
            onClick = onRequestSavePreset,
            shape = RoundedCornerShape(10.dp),
            color = cs.surfaceVariant,
            border = BorderStroke(1.dp, ext.hairline),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Icon(painterResource(R.drawable.ic_add), null, tint = cs.primary, modifier = Modifier.size(14.dp))
                Text(stringResource(R.string.studio_preset_save), style = MaterialTheme.typography.labelLarge)
            }
        }
    }

    // Recipe Sidecar (.recipe.json) import & standalone export
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Surface(
            onClick = onRequestImportRecipe,
            shape = RoundedCornerShape(10.dp),
            color = cs.surfaceVariant,
            border = BorderStroke(1.dp, ext.hairline),
            modifier = Modifier.weight(1f),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 9.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.Center,
            ) {
                Icon(painterResource(R.drawable.ic_doc), null, tint = cs.primary, modifier = Modifier.size(14.dp))
                Spacer(Modifier.width(5.dp))
                Text(stringResource(R.string.studio_recipe_import_btn), style = MaterialTheme.typography.labelLarge)
            }
        }
        Surface(
            onClick = onRequestExportRecipeJson,
            enabled = !isExportingSidecar,
            shape = RoundedCornerShape(10.dp),
            color = cs.surfaceVariant,
            border = BorderStroke(1.dp, ext.hairline),
            modifier = Modifier.weight(1f),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 9.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.Center,
            ) {
                Icon(painterResource(R.drawable.ic_share), null, tint = cs.primary, modifier = Modifier.size(14.dp))
                Spacer(Modifier.width(5.dp))
                Text(stringResource(R.string.studio_recipe_export_json_btn), style = MaterialTheme.typography.labelLarge)
            }
        }
    }

    // Built-in & User Grade Presets
    StudioSectionLabel(stringResource(R.string.studio_presets_title))
    FlowRow(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        presets.forEach { preset ->
            Row(
                modifier = Modifier
                    .clip(RoundedCornerShape(10.dp))
                    .background(cs.surface)
                    .border(1.dp, ext.hairline, RoundedCornerShape(10.dp))
                    .clickable { onApplyPreset(preset) }
                    .padding(horizontal = 11.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                val lutStatus = remember(preset.lutPath, preset.lutName) { preset.resolveLutStatus() }
                if (lutStatus != PresetLutStatus.NONE) {
                    Box(
                        modifier = Modifier
                            .size(6.dp)
                            .clip(CircleShape)
                            .background(if (lutStatus == PresetLutStatus.AVAILABLE) cs.primary else cs.tertiary),
                    )
                }
                Text(
                    text = preset.name,
                    style = MaterialTheme.typography.labelLarge,
                    color = cs.onSurface,
                )
                if (!preset.builtIn) {
                    Icon(
                        painter = painterResource(R.drawable.ic_close),
                        contentDescription = null,
                        tint = ext.textMuted,
                        modifier = Modifier
                            .size(14.dp)
                            .clickable { onDeletePreset(preset) },
                    )
                }
            }
        }
    }
}

@Composable
internal fun TrimAndSpeedPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val clip = state.recipe.clip
    val cs = MaterialTheme.colorScheme
    val endUs = StudioViewModel.effectiveTrimEndUs(state)
    val durUs = (endUs - clip.trimStartUs).coerceAtLeast(0L)

    Text(
        text = stringResource(
            R.string.studio_trim_range,
            formatTimecodeUs(clip.trimStartUs, state.fps),
            formatTimecodeUs(endUs, state.fps),
            formatDurationUs(durUs),
        ),
        style = MonoSpecStyle,
        color = cs.onSurfaceVariant,
    )

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        CompactTonalActionButton(
            iconRes = R.drawable.ic_step_prev,
            label = stringResource(R.string.studio_trim_set_in),
            onClick = studioVm::setTrimInAtPlayhead,
            modifier = Modifier.weight(1f),
        )
        CompactTonalActionButton(
            iconRes = R.drawable.ic_step_next,
            label = stringResource(R.string.studio_trim_set_out),
            onClick = studioVm::setTrimOutAtPlayhead,
            modifier = Modifier.weight(1f),
        )
        if (clip.hasTrim) {
            CompactTonalActionButton(
                iconRes = R.drawable.ic_close,
                label = stringResource(R.string.studio_trim_clear),
                onClick = studioVm::clearTrim,
            )
        }
    }

    StudioSectionLabel(stringResource(R.string.studio_speed_title))
    val presets = listOf(0.25f, 0.5f, 0.75f, 1.0f, 1.5f, 2.0f, 4.0f)
    val selectedIdx = presets.indexOfFirst { abs(it - clip.speed) < 0.02f }
    DarkroomChipFlow(
        options = presets.map { String.format(Locale.US, "%.2gx", it) },
        selectedIndex = selectedIdx,
        onSelect = { studioVm.setSpeed(presets[it]) },
        mono = true,
    )

    StudioGradeSlider(
        label = stringResource(R.string.studio_speed_title),
        value = clip.speed,
        defaultValue = 1f,
        valueRange = 0.25f..4.0f,
        valueText = String.format(Locale.US, "%.2fx", clip.speed),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(speed = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.setSpeed(1f) },
    )

    if (state.isRawSource) {
        DarkroomSegmentedBar(
            options = listOf(
                stringResource(R.string.studio_speed_mode_retime),
                stringResource(R.string.studio_speed_mode_conform),
            ),
            selectedIndex = clip.speedMode.ordinal,
            onSelect = { studioVm.setSpeedMode(SpeedMode.entries[it]) },
        )
        if (clip.speedMode == SpeedMode.CONFORM_FPS) {
            InlineAlertBanner(
                message = stringResource(R.string.studio_speed_conform_hint),
                tone = BadgeTone.INFO,
                iconRes = R.drawable.ic_raw_dng,
            )
        }
    }
}

@Composable
internal fun FramingPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val clip = state.recipe.clip
    StudioSectionLabel(stringResource(R.string.studio_aspect_title))
    val aspectEntries = AspectPreset.entries
    val aspectLabels = aspectEntries.map { preset ->
        when (preset) {
            AspectPreset.FREE -> stringResource(R.string.studio_aspect_free)
            AspectPreset.R16_9 -> "16:9"
            AspectPreset.R9_16 -> "9:16"
            AspectPreset.R4_5 -> "4:5"
            AspectPreset.R239_1 -> "2.39:1"
            AspectPreset.R1_1 -> "1:1"
        }
    }
    DarkroomChipFlow(
        options = aspectLabels,
        selectedIndex = aspectEntries.indexOf(clip.aspectPreset),
        onSelect = { studioVm.setAspectPreset(aspectEntries[it]) },
        mono = true,
    )

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        CompactTonalActionButton(
            iconRes = R.drawable.ic_rotate,
            label = stringResource(R.string.studio_rotate_90),
            onClick = studioVm::rotate90,
            modifier = Modifier.weight(1f),
        )
        CompactTonalActionButton(
            iconRes = R.drawable.ic_flip_h,
            label = stringResource(R.string.studio_flip_h),
            primary = clip.flipH,
            onClick = studioVm::toggleFlipH,
        )
        CompactTonalActionButton(
            iconRes = R.drawable.ic_flip_v,
            label = stringResource(R.string.studio_flip_v),
            primary = clip.flipV,
            onClick = studioVm::toggleFlipV,
        )
    }

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        CompactTonalActionButton(
            iconRes = R.drawable.ic_crop,
            label = stringResource(
                if (state.previewCrop) R.string.studio_edit_crop_frame else R.string.studio_preview_crop,
            ),
            primary = state.previewCrop,
            onClick = studioVm::togglePreviewCrop,
            modifier = Modifier.weight(1f),
        )
        if (clip.hasCrop || clip.hasXform) {
            CompactTonalActionButton(
                iconRes = R.drawable.ic_close,
                label = stringResource(R.string.studio_reset_framing),
                onClick = studioVm::resetFraming,
            )
        }
    }

    StudioGradeSlider(
        label = stringResource(R.string.studio_straighten),
        value = clip.straightenDeg,
        defaultValue = 0f,
        valueRange = -45f..45f,
        valueText = String.format(Locale.US, "%+.1f°", clip.straightenDeg),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(straightenDeg = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(straightenDeg = 0f) } },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun AudioPanel(
    state: StudioUiState,
    studioVm: StudioViewModel,
) {
    val clip = state.recipe.clip
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    if (!state.hasAudio) {
        InlineAlertBanner(
            message = stringResource(R.string.studio_audio_none_hint),
            tone = BadgeTone.INFO,
            iconRes = R.drawable.ic_audio_wave,
        )
    }
    val tracks = state.facts?.audioTracks.orEmpty()
    if (tracks.size > 1 && !state.isRawSource) {
        StudioSectionLabel(stringResource(R.string.studio_audio_tracks_title, tracks.size))
        FlowRow(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            val activeSelection = clip.selectedAudioTracks
            tracks.forEachIndexed { pos, track ->
                val selected = when {
                    clip.audioMute -> false
                    activeSelection == null -> pos == 0
                    else -> track.streamIndex in activeSelection
                }
                val chLabel = when (track.channels) {
                    1 -> "1.0"
                    2 -> "2.0"
                    6 -> "5.1"
                    8 -> "7.1"
                    else -> "${track.channels}ch"
                }
                val label = buildString {
                    append("#").append(pos + 1)
                    if (track.language.isNotBlank()) append(" ").append(track.language.uppercase(Locale.US))
                    append(" · ").append(track.codec.uppercase(Locale.US)).append(" ").append(chLabel)
                }
                Surface(
                    onClick = {
                        studioVm.commitClip { cur ->
                            val base = cur.selectedAudioTracks ?: listOf(tracks.first().streamIndex)
                            val next = if (track.streamIndex in base) {
                                base - track.streamIndex
                            } else {
                                (base + track.streamIndex).sorted()
                            }
                            cur.copy(
                                selectedAudioTracks = next,
                                audioMute = next.isEmpty(),
                            )
                        }
                    },
                    shape = RoundedCornerShape(8.dp),
                    color = if (selected) ext.primarySoft else cs.surfaceVariant,
                    border = BorderStroke(1.dp, if (selected) ext.primaryBorder else ext.hairline),
                ) {
                    Text(
                        text = label,
                        style = MonoSpecStyle,
                        color = if (selected) cs.primary else cs.onSurfaceVariant,
                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                    )
                }
            }
        }
        HorizontalDivider(thickness = 1.dp, color = ext.hairline)
    }
    StudioSwitchRow(
        title = stringResource(R.string.studio_audio_mute),
        subtitle = null,
        checked = clip.audioMute,
        onCheckedChange = { muted -> studioVm.commitClip { it.copy(audioMute = muted) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_audio_gain),
        value = clip.audioGainDb,
        defaultValue = 0f,
        valueRange = -24f..12f,
        valueText = String.format(Locale.US, "%+.1f dB", clip.audioGainDb),
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(audioGainDb = v) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(audioGainDb = 0f) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_audio_fade_in),
        value = clip.fadeInMs.toFloat(),
        defaultValue = 0f,
        valueRange = 0f..5000f,
        valueText = "${clip.fadeInMs} ms",
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fadeInMs = (v / 100f).roundToInt() * 100) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fadeInMs = 0) } },
    )
    StudioGradeSlider(
        label = stringResource(R.string.studio_audio_fade_out),
        value = clip.fadeOutMs.toFloat(),
        defaultValue = 0f,
        valueRange = 0f..5000f,
        valueText = "${clip.fadeOutMs} ms",
        onDragStart = studioVm::beginSliderDrag,
        onValueChange = { v -> studioVm.previewClip { it.copy(fadeOutMs = (v / 100f).roundToInt() * 100) } },
        onDragFinish = studioVm::commitSliderDrag,
        onReset = { studioVm.commitClip { it.copy(fadeOutMs = 0) } },
    )
}

// =========================================================================
// Shared Precision Darkroom Controls & Dialogs
// =========================================================================
