package dev.hatchzip.app

import android.os.Build
import android.provider.DocumentsContract
import android.system.Os
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.Timeout
import org.junit.runner.RunWith

/**
 * [Documents.deleteIfEmptied] on the emulator, as a run uses it: the
 * document comes from the system picker (so its URI and grant are the ones
 * a person's pick gives), the engine's side holds it open read and write,
 * and the check opens it again from the URI. If those two descriptors ever
 * disagreed on the file number, nothing a run empties would be deleted.
 * The delete goes through DocumentsContract.deleteDocument.
 */
@RunWith(AndroidJUnit4::class)
class DeleteEmptiedTest {
    @get:Rule
    val timeout: Timeout = Timeout.seconds(120)

    @Before
    fun noGrants() = Device.releaseGrants()

    @After
    fun releaseGrants() = Device.releaseGrants()

    @Test
    fun deletesTheEmptiedDocumentAndNothingElse() {
        val name = "delete-emptied-api${Build.VERSION.SDK_INT}.zip"
        // Made by the shell, as a download is: not the app's own file.
        Device.makeShared(name, 4)
        Device.launchApp()
        Device.click(By.text("Pick an archive"))
        SystemPicker.pick(name)
        // The app takes the grant as the picker returns the document.
        Device.ui.wait(Until.findObject(By.text("Extract")), 15_000)
        val uri = Device.persistedGrants().single()
        Device.ui.pressBack()
        assertTrue("not a document URI: $uri", DocumentsContract.isDocumentUri(Device.app, uri))

        val resolver = Device.app.contentResolver
        val documents = Documents(resolver, AndroidGrants(resolver))
        val held = resolver.openFileDescriptor(uri, "rw")!!
        val heldInode = Os.fstat(held.fileDescriptor).st_ino
        val uriInode = resolver.openFileDescriptor(uri, "r")!!.use { Os.fstat(it.fileDescriptor).st_ino }

        // Not empty yet, and another number: both left alone.
        val notEmpty = documents.deleteIfEmptied(uri.toString(), heldInode)
        val otherNumber = documents.deleteIfEmptied(uri.toString(), heldInode + 1)
        val stillThere = Device.shell("ls ${Device.SHARED}/$name").endsWith(name)

        // Emptied through the held descriptor, as the engine leaves it.
        Os.ftruncate(held.fileDescriptor, 0)
        val emptied = documents.deleteIfEmptied(uri.toString(), heldInode)
        held.close()
        val gone = !Device.shell("ls ${Device.SHARED}/").lines().any { it.trim() == name }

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
        Device.removeShared(name)
        assertEquals("the two descriptors disagree on the file number", heldInode, uriInode)
        assertEquals(Deletion.NotTheArchive, notEmpty)
        assertEquals(Deletion.NotTheArchive, otherNumber)
        assertTrue("a document that was not empty was deleted", stillThere)
        assertTrue("the emptied document was not deleted: $emptied", emptied is Deletion.Deleted)
        assertTrue("the emptied document is still there", gone)
    }
}
