package com.proresforge.app.data

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File

class RecipeSidecarTest {

    private val sampleSha = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"

    private fun sampleSidecar(): RecipeSidecar = RecipeSidecar(
        schemaVersion = 1,
        appVersion = "1.2.0-beta.4",
        createdAt = 1_767_328_466_000L,
        name = "Night_Filmic_v2",
        cubeFile = "Night_Filmic_v2.cube",
        cubeMeta = RecipeCubeMeta(gridSize = 65, space = "APPLE_LOG", mergedBaseLut = true),
        lut = RecipeLutRef(title = "Film2383", size = 33, intensity = 0.82f, sha256 = sampleSha),
        sourceClip = RecipeSourceClip(
            displayName = "A001.mcraw",
            codec = "mcraw",
            width = 3840,
            height = 2160,
            fps = 24.0,
            isRaw = true,
            dngMap = "APPLE_LOG",
        ),
        recipe = EditRecipe(
            clip = ClipEdit(
                trimStartUs = 1_500_000L,
                trimEndUs = 8_000_000L,
                crop = CropRect(0.1f, 0.05f, 0.8f, 0.9f),
                aspectPreset = AspectPreset.R239_1,
                extraRotateDeg = 90,
                flipH = true,
                straightenDeg = -1.5f,
                speed = 0.5f,
                speedMode = SpeedMode.CONFORM_FPS,
                audioGainDb = 3.5f,
                audioMute = false,
                fadeInMs = 250,
                fadeOutMs = 400,
            ),
            grade = ColorGrade(
                exposureEv = 0.45f,
                temperature = -12f,
                tint = 5f,
                contrast = 18f,
                pivot = 0.435f,
                highlights = -35f,
                shadows = 22f,
                whites = 8f,
                blacks = -10f,
                saturation = 6f,
                vibrance = 14f,
                lift = WheelValue(-0.04f, -0.02f, 0.06f, -0.01f),
                gamma = WheelValue(0.03f, 0.01f, -0.02f, 0.05f),
                gain = WheelValue(0.08f, 0.02f, -0.05f, 0.04f),
                curves = ToneCurves(
                    master = ToneCurve.FILM_S,
                    red = ToneCurve(listOf(CurvePoint(0f, 0f), CurvePoint(0.5f, 0.54f), CurvePoint(1f, 1f))),
                ),
            ),
        ),
    )

    @Test
    fun roundTripPreservesV2WheelsCurvesAndClipEdit() {
        val orig = sampleSidecar()
        val encoded = RecipeSidecarCodec.encode(orig)
        val decoded = RecipeSidecarCodec.decode(encoded).getOrThrow()

        assertEquals(orig.schemaVersion, decoded.schemaVersion)
        assertEquals(orig.name, decoded.name)
        assertEquals(orig.cubeFile, decoded.cubeFile)
        assertEquals(orig.cubeMeta, decoded.cubeMeta)
        assertEquals(orig.lut, decoded.lut)
        assertEquals(orig.sourceClip, decoded.sourceClip)
        assertEquals(orig.recipe.clip, decoded.recipe.clip)
        assertEquals(orig.recipe.grade.toSpecValue(true), decoded.recipe.grade.toSpecValue(true))
    }

    @Test
    fun ignoresUnknownFieldsForForwardCompatibility() {
        val raw = """
            {
              "schemaVersion": 1,
              "name": "FutureLook",
              "futureExperimentalBlock": { "enabled": true, "weight": 0.7 },
              "recipe": {
                "grade": { "exposureEv": 0.5, "unknownSlider": 42.0 },
                "clip": { "speed": 2.0, "unknownMode": "ai" }
              }
            }
        """.trimIndent()
        val decoded = RecipeSidecarCodec.decode(raw).getOrThrow()
        assertEquals("FutureLook", decoded.name)
        assertEquals(0.5f, decoded.recipe.grade.exposureEv, 1e-4f)
        assertEquals(2.0f, decoded.recipe.clip.speed, 1e-4f)
    }

    @Test
    fun rejectsUnsupportedSchemaOrBadJson() {
        assertTrue(RecipeSidecarCodec.decode("").isFailure)
        assertTrue(RecipeSidecarCodec.decode("{not json").isFailure)
        assertTrue(RecipeSidecarCodec.decode("""{"schemaVersion":0}""").isFailure)
        assertTrue(RecipeSidecarCodec.decode("""{"schemaVersion":2}""").isFailure)
        val huge = "\"" + "a".repeat(RecipeSidecar.MAX_JSON_BYTES + 16) + "\""
        assertTrue(RecipeSidecarCodec.decode(huge).isFailure)
    }

    @Test
    fun sanitizeClampsOutOfRangeFieldsAndStripsPaths() {
        val dirty = RecipeSidecar(
            schemaVersion = 1,
            name = "  " + "X".repeat(120) + "  ",
            cubeFile = "/storage/emulated/0/Movies/MyLook.cube",
            cubeMeta = RecipeCubeMeta(gridSize = 99, space = "SRGB_GAMMA"),
            lut = RecipeLutRef(title = "LUT", size = 999, intensity = 5.0f, sha256 = "not-a-sha"),
            sourceClip = RecipeSourceClip(width = -10, height = 99999, fps = 999.0),
            recipe = EditRecipe(
                clip = ClipEdit(
                    trimStartUs = 5_000_000L,
                    trimEndUs = 2_000_000L, // inverted -> -1L
                    extraRotateDeg = 45,    // invalid -> 0
                    straightenDeg = 90f,
                    speed = 10f,
                    audioGainDb = 50f,
                    fadeInMs = 99_000,
                ),
                grade = ColorGrade(
                    exposureEv = 99f,
                    contrast = -500f,
                    pivot = 5f,
                    saturation = 300f,
                ),
            ),
        ).sanitized()

        assertEquals(80, dirty.name.length)
        assertEquals("MyLook.cube", dirty.cubeFile)
        assertEquals(33, dirty.cubeMeta?.gridSize)
        assertNull(dirty.lut?.size)
        assertEquals(1f, dirty.lut!!.intensity, 1e-4f)
        assertNull(dirty.lut?.sha256)
        assertEquals(0, dirty.sourceClip?.width)
        assertEquals(32768, dirty.sourceClip?.height)
        assertEquals(240.0, dirty.sourceClip!!.fps, 1e-4)

        assertEquals(-1L, dirty.recipe.clip.trimEndUs)
        assertEquals(0, dirty.recipe.clip.extraRotateDeg)
        assertEquals(45f, dirty.recipe.clip.straightenDeg, 1e-4f)
        assertEquals(4f, dirty.recipe.clip.speed, 1e-4f)
        assertEquals(12f, dirty.recipe.clip.audioGainDb, 1e-4f)
        assertEquals(15_000, dirty.recipe.clip.fadeInMs)

        assertEquals(4f, dirty.recipe.grade.exposureEv, 1e-4f)
        assertEquals(-100f, dirty.recipe.grade.contrast, 1e-4f)
        assertEquals(0.90f, dirty.recipe.grade.pivot, 1e-4f)
        assertEquals(100f, dirty.recipe.grade.saturation, 1e-4f)
    }

    @Test
    fun pasteMaskAppliesSelectedAttributesOnly() {
        val target = EditRecipe(
            clip = ClipEdit(trimStartUs = 1_000_000L, trimEndUs = 9_000_000L, speed = 1.5f),
            grade = ColorGrade(exposureEv = -0.5f),
        )
        val source = sampleSidecar().recipe

        val defaultMerged = RecipePasteMask().apply(target, source)
        // Default keeps target trim & speed
        assertEquals(1_000_000L, defaultMerged.clip.trimStartUs)
        assertEquals(9_000_000L, defaultMerged.clip.trimEndUs)
        assertEquals(1.5f, defaultMerged.clip.speed, 1e-4f)
        // Copies grade, framing, audio
        assertEquals(source.grade, defaultMerged.grade)
        assertEquals(source.clip.crop, defaultMerged.clip.crop)
        assertEquals(source.clip.audioGainDb, defaultMerged.clip.audioGainDb, 1e-4f)
        assertEquals(source.clip.fadeInMs, defaultMerged.clip.fadeInMs)

        val gradeOnly = RecipePasteMask(grade = true, framing = false, audio = false).apply(target, source)
        assertEquals(source.grade, gradeOnly.grade)
        assertEquals(target.clip, gradeOnly.clip)
        assertFalse(RecipePasteMask(grade = true, framing = false, audio = false).isEmpty)
        assertTrue(RecipePasteMask(grade = false, framing = false, audio = false).isEmpty)
    }

    @Test
    fun checkLutMatchHandlesNoneMatchedAndMismatch() {
        assertEquals(LutMatchStatus.NONE, RecipeSidecarCodec.checkLutMatch(null, sampleSha))
        val ref = RecipeLutRef(title = "Film2383", sha256 = sampleSha)
        assertEquals(LutMatchStatus.MATCHED, RecipeSidecarCodec.checkLutMatch(ref, sampleSha.uppercase()))
        assertEquals(LutMatchStatus.MISSING_OR_DIFFERENT, RecipeSidecarCodec.checkLutMatch(ref, "0".repeat(64)))
        assertEquals(LutMatchStatus.MISSING_OR_DIFFERENT, RecipeSidecarCodec.checkLutMatch(ref, null))
    }

    @Test
    fun pairedStemDeduplicatesBothExtensionsTogether() {
        val exts = listOf("cube", "recipe.json")
        assertEquals("WarmLook", OutputDir.resolvePairedStem("WarmLook", exts, emptySet()))
        assertEquals(
            "WarmLook (2)",
            OutputDir.resolvePairedStem("WarmLook", exts, setOf("WarmLook.cube")),
        )
        assertEquals(
            "WarmLook (3)",
            OutputDir.resolvePairedStem(
                "WarmLook",
                exts,
                setOf("WarmLook.recipe.json", "WarmLook (2).cube"),
            ),
        )
        assertEquals("A_B_C", OutputDir.sanitizeBaseStem("  A/B:C...  "))
    }

    @Test
    fun sha256OfFileMatchesEmptyFileDigest() {
        val tmp = File.createTempFile("prf_sha_test", ".cube")
        try {
            tmp.writeBytes(ByteArray(0))
            assertEquals(sampleSha, RecipeSidecarExporter.sha256OfFile(tmp.absolutePath))
            assertNull(RecipeSidecarExporter.sha256OfFile(tmp.absolutePath + ".missing"))
            assertNotNull(RecipeSidecarExporter.sha256OfFile(tmp.absolutePath))
        } finally {
            tmp.delete()
        }
    }
}
