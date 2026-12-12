package dev.hatchzip.app

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.hatchzip.app.ui.AboutScreen
import dev.hatchzip.app.ui.CheckScreen
import dev.hatchzip.app.ui.CheckViewModel
import dev.hatchzip.app.ui.HatchZipTheme
import dev.hatchzip.app.ui.HomeScreen
import dev.hatchzip.app.ui.HomeViewModel
import dev.hatchzip.app.ui.LicenseTextsScreen
import dev.hatchzip.app.ui.ProgressScreen
import dev.hatchzip.app.ui.ProgressViewModel
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.Dispatchers

/** The archive types the picker offers; many providers report archives as octet-stream. */
private val ARCHIVE_TYPES = arrayOf(
    "application/zip",
    "application/x-7z-compressed",
    "application/x-tar",
    "application/octet-stream",
)

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        applyDebugIntent(intent)
        enableEdgeToEdge()
        val app = application as HatchZipApp
        setContent {
            HatchZipTheme { App(app, packageManager.getPackageInfo(packageName, 0).versionName ?: "") }
        }
    }
}

/** A factory for one view model, built without reflection like [App]'s. */
private inline fun <reified T : ViewModel> factory(crossinline make: () -> T) = object : ViewModelProvider.Factory {
    @Suppress("UNCHECKED_CAST")
    override fun <V : ViewModel> create(modelClass: Class<V>): V = make() as V
}

private sealed interface Screen {
    data object Home : Screen

    data object About : Screen

    data object LicenseTexts : Screen

    data class Check(val picked: PickedArchive) : Screen

    data class Progress(val run: StartedRun) : Screen
}

/** One screen on the stack, owning its view models; they are cleared when it is popped. */
private class Entry(val screen: Screen) : ViewModelStoreOwner {
    override val viewModelStore = ViewModelStore()
}

/** The back stack. A view model itself, so it survives rotation. */
private class Navigation : ViewModel() {
    val stack = mutableStateListOf(Entry(Screen.Home))

    fun push(screen: Screen): Entry = Entry(screen).also { stack.add(it) }

    fun pop() {
        if (stack.size > 1) stack.removeAt(stack.lastIndex).viewModelStore.clear()
    }

    fun replaceTop(screen: Screen) {
        val old = stack.removeAt(stack.lastIndex)
        stack.add(Entry(screen))
        old.viewModelStore.clear()
    }

    fun home() {
        while (stack.size > 1) pop()
    }

    override fun onCleared() {
        stack.forEach { it.viewModelStore.clear() }
    }
}

@Composable
private fun App(app: HatchZipApp, version: String) {
    // Built here, not by the default factory: that one uses reflection, which
    // cannot reach a private class and crashed the app on launch.
    val nav: Navigation = viewModel { Navigation() }
    val home = nav.stack.first()
    val homeVm: HomeViewModel = viewModel(home) {
        HomeViewModel(app.engine, app.grants, app.documents, app.orphanGrants, Dispatchers.IO) { app.runs.running }
    }
    val top = nav.stack.last()

    // Back in the app while the service is extracting: show that run, not Start.
    LaunchedEffect(Unit) {
        // Not one already pausing (Pause or onTimeout): it is about to stop.
        val going = app.runs.state.value?.takeIf { it.running && !it.pausing }?.run
        if (going != null && nav.stack.size == 1) nav.push(Screen.Progress(going))
    }

    // Without it the run still goes, only its notification is not shown.
    val notifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}

    // The Check screen's view model is made as its entry is pushed, so the
    // descriptor has an owner from that moment, composed or not.
    val homeState by homeVm.state.collectAsStateWithLifecycle()
    LaunchedEffect(homeState.opened) {
        if (homeState.opened == null) return@LaunchedEffect
        val picked = homeVm.takeOpened() ?: return@LaunchedEffect
        val entry = nav.push(Screen.Check(picked))
        ViewModelProvider(entry, factory { CheckViewModel(app.engine, app.grants, Dispatchers.IO, picked, app.outputs) })[CheckViewModel::class.java]
    }

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) homeVm.open(uri.toString(), takeGrant = true, continuing = false)
    }

    BackHandler(enabled = nav.stack.size > 1) { nav.pop() }

    when (val screen = top.screen) {
        Screen.Home -> {
            // Again when the service's run stops, so Home offers it at once.
            val active by app.runs.state.collectAsStateWithLifecycle()
            LaunchedEffect(top, active?.running) { homeVm.refresh() }
            HomeScreen(
                state = homeState,
                onPick = { picker.launch(ARCHIVE_TYPES) },
                onContinue = { homeVm.open(it.documentUri, takeGrant = false, continuing = true) },
                onRestore = homeVm::restore,
                onForget = homeVm::forget,
                onKeepRun = homeVm::keepRun,
                onAbout = { nav.push(Screen.About) },
                onMessageShown = homeVm::messageShown,
            )
        }
        Screen.About -> AboutScreen(version, onLicenseTexts = { nav.push(Screen.LicenseTexts) }, onBack = nav::pop)
        Screen.LicenseTexts -> LicenseTextsScreen()
        is Screen.Check -> {
            val vm: CheckViewModel = viewModel(top) {
                CheckViewModel(app.engine, app.grants, Dispatchers.IO, screen.picked, app.outputs)
            }
            val state by vm.state.collectAsStateWithLifecycle()
            CheckScreen(
                state = state,
                onPassword = vm::submitPassword,
                onExtract = {
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                        app.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
                    ) {
                        notifications.launch(Manifest.permission.POST_NOTIFICATIONS)
                    }
                    vm.extract { started ->
                        app.runStarted(started)
                        nav.replaceTop(Screen.Progress(started))
                    }
                },
                onBack = nav::pop,
            )
        }
        is Screen.Progress -> {
            val vm: ProgressViewModel = viewModel(top) {
                ProgressViewModel(app.runs, screen.run)
            }
            val state by vm.state.collectAsStateWithLifecycle()
            ProgressScreen(state = state, onPause = vm::pause, onDone = nav::home)
        }
    }
}
