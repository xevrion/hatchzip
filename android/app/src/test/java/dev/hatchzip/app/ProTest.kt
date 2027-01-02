package dev.hatchzip.app

import dev.hatchzip.app.ui.Accent
import dev.hatchzip.app.ui.Appearance
import dev.hatchzip.app.ui.ThemeMode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ProTest {
    @Test
    fun themesNeedPro() {
        assertFalse(Pro.allows(ProFeature.Themes, owned = false))
        assertTrue(Pro.allows(ProFeature.Themes, owned = true))
    }

    /** Free by default; putting them behind Pro is a line in Pro.unlocks (an open question). */
    @Test
    fun openWithAndShareStayFree() {
        assertTrue(Pro.allows(ProFeature.OpenWith, owned = false))
        assertTrue(Pro.allows(ProFeature.Share, owned = false))
    }

    @Test
    fun startingAPackRequiresPro() {
        assertFalse(Pro.allows(ProFeature.Pack, owned = false))
        assertTrue(Pro.allows(ProFeature.Pack, owned = true))
    }

    /** Starting a queue of several archives is Pro; one archive at a time is not gated at all. */
    @Test
    fun aQueueNeedsPro() {
        assertFalse(Pro.allows(ProFeature.Batch, owned = false))
        assertTrue(Pro.allows(ProFeature.Batch, owned = true))
    }

    @Test
    fun aThemeWithoutProShowsTheDefault() {
        val chosen = Appearance(ThemeMode.Light, Accent.Slate)
        assertEquals(Appearance.Default, chosen.shown(proOwned = false))
        assertEquals(chosen, chosen.shown(proOwned = true))
    }
}
