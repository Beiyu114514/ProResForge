package com.proresforge.app.data

import com.proresforge.app.fakeUri
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File

/**
 * P2 队列恢复持久化回归:
 * - [PendingJob] 全字段序列化往返(含 EditRecipe / Uri 字符串化)与非法状态拒绝;
 * - [JobStore.updatePending]/[loadPending] 异步合并落盘、清空与坏档备份(S-3 同语义)。
 */
class PendingJobTest {

    @get:Rule
    val tmp = TemporaryFolder()

    private fun fullSpec(name: String = "in.mov") = JobSpec(
        inputUri = fakeUri(), inputName = name,
        outputUri = fakeUri(), outputName = "out-$name.mp4",
        format = OutFormat.H265, tier = QualityTier.HIGH,
        scale = ScaleMode.P1080, fps = FpsMode.F30,
        lutPath = "/data/cache/luts/abc.cube", lutName = "teal", lutIntensity = 0.75f,
        audio = AudioMode.AAC, tenBit = true, faststart = false,
        dngQuality = DngQuality.FINE, dngColor = DngColorMode.D65, dngMap = DngMap.APPLE_LOG,
        mcrawLensShading = false,
        editRecipe = EditRecipe(
            clip = ClipEdit(
                trimStartUs = 1_000L, trimEndUs = 2_000L, extraRotateDeg = 90,
                flipH = true, speed = 1.5f, audioGainDb = -3f, audioMute = false,
                fadeInMs = 100, fadeOutMs = 200, tonemapHable = true,
                fxVignette = -0.2f, fxGrain = 0.3f, fxSharpen = 0.4f,
                selectedAudioTracks = listOf(1, 2),
            ),
            grade = ColorGrade(exposureEv = 0.5f, temperature = 12f, contrast = 8f, saturation = 5f),
        ),
    )

    private fun awaitPending(store: JobStore, predicate: (List<PendingJob>) -> Boolean): List<PendingJob> {
        val deadline = System.currentTimeMillis() + 5_000
        var value = runBlocking { store.loadPending() }
        while (!predicate(value) && System.currentTimeMillis() < deadline) {
            Thread.sleep(10)
            value = runBlocking { store.loadPending() }
        }
        return value
    }

    @Test
    fun pendingJobSerializationRoundTripPreservesAllSpecFields() {
        val spec = fullSpec()
        val pending = PendingJob.from("job-1", JobState.RUNNING, spec)
        val json = Json { encodeDefaults = true }
        val text = json.encodeToString(PendingJob.serializer(), pending)
        val back = json.decodeFromString(PendingJob.serializer(), text)
        assertEquals(pending, back)
        // 纯 JVM 下 mockable android.jar 的 Uri.parse 返回 null,注入占位 Uri 后比较其余字段
        val restored = back.toSpec { fakeUri() }
        assertEquals(spec, restored.copy(inputUri = spec.inputUri, outputUri = spec.outputUri))
        assertEquals(spec.inputUri.toString(), back.inputUri)
        assertEquals(spec.outputUri.toString(), back.outputUri)
    }

    @Test
    fun pendingJobRejectsTerminalStates() {
        val spec = fullSpec()
        assertThrows(IllegalArgumentException::class.java) {
            PendingJob.from("j", JobState.DONE, spec)
        }
        assertThrows(IllegalArgumentException::class.java) {
            PendingJob.from("j", JobState.FAILED, spec)
        }
        assertThrows(IllegalArgumentException::class.java) {
            PendingJob.from("j", JobState.CANCELLED, spec)
        }
    }

    @Test
    fun jobStorePersistsLoadsCoalescesAndClearsPendingQueue() {
        val dir = tmp.newFolder("pending-ok")
        val store = JobStore(File(dir, "jobs.json"))
        val a = PendingJob.from("id-a", JobState.QUEUED, fullSpec("a.mov"))
        val b = PendingJob.from("id-b", JobState.RUNNING, fullSpec("b.mov"))

        store.updatePending(listOf(a, b))
        val loaded = awaitPending(store) { it.size == 2 }
        assertEquals(listOf("id-a", "id-b"), loaded.map { it.id })
        assertEquals(JobState.QUEUED, loaded[0].state)
        assertEquals(JobState.RUNNING, loaded[1].state)
        assertTrue(File(dir, JobStore.PENDING_FILE_NAME).isFile)

        // 连续更新:最终落盘为最新快照
        store.updatePending(listOf(b))
        assertEquals(listOf("id-b"), awaitPending(store) { it.size == 1 }.map { it.id })

        // 清空队列 → 文件内容为 []
        store.updatePending(emptyList())
        assertEquals(emptyList<PendingJob>(), awaitPending(store) { it.isEmpty() })
    }

    @Test
    fun jobStoreCorruptPendingFileIsBackedUpNotSilentlyDropped() {
        val dir = tmp.newFolder("pending-corrupt")
        val store = JobStore(File(dir, "jobs.json"))
        val pendingFile = File(dir, JobStore.PENDING_FILE_NAME)
        pendingFile.writeText("{not-a-valid-pending-list")
        val loaded = runBlocking { store.loadPending() }
        assertTrue(loaded.isEmpty())
        val backups = dir.listFiles()?.filter { it.name.startsWith("${JobStore.PENDING_FILE_NAME}.corrupt-") }
            ?.toList().orEmpty()
        assertFalse("损坏的 pending_jobs.json 必须被备份,不能静默清空", backups.isEmpty())
        assertNotNull(backups.first().takeIf { it.length() > 0L })
        // 坏档恢复后仍可正常写入新快照
        store.updatePending(listOf(PendingJob.from("new", JobState.QUEUED, fullSpec())))
        assertEquals(listOf("new"), awaitPending(store) { it.size == 1 }.map { it.id })
    }
}
