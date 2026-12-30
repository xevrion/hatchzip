package dev.hatchzip.app

import android.net.Uri
import android.provider.DocumentsContract
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import dev.hatchzip.app.engine.Native
import java.io.File
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.regex.Pattern
import java.util.zip.ZipFile
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** The only source is a disposable shell-owned document. Refuse any other
 * tree, even if the picker opens at a different folder on this API level. */
@RunWith(AndroidJUnit4::class)
class NativePackTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()

    @Test
    fun packsThroughTheTreeGrant() {
        val dir = "pack-${System.nanoTime()}"
        val root = "primary:Download/${Device.FOLDER}/$dir"
        val name = "$dir/photo.jpg"
        Device.shell("mkdir -p ${Device.SHARED}/$dir")
        val hash = Device.makeShared(name, 64)
        val picked = ArrayBlockingQueue<Uri>(1)
        val initial = DocumentsContract.buildDocumentUri("com.android.externalstorage.documents", root)
        val parent = File(outputParent()).apply { mkdirs() }
        try {
            compose.runOnUiThread {
                compose.activity.activityResultRegistry.register("pack-test", ActivityResultContracts.OpenDocumentTree()) {
                    if (it != null) picked.offer(it)
                }.launch(initial)
            }
            assertTrue(Device.click(By.text(Pattern.compile("(?i)use this folder"))))
            assertTrue(Device.click(By.text(Pattern.compile("(?i)allow"))))
            val uri = checkNotNull(picked.poll(15, TimeUnit.SECONDS))
            assertEquals(root, DocumentsContract.getTreeDocumentId(uri))
            Device.takePersistedGrant(uri)
            val tree = PackDocuments(Device.app.contentResolver, uri)
            val job = tree.list(parent).copy(remove = true)
            assertEquals(listOf("photo.jpg"), job.documents.map { it.name })
            Native.init(File(Device.app.noBackupFilesDir, "state").path)
            packCall("packStart", job.encode())
            assertTrue(tree.drive(job, { false }) {})
            val report = packCall("packFinish") as JSONObject
            assertEquals(1, report.getInt("removed"))
            assertTrue(Device.shell("ls ${Device.SHARED}/$dir").isEmpty())
            ZipFile(job.archive).use { zip ->
                assertEquals(hash, Device.sha256(zip.getInputStream(zip.getEntry("photo.jpg")).use { it.readBytes() }))
            }
            File(job.archive).delete()
        } finally {
            packCall("packClose")
            Device.releaseGrants()
            Device.removeShared(name)
            Device.shell("rmdir ${Device.SHARED}/$dir")
        }
    }
}
