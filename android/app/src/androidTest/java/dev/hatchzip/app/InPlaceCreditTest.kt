package dev.hatchzip.app

import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.NativeEngine
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.SpacePlan
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.zip.CRC32
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlin.random.Random

/**
 * An archive extracted in place frees what is cut from it for the files
 * after it, so the plan needs far less than the whole output. Each way a
 * document reaches the app hands over a descriptor on the disk under the
 * FUSE mount the output path goes through, so their device numbers differ,
 * and the core finds the two on one volume by the path the descriptor names.
 *
 * The archive is stored random data, so it is as large as its output, and
 * in place the plan needs about a batch. Without the credit it needs every
 * byte.
 */
@RunWith(AndroidJUnit4::class)
class InPlaceCreditTest {
    private val api = Build.VERSION.SDK_INT
    private val engine by lazy { NativeEngine(File(Device.app.noBackupFilesDir, "in-place-credit-test").path) }

    @Before
    fun noGrants() = Device.releaseGrants()

    @After
    fun releaseGrants() = Device.releaseGrants()

    /** A MediaStore document, then cut, paused, and planned again on the same handle and on a new one. */
    @Test
    fun creditHoldsAfterACutThroughAMediaStoreDocument() {
        val name = "credit-media-api$api.zip"
        val (archive, files) = make(name, count = 4000)
        val uri = scanned(archive)
        val out = output(name)
        val first = open(uri, name)
        val outputBytes = files.values.sumOf { it.size.toLong() }
        val before = plan(first, out)
        assertCredit("fresh", before, outputBytes)

        // Run until something was cut, then pause.
        val run = engine.start(first, out.path).ok("start")
        var p = engine.progress(run)
        val started = System.currentTimeMillis()
        while (p.state == RunState.Running && p.bytesFreed == 0L) {
            check(System.currentTimeMillis() - started < 120_000) { "Nothing was cut: $p" }
            Thread.sleep(5)
            p = engine.progress(run)
        }
        engine.cancel(run)
        p = waitEnd(run)
        assertEquals("The run ended before it could be paused: $p", RunState.Paused, p.state)
        val remaining = p.bytesTotal - p.bytesDone
        // The cut went through the descriptor; by path the mount may still
        // give the old length, which is why the core never compares lengths.
        val byPath = archive.length()
        val byProvider = Device.app.contentResolver.openFileDescriptor(uri, "r")!!.use { it.statSize }

        val again = plan(first, out)
        engine.release(first)
        val reopened = open(uri, name)
        val fresh = plan(reopened, out)
        val ok = again.neededBytes < remaining / 2 && fresh.neededBytes < remaining / 2
        Device.report(
            "in_place_credit",
            ok,
            mapOf(
                "route" to "media",
                "output_bytes" to outputBytes,
                "needed_fresh" to before.neededBytes,
                "bytes_freed_at_pause" to p.bytesFreed,
                "remaining" to remaining,
                "needed_same_handle" to again.neededBytes,
                "needed_reopened" to fresh.neededBytes,
                "length_by_path" to byPath,
                "length_by_provider" to byProvider,
            ),
        )
        assertCredit("paused, same handle", again, remaining)
        assertCredit("paused, reopened", fresh, remaining)

        // And it goes on to the end from the new handle.
        val resumed = engine.start(reopened, out.path).ok("resume")
        val end = waitEnd(resumed)
        assertEquals("The resumed run ended ${end.state}: ${end.error}", RunState.Finished, end.state)
        assertTrue(end.archiveEmptied)
        val wrong = files.filter { (path, bytes) -> !File(out, path).readBytes().contentEquals(bytes) }.keys
        assertTrue("These files differ from the archive's: $wrong", wrong.isEmpty())
        engine.release(reopened)
        engine.finish(resumed).ok("finish")
        out.deleteRecursively()
        archive.delete()
    }

    /** A Downloads provider document, as the picker hands one over from Downloads or Recent. */
    @Test
    fun creditForADownloadsDocument() = picked(fromDeviceRoot = false, route = "downloads")

    /** An ExternalStorageProvider document, as the picker hands one over from the phone's own storage. */
    @Test
    fun creditForAnExternalStorageDocument() = picked(fromDeviceRoot = true, route = "external")

    private fun picked(fromDeviceRoot: Boolean, route: String) {
        val name = "credit-$route-api$api.zip"
        val (archive, files) = make(name, count = 400)
        Device.scan(name)
        Device.launchApp()
        Device.click(By.text("Pick an archive"))
        SystemPicker.pick(name, fromDeviceRoot)
        Device.ui.wait(Until.findObject(By.text("Extract")), 15_000)
        val uri = Device.persistedGrants().single()
        // Opened while the pick's grant is held; the descriptor outlives it.
        val handle = open(uri, name)
        Device.ui.pressBack()
        val out = output(name)
        val outputBytes = files.values.sumOf { it.size.toLong() }
        val plan = plan(handle, out)
        Device.report(
            "in_place_credit",
            plan.neededBytes < outputBytes / 2,
            mapOf("route" to route, "uri" to uri.toString(), "output_bytes" to outputBytes, "needed" to plan.neededBytes),
        )
        engine.release(handle)
        archive.delete()
        assertCredit(route, plan, outputBytes)
    }

    private fun assertCredit(what: String, plan: SpacePlan, bytes: Long) =
        assertTrue("$what: in place, the plan charges the whole output ($bytes bytes): $plan", plan.neededBytes < bytes / 2)

    private fun output(name: String) =
        File("/storage/emulated/0/Download/HatchZip/${name.removeSuffix(".zip")}").apply { deleteRecursively() }

    private fun open(uri: Uri, name: String): ArchiveHandle {
        val fd = Device.app.contentResolver.openFileDescriptor(uri, "rw")!!.detachFd()
        val primary = onPrimaryStorage(fd)
        assertTrue("Download is not seen as primary storage", primary)
        return engine.open(fd, uri.toString(), name, primary).ok("open").handle
    }

    private fun plan(handle: ArchiveHandle, out: File): SpacePlan =
        engine.plan(handle, out.path).ok("plan").also { assertTrue("It does not fit: $it", it.fits) }

    private fun waitEnd(run: RunId): Progress {
        val started = System.currentTimeMillis()
        var p = engine.progress(run)
        while (p.state == RunState.Running) {
            check(System.currentTimeMillis() - started < 300_000) { "The run did not end: $p" }
            Thread.sleep(100)
            p = engine.progress(run)
        }
        return p
    }

    private fun scanned(file: File): Uri {
        val done = CountDownLatch(1)
        var uri: Uri? = null
        MediaScannerConnection.scanFile(Device.app, arrayOf(file.path), null) { _, found ->
            uri = found
            done.countDown()
        }
        check(done.await(30, TimeUnit.SECONDS)) { "The media scanner did not answer for $file" }
        return checkNotNull(uri) { "The media scanner gave no URI for $file" }
    }

    /** A stored ZIP of [count] random 16 KiB files in Download/hatchzip-verify, and its contents by path. */
    private fun make(name: String, count: Int): Pair<File, Map<String, ByteArray>> {
        val folder = File("/storage/emulated/0/Download/${Device.FOLDER}").apply { mkdirs() }
        val archive = File(folder, name).apply { delete() }
        val random = Random(api.toLong())
        val files = linkedMapOf<String, ByteArray>()
        ZipOutputStream(archive.outputStream().buffered()).use { zip ->
            for (i in 0 until count) {
                val bytes = random.nextBytes(16 * 1024)
                val entry = ZipEntry("d${i / 200}/f$i.bin").apply {
                    method = ZipEntry.STORED
                    size = bytes.size.toLong()
                    compressedSize = bytes.size.toLong()
                    crc = CRC32().apply { update(bytes) }.value
                }
                zip.putNextEntry(entry)
                zip.write(bytes)
                zip.closeEntry()
                files[entry.name] = bytes
            }
        }
        return archive to files
    }

    private fun <T> EngineResult<T>.ok(step: String): T = when (this) {
        is EngineResult.Ok -> value
        is EngineResult.Err -> throw AssertionError("$step failed: ${error.kind} ${error.message}")
    }
}
