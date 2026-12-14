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

    /** Nothing that isn't built yet is listed on the Pro screen. */
    @Test
    fun unbuiltFeaturesAreNotSold() {
        assertFalse(ProFeature.Batch in Pro.unlocks)
        assertFalse(ProFeature.Pack in Pro.unlocks)
    }

    @Test
    fun aThemeWithoutProShowsTheDefault() {
        val chosen = Appearance(ThemeMode.Light, Accent.Slate)
        assertEquals(Appearance.Default, chosen.shown(proOwned = false))
        assertEquals(chosen, chosen.shown(proOwned = true))
    }
}
