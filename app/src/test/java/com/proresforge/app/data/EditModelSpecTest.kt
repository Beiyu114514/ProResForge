package com.proresforge.app.data

import com.proresforge.app.engine.SpecBuilder
import com.proresforge.app.testUri
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class EditModelSpecTest {

    private fun baseFacts(isMcraw: Boolean = false) = MediaFacts(
        codec = if (isMcraw) "mcraw" else "prores",
        width = 3840,
        height = 2160,
        fpsNum = 60,
        fpsDen = 1,
        durationUs = 10_000_000L,
        bitrate = 200_000_000L,
        nbFrames = 600L,
        rotation = 0,
        container = if (isMcraw) "mcraw" else "mov",
        pixFmt = if (isMcraw) "raw16" else "yuv422p10le",
        audioCodec = "pcm_s16le",
        audioChannels = 2,
        audioRate = 48000,
        cspace = "bt709",
        cprim = "bt709",
        ctrc = "bt709",
        isHdr = false,
        frames = if (isMcraw) 600L else -1L,
    )

    private fun baseSpec(recipe: EditRecipe = EditRecipe()) = JobSpec(
        inputUri = testUri("content://in/clip.mcraw"),
        inputName = "clip.mcraw",
        outputUri = testUri("content://out/clip.mov"),
        outputName = "clip.mov",
        format = OutFormat.H265,
        tier = QualityTier.HIGH,
        scale = ScaleMode.ORIG,
        fps = FpsMode.ORIG,
        lutPath = "/files/luts/look.cube",
        lutName = "look.cube",
        lutIntensity = 0.8f,
        audio = AudioMode.COPY,
        tenBit = true,
        faststart = true,
        dngQuality = DngQuality.BALANCED,
        dngColor = DngColorMode.CAMERA,
        dngMap = DngMap.APPLE_LOG,
        editRecipe = recipe,
    )

    @Test
    fun identityRecipeOmitsAllEditKeys() {
        val spec = SpecBuilder.buildSpec(baseSpec(), baseFacts(isMcraw = true))
        val keys = spec.lines().filter { it.isNotEmpty() }.map { it.substringBefore('=') }.toSet()
        assertFalse("trim" in keys)
        assertFalse("crop" in keys)
        assertFalse("xform" in keys)
        assertFalse("speed" in keys)
        assertFalse("grade" in keys)
        assertFalse("again" in keys)
    }

    @Test
    fun fullStudioRecipeEmitsAllSixSpecKeysCleanly() {
        val recipe = EditRecipe(
            clip = ClipEdit(
                trimStartUs = 1_500_000L,
                trimEndUs = 8_200_000L,
                crop = CropRect(0f, 0.125f, 1f, 0.75f),
                extraRotateDeg = 90,
                flipH = true,
                flipV = false,
                straightenDeg = -1.5f,
                speed = 0.4f,
                speedMode = SpeedMode.CONFORM_FPS,
                audioGainDb = 3.0f,
                fadeInMs = 300,
                fadeOutMs = 500,
            ),
            grade = ColorGrade(
                exposureEv = 0.5f,
                temperature = 12f,
                tint = -4f,
                contrast = 15f,
                pivot = 0.435f,
                highlights = -25f,
                shadows = 20f,
                whites = 5f,
                blacks = -10f,
                saturation = 8f,
                vibrance = 12f,
            ),
        )
        val map = SpecBuilder.buildSpec(baseSpec(recipe), baseFacts(isMcraw = true))
            .lines()
            .filter { '=' in it }
            .associate { it.substringBefore('=') to it.substringAfter('=') }

        assertEquals("1500000,8200000", map["trim"])
        assertEquals("0.0000,0.1250,1.0000,0.7500", map["crop"])
        assertEquals("90,1,0,-1.50", map["xform"])
        assertEquals("0.400,conform", map["speed"])
        assertEquals("3.00,300,500", map["again"])
        assertNotNull(map["grade"])
        val parsed = ColorGrade.parseSpec(map["grade"])
        assertNotNull(parsed)
        assertEquals(0.5f, parsed!!.exposureEv, 1e-3f)
        assertEquals(-25f, parsed.highlights, 1e-2f)
    }

    @Test
    fun audioMuteOverridesAudioModeToDropAndOmitsAgain() {
        val recipe = EditRecipe(
            clip = ClipEdit(audioMute = true, audioGainDb = 6f, fadeInMs = 200)
        )
        val map = SpecBuilder.buildSpec(baseSpec(recipe), baseFacts(isMcraw = false))
            .lines()
            .filter { '=' in it }
            .associate { it.substringBefore('=') to it.substringAfter('=') }
        assertEquals("drop", map["audio"])
        assertNull(map["again"])
    }

    @Test
    fun undoRedoStackAndBatchSyncPreserveTargetTrim() {
        val stack = EditHistoryStack()
        assertFalse(stack.canUndo)
        assertFalse(stack.canRedo)

        val r1 = EditRecipe(grade = ColorGrade(exposureEv = 1.0f))
        val r2 = EditRecipe(
            clip = ClipEdit(trimStartUs = 500_000L, trimEndUs = 4_000_000L, flipH = true),
            grade = ColorGrade(exposureEv = 1.0f, contrast = 25f),
        )
        stack.commit(r1)
        stack.commit(r2)
        assertTrue(stack.canUndo)
        assertEquals(r1, stack.undo())
        assertTrue(stack.canRedo)
        assertEquals(r2, stack.redo())

        val target = EditRecipe(clip = ClipEdit(trimStartUs = 2_000_000L, trimEndUs = 7_000_000L))
        val synced = target.applyLookAndFramingFrom(r2)
        assertEquals(2_000_000L, synced.clip.trimStartUs)
        assertEquals(7_000_000L, synced.clip.trimEndUs)
        assertTrue(synced.clip.flipH)
        assertEquals(25f, synced.grade.contrast, 1e-3f)
    }

    @Test
    fun historyItemEditRecipeRoundtripAndLegacyCompat() {
        val json = Json { ignoreUnknownKeys = true; encodeDefaults = true }
        val item = HistoryItem(
            id = "h1",
            ts = 123456L,
            inputName = "a.mcraw",
            outputName = "a.mov",
            format = OutFormat.PRORES,
            state = JobState.DONE,
            error = null,
            lutName = "look.cube",
            lutIntensity = 0.7f,
            inSize = 100L,
            outSize = 80L,
            durationMs = 500L,
            outputUriString = "content://out/a.mov",
            editRecipe = EditRecipe(
                clip = ClipEdit(trimStartUs = 1000L, trimEndUs = 9000L),
                grade = ColorGrade(exposureEv = -0.5f, contrast = 18f),
            ),
        )
        val encoded = json.encodeToString(item)
        val decoded = json.decodeFromString<HistoryItem>(encoded)
        assertEquals(item.editRecipe, decoded.editRecipe)
    }
}
