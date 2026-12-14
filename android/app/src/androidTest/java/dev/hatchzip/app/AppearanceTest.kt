package dev.hatchzip.app

import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertIsSelected
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.test.ext.junit.runners.AndroidJUnit4
import dev.hatchzip.app.ui.Appearance
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Appearance from About, in either build: the free build picks a theme
 * straight away; the Play build without Pro shows the choices locked and
 * leads to the Pro screen. The emulator has no Play Store to buy from.
 */
@RunWith(AndroidJUnit4::class)
class AppearanceTest {
    @get:Rule
    val compose = createAndroidComposeRule<MainActivity>()

    private val app get() = compose.activity.application as HatchZipApp

    private fun text(id: Int) = compose.activity.getString(id)

    @After
    fun reset() = app.appearance.set(Appearance.Default)

    @Test
    fun themeOrPro() {
        compose.onNodeWithContentDescription(text(R.string.home_about)).performClick()
        compose.onNodeWithText(text(R.string.appearance_title)).performClick()
        val pro = app.pro.state.value
        if (pro.owned) {
            compose.onNodeWithText(text(R.string.appearance_dark)).performClick().assertIsSelected()
            compose.onNodeWithText(text(R.string.accent_violet)).performScrollTo().performClick().assertIsSelected()
            assertEquals(Appearance(dev.hatchzip.app.ui.ThemeMode.Dark, dev.hatchzip.app.ui.Accent.Violet), app.appearance.state.value)
        } else {
            assertTrue("only the Play build sells Pro", pro.sells)
            compose.onNodeWithText(text(R.string.appearance_locked)).assertIsDisplayed()
            compose.onNodeWithText(text(R.string.appearance_dark)).assertIsNotEnabled()
            compose.onNodeWithText(text(R.string.appearance_see_pro)).performClick()
            compose.onNodeWithText(text(R.string.pro_restore)).assertIsDisplayed()
            compose.onNodeWithText(text(R.string.pro_feature_themes)).assertIsDisplayed()
        }
    }
}
