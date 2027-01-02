package dev.hatchzip.app

import androidx.activity.compose.setContent
import androidx.compose.runtime.Composable
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.isHeading
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.OpenedArchive
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.SpacePlan
import dev.hatchzip.app.engine.UnfinishedRun
import dev.hatchzip.app.ui.CheckScreen
import dev.hatchzip.app.ui.CheckState
import dev.hatchzip.app.ui.HatchZipTheme
import dev.hatchzip.app.ui.HomeScreen
import dev.hatchzip.app.ui.HomeState
import dev.hatchzip.app.ui.ProgressScreen
import dev.hatchzip.app.ui.ProgressState
import dev.hatchzip.app.ui.formatBytes
import java.util.Locale
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** What TalkBack is given on the screens: headings, one stop per fact, announced changes, named buttons. */
@RunWith(AndroidJUnit4::class)
class TalkBackTest {
    @get:Rule
    val compose = createAndroidComposeRule<MainActivity>()

    private fun text(id: Int, vararg args: Any) = compose.activity.getString(id, *args)

    private fun show(content: @Composable () -> Unit) {
        compose.runOnUiThread { compose.activity.setContent { HatchZipTheme(dynamic = false) { content() } } }
        compose.waitForIdle()
    }

    /** The locale the screens format numbers in ([dev.hatchzip.app.ui.appLocale]). */
    private fun locale() = Locale.forLanguageTag(text(R.string.locale_tag))

    private val announced = SemanticsMatcher.expectValue(SemanticsProperties.LiveRegion, LiveRegionMode.Polite)
    private val clickable = SemanticsMatcher.keyIsDefined(SemanticsActions.OnClick)

    @Test
    fun removeOriginalsHasOneNamedSwitch() {
        show { dev.hatchzip.app.ui.PackOption(R.string.pack_remove, false) {} }
        val switch = SemanticsMatcher.expectValue(SemanticsProperties.Role, androidx.compose.ui.semantics.Role.Switch)
        compose.onAllNodes(hasText(text(R.string.pack_remove)) and switch and clickable).assertCountEquals(1)
    }

    @Test
    fun homeNamesEachRunsButtonsByTheRun() {
        val runs = listOf("game.zip", "photos.7z").mapIndexed { i, name ->
            UnfinishedRun(RunId("$i"), name, "content://x/$i", "/out/$name", 1_000_000, 3_000_000)
        }
        show {
            HomeScreen(
                state = HomeState(loading = false, runs = runs),
                onPick = {}, onContinue = {}, onRestore = {}, onAbout = {}, onMessageShown = {},
            )
        }
        compose.onAllNodes(hasText(text(R.string.app_name)) and isHeading()).assertCountEquals(1)
        compose.onAllNodes(hasText(text(R.string.home_unfinished)) and isHeading()).assertCountEquals(1)
        for (name in listOf("game.zip", "photos.7z")) {
            compose.onAllNodes(hasText(name) and isHeading()).assertCountEquals(1)
            compose.onAllNodes(hasContentDescription(text(R.string.run_continue, name)) and clickable).assertCountEquals(1)
            compose.onAllNodes(hasContentDescription(text(R.string.run_restore, name)) and clickable).assertCountEquals(1)
        }
    }

    @Test
    fun checkGroupsEachFactAndAnnouncesTheVerdict() {
        val archive = OpenedArchive(ArchiveHandle(1), "photos.zip", 4_200_000_000)
        val plan = SpacePlan("/out/photos", neededBytes = 590_000_000, freeBytes = 12_800_000_000)
        show { CheckScreen(state = CheckState.Ready(archive, plan), onExtract = {}, onBack = {}) }
        val locale = locale()
        compose.onAllNodes(hasText(text(R.string.check_title)) and isHeading()).assertCountEquals(1)
        compose.onAllNodes(hasText("photos.zip") and isHeading()).assertCountEquals(1)
        // Label and value are one node, so TalkBack reads them together.
        compose.onAllNodes(hasText(text(R.string.check_free)) and hasText(formatBytes(plan.freeBytes, locale))).assertCountEquals(1)
        compose.onAllNodes(hasText(text(R.string.check_output)) and hasText(plan.outputDir)).assertCountEquals(1)
        compose.onAllNodes(hasText(text(R.string.check_fits)) and announced).assertCountEquals(1)
    }

    @Test
    fun progressAnnouncesTheByteLine() {
        val progress = Progress(RunState.Running, 1_890_000_000, 4_200_000_000, 812, 1_804, 1_850_000_000)
        show { ProgressScreen(state = ProgressState("photos.zip", "/out/photos", progress), onPause = {}, onDone = {}) }
        compose.onAllNodes(hasText(text(R.string.progress_title)) and isHeading()).assertCountEquals(1)
        compose.onAllNodes(hasText("photos.zip") and isHeading()).assertCountEquals(1)
        compose.onAllNodes(hasText(formatBytes(progress.bytesDone, locale()), substring = true) and announced)
            .assertCountEquals(1)
    }
}
