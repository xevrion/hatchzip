package dev.hatchzip.app

import android.app.NotificationManager
import android.os.Build
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.net.URLEncoder

/**
 * The notification after a restart. The shell may not send BOOT_COMPLETED,
 * so ci/emulator.sh sends it as root between the steps here:
 *
 *   arrangeNoRun, broadcast, nothingWithoutRun
 *   arrangeRun, broadcast, notifiedThenHome
 *
 * Each step is its own instrumentation, so the broadcast reaches the
 * receiver the way it does after a boot, in a process of its own.
 */
@RunWith(AndroidJUnit4::class)
class BootTest {
    private val manager get() = Device.app.getSystemService(NotificationManager::class.java)

    @Test
    fun arrangeNoRun() = step("arrange-none") {
        allowNotifications()
        records().delete()
        manager.cancelAll()
    }

    @Test
    fun nothingWithoutRun() = step("none") { result ->
        // The receiver runs in the broadcast's own process, before this one.
        Thread.sleep(2_000)
        val shown = manager.activeNotifications.any { it.id == BootReceiver.NOTIFICATION_ID }
        result["shown"] = shown
        assertFalse("A notification with no paused run", shown)
    }

    @Test
    fun arrangeRun() = step("arrange-run") {
        allowNotifications()
        manager.cancelAll()
        // A run FakeEngine saved as paused, in its records file.
        val fields = listOf("run-900", "content://$NAME", NAME, "/sdcard/Download/HatchZip/boot", "1000", "400", "Paused")
        records().writeText(fields.joinToString("\t") { URLEncoder.encode(it, "UTF-8") } + "\n")
    }

    @Test
    fun notifiedThenHome() = step("notified") { result ->
        val n = waitFor(10_000) { manager.activeNotifications.firstOrNull { it.id == BootReceiver.NOTIFICATION_ID } }
        assertNotNull("No notification after the restart", n)
        val text = n!!.notification.extras.getCharSequence("android.title")?.toString()
        result["text"] = text
        assertEquals(Device.app.getString(R.string.boot_paused), text)
        val channel = manager.getNotificationChannel(BootReceiver.CHANNEL)
        result["importance"] = channel.importance
        assertEquals(NotificationManager.IMPORTANCE_LOW, channel.importance)
        assertEquals(Device.app.getString(R.string.channel_paused), channel.name.toString())

        n.notification.contentIntent.send()
        assertNotNull("Home does not list the paused run", Device.ui.wait(Until.findObject(By.text(NAME)), 10_000))
        result["listed"] = true
        Device.screenshot("boot-home")
        records().delete()
    }

    private fun allowNotifications() {
        if (Build.VERSION.SDK_INT >= 33) Device.shell("pm grant ${Device.PACKAGE} android.permission.POST_NOTIFICATIONS")
        assertTrue("Notifications are off", manager.areNotificationsEnabled())
    }

    private fun records() = File(Device.app.filesDir, "fake-runs.tsv")

    private fun <T : Any> waitFor(millis: Long, check: () -> T?): T? {
        val deadline = System.currentTimeMillis() + millis
        while (System.currentTimeMillis() < deadline) {
            check()?.let { return it }
            Thread.sleep(500)
        }
        return check()
    }

    private fun step(phase: String, body: (MutableMap<String, Any?>) -> Unit) {
        val result = mutableMapOf<String, Any?>("phase" to phase)
        try {
            body(result)
        } catch (e: Throwable) {
            Device.dumpScreen("boot-failed-$phase")
            Device.report("boot", ok = false, result + mapOf("problem" to e.toString()))
            throw e
        }
        Device.report("boot", ok = true, result)
    }

    private companion object {
        const val NAME = "boot.zip"
    }
}
