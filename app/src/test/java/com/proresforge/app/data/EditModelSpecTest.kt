package com.proresforge.app.data

import com.proresforge.app.engine.SpecBuilder
import com.proresforge.app.fakeUri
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
        inputUri = fakeUri(),
        inputName = "clip.mcraw",
        outputUri = fakeUri(),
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
    fun colorGradeV2WheelsAndCurvesRoundtripAndBackwardsCompat() {
        // v1 grade stays v1
        val v1 = ColorGrade(exposureEv = 0.5f, contrast = 15f)
        val v1Spec = v1.toSpecValue()
        assertNotNull(v1Spec)
        assertTrue(v1Spec!!.startsWith("v1,"))
        assertNotNull(ColorGrade.parseSpec(v1Spec))

        // v2 grade emits v2 and omits identity G curve
        val v2 = ColorGrade(
            exposureEv = 0.25f,
            contrast = 12f,
            lift = WheelValue(-0.15f, 0.02f, 0.18f, 0.05f),
            gamma = WheelValue(0.06f, 0f, -0.04f, 0.10f),
            gain = WheelValue(0.20f, 0.05f, -0.12f, 0.08f),
            curves = ToneCurves(
                master = ToneCurve.FILM_S,
                red = ToneCurve(listOf(CurvePoint(0f, 0f), CurvePoint(0.5f, 0.56f), CurvePoint(1f, 1f))),
                green = ToneCurve(),
                blue = ToneCurve(listOf(CurvePoint(0f, 0.03f), CurvePoint(0.5f, 0.46f), CurvePoint(1f, 0.98f))),
            ),
        )
        val v2Spec = v2.toSpecValue()
        assertNotNull(v2Spec)
        assertTrue(v2Spec!!.startsWith("v2,"))
        assertTrue(";L=" in v2Spec)
        assertTrue(";R=" in v2Spec)
        assertFalse(";G=" in v2Spec)
        assertTrue(";B=" in v2Spec)

        val parsed = ColorGrade.parseSpec(v2Spec)
        assertNotNull(parsed)
        assertEquals(0.18f, parsed!!.lift.b, 1e-3f)
        assertEquals(0.10f, parsed.gamma.y, 1e-3f)
        assertEquals(0.20f, parsed.gain.r, 1e-3f)
        assertEquals(4, parsed.curves.master.points.size)
        assertTrue(parsed.curves.green.isIdentity)

        // Strict validation
        assertNull(ColorGrade.parseSpec("v2,0,0,0,0,0.435,0,0,0,0,0,0"))
        assertNull(ColorGrade.parseSpec("$v2Spec;X=0:0,1:1"))
        assertNull(ColorGrade.parseSpec("$v2Spec;G=0.5:0.5,0.2:0.2"))

        // Monotonicity check on FILM_S curve
        val tbl = ToneCurve.FILM_S.sampleTable256()
        for (i in 1..255) {
            assertTrue("Non-monotonic FILM_S at $i", tbl[i] >= tbl[i - 1] - 1e-5f)
        }
    }

    @Test
    fun wheelOffsetRoundtripPreservesLumaNeutrality() {
        val w = WheelValue.fromWheelOffset(0.35f, -0.45f, masterY = 0f)
        val luma = 0.2126f * w.r + 0.7152f * w.g + 0.0722f * w.b
        assertEquals(0f, luma, 1e-4f)
        val (dx, dy) = WheelValue.toWheelOffset(w)
        assertEquals(0.35f, dx, 1e-3f)
        assertEquals(-0.45f, dy, 1e-3f)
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

    @Test
    fun gradePresetResolvesLutStatusAndReferencedPaths() {
        val noLut = GradePreset(id = "p0", name = "Plain", grade = ColorGrade())
        assertEquals(PresetLutStatus.NONE, noLut.resolveLutStatus { true })

        val missingByPath = GradePreset(id = "p1", name = "Missing", grade = ColorGrade(), lutName = "Film", lutPath = "/tmp/gone.cube")
        assertEquals(PresetLutStatus.MISSING, missingByPath.resolveLutStatus { false })
        assertEquals(PresetLutStatus.AVAILABLE, missingByPath.resolveLutStatus { it == "/tmp/gone.cube" })

        val missingNameOnly = GradePreset(id = "p2", name = "Imported", grade = ColorGrade(), lutName = "Film2383", lutPath = null)
        assertEquals(PresetLutStatus.MISSING, missingNameOnly.resolveLutStatus { true })

        val tmp = java.io.File.createTempFile("prf_presets_test", ".json")
        try {
            val json = Json { encodeDefaults = true }
            tmp.writeText(
                json.encodeToString(
                    listOf(
                        noLut,
                        missingByPath,
                        GradePreset(id = "b1", name = "BuiltIn", grade = ColorGrade(), lutPath = "/should/ignore.cube", builtIn = true),
                    ),
                ),
            )
            assertEquals(setOf("/tmp/gone.cube"), GradePresetStore.readReferencedLutPaths(tmp))
        } finally {
            tmp.delete()
        }
    }

    @Test
    fun tonemapAndFilmFxEmitSpecKeysAndSanitizeBounds() {
        val edit = ClipEdit(
            tonemapHable = true,
            fxVignette = -0.5f,
            fxGrain = 0.25f,
            fxSharpen = 0.4f,
        )
        assertFalse(edit.isIdentity)
        assertEquals("hable", edit.tonemapSpecValue())
        assertEquals("-0.500,0.250,0.400", edit.fxSpecValue())

        val specText = SpecBuilder.build(
            baseSpec(EditRecipe(clip = edit)),
            baseFacts(isMcraw = false),
            dngThreadsOverride = 0,
        )
        assertTrue(specText.contains("tonemap=hable\n"))
        assertTrue(specText.contains("fx=-0.500,0.250,0.400\n"))

        val dirty = ClipEdit(fxVignette = -5f, fxGrain = 9f, fxSharpen = Float.NaN).sanitized()
        assertEquals(-1f, dirty.fxVignette, 1e-4f)
        assertEquals(1f, dirty.fxGrain, 1e-4f)
        assertEquals(0f, dirty.fxSharpen, 1e-4f)
    }

    @Test
    fun multiTrackAudioMapParsingAndSpecEmission() {
        val parsed = MediaProbe.parseAudioTracks("1:aac:2:48000:eng|2:pcm_s24le:2:48000:jpn|bad|3:opus:1:48000:")
        assertEquals(3, parsed.size)
        assertEquals(1, parsed[0].streamIndex)
        assertEquals("eng", parsed[0].language)
        assertEquals("pcm_s24le", parsed[1].codec)
        assertEquals("", parsed[2].language)

        val multiSpec = SpecBuilder.build(
            baseSpec(EditRecipe(clip = ClipEdit(selectedAudioTracks = listOf(1, 3, 1)))),
            baseFacts(isMcraw = false),
            dngThreadsOverride = 0,
        )
        assertTrue(multiSpec.contains("amap=1,3\n"))

        val dropEmpty = SpecBuilder.build(
            baseSpec(EditRecipe(clip = ClipEdit(selectedAudioTracks = emptyList()))),
            baseFacts(isMcraw = false),
            dngThreadsOverride = 0,
        )
        assertTrue(dropEmpty.contains("audio=drop\n"))
        assertFalse(dropEmpty.contains("amap="))
    }
}
