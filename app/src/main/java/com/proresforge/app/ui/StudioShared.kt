// StudioShared — 由 StudioScreen.kt 按界面职责拆分的 Studio 组件(同一包 ui,跨文件符号为 internal)。
package com.proresforge.app.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.proresforge.app.R
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import java.util.Locale
import kotlin.math.abs

@Composable
internal fun StudioToolTabStrip(
    isRawSource: Boolean,
    activeTab: StudioToolTab,
    onSelectTab: (StudioToolTab) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val tabs = remember(isRawSource) {
        buildList {
            if (isRawSource) add(StudioToolTab.RAW)
            add(StudioToolTab.TONE)
            add(StudioToolTab.COLOR)
            add(StudioToolTab.WHEELS)
            add(StudioToolTab.CURVES)
            add(StudioToolTab.LUT)
            add(StudioToolTab.TRIM)
            add(StudioToolTab.CROP)
            add(StudioToolTab.AUDIO)
        }
    }

    LazyRow(
        modifier = Modifier
            .fillMaxWidth()
            .background(cs.background)
            .padding(horizontal = 12.dp, vertical = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        items(tabs, key = { it.name }) { tab ->
            val selected = tab == activeTab
            val labelRes = when (tab) {
                StudioToolTab.RAW -> R.string.studio_tab_raw
                StudioToolTab.TONE -> R.string.studio_tab_tone
                StudioToolTab.COLOR -> R.string.studio_tab_color
                StudioToolTab.WHEELS -> R.string.studio_tab_wheels
                StudioToolTab.CURVES -> R.string.studio_tab_curves
                StudioToolTab.LUT -> R.string.studio_tab_lut
                StudioToolTab.TRIM -> R.string.studio_tab_trim
                StudioToolTab.CROP -> R.string.studio_tab_crop
                StudioToolTab.AUDIO -> R.string.studio_tab_audio
            }
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(9.dp))
                    .background(if (selected) ext.primarySoft else cs.surface)
                    .border(
                        1.dp,
                        if (selected) ext.primaryBorder else ext.hairline,
                        RoundedCornerShape(9.dp),
                    )
                    .clickable { onSelectTab(tab) }
                    .padding(horizontal = 12.dp, vertical = 7.dp),
            ) {
                Text(
                    text = stringResource(labelRes),
                    style = MaterialTheme.typography.labelLarge,
                    color = if (selected) cs.primary else cs.onSurfaceVariant,
                )
            }
        }
    }
}

// =========================================================================
// 5. Tool Panels
// =========================================================================

@Composable
internal fun StudioSectionLabel(text: String) {
    Text(
        text = text,
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
internal fun StudioSwitchRow(
    title: String,
    subtitle: String?,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(10.dp))
            .background(cs.surface)
            .border(1.dp, DarkroomTheme.colors.hairline, RoundedCornerShape(10.dp))
            .padding(horizontal = 12.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Column(Modifier.weight(1f).padding(end = 8.dp)) {
            Text(title, style = MaterialTheme.typography.titleSmall, color = cs.onSurface)
            if (subtitle != null) {
                Text(subtitle, style = MaterialTheme.typography.labelSmall, color = cs.onSurfaceVariant)
            }
        }
        Switch(
            checked = checked,
            onCheckedChange = onCheckedChange,
            colors = SwitchDefaults.colors(checkedThumbColor = cs.onPrimary, checkedTrackColor = cs.primary),
        )
    }
}

@Composable
internal fun StudioGradeSlider(
    label: String,
    value: Float,
    defaultValue: Float,
    valueRange: ClosedFloatingPointRange<Float>,
    valueText: String,
    onDragStart: () -> Unit,
    onValueChange: (Float) -> Unit,
    onDragFinish: () -> Unit,
    onReset: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val haptic = LocalHapticFeedback.current
    val modified = abs(value - defaultValue) > 1e-3f

    Column(Modifier.fillMaxWidth()) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .pointerInput(Unit) {
                    detectTapGestures(
                        onDoubleTap = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            onReset()
                        },
                    )
                },
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = label,
                style = MaterialTheme.typography.bodySmall,
                color = if (modified) cs.onSurface else cs.onSurfaceVariant,
            )
            Text(
                text = valueText,
                style = MonoSpecStyle.copy(fontWeight = if (modified) FontWeight.Bold else FontWeight.Medium),
                color = if (modified) cs.primary else cs.onSurfaceVariant,
            )
        }
        Slider(
            value = value.coerceIn(valueRange.start, valueRange.endInclusive),
            onValueChange = { next ->
                onDragStart()
                onValueChange(next)
            },
            onValueChangeFinished = onDragFinish,
            valueRange = valueRange,
            colors = SliderDefaults.colors(
                thumbColor = if (modified) cs.primary else cs.onSurfaceVariant,
                activeTrackColor = cs.primary,
                inactiveTrackColor = cs.surfaceContainerHighest,
            ),
        )
    }
}

internal fun formatTimecodeUs(us: Long, fps: Double): String {
    if (us < 0L) return "00:00.00"
    val totalSec = us / 1_000_000L
    val m = totalSec / 60L
    val s = totalSec % 60L
    val remUs = us % 1_000_000L
    val safeFps = fps.coerceIn(1.0, 120.0)
    val frame = ((remUs / 1_000_000.0) * safeFps).toInt().coerceIn(0, safeFps.toInt())
    return String.format(Locale.US, "%02d:%02d.%02d", m, s, frame)
}
