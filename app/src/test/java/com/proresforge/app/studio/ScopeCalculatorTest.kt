package com.proresforge.app.studio

import com.proresforge.app.data.ColorGrade
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs

class ScopeCalculatorTest {

    @Test
    fun computeFromRgba8DetectsClippedCrushedAndHistogramBins() {
        // 4x2 image: 4 white pixels (255,255,255), 4 black pixels (0,0,0)
        val rgba = ByteArray(4 * 2 * 4)
        for (i in 0 until 4) {
            val off = i * 4
            rgba[off] = 255.toByte()
            rgba[off + 1] = 255.toByte()
            rgba[off + 2] = 255.toByte()
            rgba[off + 3] = 255.toByte()
        }
        val data = ScopeCalculator.computeFromRgba8(rgba, 4, 2)
        assertEquals(4, data.histLuma[255])
        assertEquals(4, data.histLuma[0])
        assertEquals(50f, data.clippedHighPct, 0.1f)
        assertEquals(50f, data.crushedBlackPct, 0.1f)
    }

    @Test
    fun parseCubeLutTextForGlValidatesAndPacksHalfFloat() {
        val valid = """
            # Test LUT
            TITLE "Unit"
            DOMAIN_MIN 0.0 0.0 0.0
            DOMAIN_MAX 1.0 1.0 1.0
            LUT_3D_SIZE 2
            0.0 0.0 0.0
            1.0 0.0 0.0
            0.0 1.0 0.0
            1.0 1.0 0.0
            0.0 0.0 1.0
            1.0 0.0 1.0
            0.0 1.0 1.0
            1.0 1.0 1.0
        """.trimIndent()
        val parsed = ScopeCalculator.parseCubeLutTextForGl(valid)
        assertNotNull(parsed)
        assertEquals(2, parsed!!.size)
        assertEquals(8 * 8, parsed.rgba16fBuffer.remaining())

        // 1D LUT rejected
        assertNull(ScopeCalculator.parseCubeLutTextForGl("LUT_1D_SIZE 16\n0 0 0\n"))
        // Truncated entries rejected
        assertNull(ScopeCalculator.parseCubeLutTextForGl("LUT_3D_SIZE 2\n0 0 0\n"))
    }

    @Test
    fun f32ToF16MatchesIeee754HalfFloatVectors() {
        assertEquals(0x0000.toShort(), ScopeCalculator.f32ToF16(0.0f))
        assertEquals(0x3C00.toShort(), ScopeCalculator.f32ToF16(1.0f))
        assertEquals(0xBC00.toShort(), ScopeCalculator.f32ToF16(-1.0f))
        assertEquals(0x3800.toShort(), ScopeCalculator.f32ToF16(0.5f))
        assertEquals(0x4000.toShort(), ScopeCalculator.f32ToF16(2.0f))
        assertEquals(0x7BFF.toShort(), ScopeCalculator.f32ToF16(Float.POSITIVE_INFINITY))
        assertEquals(0x0000.toShort(), ScopeCalculator.f32ToF16(Float.NaN))
    }

    @Test
    fun computeLinearPreScalesPreservesLuminanceNormalization() {
        val id = StudioGlRenderer.computeLinearPreScales(ColorGrade())
        assertEquals(1f, id[0], 1e-6f)
        assertEquals(1f, id[1], 1e-6f)
        assertEquals(1f, id[2], 1e-6f)

        val warm = StudioGlRenderer.computeLinearPreScales(
            ColorGrade(exposureEv = 0.5f, temperature = 35f, tint = -18f),
        )
        val luma = 0.2126f * warm[0] + 0.7152f * warm[1] + 0.0722f * warm[2]
        assertEquals(Math.pow(2.0, 0.5).toFloat(), luma, 1e-4f)
        assertTrue(warm[0] > warm[2])
        assertTrue(abs(warm[1] - luma) < 0.3f)
    }

    @Test
    fun vectorscopeMapsNeutralCenterAndSkinToneUpperLeftQuadrant() {
        // Pure neutral gray -> (Cb=0, Cr=0) center bin
        val (nCb, nCr) = ScopeCalculator.rgbToCbCr709(0.5f, 0.5f, 0.5f)
        assertEquals(0f, nCb, 1e-4f)
        assertEquals(0f, nCr, 1e-4f)

        // Typical skin tone -> -Cb, +Cr (upper-left quadrant near 123° I-line)
        val (sCb, sCr) = ScopeCalculator.rgbToCbCr709(0.82f, 0.60f, 0.45f)
        assertTrue("Expected skin Cb < 0, got $sCb", sCb < 0f)
        assertTrue("Expected skin Cr > 0, got $sCr", sCr > 0f)

        // Populate a 2x2 solid skin-tone frame and verify vectorGrid hits upper-left quadrant
        val rgba = ByteArray(2 * 2 * 4)
        for (i in 0 until 4) {
            rgba[i * 4] = 209.toByte()
            rgba[i * 4 + 1] = 153.toByte()
            rgba[i * 4 + 2] = 115.toByte()
            rgba[i * 4 + 3] = 255.toByte()
        }
        val data = ScopeCalculator.computeFromRgba8(rgba, 2, 2)
        val n = data.vectorSize
        var hitUpperLeft = false
        for (vy in 0 until n / 2) {
            for (vx in 0 until n / 2) {
                if ((data.vectorGrid[vy * n + vx].toInt() and 0xFF) > 0) hitUpperLeft = true
            }
        }
        assertTrue("Skin tone must populate upper-left vectorscope quadrant", hitUpperLeft)
        assertEquals(6, ScopeCalculator.REC709_TARGETS_75.size)
    }
}
