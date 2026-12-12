package dev.hatchzip.app

import android.net.Uri
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import androidx.test.uiautomator.UiObject2
import androidx.test.uiautomator.Until
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.Timeout
import org.junit.runner.RunWith

/**
 * The Check screen after a pick through the system picker: the space plan
 * for an archive that fits and one that does not, the output folder when its
 * name is taken, and the grant given back when the person goes back.
 *
 * Screenshots: check-fits, check-does-not-fit, check-folder-taken.
 */
@RunWith(AndroidJUnit4::class)
class CheckTest {
    // A stuck picker or screen fails the test instead of hanging the job.
    @get:Rule
    val timeout: Timeout = Timeout.seconds(120)

    @Test
    fun anArchiveThatFits() {
        val output = pickAndCheck("fits.zip", fakeFreeBytes = null, verdict = "Fits", shot = "check-fits")
        assertEquals("$OUTPUT/fits", output)
    }

    @Test
    fun anArchiveThatDoesNotFit() {
        // 1 MB free: less than the fake engine's 64 MiB reserve alone.
        pickAndCheck("too-big.zip", fakeFreeBytes = 1_000_000, verdict = "Needs ", shot = "check-does-not-fit")
    }

    @Test
    fun aTakenOutputFolderGetsANumber() {
        Device.shell("mkdir -p $OUTPUT_SHELL/taken")
        try {
            val output = pickAndCheck("taken.zip", fakeFreeBytes = null, verdict = "Fits", shot = "check-folder-taken")
            assertEquals("$OUTPUT/taken (2)", output)
        } finally {
            Device.shell("rmdir $OUTPUT_SHELL/taken")
        }
    }

    /** Picks [name], checks the verdict and the Extract button, goes back; returns the output folder shown. */
    private fun pickAndCheck(name: String, fakeFreeBytes: Long?, verdict: String, shot: String): String {
        val ui = Device.ui
        Device.makeShared(name, 3 * 1024)
        var step = "start"
        try {
            Device.releaseGrants()
            Device.launchApp(fakeFreeBytes)

            step = "pick"
            assertTrue("No Pick an archive button", Device.click(By.text("Pick an archive")))
            SystemPicker.pick(name)

            step = "check"
            assertNotNull("The Check screen did not say \"$verdict\"", ui.wait(Until.findObject(By.textStartsWith(verdict)), 20_000))
            val uri: Uri = checkNotNull(Device.persistedGrants().singleOrNull()) { "The app does not hold exactly one grant" }
            assertTrue("The grant is not read and write", Device.hasPersistedGrant(uri))
            val extract = checkNotNull(ui.findObject(By.text("Extract"))) { "No Extract button" }
            // The label is a node of its own that always reads as enabled; the
            // button is the nearest clickable node at or above it (a disabled
            // Compose button keeps its click action, marked disabled).
            var button: UiObject2? = extract
            while (button != null && !button.isClickable) button = button.parent
            checkNotNull(button) { "No clickable node holds the Extract label" }
            assertEquals("Extract is enabled when it should not be, or the other way round", verdict == "Fits", button.isEnabled)
            val output = checkNotNull(ui.findObject(By.textStartsWith("/storage/"))?.text) { "No output folder shown" }
            Device.screenshot(shot)

            step = "back"
            assertTrue("No Back button", Device.click(By.text("Back")))
            assertNotNull(ui.wait(Until.findObject(By.text("Pick an archive")), 10_000))
            // Leaving without a run gives back the grant the pick took.
            val deadline = System.currentTimeMillis() + 5_000
            while (Device.hasPersistedGrant(uri) && System.currentTimeMillis() < deadline) Thread.sleep(100)
            assertFalse("The grant was kept after going back", Device.hasPersistedGrant(uri))
            Device.report("check", ok = true, mapOf("archive" to name, "verdict" to verdict, "output_dir" to output))
            return output
        } catch (e: Throwable) {
            Device.dumpScreen("check-failed-$step")
            Device.report("check", ok = false, mapOf("archive" to name, "step" to step, "problem" to e.toString()))
            throw e
        } finally {
            Device.shell("rm -f ${Device.SHARED}/$name")
        }
    }

    private companion object {
        const val OUTPUT = "/storage/emulated/0/Download/HatchZip"
        const val OUTPUT_SHELL = "/sdcard/Download/HatchZip"
    }
}
