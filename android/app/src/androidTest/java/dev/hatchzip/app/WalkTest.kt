package dev.hatchzip.app

import android.net.Uri
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.Timeout
import org.junit.runner.RunWith

/**
 * The whole flow a person goes through: Start, pick an archive in the system
 * picker, Check, Extract, Progress, Finished, Done.
 *
 * With `-e archive <name>` it walks a file hatchzip-android-ctl pushed to
 * Download/hatchzip-verify; without, it makes its own. Either way it logs one
 * `walk` line the driver reads: how the file was picked, the output folder,
 * and whether the grant was released at the end.
 */
@RunWith(AndroidJUnit4::class)
class WalkTest {
    @get:Rule
    val timeout: Timeout = Timeout.seconds(300)

    @Test
    fun startPickCheckExtractFinish() {
        val given = InstrumentationRegistry.getArguments().getString("archive")
        val name = given ?: "walk.zip"
        val sha = if (given == null) Device.makeShared(name, 3 * 1024) else Device.sharedSha256(name).also { Device.scan(name) }
        lateinit var uri: Uri
        val ui = Device.ui
        // Screenshots per archive, so the driver's walks don't overwrite each other's.
        val label = "walk-" + name.substringBeforeLast('.')
        val result = mutableMapOf<String, Any?>("archive" to name, "sha256_before" to sha)
        var step = "start"
        try {
            Device.releaseGrants()
            Device.launchApp()
            Device.screenshot("$label-1-start")

            step = "pick"
            assertTrue("No Pick an archive button", Device.click(By.text("Pick an archive")))
            result["picked_by"] = SystemPicker.pick(name)

            step = "check"
            assertNotNull("The Check screen did not say the archive fits", ui.wait(Until.findObject(By.text("Fits")), 20_000))
            // The picker's URI, which names whichever provider it was picked through.
            val picked = Device.persistedGrants().singleOrNull()
            assertNotNull("The app does not hold exactly one persisted grant after the pick", picked)
            uri = picked!!
            result["uri"] = uri.toString()
            assertTrue("The persisted grant is not read and write", Device.hasPersistedGrant(uri))
            // The picker matched a name; the bytes say it is the file that was staged.
            assertEquals("The picked document is not the staged archive", sha, Device.sha256Through(uri))
            Device.screenshot("$label-2-check")

            step = "extract"
            assertTrue("No Extract button", Device.click(By.text("Extract")))
            val finished = ui.wait(Until.findObject(By.text("Finished")), 120_000)
            Device.screenshot("$label-3-progress")
            assertNotNull("The run did not finish", finished)
            val into = ui.findObject(By.textStartsWith("Into "))?.text
            assertNotNull("The Progress screen does not show the output folder", into)
            result["output_dir"] = into!!.removePrefix("Into ")
            result["state"] = "Finished"

            // Released by the finished run itself, before the Start screen's
            // refresh could release it instead. Any mode left counts as kept.
            step = "release"
            val deadline = System.currentTimeMillis() + 5_000
            while (uri in Device.persistedGrants() && System.currentTimeMillis() < deadline) Thread.sleep(100)
            val released = uri !in Device.persistedGrants()
            result["grant_released"] = released
            assertTrue("The grant was kept after the run finished", released)

            step = "done"
            assertTrue("No Done button", Device.click(By.text("Done")))
            assertNotNull("Done did not go back to the Start screen", ui.wait(Until.findObject(By.text("Pick an archive")), 10_000))
            Device.screenshot("$label-4-done")
        } catch (e: Throwable) {
            Device.dumpScreen("$label-failed-$step")
            Device.report("walk", ok = false, result + mapOf("step" to step, "problem" to e.toString()))
            throw e
        } finally {
            // Only the file this test made; the driver removes its own.
            if (given == null) Device.removeShared(name)
        }
        Device.report("walk", ok = true, result)
    }
}
