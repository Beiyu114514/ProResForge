package com.proresforge.app.studio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class AudioWaveformExtractorTest {

    @Test
    fun peakPcm16ReadsLittleEndianSamplesAndClamps() {
        // 4 samples: 0, +16384 (~0.5), -32768 (1.0), 0
        val samples = shortArrayOf(0, 16384, -32768, 0)
        val pcm = ByteArray(samples.size * 2)
        for (i in samples.indices) {
            val s = samples[i].toInt()
            pcm[i * 2] = (s and 0xFF).toByte()
            pcm[i * 2 + 1] = ((s ushr 8) and 0xFF).toByte()
        }
        assertEquals(1.0f, AudioWaveformExtractor.peakPcm16(pcm, pcm.size, stepBytes = 2), 1e-4f)
        // Only read first two samples (0, +16384)
        assertEquals(0.5f, AudioWaveformExtractor.peakPcm16(pcm, 4, stepBytes = 2), 1e-3f)
        assertEquals(0f, AudioWaveformExtractor.peakPcm16(pcm, 0), 1e-6f)
    }

    @Test
    fun normalizePeaksPreservesRelativeDynamicsAndHandlesSilence() {
        val quiet = floatArrayOf(0f, 0.25f, 0.5f, 0.1f)
        val norm = AudioWaveformExtractor.normalizePeaks(quiet)
        assertEquals(0f, norm[0], 1e-5f)
        assertEquals(0.5f, norm[1], 1e-5f)
        assertEquals(1.0f, norm[2], 1e-5f)
        assertEquals(0.2f, norm[3], 1e-5f)

        val silent = floatArrayOf(0f, 0f, 0f)
        val sNorm = AudioWaveformExtractor.normalizePeaks(silent)
        assertTrue(sNorm.all { it == 0f })
    }

    @Test
    fun gainMultiplierAndFadeEnvelopeMatchExpectedCurve() {
        assertEquals(0f, AudioWaveformExtractor.gainMultiplier(6f, muted = true), 1e-6f)
        assertEquals(1f, AudioWaveformExtractor.gainMultiplier(0f, muted = false), 1e-5f)
        assertTrue(AudioWaveformExtractor.gainMultiplier(6f, muted = false) > 1.9f)
        assertTrue(AudioWaveformExtractor.gainMultiplier(-6f, muted = false) < 0.55f)

        // 4000ms clip, 1000ms fade-in, 1000ms fade-out
        assertEquals(0.0f, AudioWaveformExtractor.fadeEnvelope(0L, 4000L, 1000, 1000), 1e-4f)
        assertEquals(0.5f, AudioWaveformExtractor.fadeEnvelope(500L, 4000L, 1000, 1000), 1e-4f)
        assertEquals(1.0f, AudioWaveformExtractor.fadeEnvelope(2000L, 4000L, 1000, 1000), 1e-4f)
        assertEquals(0.5f, AudioWaveformExtractor.fadeEnvelope(3500L, 4000L, 1000, 1000), 1e-4f)
        assertEquals(0.0f, AudioWaveformExtractor.fadeEnvelope(4000L, 4000L, 1000, 1000), 1e-4f)
    }
}
