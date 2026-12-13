package dev.hatchzip.app

import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.ParcelFileDescriptor
import android.system.Os
import androidx.test.ext.junit.runners.AndroidJUnit4
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.NativeEngine
import dev.hatchzip.app.engine.RunState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.util.Base64
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.zip.CRC32
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlin.random.Random

/**
 * A real extraction through the JNI bridge, in the debug build (whose screens
 * run FakeEngine): NativeEngine and libhatchzip_android.so extract a ZIP in
 * Download into Download/HatchZip, on the phone's shared storage, and every
 * file is compared byte for byte.
 *
 * The archive is the app's own file opened read and write by path, the same
 * kind of FUSE descriptor the system picker hands over for a document in
 * Download. On primary storage it is extracted in place and comes out
 * empty; handed over as if it were elsewhere, it is kept unchanged.
 */
@RunWith(AndroidJUnit4::class)
class NativeExtractTest {
    @Test
    fun extractsAZipInDownloadInPlace() = extract(inPlace = true)

    @Test
    fun extractsAZipKeepingItWhenNotOnPrimaryStorage() = extract(inPlace = false)

    /**
     * Folder entries with a Unix mode, as `zip -r`, Windows and macOS write
     * them. Shared storage refuses `fchmod` on a folder (EACCES), which
     * stopped every such run at its last step, with every file out.
     */
    @Test
    fun extractsAZipWithFolderEntriesInPlace() = extract(inPlace = true, kind = "folders", write = ::writeFolderZip)

    /**
     * [inPlace]: the archive is handed over as on primary storage, which the
     * app reads from the descriptor ([onPrimaryStorage]); otherwise as if it
     * were elsewhere, where a run keeps it.
     */
    private fun extract(
        inPlace: Boolean,
        kind: String = "files",
        write: (File) -> Map<String, ByteArray> = ::writeZip,
    ) {
        val api = Build.VERSION.SDK_INT
        val mode = (if (inPlace) "in-place" else "kept") + if (kind == "files") "" else "-$kind"
        val name = "native-extract-$mode-api$api.zip"
        val shared = File("/storage/emulated/0/Download/${Device.FOLDER}").apply { mkdirs() }
        val archive = File(shared, name)
        val out = File("/storage/emulated/0/Download/HatchZip/native-extract-$mode-api$api")
        out.deleteRecursively()
        archive.delete()

        val files = write(archive)
        val size = archive.length()
        val archiveSha = Device.sha256(archive.readBytes())
        val engine = NativeEngine(File(Device.app.noBackupFilesDir, "native-extract-test").path)

        val (fd, picked) = openAsPicked(archive)
        // fromFd works on a copy of the descriptor, closed here.
        val archiveDevice = ParcelFileDescriptor.fromFd(fd).use { Os.fstat(it.fileDescriptor).st_dev }
        val primary = onPrimaryStorage(fd)
        assertTrue("Download is not seen as primary storage", primary)
        val opened = engine.open(fd, "file://${archive.path}", name, primary && inPlace).ok("open")
        assertEquals(size, opened.sizeBytes)
        val plan = engine.plan(opened.handle, out.path).ok("plan")
        assertEquals(out.path, plan.outputDir)
        assertTrue("The plan says it does not fit: $plan", plan.fits)
        // In place, the bytes cut from the archive are free for the files
        // after them, so the run needs less than the whole output (about
        // 4.2 MB of 5.7 here: half the archive's entries are compressed, so
        // its 2.6 MB can't cover the output's difference). The picker's
        // descriptor is on the disk under the FUSE mount the output path goes
        // through, and comparing their device numbers alone charged every
        // byte and then some. Only for that archive: the folder one holds
        // 8 bytes, less than any plan's slack.
        val outputBytes = files.values.sumOf { it.size.toLong() }
        if (kind == "files" && inPlace) {
            assertTrue("In place, the plan charges the whole output: $plan", plan.neededBytes < outputBytes)
        } else if (kind == "files") {
            assertTrue("Kept, the plan must charge the whole output: $plan", plan.neededBytes >= outputBytes)
        }

        val started = System.currentTimeMillis()
        val run = engine.start(opened.handle, out.path).ok("start")
        var progress = engine.progress(run)
        while (progress.state == RunState.Running) {
            check(System.currentTimeMillis() - started < 120_000) { "The run did not end: $progress" }
            Thread.sleep(250)
            progress = engine.progress(run)
        }
        val millis = System.currentTimeMillis() - started
        engine.release(opened.handle)

        val mismatched = files.filter { (path, bytes) ->
            val f = File(out, path)
            !f.isFile || !f.readBytes().contentEquals(bytes)
        }.keys
        // Through the provider, as the app's deleteIfEmptied reads it: the
        // run cut the archive through a descriptor on the disk under the
        // FUSE mount, and by path FUSE can still give the old length.
        val left = Device.app.contentResolver.openFileDescriptor(picked, "r")!!.use { it.statSize }
        val archiveKept = Device.sha256(archive.readBytes()) == archiveSha
        val archiveRight = if (inPlace) left == 0L && progress.archiveEmptied && progress.bytesFreed == size
        else archiveKept && !progress.archiveEmptied && progress.bytesFreed == 0L
        val ok = progress.state == RunState.Finished && mismatched.isEmpty() && archiveRight &&
            progress.filesDone == files.size.toLong() && progress.filesTotal == files.size.toLong()
        Device.report(
            "native_extract",
            ok,
            mapOf(
                "mode" to mode,
                "state" to progress.state.name,
                "error" to progress.error?.message,
                "files" to files.size,
                "bytes" to files.values.sumOf { it.size.toLong() },
                "files_done" to progress.filesDone,
                "bytes_done" to progress.bytesDone,
                "mismatched" to mismatched.joinToString(),
                "archive_bytes_before" to size,
                "archive_bytes_after" to left,
                "bytes_freed" to progress.bytesFreed,
                "archive_emptied" to progress.archiveEmptied,
                "archive_kept" to archiveKept,
                "archive_device" to archiveDevice,
                "output_device" to Os.stat(shared.path).st_dev,
                "needed_bytes" to plan.neededBytes,
                "millis" to millis,
            ),
        )
        assertEquals("The run ended ${progress.state}: ${progress.error}", RunState.Finished, progress.state)
        assertTrue("These files differ from the archive's: $mismatched", mismatched.isEmpty())
        if (inPlace) {
            assertEquals("The archive was not emptied", 0L, left)
            assertTrue(progress.archiveEmptied)
            assertEquals(size, progress.bytesFreed)
            // What the app does with an emptied archive, before finishing.
            assertTrue(archive.delete())
        } else {
            assertTrue("The kept archive changed", archiveKept)
            assertTrue(!progress.archiveEmptied)
        }
        assertEquals(files.size.toLong(), progress.filesDone)
        assertEquals(files.size.toLong(), progress.filesTotal)
        assertEquals(files.values.sumOf { it.size.toLong() }, progress.bytesTotal)

        engine.finish(run).ok("finish")
        assertTrue("A finished run is still listed", engine.listRuns().none { it.run == run })

        out.deleteRecursively()
        archive.delete()
    }

    /**
     * Opens [file] read and write as the system picker hands a document over:
     * through its MediaStore URI, which the provider opens on the disk under
     * the FUSE mount, not through it. Returns the descriptor and that URI.
     */
    private fun openAsPicked(file: File): Pair<Int, Uri> {
        val scanned = CountDownLatch(1)
        var uri: Uri? = null
        MediaScannerConnection.scanFile(Device.app, arrayOf(file.path), null) { _, found ->
            uri = found
            scanned.countDown()
        }
        check(scanned.await(30, TimeUnit.SECONDS)) { "The media scanner did not answer for $file" }
        val found = checkNotNull(uri) { "The media scanner gave no URI for $file" }
        return Device.app.contentResolver.openFileDescriptor(found, "rw")!!.detachFd() to found
    }

    /**
     * `zip -X` of `a/one.txt` and `a/b/two.txt`, with the folder entries
     * `a/` and `a/b/` at mode 0755, which ZipOutputStream can't write.
     */
    private fun writeFolderZip(file: File): Map<String, ByteArray> {
        file.writeBytes(Base64.getDecoder().decode(FOLDER_ZIP))
        return mapOf("a/one.txt" to "one\n".toByteArray(), "a/b/two.txt" to "two\n".toByteArray())
    }

    /** A ZIP with stored and deflated entries in nested folders, and its contents by path. */
    private fun writeZip(file: File): Map<String, ByteArray> {
        val random = Random(42)
        val files = linkedMapOf<String, ByteArray>()
        for (i in 0 until 24) {
            val size = when (i % 4) {
                0 -> 0
                1 -> 1 + random.nextInt(4096)
                2 -> 64 * 1024 + random.nextInt(64 * 1024)
                else -> 512 * 1024 + random.nextInt(512 * 1024)
            }
            // Half random (incompressible), half repetitive (compresses well).
            val bytes = if (i % 2 == 0) random.nextBytes(size) else ByteArray(size) { (it % 251).toByte() }
            files["folder${i % 3}/sub${i % 5}/file$i.bin"] = bytes
        }
        ZipOutputStream(file.outputStream()).use { zip ->
            files.entries.forEachIndexed { i, (path, bytes) ->
                val entry = ZipEntry(path)
                if (i % 3 == 0) {
                    entry.method = ZipEntry.STORED
                    entry.size = bytes.size.toLong()
                    entry.compressedSize = bytes.size.toLong()
                    entry.crc = CRC32().apply { update(bytes) }.value
                }
                zip.putNextEntry(entry)
                zip.write(bytes)
                zip.closeEntry()
            }
        }
        return files
    }

    private fun <T> EngineResult<T>.ok(step: String): T = when (this) {
        is EngineResult.Ok -> value
        is EngineResult.Err -> throw AssertionError("$step failed: ${error.kind} ${error.message}")
    }
}

private const val FOLDER_ZIP =
    "UEsDBAoAAAAAAH2CjV0AAAAAAAAAAAAAAAACAAAAYS9QSwMECgAAAAAAfYKNXZ+oF/gEAAAABAAAAAkAAABhL29uZS50eHRvbmUKUEsDBAoAAAAAAH2CjV0AAAAAAAAAAAAAAAAEAAAAYS9iL1BLAwQKAAAAAAB9go1ddAgXlgQAAAAEAAAACwAAAGEvYi90d28udHh0dHdvClBLAQIeAwoAAAAAAH2CjV0AAAAAAAAAAAAAAAACAAAAAAAAAAAAEADtQQAAAABhL1BLAQIeAwoAAAAAAH2CjV2fqBf4BAAAAAQAAAAJAAAAAAAAAAEAAACkgSAAAABhL29uZS50eHRQSwECHgMKAAAAAAB9go1dAAAAAAAAAAAAAAAABAAAAAAAAAAAABAA7UFLAAAAYS9iL1BLAQIeAwoAAAAAAH2CjV10CBeWBAAAAAQAAAALAAAAAAAAAAEAAACkgW0AAABhL2IvdHdvLnR4dFBLBQYAAAAABAAEANIAAACaAAAAAAA="
