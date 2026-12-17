package dev.hatchzip.app

import dev.hatchzip.app.ui.JAVA_LIBRARIES
import dev.hatchzip.app.ui.Notice
import dev.hatchzip.app.ui.RUST_CRATES
import java.io.File
import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** The About screen's licence list matches what the APK ships. */
class LicensesTest {
    private val repo = File("../..").canonicalFile

    /**
     * The crates libhatchzip_android.so links: normal dependencies of
     * hatchzip-android on Android, without proc macros or the workspace's own.
     * cargo tree resolves features for this package alone, as the app's build
     * does; cargo metadata would resolve them for the whole workspace, where
     * the desktop app's keychain feature brings in crates Android never builds.
     */
    private fun shippedCrates(): Set<Notice> {
        val process = ProcessBuilder(
            "cargo", "tree", "--locked", "-p", "hatchzip-android", "--target", "aarch64-linux-android",
            "-e", "normal,no-proc-macro",
            // The app's build turns RAR on (build.gradle.kts).
            "--features", "rar",
            "--prefix", "none", "--format", "{p}|{l}",
        ).directory(repo).redirectError(ProcessBuilder.Redirect.INHERIT).start()
        val out = process.inputStream.bufferedReader().readText()
        assertTrue("cargo tree did not finish", process.waitFor(5, TimeUnit.MINUTES))
        assertEquals("cargo tree failed", 0, process.exitValue())
        // "name vX.Y.Z (path)|licence", with " (*)" after a crate seen before.
        return out.lines()
            .filter { it.contains('|') }
            .map { line ->
                val (pkg, licence) = line.split('|', limit = 2)
                Notice(pkg.substringBefore(' '), licence.removeSuffix(" (*)").trim())
            }
            .filterNot { it.name.startsWith("hatchzip-") }
            .toSet()
    }

    @Test
    fun rustCratesMatchCargo() {
        val expected = shippedCrates()
        val listed = RUST_CRATES.toSet()
        val paste = expected.sortedBy { it.name }.joinToString("\n") { "    Notice(\"${it.name}\", \"${it.license}\")," }
        assertEquals(
            "RUST_CRATES in ui/Licenses.kt is out of date. Missing: ${expected - listed}. Not shipped: ${listed - expected}.\n" +
                "Replace the list with:\n$paste\n",
            expected,
            listed,
        )
        assertTrue("A crate has no licence in its manifest", expected.none { it.license.isBlank() })
        assertEquals("RUST_CRATES lists a crate twice", RUST_CRATES.size, listed.size)
    }

    @Test
    fun licenceTextsCoverEveryCrate() {
        val header = Regex("""^== (\S+) \S+ \((.+)\)$""", RegexOption.MULTILINE)
        val inFile = header.findAll(File("src/main/assets/licenses.txt").readText())
            .map { Notice(it.groupValues[1], it.groupValues[2]) }
            .toSet()
        assertEquals("assets/licenses.txt is out of date: run python3 ci/licenses.py", RUST_CRATES.toSet(), inFile)
    }

    @Test
    fun everyDeclaredLibraryIsListed() {
        val declared = Regex("""implementation\(\s*(?:platform\()?"([^":]+):""")
            .findAll(File("build.gradle.kts").readText())
            .map { it.groupValues[1] }
            .toSet()
        assertTrue("No implementation() lines found in build.gradle.kts", declared.isNotEmpty())
        val listed = JAVA_LIBRARIES.map { it.name }.toSet()
        assertEquals("Groups missing from JAVA_LIBRARIES", emptySet<String>(), declared - listed)
    }
}
