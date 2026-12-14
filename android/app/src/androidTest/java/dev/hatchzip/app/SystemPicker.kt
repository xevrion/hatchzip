package dev.hatchzip.app

import android.os.Build
import android.view.KeyEvent
import androidx.test.uiautomator.By
import androidx.test.uiautomator.BySelector
import androidx.test.uiautomator.Until
import java.util.regex.Pattern

/**
 * Picks a file in Download/hatchzip-verify in the system picker
 * (DocumentsUI), as a person would.
 *
 * The probe's emulator runs found that Android 11's picker shows the file
 * but ignores taps sent from outside, while it follows the keyboard; later
 * versions take the tap. So: tap first, then the keyboard.
 */
object SystemPicker {
    private val PICKER: BySelector = By.pkg(Pattern.compile(".*documentsui"))

    /**
     * Returns how the file was picked: "tap" or "keyboard". Throws when it
     * could not be. [fromDeviceRoot]: through the phone's own storage in the
     * list of places, which hands over an ExternalStorageProvider document,
     * not a Downloads one.
     */
    fun pick(name: String, fromDeviceRoot: Boolean = false): String {
        val ui = Device.ui
        checkNotNull(ui.wait(Until.findObject(PICKER), 15_000)) { "The system picker did not open" }
        if (!(if (fromDeviceRoot) showFromDeviceRoot(name) else showFile(name))) {
            Device.dumpScreen("picker-no-file")
            error("$name is not in the picker")
        }
        repeat(2) {
            Device.click(By.text(name), 3_000)
            if (ui.wait(Until.gone(PICKER), 3_000)) return "tap"
        }
        repeat(40) {
            val focused = ui.findObject(By.focused(true).hasDescendant(By.text(name)))
                ?: ui.findObject(By.focused(true).text(name))
            if (focused != null) {
                ui.pressEnter()
                if (ui.wait(Until.gone(PICKER), 5_000)) return "keyboard"
            }
            ui.pressKeyCode(KeyEvent.KEYCODE_TAB)
        }
        Device.dumpScreen("picker-not-picked")
        error("The picker showed $name but did not return it")
    }

    /** Gets the file on screen: from Recent, the current folder, or by going to Download/hatchzip-verify. */
    private fun showFile(name: String): Boolean {
        val ui = Device.ui
        if (ui.wait(Until.hasObject(By.text(name)), 4_000)) return true
        // Only a row of the list: when the picker reopens inside the folder,
        // its name is also in the breadcrumb, which a click does nothing on.
        if (Device.click(FOLDER_ROW, 3_000) && ui.wait(Until.hasObject(By.text(name)), 5_000)) return true
        // A file the shell made is often not in Recent, and a folder the
        // picker reopens in can show its list from before the file was made:
        // go to Downloads in the list of places, a drawer on a phone-sized
        // screen, and into the folder from there.
        if (!ui.hasObject(DOWNLOADS_ROOT)) Device.click(By.desc("Show roots"), 3_000)
        if (!Device.click(DOWNLOADS_ROOT, 5_000)) return false
        // From Downloads the breadcrumb does not name the folder yet.
        if (!Device.click(By.text(Device.FOLDER), 10_000)) return false
        return ui.wait(Until.hasObject(By.text(name)), 10_000)
    }

    /** Download/hatchzip-verify reached from the device's own root, named after the model. */
    private fun showFromDeviceRoot(name: String): Boolean {
        val ui = Device.ui
        val root = By.res("android:id/title").text(Build.MODEL)
        if (!ui.hasObject(root)) Device.click(By.desc("Show roots"), 3_000)
        if (!Device.click(root, 5_000)) return false
        if (!Device.click(By.res("android:id/title").text("Download"), 10_000)) return false
        if (!Device.click(FOLDER_ROW, 10_000)) return false
        return ui.wait(Until.hasObject(By.text(name)), 10_000)
    }

    private val DOWNLOADS_ROOT: BySelector = By.res("android:id/title").text("Downloads")

    private val FOLDER_ROW: BySelector = By.res("android:id/title").text(Device.FOLDER)
}
