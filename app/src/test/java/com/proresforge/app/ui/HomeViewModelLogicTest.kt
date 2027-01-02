package com.proresforge.app.ui

import com.proresforge.app.data.AudioMode
import com.proresforge.app.data.DngColorMode
import com.proresforge.app.data.DngMap
import com.proresforge.app.data.DngQuality
import com.proresforge.app.data.FpsMode
import com.proresforge.app.data.MediaFacts
import com.proresforge.app.data.OutFormat
import com.proresforge.app.data.QualityTier
import com.proresforge.app.data.ScaleMode
import com.proresforge.app.engine.AppLog
import com.proresforge.app.fakeUri
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** HomeViewModel 纯状态判定单测(无需 Android 环境)。 */
class HomeViewModelLogicTest {

    private fun picked(name: String, facts: MediaFacts? = null, probed: Boolean = facts != null) =
        HomeViewModel.PickedFile(
            uri = fakeUri(),
            name = name,
            size = 100L,
            facts = facts,
            probed = probed,
        )

    private fun zipFacts() = MediaFacts(
        codec = "dng", width = 4096, height = 3072,
        fpsNum = 0, fpsDen = 0, durationUs = 0L, bitrate = 0L, nbFrames = 10L,
        rotation = 0, container = "zip", pixFmt = "gbrp16le",
        audioCodec = null, audioChannels = 0, audioRate = 0,
        cspace = null, cprim = null, ctrc = null, isHdr = false, frames = 10L,
    )

    @Test
    fun isZipFileNameIsCaseInsensitive() {
        assertTrue(isZipFileName("clip.zip"))
        assertTrue(isZipFileName("CLIP.ZIP"))
        assertFalse(isZipFileName("clip.mov"))
        assertFalse(isZipFileName("zip"))
        assertTrue(isMcrawFileName("261230_VIDEO.mcraw"))
        assertTrue(isMcrawFileName("CLIP.MCRAW"))
        assertFalse(isMcrawFileName("clip.zip"))
    }

    @Test
    fun shouldResetFpsOnlyWhenLeavingZipWithNonStandardRate() {
        val zip = picked("raw.zip")
        val mov = picked("clip.mov")

        assertTrue(shouldResetFpsForSelection(listOf(zip), listOf(mov), FpsMode.F48))
        assertTrue(shouldResetFpsForSelection(listOf(picked("raw", zipFacts())), listOf(mov), FpsMode.F50))
        // 仍含尚未探完的 .zip(probed=false)时不得重置 48/50fps
        assertFalse(shouldResetFpsForSelection(listOf(zip), listOf(zip), FpsMode.F48))
        // 有效 DNG zip 移除后仅剩探测失败的损坏 .zip(probed=true, facts=null)时应归位
        val brokenZip = picked("broken.zip", facts = null, probed = true)
        assertTrue(shouldResetFpsForSelection(listOf(picked("ok.zip", zipFacts())), listOf(brokenZip), FpsMode.F48))
        // standard 档位无需归位
        assertFalse(shouldResetFpsForSelection(listOf(zip), listOf(mov), FpsMode.F25))
        assertEquals(FpsMode.F48, FpsMode.zipOptions.first { it == FpsMode.F48 })
    }

    @Test
    fun detectActivePresetMatchesBuiltInRecipesAndCustomFallback() {
        val archive = HomeViewModel.HomeUiState(
            format = OutFormat.H265,
            tier = QualityTier.HIGH,
            tenBit = true,
            scale = ScaleMode.ORIG,
            audio = AudioMode.COPY,
        )
        assertEquals(TranscodePreset.ARCHIVE, detectActivePreset(archive, hasDngZip = false))

        val social = HomeViewModel.HomeUiState(
            format = OutFormat.H264,
            tier = QualityTier.MEDIUM,
            tenBit = false,
            scale = ScaleMode.P1080,
            audio = AudioMode.AAC,
        )
        assertEquals(TranscodePreset.SOCIAL, detectActivePreset(social, hasDngZip = false))

        val dngLog = HomeViewModel.HomeUiState(
            format = OutFormat.PRORES,
            scale = ScaleMode.ORIG,
            audio = AudioMode.COPY,
            dngQuality = DngQuality.BALANCED,
            dngColor = DngColorMode.CAMERA,
            dngMap = DngMap.APPLE_LOG,
        )
        assertEquals(TranscodePreset.DNG_APPLE_LOG, detectActivePreset(dngLog, hasDngZip = true))

        val custom = archive.copy(scale = ScaleMode.P720)
        assertNull(detectActivePreset(custom, hasDngZip = false))
    }

    @Test
    fun compressionSavedPctHandlesBounds() {
        assertEquals(84, compressionSavedPct(1000L, 160L))
        assertEquals(99, compressionSavedPct(10_000L, 1L))
        // 节省 <5% 或输出更大/未知时不显示压缩徽章
        assertNull(compressionSavedPct(1000L, 970L))
        assertNull(compressionSavedPct(1000L, 1200L))
        assertNull(compressionSavedPct(0L, 100L))
        assertNull(compressionSavedPct(1000L, 0L))
    }

    @Test
    fun resolveAudioForFormatClampsUnsupportedAacOnVp9ToDrop() {
        assertEquals(AudioMode.COPY, resolveAudioForFormat(OutFormat.VP9, AudioMode.COPY))
        assertEquals(AudioMode.DROP, resolveAudioForFormat(OutFormat.VP9, AudioMode.AAC))
        assertEquals(AudioMode.DROP, resolveAudioForFormat(OutFormat.VP9, AudioMode.DROP))

        assertEquals(AudioMode.AAC, resolveAudioForFormat(OutFormat.H264, AudioMode.AAC))
        assertEquals(AudioMode.AAC, resolveAudioForFormat(OutFormat.H265, AudioMode.AAC))
        assertEquals(AudioMode.AAC, resolveAudioForFormat(OutFormat.PRORES, AudioMode.AAC))
    }

    @Test
    fun busyTracksIndependentOperationsWithoutPrematureClear() {
        val idle = HomeViewModel.HomeUiState()
        assertFalse(idle.busy)

        val both = idle.copy(isProbing = true, isStagingLut = true)
        assertTrue(both.busy)

        // LUT 加载结束时，探测仍在进行，busy 必须保持 true
        val afterLutDone = both.copy(isStagingLut = false)
        assertTrue(afterLutDone.busy)

        val allDone = afterLutDone.copy(isProbing = false)
        assertFalse(allDone.busy)
    }

    @Test
    fun appLogRedactsPrivateFileNamesAndExportPaths() {
        val redacted = AppLog.redactName("MySecretWedding_001.mov")
        assertFalse(redacted.contains("MySecretWedding"))
        assertTrue(redacted.endsWith(".mov"))
        assertEquals(redacted, AppLog.redactName("MySecretWedding_001.mov"))

        val rawLog = "probe 失败: content://com.android.externalstorage.documents/tree/primary%3AMovies/Secret " +
            "file=/storage/emulated/0/Movies/Private/clip.mov"
        val sanitized = AppLog.sanitizeForExport(rawLog)
        assertFalse(sanitized.contains("content://"))
        assertFalse(sanitized.contains("/storage/emulated"))
        assertFalse(sanitized.contains("Secret"))
        assertFalse(sanitized.contains("Private"))
    }
}
