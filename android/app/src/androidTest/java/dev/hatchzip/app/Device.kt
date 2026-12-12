package dev.hatchzip.app

import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Process
import android.provider.DocumentsContract
import android.util.Log
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.uiautomator.By
import androidx.test.uiautomator.BySelector
import androidx.test.uiautomator.StaleObjectException
import androidx.test.uiautomator.UiDevice
import androidx.test.uiautomator.Until
import org.json.JSONObject
import java.io.File
import java.security.MessageDigest

/**
 * What the instrumented tests share: the shell, shared storage, the app's
 * grants and the result lines hatchzip-android-ctl and the CI job read.
 *
 * The tests run in the app's own process, so `app` is the app as Android
 * sees it: its grants are the app's grants.
 */
object Device {
    const val PACKAGE = "dev.hatchzip.app"

    /** Where hatchzip-android-ctl pushes archives, and the tests make theirs. */
    const val FOLDER = "hatchzip-verify"
    const val SHARED = "/sdcard/Download/$FOLDER"

    /** Screenshots, written by the shell so adb can pull them. */
    const val SHOTS = "/data/local/tmp/hatchzip-app"

    /** The logcat tag of the result lines, one JSON object each. */
    const val TAG = "HatchZipCtl"

    /** The same lines, in the app's files; ci/emulator.sh reads them with run-as. */
    const val RESULTS = "results.jsonl"

    private const val READ_WRITE = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION

    val app: Context get() = InstrumentationRegistry.getInstrumentation().targetContext

    val ui: UiDevice by lazy { UiDevice.getInstance(InstrumentationRegistry.getInstrumentation()) }

    /** Runs as the shell user, as `adb shell` would. Arguments are split on spaces; no quoting. */
    fun shell(command: String): String = ui.executeShellCommand(command).trim()

    /**
     * Makes a file of random bytes in Download/hatchzip-verify as the shell,
     * so the app did not create it, and returns its SHA-256.
     */
    fun makeShared(name: String, kib: Int): String {
        shell("mkdir -p $SHARED")
        shell("dd if=/dev/urandom of=$SHARED/$name bs=1024 count=$kib")
        val size = shell("stat -c %s $SHARED/$name")
        check(size == (kib * 1024L).toString()) { "The shell could not make $SHARED/$name: size $size" }
        scan(name)
        return sharedSha256(name)
    }

    fun removeShared(name: String) {
        shell("rm -f $SHARED/$name")
    }

    fun sharedSha256(name: String): String = shell("sha256sum $SHARED/$name").substringBefore(' ')

    /** Lets the picker's Recent list see a file the shell made. */
    fun scan(name: String) {
        shell("am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d file:///storage/emulated/0/Download/$FOLDER/$name")
    }

    /** The document the system picker returns for a file in Download/hatchzip-verify. */
    fun sharedDocument(name: String): Uri =
        DocumentsContract.buildDocumentUri("com.android.externalstorage.documents", "primary:Download/$FOLDER/$name")

    fun persistedGrants(): List<Uri> = app.contentResolver.persistedUriPermissions.map { it.uri }

    fun hasPersistedGrant(uri: Uri): Boolean =
        app.contentResolver.persistedUriPermissions.any { it.uri == uri && it.isReadPermission && it.isWritePermission }

    /** A grant of any kind, persisted or only for this process's lifetime. */
    fun canReadWrite(uri: Uri): Boolean =
        app.checkUriPermission(uri, Process.myPid(), Process.myUid(), READ_WRITE) == PackageManager.PERMISSION_GRANTED

    fun takePersistedGrant(uri: Uri) = app.contentResolver.takePersistableUriPermission(uri, READ_WRITE)

    fun releaseGrants() {
        for (p in app.contentResolver.persistedUriPermissions) {
            app.contentResolver.releasePersistableUriPermission(p.uri, READ_WRITE)
        }
    }

    /** Opens [uri] "rw" as the app does and hashes what it reads. */
    fun sha256Through(uri: Uri): String {
        val digest = MessageDigest.getInstance("SHA-256")
        app.contentResolver.openFileDescriptor(uri, "rw")!!.use { pfd ->
            java.io.FileInputStream(pfd.fileDescriptor).use { input ->
                val buf = ByteArray(1 shl 16)
                while (true) {
                    val n = input.read(buf)
                    if (n < 0) break
                    digest.update(buf, 0, n)
                }
            }
        }
        return hex(digest.digest())
    }

    fun sha256(bytes: ByteArray): String = hex(MessageDigest.getInstance("SHA-256").digest(bytes))

    private fun hex(bytes: ByteArray) = bytes.joinToString("") { "%02x".format(it) }

    /**
     * Clicks the first match within [timeoutMs]. The picker redraws its lists
     * as they load, so a match found a moment ago can be gone by the click;
     * that is retried with a fresh match, not treated as a failure.
     */
    fun click(selector: BySelector, timeoutMs: Long = 10_000): Boolean {
        val deadline = System.currentTimeMillis() + timeoutMs
        while (System.currentTimeMillis() < deadline) {
            val found = ui.wait(Until.findObject(selector), 1_000) ?: continue
            try {
                found.click()
                return true
            } catch (_: StaleObjectException) {
                // Redrawn between finding and clicking: look again.
            }
        }
        return false
    }

    /** URI grants Android holds that mention the app's package, from `dumpsys activity permissions`. */
    fun grantDump(): String =
        shell("dumpsys activity permissions").lines().filter { PACKAGE in it || "hatchzip" in it }.joinToString("\n").take(1500)

    /**
     * Starts the app on its Start screen, as a fresh task. [fakeFreeBytes]
     * sets the free space the debug build's fake engine reports.
     */
    fun launchApp(fakeFreeBytes: Long? = null) {
        // So the notification permission prompt never covers the screens.
        if (Build.VERSION.SDK_INT >= 33) shell("pm grant $PACKAGE android.permission.POST_NOTIFICATIONS")
        app.startActivity(
            Intent(Intent.ACTION_MAIN)
                .setClassName(PACKAGE, "$PACKAGE.MainActivity")
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TASK)
                .apply { if (fakeFreeBytes != null) putExtra("$PACKAGE.FAKE_FREE_BYTES", fakeFreeBytes) },
        )
        waitForStart()
    }

    /** Waits for the Start screen; the startup sweep drops grants no run holds, so callers wait past it. */
    fun waitForStart() {
        checkNotNull(ui.wait(Until.findObject(By.text("Pick an archive")), 15_000)) { "The Start screen did not show" }
        Thread.sleep(1_000)
    }

    fun screenshot(label: String) {
        shell("mkdir -p $SHOTS")
        shell("screencap -p $SHOTS/api${Build.VERSION.SDK_INT}-$label.png")
    }

    /** Saves what is on screen, for a step that could not find what it looked for. */
    fun dumpScreen(label: String) {
        screenshot(label)
        val dir = File(app.filesDir, "evidence").apply { mkdirs() }
        File(dir, "api${Build.VERSION.SDK_INT}-$label.xml").outputStream().use { ui.dumpWindowHierarchy(it) }
    }

    /** One result line for the CI log and hatchzip-android-ctl. */
    fun report(check: String, ok: Boolean, fields: Map<String, Any?>) {
        val line = JSONObject()
            .put("v", 1)
            .put("check", check)
            .put("api", Build.VERSION.SDK_INT)
            .put("ok", ok)
        fields.forEach { (k, v) -> line.put(k, v ?: JSONObject.NULL) }
        Log.i(TAG, line.toString())
        // Also kept in a file: the route tests clear the log to read the
        // system's reasons, which would take earlier lines with it.
        File(app.filesDir, RESULTS).appendText(line.toString() + "\n")
    }
}
