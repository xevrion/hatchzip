package dev.hatchzip.app

import dev.hatchzip.app.ui.Accent
import dev.hatchzip.app.ui.Appearance
import dev.hatchzip.app.ui.ThemeMode
import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** The GitHub and F-Droid build: everything Pro unlocks is on, and nothing is sold. */
class FreeProStoreTest {
    @Test
    fun everythingIsUnlocked() {
        val state = FreeProStore.state.value
        assertTrue(state.owned)
        assertFalse(state.sells)
        ProFeature.entries.forEach { assertTrue("$it is locked in the free build", Pro.allows(it, state.owned)) }
    }

    @Test
    fun themesApply() {
        val chosen = Appearance(ThemeMode.Dark, Accent.Violet)
        assertEquals(chosen, chosen.shown(FreeProStore.state.value.owned))
    }

    /** No billing library in the free build: its sources and dependencies never name it. */
    @Test
    fun noBillingLibrary() {
        val gradle = File("build.gradle.kts").readText()
        val billingLines = gradle.lines().filter { "billingclient" in it && !it.trim().startsWith("//") }
        assertTrue("billing must be playImplementation only: $billingLines", billingLines.all { it.trim().startsWith("\"playImplementation\"(") })
        val mentions = File("src/main").walkTopDown().plus(File("src/free").walkTopDown())
            .filter { it.isFile && (it.extension == "kt" || it.extension == "xml") }
            .filter { "com.android.billingclient" in it.readText() }
            .toList()
        assertEquals("main and free must not use the billing library", emptyList<File>(), mentions)
    }
}
