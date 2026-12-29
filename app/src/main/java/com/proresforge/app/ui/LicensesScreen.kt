// LicensesScreen.kt — 开源许可底部抽屉(S-2):从 assets/licenses/ 读取 NOTICE.md 与
// 各第三方许可证全文,随包分发;支持按许可文件标签一键切换浏览(U-17 扁平行懒加载保持丝滑)。
package com.proresforge.app.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.BottomSheetDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.proresforge.app.R
import com.proresforge.app.ui.theme.DarkroomTheme
import com.proresforge.app.ui.theme.MonoSpecStyle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

private const val LICENSES_ASSETS_DIR = "licenses"

/** 一个许可证文本文件(文件名去掉扩展名作标题)。 */
private data class LicenseDoc(val title: String, val body: String)

/** U-17:LazyColumn 的扁平行(文档标题 / 正文一行)。 */
private sealed interface LicenseRow {
    data class Title(val text: String) : LicenseRow
    data class Line(val text: String) : LicenseRow
}

private fun stripInlineMarkdown(s: String): String = s
    .replace(Regex("\\[([^\\]]+)]\\(([^)]+)\\)")) { m -> "${m.groupValues[1]} (${m.groupValues[2]})" }
    .replace("**", "")
    .replace("__", "")
    .replace("`", "")

private fun LicenseDoc.toRows(): List<LicenseRow> = buildList {
    add(LicenseRow.Title(title))
    body.lineSequence().forEach { raw ->
        val line = raw.trimEnd()
        val text = line.trim()
        if (text.isEmpty()) return@forEach
        when {
            text.all { ch -> ch == '-' || ch == '*' || ch == '_' } -> Unit
            text.startsWith("|") || text.endsWith("|") ->
                if (text.trim('|', '-', ':', ' ').isEmpty()) Unit
                else add(
                    LicenseRow.Line(
                        stripInlineMarkdown(
                            text.trim('|').split('|').joinToString("   ") { cell -> cell.trim() },
                        ),
                    ),
                )
            text.startsWith("#") -> add(LicenseRow.Title(stripInlineMarkdown(text.trimStart('#').trim())))
            text.startsWith(">") -> add(LicenseRow.Line(stripInlineMarkdown(text.trimStart('>').trim())))
            else -> add(
                LicenseRow.Line(
                    stripInlineMarkdown(line.removePrefix("- ").removePrefix("* ").removePrefix("+ ")),
                ),
            )
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun LicensesDialog(onDismiss: () -> Unit) {
    val context = LocalContext.current
    val cs = MaterialTheme.colorScheme
    val ext = DarkroomTheme.colors
    var docs by remember { mutableStateOf<List<LicenseDoc>?>(null) }
    var selectedDocIndex by remember { mutableIntStateOf(0) }

    LaunchedEffect(Unit) {
        docs = withContext(Dispatchers.IO) {
            runCatching {
                val names = context.assets.list(LICENSES_ASSETS_DIR).orEmpty()
                    .filter { it.endsWith(".txt") || it.endsWith(".md") }
                    .sortedWith(
                        compareByDescending<String> { it.equals("NOTICE.md", ignoreCase = true) }
                            .thenBy { it },
                    )
                names.map { name ->
                    val body = context.assets.open("$LICENSES_ASSETS_DIR/$name")
                        .use { it.readBytes().toString(Charsets.UTF_8) }
                    LicenseDoc(title = name.substringBeforeLast('.'), body = body)
                }
            }.getOrElse { emptyList() }
        }
    }

    val currentDoc = docs?.getOrNull(selectedDocIndex)
    val rows = remember(currentDoc) { currentDoc?.toRows().orEmpty() }
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = cs.surface,
        contentColor = cs.onSurface,
        dragHandle = { BottomSheetDefaults.DragHandle(color = ext.borderStrong) },
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .padding(horizontal = 16.dp, vertical = 4.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = stringResource(R.string.licenses_title),
                    style = MaterialTheme.typography.titleLarge,
                    color = cs.onSurface,
                )
                IconButton(onClick = onDismiss) {
                    Icon(
                        painter = painterResource(R.drawable.ic_close),
                        contentDescription = stringResource(R.string.licenses_close),
                        tint = cs.onSurfaceVariant,
                        modifier = Modifier.size(18.dp),
                    )
                }
            }

            val list = docs
            when {
                list == null -> {
                    Text(
                        text = stringResource(R.string.progress_indeterminate),
                        modifier = Modifier.padding(vertical = 24.dp),
                        style = MaterialTheme.typography.bodyMedium,
                        color = cs.onSurfaceVariant,
                    )
                }

                list.isEmpty() -> {
                    Text(
                        text = stringResource(R.string.licenses_load_failed),
                        modifier = Modifier.padding(vertical = 24.dp),
                        style = MaterialTheme.typography.bodyMedium,
                        color = cs.error,
                    )
                }

                else -> {
                    // 许可文档横向快速切换条
                    LazyRow(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        contentPadding = PaddingValues(vertical = 8.dp),
                    ) {
                        itemsIndexed(list) { index, doc ->
                            val selected = index == selectedDocIndex
                            Box(
                                modifier = Modifier
                                    .clip(RoundedCornerShape(8.dp))
                                    .background(if (selected) ext.primarySoft else cs.surfaceVariant)
                                    .border(
                                        1.dp,
                                        if (selected) ext.primaryBorder else ext.hairline,
                                        RoundedCornerShape(8.dp),
                                    )
                                    .clickable { selectedDocIndex = index }
                                    .padding(horizontal = 10.dp, vertical = 6.dp),
                            ) {
                                Text(
                                    text = doc.title,
                                    style = MonoSpecStyle.copy(
                                        fontWeight = if (selected) FontWeight.Bold else FontWeight.Medium,
                                    ),
                                    color = if (selected) cs.primary else cs.onSurfaceVariant,
                                )
                            }
                        }
                    }

                    Spacer(Modifier.height(6.dp))

                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 200.dp, max = 380.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .background(cs.background)
                            .border(1.dp, ext.hairline, RoundedCornerShape(12.dp)),
                    ) {
                        LazyColumn(
                            modifier = Modifier.fillMaxWidth(),
                            contentPadding = PaddingValues(14.dp),
                            verticalArrangement = Arrangement.spacedBy(3.dp),
                        ) {
                            items(rows.size) { i ->
                                when (val row = rows[i]) {
                                    is LicenseRow.Title -> Text(
                                        text = row.text,
                                        style = MaterialTheme.typography.titleSmall,
                                        color = cs.primary,
                                        modifier = Modifier.padding(top = 8.dp, bottom = 2.dp),
                                    )

                                    is LicenseRow.Line -> Text(
                                        text = row.text,
                                        style = MaterialTheme.typography.bodySmall,
                                        fontFamily = FontFamily.Monospace,
                                        color = cs.onSurfaceVariant,
                                    )
                                }
                            }
                        }
                    }
                }
            }

            Spacer(Modifier.height(12.dp))
            Button(
                onClick = onDismiss,
                modifier = Modifier.fillMaxWidth(),
                shape = RoundedCornerShape(11.dp),
                colors = ButtonDefaults.buttonColors(
                    containerColor = cs.surfaceVariant,
                    contentColor = cs.onSurface,
                ),
            ) {
                Text(stringResource(R.string.licenses_close))
            }
            Spacer(Modifier.height(12.dp))
        }
    }
}
