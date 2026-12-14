package dev.hatchzip.app

import app.cash.paparazzi.DeviceConfig
import app.cash.paparazzi.Paparazzi
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalInspectionMode
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.LayoutDirection
import com.android.resources.NightMode
import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.OpenedArchive
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.engine.SpacePlan
import dev.hatchzip.app.engine.UnfinishedRun
import dev.hatchzip.app.ui.AboutScreen
import dev.hatchzip.app.ui.Accent
import dev.hatchzip.app.ui.Appearance
import dev.hatchzip.app.ui.AppearanceScreen
import dev.hatchzip.app.ui.ProScreen
import dev.hatchzip.app.ui.ThemeMode
import dev.hatchzip.app.ui.CheckScreen
import dev.hatchzip.app.ui.CheckState
import dev.hatchzip.app.ui.HatchZipTheme
import dev.hatchzip.app.ui.HomeScreen
import dev.hatchzip.app.ui.HomeState
import dev.hatchzip.app.ui.ProgressScreen
import dev.hatchzip.app.ui.ProgressState
import dev.hatchzip.app.ui.QueueScreen
import dev.hatchzip.app.ui.QueueScreenState
import org.junit.Rule
import org.junit.Test

/** The screens' fixed states, shared by the light and dark screenshot tests. */
internal object Shots {
    val photos = OpenedArchive(ArchiveHandle(1), "holiday-photos.zip", 4_200 * MB)
    const val OUTPUT = "/storage/emulated/0/Download/HatchZip/holiday-photos"

    @Composable
    fun home(runs: Boolean) = HomeScreen(
        state = HomeState(
            loading = false,
            runs = if (!runs) emptyList() else listOf(
                UnfinishedRun(RunId("1"), "game-assets.7z", "content://x/1", "$PARENT/game-assets", 1_300 * MB, 3_100 * MB),
            ),
        ),
        onPick = {}, onContinue = {}, onRestore = {}, onAbout = {}, onMessageShown = {},
    )

    @Composable
    fun checkFits() = CheckScreen(
        state = CheckState.Ready(
            photos,
            SpacePlan(OUTPUT, neededBytes = 590 * MB, freeBytes = 6_800 * MB, normalNeedsBytes = 4_300 * MB),
            canChooseFolder = true,
        ),
        onExtract = {}, onBack = {},
    )

    @Composable
    fun checkDoesNotFit() = CheckScreen(
        state = CheckState.Ready(
            photos,
            SpacePlan(OUTPUT, neededBytes = 2_900 * MB, freeBytes = 1_100 * MB, solidBlockBound = true, normalNeedsBytes = 4_300 * MB),
        ),
        onExtract = {}, onBack = {},
    )

    @Composable
    fun checkRefused() = CheckScreen(
        state = CheckState.Failed(
            "links.zip",
            EngineError(ErrorKind.Refused, "Android's shared storage cannot hold symbolic links; this archive has 1. The archive was not modified"),
        ),
        onExtract = {}, onBack = {},
    )

    @Composable
    fun checkPassword() = CheckScreen(state = CheckState.NeedsPassword(photos, wrong = true), onExtract = {}, onBack = {})

    @Composable
    fun progress(state: RunState, done: Long, files: Long, freed: Long, error: EngineError? = null) = ProgressScreen(
        state = ProgressState(
            "holiday-photos.zip",
            OUTPUT,
            Progress(state, done, 4_200 * MB, files, 1_804, freed, error, archiveEmptied = state == RunState.Finished && freed > 0),
            archiveBytes = 4_200 * MB,
        ),
        onPause = {}, onDone = {},
    )

    @Composable
    fun about() = AboutScreen("0.2.0", onLicenseTexts = {}, onBack = {})

    /** The Play build's About, with the Pro row. */
    @Composable
    fun aboutPlay() = AboutScreen("0.2.0", onLicenseTexts = {}, onBack = {}, pro = ProState(owned = false, sells = true, price = "₹149.00"))

    @Composable
    fun pro(state: ProState) = ProScreen(state, onBuy = {}, onRestore = {}, onBack = {})

    val proForSale = ProState(owned = false, sells = true, price = "₹149.00")

    private fun item(name: String, state: ItemState = ItemState.Waiting, run: String? = null, skip: Skip? = null) =
        QueueItem("content://x/$name", name, persisted = true, state = state, run = run, skip = skip)

    private val waiting = listOf("rom-pack-03.7z", "rom-pack-04.7z", "scans-2019.zip").map { item(it) }

    /** Picked, not started: the list and Extract. */
    val queueReady = QueueScreenState(Queue(listOf(item("rom-pack-01.7z"), item("rom-pack-02.7z")) + waiting))

    /** The third of six going, one extracted and one skipped before it. */
    val queueGoing = QueueScreenState(
        Queue(
            listOf(
                item("rom-pack-01.7z", ItemState.Extracted, run = "1"),
                item("family-videos.zip", ItemState.Skipped, skip = Skip(SkipReason.NoSpace, bytes = 1_200 * MB)),
                item("rom-pack-02.7z", ItemState.Going, run = "3"),
            ) + waiting,
            started = true,
        ),
        progress = Progress(RunState.Running, 1_700 * MB, 4_200 * MB, 320, 800, 1_650 * MB),
    )

    val queuePaused = queueGoing.copy(queue = queueGoing.queue.copy(paused = true), progress = null)

    val queueFinished = QueueScreenState(
        Queue(
            listOf(
                item("rom-pack-01.7z", ItemState.Extracted, run = "1"),
                item("family-videos.zip", ItemState.Skipped, skip = Skip(SkipReason.NoSpace, bytes = 1_200 * MB)),
                item("rom-pack-02.7z", ItemState.Extracted, run = "3"),
                item("links.zip", ItemState.Skipped, skip = Skip(SkipReason.Refused, EngineError(ErrorKind.Refused, "Android's shared storage cannot hold symbolic links; this archive has 1. The archive was not modified"))),
                item("secret.7z", ItemState.Skipped, skip = Skip(SkipReason.PasswordNeeded)),
                item("scans-2019.zip", ItemState.Extracted, run = "6"),
            ),
            started = true,
        ),
    )

    @Composable
    fun queue(state: QueueScreenState) = QueueScreen(state, onStart = {}, onPause = {}, onStop = {}, onDone = {}, onBack = {})

    /** Start with a paused queue above an unfinished run. */
    @Composable
    fun homeQueue() = HomeScreen(
        state = HomeState(loading = false),
        onPick = {}, onContinue = {}, onRestore = {}, onAbout = {}, onMessageShown = {},
        queue = queuePaused.queue,
    )

    @Composable
    fun appearance(locked: Boolean, appearance: Appearance = Appearance(ThemeMode.Dark, Accent.Violet)) =
        AppearanceScreen(appearance, locked = locked, wallpaper = true, onChange = {}, onPro = {}, onBack = {})
}

/**
 * The screens rendered headless by Paparazzi, from fixed states, with
 * HatchZip's own colours. `gradle recordPaparazziPlayDebug` writes the images
 * to src/test/snapshots; `verifyPaparazziPlayDebug` and
 * `verifyPaparazziFreeDebug` compare both builds against them.
 */
class ScreenshotTest {
    @get:Rule
    val paparazzi = Paparazzi(deviceConfig = DeviceConfig.PIXEL_5, theme = "android:Theme.Material.Light.NoActionBar")

    // Inspection mode makes every animation show its resting frame, not its first.
    private fun shot(content: @Composable () -> Unit) = paparazzi.snapshot {
        CompositionLocalProvider(LocalInspectionMode provides true) {
            HatchZipTheme(dynamic = false) { content() }
        }
    }

    @Test
    fun home() = shot { Shots.home(runs = true) }

    @Test
    fun homeEmpty() = shot { Shots.home(runs = false) }

    @Test
    fun checkFits() = shot { Shots.checkFits() }

    @Test
    fun checkDoesNotFit() = shot { Shots.checkDoesNotFit() }

    @Test
    fun checkRefused() = shot { Shots.checkRefused() }

    @Test
    fun checkPassword() = shot { Shots.checkPassword() }

    @Test
    fun progressRunning() = shot { Shots.progress(RunState.Running, 1_890 * MB, 812, 1_850 * MB) }

    @Test
    fun progressPaused() = shot { Shots.progress(RunState.Paused, 2_300 * MB, 990, 2_250 * MB) }

    @Test
    fun progressFinished() = shot { Shots.progress(RunState.Finished, 4_200 * MB, 1_804, 4_200 * MB) }

    @Test
    fun progressFailed() = shot {
        Shots.progress(RunState.Failed, 2_100 * MB, 900, 2_050 * MB, EngineError(ErrorKind.Io, "Could not write to the output folder"))
    }

    @Test
    fun queueReady() = shot { Shots.queue(Shots.queueReady) }

    @Test
    fun queueGoing() = shot { Shots.queue(Shots.queueGoing) }

    @Test
    fun queuePaused() = shot { Shots.queue(Shots.queuePaused) }

    @Test
    fun queueFinished() = shot { Shots.queue(Shots.queueFinished) }

    @Test
    fun homeQueue() = shot { Shots.homeQueue() }

    @Test
    fun about() = shot { Shots.about() }

    @Test
    fun aboutPlay() = shot { Shots.aboutPlay() }

    @Test
    fun proForSale() = shot { Shots.pro(Shots.proForSale) }

    @Test
    fun proOwned() = shot { Shots.pro(ProState(owned = true, sells = true, price = "₹149.00")) }

    @Test
    fun proPending() = shot { Shots.pro(Shots.proForSale.copy(pending = true)) }

    @Test
    fun proUnavailable() = shot { Shots.pro(ProState(owned = false, sells = true, problem = ProProblem.Unavailable)) }

    @Test
    fun proLargeText() = shot {
        CompositionLocalProvider(LocalDensity provides Density(LocalDensity.current.density, fontScale = 2f)) {
            Shots.pro(Shots.proForSale)
        }
    }

    @Test
    fun appearanceLocked() = shot { Shots.appearance(locked = true) }

    /** The chosen theme applied: dark with the violet accent, on a light phone. */
    @Test
    fun appearanceVioletDark() = paparazzi.snapshot {
        CompositionLocalProvider(LocalInspectionMode provides true) {
            HatchZipTheme(dynamic = false, appearance = Appearance(ThemeMode.Dark, Accent.Violet)) { Shots.appearance(locked = false) }
        }
    }

    @Test
    fun proSlate() = paparazzi.snapshot {
        CompositionLocalProvider(LocalInspectionMode provides true) {
            HatchZipTheme(dynamic = false, appearance = Appearance(ThemeMode.Light, Accent.Slate)) { Shots.pro(Shots.proForSale) }
        }
    }

    @Test
    fun checkLargeText() = shot {
        CompositionLocalProvider(LocalDensity provides Density(LocalDensity.current.density, fontScale = 2f)) {
            Shots.checkFits()
        }
    }

    @Test
    fun progressLargeText() = shot {
        CompositionLocalProvider(LocalDensity provides Density(LocalDensity.current.density, fontScale = 2f)) {
            Shots.progress(RunState.Running, 1_890 * MB, 812, 1_850 * MB)
        }
    }

    @Test
    fun progressKept() = shot { Shots.progress(RunState.Finished, 4_200 * MB, 1_804, 0) }

    /** Right to left: the layouts mirror, and the bars still fill from the start edge. */
    @Test
    fun checkFitsRtl() = shot {
        CompositionLocalProvider(LocalLayoutDirection provides LayoutDirection.Rtl) { Shots.checkFits() }
    }

    @Test
    fun progressRunningRtl() = shot {
        CompositionLocalProvider(LocalLayoutDirection provides LayoutDirection.Rtl) {
            Shots.progress(RunState.Running, 1_890 * MB, 812, 1_850 * MB)
        }
    }
}

/** The same screens in the dark theme. */
class DarkScreenshotTest {
    @get:Rule
    val paparazzi = Paparazzi(
        deviceConfig = DeviceConfig.PIXEL_5.copy(nightMode = NightMode.NIGHT),
        theme = "android:Theme.Material.NoActionBar",
    )

    // Inspection mode makes every animation show its resting frame, not its first.
    private fun shot(content: @Composable () -> Unit) = paparazzi.snapshot {
        CompositionLocalProvider(LocalInspectionMode provides true) {
            HatchZipTheme(dynamic = false) { content() }
        }
    }

    @Test
    fun homeEmpty() = shot { Shots.home(runs = false) }

    @Test
    fun checkFits() = shot { Shots.checkFits() }

    @Test
    fun progressRunning() = shot { Shots.progress(RunState.Running, 1_890 * MB, 812, 1_850 * MB) }

    @Test
    fun progressFinished() = shot { Shots.progress(RunState.Finished, 4_200 * MB, 1_804, 4_200 * MB) }

    @Test
    fun proForSale() = shot { Shots.pro(Shots.proForSale) }

    @Test
    fun queueGoing() = shot { Shots.queue(Shots.queueGoing) }
}
