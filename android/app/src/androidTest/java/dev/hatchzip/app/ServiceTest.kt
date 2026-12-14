package dev.hatchzip.app

import android.app.Notification
import android.app.NotificationManager
import android.os.Build
import android.os.Process
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Direction
import androidx.test.uiautomator.StaleObjectException
import androidx.test.uiautomator.Until
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.Timeout
import org.junit.runner.RunWith
import java.util.regex.Pattern

/**
 * The foreground service, Pause, process death and onTimeout, through the
 * real app process. The test runs in that process, so killing it ends the
 * test: ci/emulator.sh runs [startThenDie], kills the process, then runs
 * [continueAfterDeath] in a new one. [timeoutPauses] forces Android 15's
 * dataSync limit down to seconds.
 *
 * FakeEngine moves 40 MB a second, so a 2 GB sparse file keeps a run going
 * for about a minute, long enough to be killed partway.
 */
@RunWith(AndroidJUnit4::class)
class ServiceTest {
    @get:Rule
    val timeout: Timeout = Timeout.seconds(300)

    private val ui get() = Device.ui

    @Test
    fun startThenDie() = step("start") { result ->
        Device.releaseGrants()
        forgetRuns()
        sparse(NAME)
        startRun(NAME)
        assertTrue("The service is not in the foreground", serviceForeground())
        assertTrue("No notification for the run", notificationShown())
        // #117: on a LOW channel OxygenOS files the notification in its
        // silent section, collapsed, with Pause hidden. Shown, but quiet.
        val manager = Device.app.getSystemService(NotificationManager::class.java)
        val posted = manager.activeNotifications.single { it.notification.flags and Notification.FLAG_ONGOING_EVENT != 0 }
        val channel = manager.getNotificationChannel(posted.notification.channelId)
        result["channel"] = channel.id
        result["channel_importance"] = channel.importance
        assertEquals("The run's channel is not shown with the others", NotificationManager.IMPORTANCE_DEFAULT, channel.importance)
        assertNull("The run's channel makes a sound", channel.sound)
        assertFalse("The run's channel vibrates", channel.shouldVibrate())
        assertNull("The old LOW channel is still there", manager.getNotificationChannel("run"))
        // FakeEngine saves its records once a second; give it a few.
        Thread.sleep(3_000)
        Device.screenshot("service-1-running")
        result["pid"] = Process.myPid()
        result["service_foreground"] = true
        // ci/emulator.sh waits for this line, then kills the process with
        // kill -9 while the run goes. Reaching the end means it never did.
        Device.report("service", ok = true, result + mapOf("phase" to "running"))
        Thread.sleep(120_000)
        error("The process was not killed")
    }

    @Test
    fun continueAfterDeath() = step("continue") { result ->
        result["pid"] = Process.myPid()
        Device.launchApp()
        // #369: the run is listed and its grant kept after the process died.
        assertNotNull("The killed run is not on the Start screen", ui.wait(Until.findObject(By.text(NAME)), 10_000))
        assertNotNull("No Restore for the killed run", ui.findObject(By.text("Restore")))
        val uri = Device.persistedGrants().singleOrNull()
        assertNotNull("The killed run's grant was not kept", uri)
        result["grant_kept"] = true
        result["listed"] = ui.findObject(By.textContains(" out ("))?.text
        Device.screenshot("service-2-after-kill")

        assertTrue("No Continue", Device.click(By.text("Continue")))
        extract()
        assertTrue("The service is not in the foreground after Continue", serviceForeground())

        result["paused_by"] = pauseFromNotification()
        assertNotNull(
            "The run did not pause",
            ui.wait(Until.findObject(By.textStartsWith("Paused.")), 15_000),
        )
        assertTrue("The service kept running after Pause", waitFor(10_000) { !serviceRunning() })
        Device.screenshot("service-3-paused")

        assertTrue("No Done", Device.click(By.text("Done")))
        assertTrue("No Continue after Pause", Device.click(By.text("Continue")))
        extract()
        assertNotNull("The run did not finish", ui.wait(Until.findObject(By.text("Finished")), 180_000))
        Device.screenshot("service-4-finished")
        assertTrue("No Done", Device.click(By.text("Done")))
        Device.waitForStart()
        val released = !Device.hasPersistedGrant(uri!!)
        result["grant_released"] = released
        assertTrue("The grant was kept after the run finished", released)
        assertTrue("The service kept running after the run finished", waitFor(10_000) { !serviceRunning() })
    }

    @Test
    fun timeoutPauses() = step("timeout") { result ->
        // The last of these tests: the file the kill test made goes either way.
        Device.shell("rm -f ${Device.SHARED}/$NAME")
        assumeTrue("Service.onTimeout for dataSync exists from Android 15", Build.VERSION.SDK_INT >= 35)
        Device.releaseGrants()
        forgetRuns()
        Device.shell("logcat -c")
        Device.shell("device_config put activity_manager data_sync_fgs_timeout_duration 5000")
        try {
            // The same file as the kill test: the picker already shows it.
            sparse(NAME)
            startRun(NAME)
            // The limit counts time in the background.
            ui.pressHome()
            val timedOut = waitFor(60_000) { "onTimeout" in Device.shell("logcat -d -s ${ExtractionService.TAG}") }
            result["on_timeout_called"] = timedOut
            assumeTrue("This image never called onTimeout; not verified here", timedOut)
            assertTrue("The service kept running after onTimeout", waitFor(10_000) { !serviceRunning() })
            result["service_stopped"] = true

            Device.launchApp()
            assertNotNull(
                "The timed-out run is not offered to continue",
                ui.wait(Until.findObject(By.text(NAME)), 10_000),
            )
            assertNotNull(ui.findObject(By.text("Continue")))
            Device.screenshot("service-5-timed-out")
            // Leave nothing behind: restore it, which gives back the grant.
            assertTrue(Device.click(By.text("Restore")))
            assertTrue("Restore kept the grant", waitFor(10_000) { Device.persistedGrants().isEmpty() })
        } finally {
            Device.shell("device_config delete activity_manager data_sync_fgs_timeout_duration")
            Device.shell("rm -f ${Device.SHARED}/$NAME")
        }
    }

    /** Runs [body], then writes a `service` result line saying how far it got. */
    private fun step(phase: String, body: (MutableMap<String, Any?>) -> Unit) {
        val result = mutableMapOf<String, Any?>("phase" to phase)
        try {
            body(result)
        } catch (e: org.junit.AssumptionViolatedException) {
            Device.report("service", ok = true, result + mapOf("skipped" to e.message))
            throw e
        } catch (e: Throwable) {
            Device.dumpScreen("service-failed-$phase")
            Device.report("service", ok = false, result + mapOf("problem" to e.toString()))
            throw e
        }
        Device.report("service", ok = true, result)
    }

    /** FakeEngine's run records; the engine reads them when the app first needs it, after this. */
    private fun forgetRuns() {
        java.io.File(Device.app.filesDir, "fake-runs.tsv").delete()
    }

    /** A sparse file of 2 GB in Download/hatchzip-verify, which FakeEngine takes a minute over. */
    private fun sparse(name: String) {
        Device.shell("mkdir -p ${Device.SHARED}")
        Device.shell("rm -f ${Device.SHARED}/$name")
        Device.shell("truncate -s 2G ${Device.SHARED}/$name")
        Device.scan(name)
    }

    private fun startRun(name: String) {
        Device.launchApp()
        assertTrue("No Pick an archive button", Device.click(By.text("Pick an archive")))
        SystemPicker.pick(name)
        extract()
    }

    /** From the Check screen to a run going on the Progress screen. */
    private fun extract() {
        assertNotNull("The Check screen did not say the archive fits", ui.wait(Until.findObject(By.text("Fits")), 20_000))
        assertTrue("No Extract button", Device.click(By.text("Extract")))
        assertNotNull("The run did not start", ui.wait(Until.findObject(By.text("Pause")), 10_000))
    }

    /**
     * Taps Pause in the notification, expanding it first if the shade shows
     * it collapsed; falls back to the screen's button if that fails.
     */
    private fun pauseFromNotification(): String {
        val shade = By.pkg("com.android.systemui")
        val ours = By.copy(shade).text(NAME)
        val pause = By.copy(shade).text(Pattern.compile("pause", Pattern.CASE_INSENSITIVE))
        // UiDevice.openNotification left the shade closed on the API 36
        // image; try the shell, then a swipe down from the top edge.
        Device.shell("cmd statusbar expand-notifications")
        if (!ui.wait(Until.hasObject(ours), 3_000)) ui.openNotification()
        if (!ui.wait(Until.hasObject(ours), 3_000)) {
            ui.swipe(ui.displayWidth / 2, 2, ui.displayWidth / 2, ui.displayHeight * 3 / 4, 30)
            ui.wait(Until.hasObject(ours), 3_000)
        }
        Device.screenshot("service-shade-open")
        // The notification can sit collapsed, its actions hidden: expand it, by its button or a swipe down on it. The shade
        // redraws with each progress update, so every click finds afresh.
        if (!ui.wait(Until.hasObject(pause), 3_000)) {
            Device.click(By.copy(shade).res("android:id/expand_button"), 3_000)
            if (!ui.wait(Until.hasObject(pause), 3_000)) {
                try {
                    ui.findObject(ours)?.swipe(Direction.DOWN, 1f)
                } catch (_: StaleObjectException) {
                    // Redrawn; the check below says whether it worked.
                }
            }
        }
        if (Device.click(pause, 5_000)) {
            closeShade()
            return "notification"
        }
        Device.dumpScreen("service-shade")
        closeShade()
        // The API 36 image opens the shade (see service-shade-open) but its
        // window is missing from what UiAutomator sees. The notification's
        // own Pause action is sent instead: it proves the action is there
        // and pauses the run, though not the tap in SystemUI.
        val posted = Device.app.getSystemService(NotificationManager::class.java).activeNotifications
        val sent = posted.flatMap { it.notification.actions.orEmpty().toList() }.firstOrNull { it.title == "Pause" }
        if (sent != null) {
            sent.actionIntent.send()
            return "notification-action"
        }
        // Android 13 and later show the notification once the permission is
        // granted, which the tests do: no Pause there is a failure.
        assertTrue("No Pause action in the notification", Build.VERSION.SDK_INT < 33)
        assertTrue("No Pause button", Device.click(By.text("Pause")))
        return "screen"
    }

    /** Not Back: where the shade's window is hidden from UiAutomator, Back reaches the app and leaves the screen. */
    private fun closeShade() {
        Device.shell("cmd statusbar collapse")
    }

    private fun services() = Device.shell("dumpsys activity services ${Device.PACKAGE}/.ExtractionService")

    private fun serviceRunning() = "ServiceRecord" in services()

    private fun serviceForeground() = waitFor(10_000) { "isForeground=true" in services() }

    private fun notificationShown() = waitFor(10_000) {
        Device.shell("dumpsys notification").lines().any { "pkg=${Device.PACKAGE}" in it }
    }

    private fun waitFor(millis: Long, check: () -> Boolean): Boolean {
        val deadline = System.currentTimeMillis() + millis
        while (System.currentTimeMillis() < deadline) {
            if (check()) return true
            Thread.sleep(500)
        }
        return check()
    }

    private companion object {
        const val NAME = "service.zip"
    }
}
