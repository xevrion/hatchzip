package dev.hatchzip.app

import app.cash.paparazzi.DeviceConfig
import app.cash.paparazzi.Paparazzi
import androidx.compose.runtime.Composable
import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.ErrorKind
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
import org.junit.Rule
import org.junit.Test

/**
 * The milestone 1 screens rendered headless by Paparazzi, from fixed states.
 * `gradle recordPaparazziDebug` writes the images to src/test/snapshots;
 * `verifyPaparazziDebug` compares against them.
 */
class ScreenshotTest {
    @get:Rule
    val paparazzi = Paparazzi(deviceConfig = DeviceConfig.PIXEL_5, theme = "android:Theme.Material.Light.NoActionBar")

    private fun shot(content: @Composable () -> Unit) = paparazzi.snapshot {
        HatchZipTheme(dynamic = false) { content() }
    }

    private val photos = OpenedArchive(ArchiveHandle(1), "holiday-photos.zip", 4_200 * MB)
    private val output = "/storage/emulated/0/Download/HatchZip/holiday-photos"

    @Test
    fun home() = shot {
        HomeScreen(
            state = HomeState(
                loading = false,
                runs = listOf(
                    UnfinishedRun(RunId("1"), "game-assets.7z", "content://x/1", "$PARENT/game-assets", 1_300 * MB, 3_100 * MB),
                ),
            ),
            onPick = {}, onContinue = {}, onRestore = {}, onAbout = {}, onMessageShown = {},
        )
    }

    @Test
    fun checkFits() = shot {
        CheckScreen(
            state = CheckState.Ready(photos, SpacePlan(output, neededBytes = 590 * MB, freeBytes = 12_800 * MB)),
            onExtract = {}, onBack = {},
        )
    }

    @Test
    fun checkDoesNotFit() = shot {
        CheckScreen(
            state = CheckState.Ready(photos, SpacePlan(output, neededBytes = 2_900 * MB, freeBytes = 1_100 * MB, solidBlockBound = true)),
            onExtract = {}, onBack = {},
        )
    }

    @Test
    fun progressRunning() = shot {
        ProgressScreen(
            state = ProgressState("holiday-photos.zip", output, Progress(RunState.Running, 1_890 * MB, 4_200 * MB, 812, 1_804, 1_850 * MB)),
            onPause = {}, onDone = {},
        )
    }

    @Test
    fun progressFinished() = shot {
        ProgressScreen(
            state = ProgressState("holiday-photos.zip", output, Progress(RunState.Finished, 4_200 * MB, 4_200 * MB, 1_804, 1_804, 4_200 * MB)),
            onPause = {}, onDone = {},
        )
    }

    @Test
    fun progressFailed() = shot {
        ProgressScreen(
            state = ProgressState(
                "holiday-photos.zip",
                output,
                Progress(
                    RunState.Failed, 2_100 * MB, 4_200 * MB, 900, 1_804, 2_050 * MB,
                    EngineError(ErrorKind.Io, "Could not write to the output folder"),
                ),
            ),
            onPause = {}, onDone = {},
        )
    }
}
