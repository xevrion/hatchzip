package dev.hatchzip.app

import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.test.ext.junit.runners.AndroidJUnit4
import dev.hatchzip.app.ui.HATCH_AUTHOR
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** About opens from the Start screen and shows what it promises, down to the licence list. */
@RunWith(AndroidJUnit4::class)
class AboutTest {
    @get:Rule
    val compose = createAndroidComposeRule<MainActivity>()

    private fun text(id: Int, vararg args: Any) = compose.activity.getString(id, *args)

    @Test
    fun opensFromStart() {
        compose.onNodeWithContentDescription(text(R.string.home_about)).performClick()

        val activity = compose.activity
        val version = activity.packageManager.getPackageInfo(activity.packageName, 0).versionName ?: ""
        compose.onNodeWithText(text(R.string.about_version, version)).assertIsDisplayed()
        compose.onNodeWithText(text(R.string.about_permissions)).assertIsDisplayed()
        compose.onNodeWithText(text(R.string.about_license)).performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("github.com/xevrion/hatchzip").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText(text(R.string.about_credits, HATCH_AUTHOR)).performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("zstd").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("androidx.compose.ui").performScrollTo().assertIsDisplayed()

        // Play asks for the privacy policy inside the app.
        compose.onNodeWithText(text(R.string.about_privacy)).performScrollTo().assertIsDisplayed()
        assertEquals("https://hatchzip.dev/privacy.html", dev.hatchzip.app.ui.PRIVACY_URL)
        compose.onNodeWithText(text(R.string.about_license_texts)).performScrollTo().performClick()
        // The texts load off the main thread; a spinner shows until then.
        compose.waitUntil(timeoutMillis = 10_000) {
            compose.onAllNodesWithText("== adler2", substring = true).fetchSemanticsNodes().isNotEmpty()
        }
        compose.onNodeWithText("== adler2", substring = true).assertIsDisplayed()
        compose.activity.runOnUiThread { compose.activity.onBackPressedDispatcher.onBackPressed() }

        compose.onNodeWithContentDescription(text(R.string.action_back)).performClick()
        compose.onNodeWithText(text(R.string.home_pick)).assertIsDisplayed()
    }
}
