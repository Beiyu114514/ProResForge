// HistoryScreen.kt — Darkroom 历史归档页:
// - 移除重复标题栏与内置日志/许可按钮(已收进 AppNav 全局顶栏与设置抽屉);
// - 新增「全部 / 已完成 / 失败·取消」状态筛选芯片;
// - 卡片展示相对时间戳、语义状态胶囊、体积压缩率(-XX%)、LUT 标签、轻量化打开/分享与一键「复用参数/重试」。
package com.proresforge.app.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.proresforge.app.R
import com.proresforge.app.data.HistoryItem
import com.proresforge.app.data.JobState
import com.proresforge.app.data.JobStore
import com.proresforge.app.data.OutFormat
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle

private const val FILTER_ALL = 0
private const val FILTER_DONE = 1
private const val FILTER_FAILED = 2

@Composable
fun HistoryScreen(
    modifier: Modifier = Modifier,
    onReuseRecipe: (HistoryItem) -> Unit = {},
) {
    val context = LocalContext.current
    val jobStore = remember(context) { JobStore.get(context) }
    val history by jobStore.history.collectAsStateWithLifecycle()
    var filter by rememberSaveable { mutableIntStateOf(FILTER_ALL) }

    val ordered = remember(history) { history.sortedByDescending { it.ts } }
    val doneCount = remember(ordered) { ordered.count { it.state == JobState.DONE } }
    val failedCount = remember(ordered) {
        ordered.count { it.state == JobState.FAILED || it.state == JobState.CANCELLED }
    }
    val filtered = remember(ordered, filter) {
        when (filter) {
            FILTER_DONE -> ordered.filter { it.state == JobState.DONE }
            FILTER_FAILED -> ordered.filter {
                it.state == JobState.FAILED || it.state == JobState.CANCELLED
            }
            else -> ordered
        }
    }

    Column(modifier.fillMaxSize()) {
        if (ordered.isNotEmpty()) {
            Box(Modifier.padding(start = 16.dp, end = 16.dp, top = 12.dp, bottom = 4.dp)) {
                DarkroomChipFlow(
                    options = listOf(
                        "${stringResource(R.string.history_filter_all)} ${ordered.size}",
                        "${stringResource(R.string.history_filter_done)} $doneCount",
                        "${stringResource(R.string.history_filter_failed)} $failedCount",
                    ),
                    selectedIndex = filter,
                    onSelect = { filter = it },
                )
            }
        }

        if (filtered.isEmpty()) {
            Box(
                modifier = Modifier
                    .weight(1f)
                    .fillMaxWidth(),
                contentAlignment = Alignment.Center,
            ) {
                EmptyStateView(
                    iconRes = R.drawable.ic_nav_history,
                    title = stringResource(R.string.history_empty),
                    description = stringResource(R.string.history_empty_desc),
                )
            }
        } else {
            LazyColumn(
                modifier = Modifier.weight(1f),
                contentPadding = PaddingValues(horizontal = 16.dp, vertical = 10.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                items(filtered, key = { it.id }) { item ->
                    HistoryCard(
                        item = item,
                        onOpen = {
                            openOutputUri(context, item.outputUriString, item.format.mime)
                        },
                        onShare = {
                            shareOutputUri(
                                context,
                                item.outputUriString,
                                item.format.mime,
                                item.outputName,
                            )
                        },
                        onReuse = { onReuseRecipe(item) },
                    )
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun HistoryCard(
    item: HistoryItem,
    onOpen: () -> Unit,
    onShare: () -> Unit,
    onReuse: () -> Unit,
) {
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    val isDone = item.state == JobState.DONE
    val isFailed = item.state == JobState.FAILED
    val savedPct = if (isDone) compressionSavedPct(item.inSize, item.outSize) else null

    ForgeCard(contentPadding = PaddingValues(13.dp)) {
        // 顶行:输入输出名 + 右侧语义状态胶囊与相对时间
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.Top,
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    text = item.inputName,
                    style = MaterialTheme.typography.titleSmall,
                    color = cs.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Spacer(Modifier.height(2.dp))
                Text(
                    text = "→ ${item.outputName}",
                    style = MonoSpecStyle,
                    color = cs.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Spacer(Modifier.width(8.dp))
            Column(
                horizontalAlignment = Alignment.End,
                verticalArrangement = Arrangement.spacedBy(3.dp),
            ) {
                StatusBadge(
                    text = historyStateLabel(item.state),
                    tone = when {
                        isDone -> BadgeTone.DONE
                        isFailed -> BadgeTone.ERROR
                        else -> BadgeTone.NEUTRAL
                    },
                )
                Text(
                    text = formatRelativeTime(item.ts),
                    style = MaterialTheme.typography.labelSmall,
                    color = ext.textMuted,
                )
            }
        }

        Spacer(Modifier.height(8.dp))

        // 规格与压缩率标签条
        FlowRow(
            horizontalArrangement = Arrangement.spacedBy(6.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            val fmtTag = stringResource(item.format.labelRes) +
                if (item.format == OutFormat.H265 && item.tenBit) " 10b" else ""
            MonoSpecPill(fmtTag)
            if (!item.lutName.isNullOrEmpty()) {
                StatusBadge(
                    text = "LUT ${(item.lutIntensity * 100).toInt()}%",
                    tone = BadgeTone.PRIMARY,
                    mono = true,
                )
            }
            if (!item.editRecipe.grade.isIdentity) {
                StatusBadge(text = stringResource(R.string.studio_graded_badge), tone = BadgeTone.PRIMARY)
            }
            if (item.editRecipe.clip.hasTrim) {
                StatusBadge(text = stringResource(R.string.studio_trimmed_badge), tone = BadgeTone.INFO)
            }
            if (savedPct != null) {
                StatusBadge(
                    text = stringResource(R.string.saved_size_pct, savedPct),
                    tone = BadgeTone.DONE,
                    mono = true,
                )
            }
        }

        Spacer(Modifier.height(7.dp))

        // 体积与耗时行(等宽数字)
        val sizeText = if (isDone) {
            "${formatSize(item.inSize)} → ${formatSize(item.outSize)}"
        } else {
            formatSize(item.inSize)
        }
        Text(
            text = "$sizeText · ${formatDurationMs(item.durationMs)}",
            style = MonoSpecStyle,
            color = cs.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )

        if (!item.lutName.isNullOrEmpty()) {
            Spacer(Modifier.height(2.dp))
            Text(
                text = stringResource(
                    R.string.fact_lut_value,
                    item.lutName.orEmpty(),
                    (item.lutIntensity * 100).toInt(),
                ),
                style = MaterialTheme.typography.labelSmall,
                color = ext.textMuted,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }

        val error = item.error
        if (!isDone && !error.isNullOrEmpty()) {
            Spacer(Modifier.height(8.dp))
            InlineAlertBanner(message = error, tone = BadgeTone.ERROR)
        }

        // 轻量化操作条:打开 / 分享 + 复用参数/一键重试
        Spacer(Modifier.height(10.dp))
        HorizontalDivider(thickness = 1.dp, color = ext.hairline)
        Spacer(Modifier.height(8.dp))
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (isDone) {
                CompactTonalActionButton(
                    iconRes = R.drawable.ic_play,
                    label = stringResource(R.string.open),
                    onClick = onOpen,
                )
                CompactTonalActionButton(
                    iconRes = R.drawable.ic_share,
                    label = stringResource(R.string.share),
                    onClick = onShare,
                )
            }
            Spacer(Modifier.weight(1f))
            CompactTonalActionButton(
                iconRes = R.drawable.ic_reuse,
                label = stringResource(if (isDone) R.string.btn_reuse_recipe else R.string.btn_retry_recipe),
                primary = !isDone,
                onClick = onReuse,
            )
        }
    }
}

@Composable
private fun historyStateLabel(state: JobState): String = stringResource(
    when (state) {
        JobState.QUEUED -> R.string.job_state_queued
        JobState.RUNNING -> R.string.job_state_running
        JobState.DONE -> R.string.job_state_done
        JobState.FAILED -> R.string.job_state_failed
        JobState.CANCELLED -> R.string.job_state_cancelled
    },
)
