package dev.hatchzip.app

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

/**
 * The app starts and stays up. Unit and screenshot tests never create the
 * activity, which is how a crash on launch (the navigation view model built
 * by reflection) reached main.
 */
@RunWith(AndroidJUnit4::class)
class LaunchTest {
    @Test
    fun startsOnTheStartScreenAndStaysUp() {
        Device.launchApp()
        Device.screenshot("launch")
        val pid = Device.shell("pidof ${Device.PACKAGE}")
        assertTrue("The app is not running after launch", pid.isNotEmpty())
        // A crash in a later frame or in the first refresh would end the process.
        Thread.sleep(3_000)
        assertTrue("The Start screen went away", Device.ui.hasObject(By.text("Pick an archive")))
        assertTrue("The app process changed: it crashed and restarted", Device.shell("pidof ${Device.PACKAGE}") == pid)
        assertTrue(Device.ui.wait(Until.hasObject(By.pkg(Device.PACKAGE)), 1_000))
    }
}
