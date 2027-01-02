package com.proresforge.app

import android.net.Uri
import android.os.ParcelFileDescriptor
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.proresforge.app.data.AudioMode
import com.proresforge.app.data.FpsMode
import com.proresforge.app.data.JobSpec
import com.proresforge.app.data.MediaProbe
import com.proresforge.app.data.OutFormat
import com.proresforge.app.data.QualityTier
import com.proresforge.app.data.ScaleMode
import com.proresforge.app.engine.FFmpeg
import com.proresforge.app.engine.SpecBuilder
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.util.concurrent.CopyOnWriteArrayList

/**
 * 设备端端到端冒烟测试（CI emulator job；也可手工 `connectedDebugAndroidTest` 运行）：
 *   1. androidTest asset `smoke_1s.mp4`（1 秒 64×48 H.264 + AAC）拷到被测 App cacheDir；
 *   2. `nativeInfo` 探测 → `MediaProbe.parseInfo` → `SpecBuilder.buildSpec` 生成 MP4·H.264 spec；
 *   3. `FFmpeg.nativeRun` 真实跑通 JNI → native 转码管线（解码/滤镜/libx264 或 MediaCodec/封装）；
 *   4. 校验返回码 0、输出非空且是 ISO BMFF、可被 `nativeInfo` 再次探测（h264、尺寸一致）；
 *   5. 清理暂存文件并确认无残留。
 *
 * 目的：补上「PR 阶段只跑宿主单测、不编 Android native/APK」的集成测试缺口——
 * 只要 CMake 源清单、JNI 签名、libffmpeg-transcode.so 打包或 SpecBuilder 任一处断裂，
 * 该用例都会在模拟器上直接失败。
 */
@RunWith(AndroidJUnit4::class)
class NativeTranscodeSmokeTest {

    private fun openFd(file: File, write: Boolean): Pair<Int, Long> {
        val mode = if (write) {
            ParcelFileDescriptor.MODE_CREATE or ParcelFileDescriptor.MODE_TRUNCATE or
                ParcelFileDescriptor.MODE_READ_WRITE
        } else {
            ParcelFileDescriptor.MODE_READ_ONLY
        }
        val pfd = ParcelFileDescriptor.open(file, mode)
        return pfd.detachFd() to file.length()
    }

    @Test
    fun nativeRun_transcodesSampleMp4ToH264() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val testCtx = inst.context       // androidTest APK：assets 在这里
        val targetCtx = inst.targetContext // 被测 App：cacheDir 在这里
        val inFile = File(targetCtx.cacheDir, "smoke_in.mp4")
        val outFile = File(targetCtx.cacheDir, "smoke_out.mp4")
        outFile.delete()

        testCtx.assets.open("smoke_1s.mp4").use { input ->
            inFile.outputStream().use { output -> input.copyTo(output) }
        }
        assertTrue("fixture asset 应为非空 mp4", inFile.length() > 0)

        try {
            // 1) 探测输入（契约 §4）
            val probe = MediaProbe(targetCtx)
            val (probeFd, probeLen) = openFd(inFile, write = false)
            val info = FFmpeg.nativeInfo(probeFd, probeLen)
            val facts = probe.parseInfo(info)
            assertNotNull("nativeInfo 应返回可解析信息, got: $info", facts)
            facts!!
            assertTrue(
                "w/h 应 > 0: ${facts.width}x${facts.height}",
                facts.width > 0 && facts.height > 0,
            )

            // 2) 组装 spec（走真实 SpecBuilder 路径）
            val job = JobSpec(
                inputUri = Uri.fromFile(inFile),
                inputName = inFile.name,
                outputUri = Uri.fromFile(outFile),
                outputName = outFile.name,
                format = OutFormat.H264,
                tier = QualityTier.LOW,
                scale = ScaleMode.ORIG,
                fps = FpsMode.ORIG,
                lutPath = null,
                lutName = null,
                lutIntensity = 0f,
                audio = AudioMode.COPY,
                tenBit = false,
                faststart = true,
            )
            val spec = SpecBuilder.buildSpec(job, facts)

            // 3) 跑 native 转码（fd 所有权按契约 §2 移交 native，native 负责 close）
            FFmpeg.clearPendingCancel()
            val stages = CopyOnWriteArrayList<String>()
            val progress = object : FFmpeg.Progress {
                override fun onProgress(pct: Int, stage: String, frame: Long, totalFrames: Long) {
                    stages.add("$stage:$pct")
                }
            }
            val (inFd, inLen) = openFd(inFile, write = false)
            val (outFd, _) = openFd(outFile, write = true)
            val rc = FFmpeg.nativeRun(inFd, inLen, outFd, spec, progress)
            assertEquals("nativeRun 应成功 (rc=$rc, stages=$stages)", 0, rc)
            assertTrue("应收到进度回调, stages=$stages", stages.isNotEmpty())
            assertTrue(
                "应进入 finalize/done 阶段, stages=$stages",
                stages.any { it.startsWith("finalize") } || stages.any { it.startsWith("done") },
            )

            // 4) 输出校验
            assertTrue("输出文件应非空", outFile.length() > 0)
            val head = ByteArray(12)
            outFile.inputStream().use { it.read(head) }
            assertEquals(
                "输出应为 ISO BMFF（偏移 4 处 ftyp）",
                "ftyp",
                String(head, 4, 4, Charsets.US_ASCII),
            )

            val (outProbeFd, outProbeLen) = openFd(outFile, write = false)
            val outFacts = probe.parseInfo(FFmpeg.nativeInfo(outProbeFd, outProbeLen))
            assertNotNull("输出应能被 nativeInfo 再次探测", outFacts)
            outFacts!!
            assertTrue(
                "输出视频编码应为 h264, got=${outFacts.codec}",
                outFacts.codec.contains("h264", ignoreCase = true),
            )
            assertEquals("输出宽度应与源一致（ScaleMode.ORIG）", facts.width, outFacts.width)
        } finally {
            // 5) 清理暂存文件
            inFile.delete()
            outFile.delete()
        }
        assertFalse("暂存的输入文件应已清理", inFile.exists())
        assertFalse("输出文件应已清理", outFile.exists())
    }
}
