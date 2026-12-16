package dev.hatchzip.app

import dev.hatchzip.app.ui.JAVA_LIBRARIES
import dev.hatchzip.app.ui.Notice
import dev.hatchzip.app.ui.RUST_CRATES
import java.io.File
import java.util.concurrent.TimeUnit
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** The About screen's licence list matches what the APK ships. */
class LicensesTest {
    private val repo = File("../..").canonicalFile

    /**
     * The crates libhatchzip_android.so links: normal dependencies of
     * hatchzip-android on Android, without proc macros or the workspace's own.
     */
    private fun shippedCrates(): Set<Notice> {
        val process = ProcessBuilder(
            "cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", "aarch64-linux-android",
            // The app's build turns RAR on (build.gradle.kts).
            "--features", "hatchzip-android/rar",
        ).directory(repo).redirectError(ProcessBuilder.Redirect.INHERIT).start()
        val json = process.inputStream.bufferedReader().readText()
        assertTrue("cargo metadata did not finish", process.waitFor(5, TimeUnit.MINUTES))
        assertEquals("cargo metadata failed", 0, process.exitValue())
        val metadata = JSONObject(json)

        val packages = metadata.getJSONArray("packages").let { a -> (0 until a.length()).map { a.getJSONObject(it) } }
            .associateBy { it.getString("id") }
        val nodes = metadata.getJSONObject("resolve").getJSONArray("nodes")
            .let { a -> (0 until a.length()).map { a.getJSONObject(it) } }
            .associateBy { it.getString("id") }
        fun isProcMacro(p: JSONObject): Boolean {
            val targets = p.getJSONArray("targets")
            return (0 until targets.length()).any { t ->
                val kinds = targets.getJSONObject(t).getJSONArray("kind")
                (0 until kinds.length()).any { kinds.getString(it) == "proc-macro" }
            }
        }

        val root = packages.values.single { it.getString("name") == "hatchzip-android" }.getString("id")
        val seen = mutableSetOf<String>()
        val todo = ArrayDeque(listOf(root))
        while (todo.isNotEmpty()) {
            val id = todo.removeLast()
            if (!seen.add(id)) continue
            val deps = nodes.getValue(id).getJSONArray("deps")
            for (i in 0 until deps.length()) {
                val dep = deps.getJSONObject(i)
                val kinds = dep.getJSONArray("dep_kinds")
                val normal = (0 until kinds.length()).any { kinds.getJSONObject(it).isNull("kind") }
                val pkg = dep.getString("pkg")
                if (normal && !isProcMacro(packages.getValue(pkg))) todo.addLast(pkg)
            }
        }
        return seen.map { packages.getValue(it) }
            .filterNot { it.getString("name").startsWith("hatchzip-") }
            .map { Notice(it.getString("name"), it.optString("license", "")) }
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
