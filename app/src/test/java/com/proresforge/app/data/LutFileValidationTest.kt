package com.proresforge.app.data

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.BufferedReader
import java.io.StringReader

/**
 * LutFile 流式校验纯 JVM 单测（覆盖 .cube / .3dl 完整行数、1D 拒收与小文件大尺寸防御）。
 */
class LutFileValidationTest {

    private fun validate(text: String, ext: String, passSize: Boolean = true): LutHeader {
        val bytes = if (passSize) text.toByteArray(Charsets.UTF_8).size.toLong() else -1L
        return BufferedReader(StringReader(text)).use { parseAndValidateLut(it, ext, bytes) }
    }

    private fun validCube(n: Int, title: String? = "Test"): String = buildString {
        if (title != null) append("TITLE \"").append(title).append("\"\n")
        append("LUT_3D_SIZE ").append(n).append('\n')
        append("DOMAIN_MIN 0.0 0.0 0.0\n")
        append("DOMAIN_MAX 1.0 1.0 1.0\n")
        val total = n * n * n
        for (i in 0 until total) {
            append("0.0 0.5 1.0\n")
        }
    }

    @Test
    fun validCubePassesWithExactRowCount() {
        val h = validate(validCube(2, "Identity 2"), "cube")
        assertTrue(h.valid)
        assertEquals("Identity 2", h.title)
        assertEquals(2, h.size)
    }

    @Test
    fun headerOnlyCubeWithoutDataRowsIsRejected() {
        val h = validate("TITLE \"Empty\"\nLUT_3D_SIZE 33\n", "cube")
        assertFalse(h.valid)
        assertNull(h.size)
    }

    @Test
    fun truncatedCubeWithTooFewRowsIsRejected() {
        val text = buildString {
            append("LUT_3D_SIZE 3\n")
            repeat(26) { append("0.0 0.0 0.0\n") } // expects 27
        }
        val h = validate(text, "cube")
        assertFalse(h.valid)
    }

    @Test
    fun cubeWithExtraRowsOrDuplicateSizeOr1dIsRejected() {
        val extra = validCube(2) + "0.0 0.0 0.0\n"
        assertFalse(validate(extra, "cube").valid)

        val dup = "LUT_3D_SIZE 2\n" + validCube(2)
        assertFalse(validate(dup, "cube").valid)

        val lut1d = "LUT_1D_SIZE 33\n0.0 0.0 0.0\n"
        assertFalse(validate(lut1d, "cube").valid)

        val tiny256 = "LUT_3D_SIZE 256\n"
        assertFalse(validate(tiny256, "cube").valid)
    }

    @Test
    fun valid3dlWithMeshHeaderAndHeaderlessCubePass() {
        val withMesh = buildString {
            append("# Autodesk 3DL\n")
            append("0 512 1023\n") // 3-point shaper mesh
            repeat(27) { append("0 512 1023\n") }
        }
        val h1 = validate(withMesh, "3dl")
        assertTrue(h1.valid)
        assertEquals(3, h1.size)

        val with4Mesh = buildString {
            append("0 341 682 1023\n")
            repeat(64) { append("0 512 1023\n") }
        }
        val h2 = validate(with4Mesh, "3dl")
        assertTrue(h2.valid)
        assertEquals(4, h2.size)

        val headerless = buildString {
            repeat(8) { append("0 512 1023\n") }
        }
        val h3 = validate(headerless, "3dl")
        assertTrue(h3.valid)
        assertEquals(2, h3.size)
    }

    @Test
    fun truncatedOrGarbage3dlIsRejected() {
        val shortMesh = buildString {
            append("0 341 682 1023\n")
            repeat(10) { append("0 512 1023\n") } // expects 64
        }
        assertFalse(validate(shortMesh, "3dl").valid)

        val nonCube = buildString {
            repeat(10) { append("0 512 1023\n") }
        }
        assertFalse(validate(nonCube, "3dl").valid)
    }

    @Test
    fun cubeGrammarMatchesNativeStrictlyRejectingSizeAliasLowercaseAndNonFinite() {
        val base = validCube(2)
        // SIZE 别名与小写关键字不得通过 .cube 校验（与 pf_color_ref.h / Rust color.rs 严格对齐）
        assertFalse(validate(base.replace("LUT_3D_SIZE", "SIZE"), "cube").valid)
        assertFalse(validate(base.replace("LUT_3D_SIZE", "lut_3d_size"), "cube").valid)
        assertFalse(validate(base.replace("DOMAIN_MIN", "domain_min"), "cube").valid)
        assertFalse(validate(base.replace("LUT_3D_SIZE 2", "LUT_3D_SIZE 2 extra"), "cube").valid)
        assertFalse(validate(base.replace("0.0 0.5 1.0", "NaN 0.5 1.0"), "cube").valid)
        assertFalse(validate(base.replace("0.0 0.5 1.0", "Infinity 0.5 1.0"), "cube").valid)
        assertFalse(validate(base.replace("DOMAIN_MIN 0.0 0.0 0.0", "DOMAIN_MIN NaN 0.0 0.0"), "cube").valid)
    }
}
