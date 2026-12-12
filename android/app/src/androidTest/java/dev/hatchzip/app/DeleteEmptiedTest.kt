package dev.hatchzip.app

import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.system.Os
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * [Documents.deleteIfEmptied] on the emulator's shared storage, through two
 * descriptors as in a run: the one the engine holds (opened read and write)
 * and the one the check opens from the document's URI. If the two ever
 * disagree on the file number, nothing an app empties would be deleted.
 *
 * The URI is a document URI, as the picker hands over, for a file the app
 * made in Download: MediaStore.getDocumentUri turns the file's MediaStore
 * URI into the external storage provider's, with no picker, so the delete
 * goes through DocumentsContract.deleteDocument as in a real run.
 */
@RunWith(AndroidJUnit4::class)
class DeleteEmptiedTest {
    @Test
    fun deletesTheEmptiedFileAndNothingElse() {
        val api = Build.VERSION.SDK_INT
        val dir = File("/storage/emulated/0/Download/${Device.FOLDER}").apply { mkdirs() }
        val file = File(dir, "delete-emptied-api$api.zip").apply { delete() }
        file.writeBytes(ByteArray(4096) { it.toByte() })
        val uri = MediaStore.getDocumentUri(Device.app, scan(file))
            ?: error("no document URI for ${file.path}")
        assertTrue("not a document URI: $uri", DocumentsContract.isDocumentUri(Device.app, uri))
        val resolver = Device.app.contentResolver
        val documents = Documents(resolver, AndroidGrants(resolver))

        val held = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_WRITE)
        val heldInode = Os.fstat(held.fileDescriptor).st_ino
        val uriInode = resolver.openFileDescriptor(uri, "r")!!.use { Os.fstat(it.fileDescriptor).st_ino }

        // Not empty yet, and another number: both left alone.
        val notEmpty = documents.deleteIfEmptied(uri.toString(), heldInode)
        val otherNumber = documents.deleteIfEmptied(uri.toString(), heldInode + 1)
        val stillThere = file.exists()

        // Emptied through the held descriptor, as the engine leaves it.
        Os.ftruncate(held.fileDescriptor, 0)
        val emptied = documents.deleteIfEmptied(uri.toString(), heldInode)
        val gone = !file.exists()
        held.close()

        Device.report(
            "delete_emptied",
            heldInode == uriInode && notEmpty == Deletion.NotTheArchive &&
                otherNumber == Deletion.NotTheArchive && stillThere && emptied is Deletion.Deleted && gone,
            mapOf(
                "uri" to uri.toString(),
                "held_inode" to heldInode,
                "uri_inode" to uriInode,
                "not_empty" to notEmpty.toString(),
                "other_number" to otherNumber.toString(),
                "emptied" to emptied.toString(),
                "gone" to gone,
            ),
        )
        assertEquals("the two descriptors disagree on the file number", heldInode, uriInode)
        assertEquals(Deletion.NotTheArchive, notEmpty)
        assertEquals(Deletion.NotTheArchive, otherNumber)
        assertTrue("a file that was not empty was deleted", stillThere)
        assertTrue("the emptied file was not deleted: $emptied", emptied is Deletion.Deleted)
        assertTrue("the emptied file is still there", gone)
        file.delete()
    }

    /** The MediaStore URI of [file], once the scanner has it. */
    private fun scan(file: File): Uri {
        val done = CountDownLatch(1)
        var found: Uri? = null
        MediaScannerConnection.scanFile(Device.app, arrayOf(file.path), null) { _, uri ->
            found = uri
            done.countDown()
        }
        check(done.await(30, TimeUnit.SECONDS)) { "the media scanner did not answer" }
        assertNotNull("the media scanner gave no URI", found)
        return found!!
    }
}
