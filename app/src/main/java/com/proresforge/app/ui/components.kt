// components.kt — Darkroom 设计系统共享组件(ForgeCard / StatusBadge / MonoSpecPill /
// DarkroomSegmentedBar / DarkroomChipFlow / InlineAlertBanner / EmptyStateView / LabeledSlider /
// FactRow)与本地化格式工具(体积、时长、时钟、相对时间、压缩率)。
package com.proresforge.app.ui

import androidx.annotation.DrawableRes
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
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
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.proresforge.app.R
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

enum class BadgeTone { NEUTRAL, PRIMARY, DONE, WARN, ERROR, INFO }

/** Darkroom 标准圆角卡片容器(自带 1dp 细描边,不加额外外侧横向 padding 以免与页面 16dp 栅格叠加)。 */
@Composable
fun ForgeCard(
    modifier: Modifier = Modifier,
    containerColor: Color = MaterialTheme.colorScheme.surface,
    borderColor: Color = DarkroomTheme.colors.hairline,
    contentPadding: PaddingValues = PaddingValues(14.dp),
    content: @Composable ColumnScope.() -> Unit,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(16.dp),
        color = containerColor,
        border = BorderStroke(1.dp, borderColor),
    ) {
        Column(Modifier.padding(contentPadding), content = content)
    }
}

/** 语义状态/格式微胶囊。 */
@Composable
fun StatusBadge(
    text: String,
    tone: BadgeTone = BadgeTone.NEUTRAL,
    mono: Boolean = false,
    modifier: Modifier = Modifier,
) {
    val ext = DarkroomTheme.colors
    val cs = MaterialTheme.colorScheme
    val (bg, fg, border) = when (tone) {
        BadgeTone.NEUTRAL -> Triple(cs.surfaceVariant, cs.onSurfaceVariant, ext.hairline)
        BadgeTone.PRIMARY -> Triple(ext.primarySoft, cs.primary, Color.Transparent)
        BadgeTone.DONE -> Triple(ext.doneSoft, ext.done, Color.Transparent)
        BadgeTone.WARN -> Triple(ext.warnSoft, ext.warn, Color.Transparent)
        BadgeTone.ERROR -> Triple(ext.errorSoft, cs.error, Color.Transparent)
        BadgeTone.INFO -> Triple(ext.infoSoft, ext.info, Color.Transparent)
    }
    Box(
        modifier = modifier
            .clip(RoundedCornerShape(6.dp))
            .background(bg)
            .then(
                if (border != Color.Transparent) {
                    Modifier.border(1.dp, border, RoundedCornerShape(6.dp))
                } else {
                    Modifier
                },
            )
            .padding(horizontal = 7.dp, vertical = 2.dp),
    ) {
        Text(
            text = text,
            style = if (mono) MonoSpecStyle else MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
            color = fg,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

/** 等宽技术规格胶囊(媒体信息条 / 参数角标)。 */
@Composable
fun MonoSpecPill(text: String, modifier: Modifier = Modifier) {
    StatusBadge(text = text, tone = BadgeTone.NEUTRAL, mono = true, modifier = modifier)
}

/** 凹槽式等宽分段选择器(画质/音频/主题/DNG 管线等 2-3 选 1 控件)。 */
@Composable
fun DarkroomSegmentedBar(
    options: List<String>,
    selectedIndex: Int,
    onSelect: (Int) -> Unit,
    modifier: Modifier = Modifier,
) {
    val ext = DarkroomTheme.colors
    val cs = MaterialTheme.colorScheme
    Row(
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(10.dp))
            .background(cs.background)
            .border(1.dp, ext.hairline, RoundedCornerShape(10.dp))
            .padding(3.dp),
        horizontalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        options.forEachIndexed { index, label ->
            val selected = index == selectedIndex
            Box(
                modifier = Modifier
                    .weight(1f)
                    .clip(RoundedCornerShape(7.dp))
                    .background(if (selected) cs.surfaceContainerHighest else Color.Transparent)
                    .clickable { onSelect(index) }
                    .padding(horizontal = 6.dp, vertical = 8.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelLarge,
                    color = if (selected) cs.onSurface else cs.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

/** 流式选择芯片组(分辨率/帧率/历史筛选)。 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun DarkroomChipFlow(
    options: List<String>,
    selectedIndex: Int,
    onSelect: (Int) -> Unit,
    mono: Boolean = false,
    modifier: Modifier = Modifier,
) {
    val ext = DarkroomTheme.colors
    val cs = MaterialTheme.colorScheme
    FlowRow(
        modifier = modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        options.forEachIndexed { index, label ->
            val selected = index == selectedIndex
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(9.dp))
                    .background(if (selected) ext.primarySoft else cs.surfaceVariant)
                    .border(
                        width = 1.dp,
                        color = if (selected) ext.primaryBorder else ext.hairline,
                        shape = RoundedCornerShape(9.dp),
                    )
                    .clickable { onSelect(index) }
                    .padding(horizontal = 12.dp, vertical = 7.dp),
            ) {
                Text(
                    text = label,
                    style = if (mono) {
                        MonoSpecStyle.copy(fontWeight = if (selected) FontWeight.Bold else FontWeight.Medium)
                    } else {
                        MaterialTheme.typography.labelLarge
                    },
                    color = if (selected) cs.primary else cs.onSurfaceVariant,
                    maxLines = 1,
                )
            }
        }
    }
}

/** 情境告警横幅(HDR 提示 / 坏文件移除 / 大尺寸 DNG 预估)。 */
@Composable
fun InlineAlertBanner(
    message: String,
    tone: BadgeTone,
    @DrawableRes iconRes: Int = R.drawable.ic_warning,
    actionLabel: String? = null,
    onAction: (() -> Unit)? = null,
    modifier: Modifier = Modifier,
) {
    val ext = DarkroomTheme.colors
    val cs = MaterialTheme.colorScheme
    val (bg, fg, border) = when (tone) {
        BadgeTone.ERROR -> Triple(ext.errorSoft, cs.error, ext.errorBorder)
        BadgeTone.WARN -> Triple(ext.warnSoft, ext.warn, ext.warnBorder)
        BadgeTone.INFO -> Triple(ext.infoSoft, ext.info, ext.infoBorder)
        BadgeTone.DONE -> Triple(ext.doneSoft, ext.done, ext.done.copy(alpha = 0.35f))
        else -> Triple(ext.primarySoft, cs.primary, ext.primaryBorder)
    }
    Row(
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(bg)
            .border(1.dp, border, RoundedCornerShape(12.dp))
            .padding(horizontal = 11.dp, vertical = 9.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(
            painter = painterResource(iconRes),
            contentDescription = null,
            tint = fg,
            modifier = Modifier.size(16.dp),
        )
        Text(
            text = message,
            style = MaterialTheme.typography.bodySmall,
            color = fg,
            modifier = Modifier.weight(1f),
        )
        if (actionLabel != null && onAction != null) {
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(8.dp))
                    .background(fg.copy(alpha = 0.16f))
                    .clickable(onClick = onAction)
                    .padding(horizontal = 9.dp, vertical = 5.dp),
            ) {
                Text(
                    text = actionLabel,
                    style = MaterialTheme.typography.labelMedium,
                    color = fg,
                    maxLines = 1,
                )
            }
        }
    }
}

/** 带图标与主引导动作的空状态占位。 */
@Composable
fun EmptyStateView(
    @DrawableRes iconRes: Int,
    title: String,
    description: String,
    actionLabel: String? = null,
    onAction: (() -> Unit)? = null,
    modifier: Modifier = Modifier,
) {
    val ext = DarkroomTheme.colors
    val cs = MaterialTheme.colorScheme
    Column(
        modifier = modifier
            .fillMaxWidth()
            .padding(horizontal = 28.dp, vertical = 48.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center,
    ) {
        Box(
            modifier = Modifier
                .size(56.dp)
                .clip(RoundedCornerShape(16.dp))
                .background(cs.surface)
                .border(1.dp, ext.hairline, RoundedCornerShape(16.dp)),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                painter = painterResource(iconRes),
                contentDescription = null,
                tint = cs.onSurfaceVariant,
                modifier = Modifier.size(26.dp),
            )
        }
        Spacer(Modifier.height(14.dp))
        Text(
            text = title,
            style = MaterialTheme.typography.titleMedium,
            color = cs.onSurface,
            textAlign = TextAlign.Center,
        )
        Spacer(Modifier.height(6.dp))
        Text(
            text = description,
            style = MaterialTheme.typography.bodySmall,
            color = cs.onSurfaceVariant,
            textAlign = TextAlign.Center,
        )
        if (actionLabel != null && onAction != null) {
            Spacer(Modifier.height(16.dp))
            Button(
                onClick = onAction,
                shape = RoundedCornerShape(11.dp),
                colors = ButtonDefaults.buttonColors(
                    containerColor = cs.primary,
                    contentColor = cs.onPrimary,
                ),
            ) {
                Text(actionLabel, style = MaterialTheme.typography.labelLarge)
            }
        }
    }
}

/** 滑块 + 左标签右等宽数值:LUT 强度等处使用。 */
@Composable
fun LabeledSlider(
    label: String,
    value: Float,
    valueRange: ClosedFloatingPointRange<Float>,
    steps: Int = 0,
    onChange: (Float) -> Unit,
    valueText: String,
) {
    val cs = MaterialTheme.colorScheme
    Column(Modifier.fillMaxWidth()) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = label,
                style = MaterialTheme.typography.bodySmall,
                color = cs.onSurfaceVariant,
            )
            Text(
                text = valueText,
                style = MonoSpecStyle.copy(fontWeight = FontWeight.Bold),
                color = cs.primary,
            )
        }
        Slider(
            value = value,
            onValueChange = onChange,
            valueRange = valueRange,
            steps = steps,
            colors = SliderDefaults.colors(
                thumbColor = cs.primary,
                activeTrackColor = cs.primary,
                inactiveTrackColor = cs.surfaceContainerHighest,
            ),
        )
    }
}

/** 两列文本行:左标签(定宽小号灰字),右值(正文色,可多行截断)。 */
@Composable
fun FactRow(label: String, value: String, warn: Boolean = false, monoValue: Boolean = false) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(vertical = 2.dp),
        verticalAlignment = Alignment.Top,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.widthIn(min = 76.dp),
        )
        // U-16:标签与值之间留 8dp(大字体下不贴在一起)
        Spacer(Modifier.width(8.dp))
        Text(
            text = value,
            style = if (monoValue) MonoSpecStyle else MaterialTheme.typography.bodyMedium,
            color = if (warn) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface,
            maxLines = 3,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

/** 进度行:pct >= 0 显示确定进度条,pct == -1 显示不确定进度条;detail 为阶段/帧数文字。 */
@Composable
fun ProgressRow(pct: Int, detail: String) {
    val cs = MaterialTheme.colorScheme
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(vertical = 6.dp),
    ) {
        if (pct in 0..100) {
            LinearProgressIndicator(
                progress = { pct / 100f },
                modifier = Modifier
                    .fillMaxWidth()
                    .height(6.dp),
                color = cs.primary,
                trackColor = cs.surfaceContainerHighest,
                strokeCap = StrokeCap.Round,
            )
        } else {
            LinearProgressIndicator(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(6.dp),
                color = cs.primary,
                trackColor = cs.surfaceContainerHighest,
                strokeCap = StrokeCap.Round,
            )
        }
        Spacer(Modifier.height(4.dp))
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Text(
                text = detail,
                style = MaterialTheme.typography.bodySmall,
                color = cs.onSurfaceVariant,
            )
            Text(
                text = if (pct in 0..100) "$pct%" else stringResource(R.string.progress_indeterminate),
                style = MonoSpecStyle.copy(fontWeight = FontWeight.Bold),
                color = cs.primary,
            )
        }
    }
}

/** 字节数 → "12.3 KB / 4.5 MB / 1.02 GB";未知(<=0)显示 "-"。 */
fun formatSize(bytes: Long): String = when {
    bytes <= 0L -> "-"
    bytes < 1024L * 1024L -> "%.1f KB".format(Locale.US, bytes / 1024.0)
    bytes < 1024L * 1024L * 1024L -> "%.1f MB".format(Locale.US, bytes / 1024.0 / 1024.0)
    else -> "%.2f GB".format(Locale.US, bytes / 1024.0 / 1024.0 / 1024.0)
}

/** 毫秒 → "m:ss" 或 "h:mm:ss"。 */
fun formatDurationMs(ms: Long): String {
    if (ms <= 0) return "-"
    val totalSec = ms / 1000
    val h = totalSec / 3600
    val m = totalSec % 3600 / 60
    val s = totalSec % 60
    return if (h > 0) {
        "%d:%02d:%02d".format(Locale.US, h, m, s)
    } else {
        "%d:%02d".format(Locale.US, m, s)
    }
}

/** 微秒(MediaFacts.durationUs)→ 时长文本。 */
fun formatDurationUs(us: Long): String = if (us > 0) formatDurationMs(us / 1000) else "-"

/** epoch 毫秒 → 本地 "HH:mm:ss"。 */
fun formatClock(epochMs: Long): String =
    if (epochMs <= 0) "-"
    else SimpleDateFormat("HH:mm:ss", Locale.getDefault()).format(Date(epochMs))

/** 计算体积压缩节省百分比(0..99);无压缩或大小无效返回 null。 */
fun compressionSavedPct(inSize: Long, outSize: Long): Int? {
    if (inSize <= 0L || outSize <= 0L || outSize >= inSize) return null
    val saved = ((inSize - outSize).toDouble() / inSize.toDouble() * 100.0).toInt()
    return saved.takeIf { it >= 5 }?.coerceAtMost(99)
}

/** 历史条目相对时间格式化(如 刚刚 / 14 分钟前 / 3 小时前 / 12-30)。 */
@Composable
fun formatRelativeTime(epochMs: Long, nowMs: Long = System.currentTimeMillis()): String {
    if (epochMs <= 0L) return "-"
    val diffSec = ((nowMs - epochMs) / 1000L).coerceAtLeast(0L)
    return when {
        diffSec < 60L -> stringResource(R.string.time_just_now)
        diffSec < 3600L -> stringResource(R.string.time_minutes_ago, (diffSec / 60L).toInt())
        diffSec < 86400L -> stringResource(R.string.time_hours_ago, (diffSec / 3600L).toInt())
        diffSec < 7 * 86400L -> stringResource(R.string.time_days_ago, (diffSec / 86400L).toInt())
        else -> SimpleDateFormat("MM-dd HH:mm", Locale.getDefault()).format(Date(epochMs))
    }
}
