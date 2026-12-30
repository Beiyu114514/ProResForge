package com.proresforge.app.data

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.BufferedReader
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.security.MessageDigest

/**
 * 暂存到 cacheDir 的 LUT 信息。
 * - path:cacheDir/luts/<sha256(uri)>.<ext> 绝对路径(传给 FFmpeg 的 lut= 行 / nativePreview)
 * - title:文件里的 TITLE(没有则 null);size:LUT_3D_SIZE(没有则 null);
 * - bytes:暂存文件字节数
 * - ext:"cube" / "3dl"(不含点)
 */
data class StagedLut(val path: String, val title: String?, val size: Int?, val ext: String, val bytes: Long = 0L)

/**
 * LUT 暂存管理(契约 §2 fd 语义末段 + §8.2)。
 * 只接受 3D LUT(.cube / .3dl;1D 表没有渲染路径,带 LUT_1D_SIZE 判非法);
 * 解析头部 TITLE / LUT_3D_SIZE,校验通过后整体拷到
 * context.cacheDir/luts/<sha256(uri 字符串)>.<ext>,非法返回 null。
 * (注:契约 §8.2 早期表述写过「.dat / sha1」,以这里的实现为准:
 *  <sha256(uri 字符串)>.<ext>。)
 * 暂存成功同时把「最近使用 LUT(uri + 名称)」写回 SettingsStore(契约 §8.2),
 * 强度不做处理(由 UI 的强度滑条负责)。
 */
class LutManager(context: Context) {

    private val appContext = context.applicationContext
    private val settings = SettingsStore(appContext)

    /** cacheDir/luts 目录(不存在则创建)。 */
    private val lutDir: File
        get() = File(appContext.cacheDir, "luts").apply { if (!exists()) mkdirs() }

    /** 暂存;非法(扩展名/1D 表/非法 LUT_3D_SIZE/无法读取/无 LUT 数据)返回 null。 */
    suspend fun stage(uri: Uri): StagedLut? = withContext(Dispatchers.IO) {
        val ext = extensionOf(uri) ?: return@withContext null

        // 原子落盘:直接流式写入唯一临时文件(免除整文件 ByteArray + String 双份驻留内存),
        // 校验通过后再 renameTo 原子替换(ext4 原子替换，无需先 delete dest)。
        val dest = File(lutDir, digest(uri.toString()) + "." + ext)
        // tmp 名带唯一后缀:固定名 "<dest>.tmp" 时,同一 uri 并发 stage 会写坏同一文件。
        val tmp = File(dest.parentFile, "${dest.name}.${System.nanoTime()}.tmp")
        val writtenBytes = try {
            val ins = appContext.contentResolver.openInputStream(uri) ?: return@withContext null
            ins.use { input ->
                FileOutputStream(tmp).use { output ->
                    input.copyCappedTo(output, MAX_BYTES)
                }
            }
        } catch (e: IOException) {
            tmp.delete()
            null
        } catch (e: SecurityException) {
            tmp.delete()
            null
        } ?: run {
            tmp.delete()
            return@withContext null
        }

        // 空文件判非法(超大文件 copyCappedTo 会直接返回 null)
        if (writtenBytes <= 0L) {
            tmp.delete()
            return@withContext null
        }

        val header = try {
            tmp.bufferedReader(Charsets.UTF_8).use { parseAndValidateLut(it, ext, writtenBytes) }
        } catch (e: IOException) {
            tmp.delete()
            return@withContext null
        }
        if (!header.valid) {
            tmp.delete()
            return@withContext null
        }

        try {
            if (!tmp.renameTo(dest)) {
                tmp.delete()
                return@withContext null
            }
        } catch (e: IOException) {
            tmp.delete()
            return@withContext null
        }

        // 契约 §8.2:记录最近使用的 LUT(不含强度)
        settings.lastLutUri = uri.toString()
        settings.lastLutName = header.title ?: displayNameOf(uri)

        StagedLut(
            path = dest.absolutePath,
            title = header.title,
            size = header.size,
            ext = ext,
            bytes = writtenBytes,
        )
    }

    // ------------------------------------------------------------------ 内部实现

    /** 扩展名小写(不含点);只接受 cube/3dl,其它返回 null。 */
    private fun extensionOf(uri: Uri): String? {
        val name = displayNameOf(uri)?.lowercase()
        val byName = name?.substringAfterLast('.', "")?.takeIf { it.isNotEmpty() && it != name }
        val byMime = appContext.contentResolver.getType(uri)
            ?.substringAfterLast('/', "")?.lowercase()
        return (byName ?: byMime)?.takeIf { it in EXT_ORDER }
    }

    private fun displayNameOf(uri: Uri): String? = try {
        appContext.contentResolver.query(
            uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null
        )?.use { c -> if (c.moveToFirst()) c.getString(0) else null }
            ?: uri.lastPathSegment?.substringAfterLast('/')
    } catch (e: Exception) {
        uri.lastPathSegment?.substringAfterLast('/')
    }

    /** sha256(uri 字符串) 十六进制小写。 */
    private fun digest(s: String): String =
        MessageDigest.getInstance("SHA-256").digest(s.toByteArray(Charsets.UTF_8))
            .joinToString("") { b -> "%02x".format(b) }

    /** 限长流式复制:超过 limit 字节立即返回 null(判非法),不占用整文件内存。 */
    private fun InputStream.copyCappedTo(out: FileOutputStream, limit: Long): Long? {
        val chunk = ByteArray(16 * 1024)
        var total = 0L
        while (true) {
            val n = read(chunk)
            if (n < 0) break
            total += n
            if (total > limit) return null
            out.write(chunk, 0, n)
        }
        return total
    }

    companion object {
        /** 接受的扩展名(缓存路径的扩展名也由此决定)。 */
        private val EXT_ORDER = listOf("cube", "3dl")

        /** LUT 文件体积上限(16 MiB):超过即判非法。 */
        private const val MAX_BYTES = 16L * 1024L * 1024L
    }
}

internal data class LutHeader(val valid: Boolean, val title: String?, val size: Int?)

private const val LUT_MAX_LINE_CHARS = 8192
private const val LUT_MAX_SCAN_LINES = 3_000_000
private val WHITESPACE_RE = Regex("\\s+")

/**
 * 流式校验 3D LUT（.cube / .3dl）完整数据行数与头部合法性（O(1) 内存，零 Android 依赖）。
 *
 * 与 native 解析语义对齐：
 * - `.cube`: 必须包含唯一合法 `LUT_3D_SIZE`（2..256），拒绝 `LUT_1D_SIZE` 与非数据垃圾行，
 *   数据行数必须精确等于 `size^3`（并在发现文件字节数不可能容纳 `size^3` 行时立即早退）。
 * - `.3dl`: 拒绝 `LUT_1D_SIZE`；支持可选 Autodesk 网格首行（2..256 个单调非降整数）或
 *   `LUT_3D_SIZE`/`SIZE`，校验所有数据行为合法 RGB 三元组且总数匹配 `size^3`（无网格头时须
 *   为合法完全立方 `N^3`, `N in 2..256`）。
 */
internal fun parseAndValidateLut(
    reader: BufferedReader,
    ext: String,
    fileBytes: Long = -1L,
): LutHeader {
    val isCube = ext.equals("cube", ignoreCase = true)
    var title: String? = null
    var size: Int? = null
    var expectedRows: Long = -1L
    var dataLines: Long = 0L
    var scanned = 0
    var isFirstLine = true
    var firstTripletWasMonotonicInts = false

    while (scanned < LUT_MAX_SCAN_LINES) {
        val raw = readLutLineCapped(reader, LUT_MAX_LINE_CHARS) ?: break
        scanned++
        val cleaned = if (isFirstLine) {
            isFirstLine = false
            raw.trimStart('\uFEFF')
        } else {
            raw
        }
        val line = cleaned.trim()
        if (line.isEmpty() || line.startsWith("#")) continue

        val firstSpace = line.indexOfFirst { it.isWhitespace() }
        val key = (if (firstSpace < 0) line else line.substring(0, firstSpace)).uppercase()
        val value = if (firstSpace < 0) "" else line.substring(firstSpace).trim()

        when (key) {
            "TITLE" -> {
                title = value.trim('"', '\'', ' ').ifEmpty { null }
            }

            "LUT_1D_SIZE" -> {
                return LutHeader(valid = false, title = title, size = null)
            }

            "LUT_3D_SIZE", "SIZE" -> {
                if (size != null) {
                    return LutHeader(valid = false, title = title, size = null)
                }
                val parsed = parseFirstLutInt(value)
                if (parsed == null || parsed !in 2..256) {
                    return LutHeader(valid = false, title = title, size = null)
                }
                val exp = parsed.toLong() * parsed.toLong() * parsed.toLong()
                // 每行至少 "0 0 0" (5B) + 前置换行 (6B/行)，极小文件直接拒收
                if (fileBytes >= 0L && fileBytes < exp * 6L - 1L) {
                    return LutHeader(valid = false, title = title, size = null)
                }
                size = parsed
                expectedRows = exp
            }

            "DOMAIN_MIN", "DOMAIN_MAX" -> {
                if (!isExactFiniteTriplet(value)) {
                    return LutHeader(valid = false, title = title, size = null)
                }
            }

            else -> {
                val tokens = line.split(WHITESPACE_RE)
                if (!isCube && size == null && dataLines == 0L && tokens.size != 3) {
                    // Autodesk .3dl 首行网格映射表（N 个单调非降整数，N in 2..256）
                    val meshN = parse3dlMeshLine(tokens)
                    if (meshN != null) {
                        val exp = meshN.toLong() * meshN.toLong() * meshN.toLong()
                        if (fileBytes >= 0L && fileBytes < exp * 6L - 1L) {
                            return LutHeader(valid = false, title = title, size = null)
                        }
                        size = meshN
                        expectedRows = exp
                        continue
                    }
                    return LutHeader(valid = false, title = title, size = null)
                }
                if (!isExactFiniteTripletTokens(tokens)) {
                    return LutHeader(valid = false, title = title, size = null)
                }
                if (!isCube && dataLines == 0L && size == null && parse3dlMeshLine(tokens) != null) {
                    firstTripletWasMonotonicInts = true
                }
                dataLines++
                if (expectedRows > 0L && dataLines > expectedRows) {
                    return LutHeader(valid = false, title = title, size = null)
                }
            }
        }
    }

    if (isCube) {
        val valid = size != null && dataLines == expectedRows
        return LutHeader(valid = valid, title = title, size = if (valid) size else null)
    }

    // .3dl 终检
    if (size != null) {
        val valid = dataLines == expectedRows
        return LutHeader(valid = valid, title = title, size = if (valid) size else null)
    }
    // 处理 3 点网格首行恰好 3 个 token（3^3 + 1 = 28 行）的情形
    if (firstTripletWasMonotonicInts && dataLines == 28L) {
        return LutHeader(valid = true, title = title, size = 3)
    }
    val inferredSize = exactCubeRootInRange(dataLines, 2, 256)
    return LutHeader(valid = inferredSize != null, title = title, size = inferredSize)
}

/** 读取单行并限制缓冲字符数；兼容 LF / CRLF / 纯 CR 换行，遇到超长行时丢弃行尾防 OOM。 */
private fun readLutLineCapped(reader: BufferedReader, maxChars: Int): String? {
    val sb = StringBuilder()
    var sawAny = false
    while (true) {
        val ch = reader.read()
        if (ch < 0) return if (sawAny) sb.toString() else null
        sawAny = true
        if (ch == '\n'.code) break
        if (ch == '\r'.code) {
            reader.mark(1)
            if (reader.read() != '\n'.code) reader.reset()
            break
        }
        if (sb.length < maxChars) sb.append(ch.toChar())
    }
    return sb.toString()
}

private fun isExactFiniteTriplet(text: String): Boolean {
    if (text.isEmpty()) return false
    return isExactFiniteTripletTokens(text.split(WHITESPACE_RE))
}

private fun isExactFiniteTripletTokens(tokens: List<String>): Boolean {
    if (tokens.size != 3) return false
    for (t in tokens) {
        val v = t.toFloatOrNull() ?: return false
        if (!v.isFinite()) return false
    }
    return true
}

private fun parse3dlMeshLine(tokens: List<String>): Int? {
    if (tokens.size !in 2..256) return null
    var prev = Int.MIN_VALUE
    for (t in tokens) {
        val v = t.toIntOrNull() ?: return null
        if (v < 0 || v < prev) return null
        prev = v
    }
    return tokens.size
}

private fun exactCubeRootInRange(count: Long, minN: Int, maxN: Int): Int? {
    if (count < minN.toLong() * minN * minN) return null
    for (n in minN..maxN) {
        val cube = n.toLong() * n.toLong() * n.toLong()
        if (cube == count) return n
        if (cube > count) return null
    }
    return null
}

private fun parseFirstLutInt(rest: String): Int? =
    rest.trim().split(WHITESPACE_RE).firstOrNull()?.toIntOrNull()
