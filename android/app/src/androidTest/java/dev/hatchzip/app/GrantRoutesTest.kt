package dev.hatchzip.app

import android.net.Uri
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import dev.hatchzip.app.testing.TestDocuments
import org.junit.After
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.Timeout
import org.junit.runner.RunWith

/**
 * The open question in docs/android.md: can a test hand the app a
 * `content://` document with a persistable read and write grant without a
 * person tapping the system picker? Each test tries one route, logs one
 * `grant_route` line saying how far it got (the CI job prints them), and
 * asserts the answer measured on the API 30 and 36 emulators, so a system
 * image that behaves differently fails here and says which route changed.
 *
 * - a-shell: `am start` from the shell with a document URI and the grant flags.
 * - a-root: the same through `su 0`, which emulator images allow and phones do not.
 * - b-test-provider: a documents provider in the test APK grants it, as "Open with" would.
 * - b-test-provider-grant-call: the same provider, through Context.grantUriPermission.
 * - c-picker: the system picker, driven through UiAutomator.
 */
@RunWith(AndroidJUnit4::class)
class GrantRoutesTest {
    // A route that hangs fails with a stack trace instead of using up the job.
    @get:Rule
    val timeout: Timeout = Timeout.seconds(120)

    @Before
    fun noGrants() = Device.releaseGrants()

    @After
    fun releaseGrants() = Device.releaseGrants()

    @Test
    fun shellAmStart() {
        val name = "route-a-shell.bin"
        val sha = Device.makeShared(name, 64)
        val uri = Device.sharedDocument(name)
        Device.launchApp()
        Device.shell("logcat -c")
        val out = Device.shell(viewCommand(uri))
        val r = record("a-shell", uri, sha, out)
        Device.removeShared(name)
        // The route was really tried: am parsed the intent and sent it.
        assertTrue("am start did not try the intent: $out", "Starting: Intent" in out)
        // No grant of any kind on API 30 or 36. am stops before the app
        // starts, and says why on stderr (ci/emulator.sh runs the same
        // command over adb to log it): "SecurityException: UID 2000 does not
        // have permission to content://com.android.externalstorage.documents/
        // ...; you could obtain access using ACTION_OPEN_DOCUMENT".
        assertFalse("The shell gave the app a grant", r.granted)
    }

    @Test
    fun rootAmStart() {
        val name = "route-a-root.bin"
        val sha = Device.makeShared(name, 64)
        val uri = Device.sharedDocument(name)
        Device.launchApp()
        Device.shell("logcat -c")
        val out = Device.shell("su 0 " + viewCommand(uri))
        val r = record("a-root", uri, sha, out)
        Device.removeShared(name)
        assertTrue("su 0 am start did not start the app: $out", "Starting: Intent" in out && "Error" !in out)
        // Refused by the system on API 30 and 36, and it says so.
        assertTrue(
            "The system did not log why it refused the grant",
            "cannot issue a Uri permission grant" in r.systemLog,
        )
        assertFalse("Root gave the app a grant", r.granted)
    }

    @Test
    fun testPackageProviderIntent() = testPackageProvider("b-test-provider", "intent")

    @Test
    fun testPackageProviderGrantCall() = testPackageProvider("b-test-provider-grant-call", "grant")

    /** [how] is "intent" (an ACTION_VIEW with grant flags) or "grant" (Context.grantUriPermission). */
    private fun testPackageProvider(route: String, how: String) {
        val name = "$route.bin"
        val uri = TestDocuments.uri(name)
        Device.launchApp()
        Device.shell("logcat -c")
        // No -W: the activity finishes at once, and on API 30 waiting for it hung.
        val out = Device.shell("am start -n dev.hatchzip.app.test/dev.hatchzip.app.testing.GrantActivity --es name $name --es how $how")
        // The provider's owner may grant its own documents.
        assertTrue("No persistable read and write grant through $route", record(route, uri, Device.sha256(TestDocuments.content(name)), out).ok)
    }

    @Test
    fun systemPicker() {
        // Named like an archive: a pick the app can't extract by name is
        // refused and its grant given back before anything could check it.
        val name = "route-c.zip"
        val sha = Device.makeShared(name, 64)
        Device.launchApp()
        Device.shell("logcat -c")
        Device.click(By.text("Pick an archive"))
        val how = runCatching { SystemPicker.pick(name) }
        // The app takes the grant itself when it gets the document back. The
        // URI is the picker's: which provider it names depends on the place
        // the file was picked from (Downloads gives the downloads provider's).
        Device.ui.wait(Until.findObject(By.text("Extract")), 15_000)
        val uri = Device.persistedGrants().singleOrNull() ?: Device.sharedDocument(name)
        val r = record("c-picker", uri, sha, how.getOrElse { "failed: ${it.message}" }, appTookGrant = true)
        Device.ui.pressBack()
        Device.removeShared(name)
        assertTrue("No persistable read and write grant through the picker", r.ok)
    }

    private fun viewCommand(uri: Uri) =
        "am start -W -a android.intent.action.VIEW -d $uri -n ${Device.PACKAGE}/.MainActivity " +
            "--grant-read-uri-permission --grant-write-uri-permission --grant-persistable-uri-permission"

    /**
     * Follows the grant as far as it goes: was it given, can the app persist
     * it, can it open the document "rw", and are the bytes the ones written.
     *
     * The app was started before the command, and the command opens it again:
     * the Start screen's refresh releases persisted grants no run holds, so
     * the grant is persisted only after that refresh has had its turn.
     */
    private class Outcome(val granted: Boolean, val ok: Boolean, val systemLog: String)

    private fun record(route: String, uri: Uri, expectedSha: String, how: String, appTookGrant: Boolean = false): Outcome {
        if (!appTookGrant) Thread.sleep(3_000)
        val grantsHeld = Device.grantDump()
        // Why a grant was refused, in the system's words.
        val log = Device.shell("logcat -d -s UriGrantsManagerService:V ActivityTaskManager:V ActivityManager:W HatchZipGrant:V")
            .lines().filter { "hatchzip" in it || "Uri" in it || "ermission" in it }.joinToString("\n").takeLast(2000)
        var granted = false
        val deadline = System.currentTimeMillis() + 10_000
        while (!granted && System.currentTimeMillis() < deadline) {
            granted = Device.canReadWrite(uri)
            if (!granted) Thread.sleep(250)
        }
        var problem: String? = null
        val persisted = if (appTookGrant) {
            Device.hasPersistedGrant(uri)
        } else {
            granted && runCatching { Device.takePersistedGrant(uri) }
                .onFailure { problem = it.toString() }
                .isSuccess && Device.hasPersistedGrant(uri)
        }
        val sha = if (persisted) runCatching { Device.sha256Through(uri) }.onFailure { problem = it.toString() }.getOrNull() else null
        val ok = persisted && sha == expectedSha
        Device.report(
            "grant_route",
            ok = ok,
            mapOf(
                "route" to route,
                "uri" to uri.toString(),
                "granted" to granted,
                "persisted" to persisted,
                "opened_rw" to (sha != null),
                "bytes_match" to (sha == expectedSha),
                "problem" to problem,
                "command_output" to how.take(600),
                "uri_grants" to grantsHeld,
                "system_log" to log,
            ),
        )
        return Outcome(granted, ok, log)
    }
}
