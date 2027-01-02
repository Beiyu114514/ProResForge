// StudioDialogs — 由 StudioScreen.kt 按界面职责拆分的 Studio 组件(同一包 ui,跨文件符号为 internal)。
package com.proresforge.app.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import com.proresforge.app.R
import com.proresforge.app.data.CubeExportSpace
import com.proresforge.app.data.LutMatchStatus
import com.proresforge.app.data.RecipePasteMask
import com.proresforge.app.data.RecipeSidecar
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle

@Composable
internal fun SavePresetDialog(
    onConfirm: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    var name by remember { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = cs.surface,
        title = { Text(stringResource(R.string.studio_preset_save_title)) },
        text = {
            OutlinedTextField(
                value = name,
                onValueChange = { name = it },
                label = { Text(stringResource(R.string.studio_preset_name_hint)) },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
        },
        confirmButton = {
            TextButton(onClick = { onConfirm(name) }) {
                Text(stringResource(R.string.studio_confirm), color = cs.primary)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.btn_cancel))
            }
        },
    )
}

@Composable
internal fun ExportCubeLutDialog(
    initialTitle: String,
    initialGrid: Int,
    initialSpace: CubeExportSpace,
    activeLutName: String?,
    initialMergeBase: Boolean,
    initialIncludeSidecar: Boolean,
    outputDirName: String?,
    onConfirm: (title: String, gridSize: Int, space: CubeExportSpace, mergeBase: Boolean, includeSidecar: Boolean) -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    var title by remember(initialTitle) { mutableStateOf(initialTitle) }
    var gridSize by remember(initialGrid) { mutableIntStateOf(initialGrid) }
    var space by remember(initialSpace) { mutableStateOf(initialSpace) }
    var mergeBase by remember(initialMergeBase) { mutableStateOf(initialMergeBase) }
    var includeSidecar by remember(initialIncludeSidecar) { mutableStateOf(initialIncludeSidecar) }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = cs.surface,
        title = { Text(stringResource(R.string.studio_cube_dialog_title)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                OutlinedTextField(
                    value = title,
                    onValueChange = { title = it },
                    label = { Text(stringResource(R.string.studio_cube_title_label)) },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    StudioSectionLabel(stringResource(R.string.studio_cube_grid_label))
                    DarkroomSegmentedBar(
                        options = listOf(
                            stringResource(R.string.studio_cube_grid_33),
                            stringResource(R.string.studio_cube_grid_65),
                        ),
                        selectedIndex = if (gridSize == 65) 1 else 0,
                        onSelect = { gridSize = if (it == 1) 65 else 33 },
                    )
                }
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    StudioSectionLabel(stringResource(R.string.studio_cube_space_label))
                    val spaces = listOf(
                        CubeExportSpace.APPLE_LOG,
                        CubeExportSpace.SRGB_GAMMA,
                        CubeExportSpace.WORKING_ONLY,
                    )
                    DarkroomSegmentedBar(
                        options = listOf(
                            stringResource(R.string.studio_cube_space_applelog),
                            stringResource(R.string.studio_cube_space_srgb),
                            stringResource(R.string.studio_cube_space_working),
                        ),
                        selectedIndex = spaces.indexOf(space).coerceAtLeast(0),
                        onSelect = { space = spaces[it] },
                    )
                }
                if (!activeLutName.isNullOrBlank()) {
                    StudioSwitchRow(
                        title = stringResource(R.string.studio_cube_merge_base, activeLutName),
                        subtitle = null,
                        checked = mergeBase,
                        onCheckedChange = { mergeBase = it },
                    )
                }
                StudioSwitchRow(
                    title = stringResource(R.string.studio_sidecar_include_toggle),
                    subtitle = if (includeSidecar) {
                        if (!outputDirName.isNullOrBlank()) {
                            stringResource(R.string.studio_sidecar_dir_hint, outputDirName)
                        } else {
                            stringResource(R.string.studio_sidecar_pick_dir_hint)
                        }
                    } else {
                        null
                    },
                    checked = includeSidecar,
                    onCheckedChange = { includeSidecar = it },
                )
            }
        },
        confirmButton = {
            TextButton(onClick = { onConfirm(title, gridSize, space, mergeBase, includeSidecar) }) {
                val btnRes = when {
                    includeSidecar && !outputDirName.isNullOrBlank() -> R.string.studio_sidecar_export_pair_btn
                    includeSidecar -> R.string.studio_sidecar_pick_dir_btn
                    else -> R.string.studio_cube_export_btn
                }
                Text(stringResource(btnRes), color = cs.primary)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.btn_cancel), color = ext.textMuted)
            }
        },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun RecipeMaskSelector(
    mask: RecipePasteMask,
    onChange: (RecipePasteMask) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    FlowRow(
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        val items: List<Triple<String, Boolean, () -> RecipePasteMask>> = listOf(
            Triple(stringResource(R.string.studio_mask_grade), mask.grade, { mask.copy(grade = !mask.grade) }),
            Triple(stringResource(R.string.studio_mask_framing), mask.framing, { mask.copy(framing = !mask.framing) }),
            Triple(stringResource(R.string.studio_mask_audio), mask.audio, { mask.copy(audio = !mask.audio) }),
            Triple(stringResource(R.string.studio_mask_speed), mask.speed, { mask.copy(speed = !mask.speed) }),
            Triple(stringResource(R.string.studio_mask_trim), mask.trim, { mask.copy(trim = !mask.trim) }),
        )
        items.forEach { (label, checked, toggle) ->
            Surface(
                onClick = { onChange(toggle()) },
                shape = RoundedCornerShape(8.dp),
                color = if (checked) ext.primarySoft else cs.surfaceVariant,
                border = BorderStroke(1.dp, if (checked) ext.primaryBorder else ext.hairline),
            ) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelMedium,
                    color = if (checked) cs.primary else cs.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                )
            }
        }
    }
}

@Composable
internal fun PasteRecipeDialog(
    sourceName: String,
    onConfirm: (RecipePasteMask) -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    var mask by remember { mutableStateOf(RecipePasteMask()) }
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = cs.surface,
        title = { Text(stringResource(R.string.studio_recipe_paste_title)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    text = stringResource(R.string.studio_recipe_paste_source, sourceName),
                    style = MaterialTheme.typography.bodySmall,
                    color = cs.onSurfaceVariant,
                )
                RecipeMaskSelector(mask = mask, onChange = { mask = it })
            }
        },
        confirmButton = {
            TextButton(
                onClick = { onConfirm(mask) },
                enabled = !mask.isEmpty,
            ) {
                Text(stringResource(R.string.studio_recipe_paste_apply), color = cs.primary)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.btn_cancel))
            }
        },
    )
}

@Composable
internal fun ImportRecipeSidecarDialog(
    sidecar: RecipeSidecar,
    lutMatch: LutMatchStatus,
    batchCount: Int,
    onApplyCurrent: (RecipePasteMask) -> Unit,
    onApplyAll: (RecipePasteMask) -> Unit,
    onSavePreset: () -> Unit,
    onDismiss: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    var mask by remember { mutableStateOf(RecipePasteMask()) }
    val displayName = sidecar.name.ifBlank { stringResource(R.string.studio_recipe_unnamed) }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = cs.surface,
        title = { Text(stringResource(R.string.studio_recipe_import_dialog_title, displayName)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                val src = sidecar.sourceClip
                val metaParts = buildList {
                    add("v${sidecar.schemaVersion}")
                    sidecar.cubeMeta?.let { add("${it.gridSize}³ ${it.space}") }
                    if (src != null && src.displayName.isNotBlank()) add(src.displayName)
                }
                Text(
                    text = metaParts.joinToString(" · "),
                    style = MonoSpecStyle,
                    color = cs.onSurfaceVariant,
                )
                if (lutMatch == LutMatchStatus.MATCHED) {
                    StatusBadge(stringResource(R.string.studio_recipe_lut_matched), BadgeTone.DONE)
                } else if (lutMatch == LutMatchStatus.MISSING_OR_DIFFERENT) {
                    val lutLabel = sidecar.lut?.title ?: "LUT"
                    Text(
                        text = stringResource(R.string.studio_recipe_lut_mismatch, lutLabel),
                        style = MaterialTheme.typography.labelSmall,
                        color = cs.tertiary,
                    )
                }
                StudioSectionLabel(stringResource(R.string.studio_recipe_select_attrs))
                RecipeMaskSelector(mask = mask, onChange = { mask = it })
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Surface(
                        onClick = onSavePreset,
                        shape = RoundedCornerShape(8.dp),
                        color = cs.surfaceVariant,
                        border = BorderStroke(1.dp, ext.hairline),
                        modifier = Modifier.weight(1f),
                    ) {
                        Text(
                            text = stringResource(R.string.studio_recipe_save_as_preset),
                            style = MaterialTheme.typography.labelMedium,
                            color = cs.onSurface,
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 7.dp),
                        )
                    }
                    if (batchCount > 1) {
                        Surface(
                            onClick = { if (!mask.isEmpty) onApplyAll(mask) },
                            enabled = !mask.isEmpty,
                            shape = RoundedCornerShape(8.dp),
                            color = ext.primarySoft,
                            border = BorderStroke(1.dp, ext.primaryBorder),
                            modifier = Modifier.weight(1f),
                        ) {
                            Text(
                                text = stringResource(R.string.studio_recipe_apply_all_btn, batchCount),
                                style = MaterialTheme.typography.labelMedium,
                                color = cs.primary,
                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 7.dp),
                            )
                        }
                    }
                }
            }
        },
        confirmButton = {
            TextButton(
                onClick = { onApplyCurrent(mask) },
                enabled = !mask.isEmpty,
            ) {
                Text(stringResource(R.string.studio_recipe_apply_current_btn), color = cs.primary)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.btn_cancel))
            }
        },
    )
}
