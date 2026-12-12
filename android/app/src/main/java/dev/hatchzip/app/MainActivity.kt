package dev.hatchzip.app

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.annotation.StringRes
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.createSavedStateHandle
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.hatchzip.app.ui.AboutScreen
import dev.hatchzip.app.ui.CheckScreen
import dev.hatchzip.app.ui.CheckViewModel
import dev.hatchzip.app.ui.HatchZipTheme
import dev.hatchzip.app.ui.HomeScreen
import dev.hatchzip.app.ui.HomeViewModel
import dev.hatchzip.app.ui.Message
import dev.hatchzip.app.ui.openFailed
import dev.hatchzip.app.ui.LicenseTextsScreen
import dev.hatchzip.app.ui.ProgressScreen
import dev.hatchzip.app.ui.ProgressViewModel
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.Dispatchers

/** A document another app handed over and the type it said it was, or why it can't be taken. */
private data class Shared(val uri: String?, val type: String?, @StringRes val refusal: Int? = null)

class MainActivity : ComponentActivity() {
    private val shared = mutableStateOf<Shared?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        applyDebugIntent(intent)
        // Recreated (a rotation): the view model already took it.
        if (savedInstanceState == null) shared.value = sharedArchive(intent)
        enableEdgeToEdge()
        val app = application as HatchZipApp
        setContent {
            HatchZipTheme {
                App(app, packageManager.getPackageInfo(packageName, 0).versionName ?: "", shared.value) { shared.value = null }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        sharedArchive(intent)?.let { shared.value = it }
    }
}

/** The archive an "Open with" or share intent hands over, if it is one. */
private fun sharedArchive(intent: Intent?): Shared? {
    intent ?: return null
    val stream = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
    } else {
        @Suppress("DEPRECATION")
        intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)
    }
    val uri = Incoming.uri(intent.action, intent.dataString, stream?.toString())
        ?: return Incoming.refusal(intent.action, intent.dataString, stream?.toString())?.let { Shared(null, null, it) }
    return Shared(uri, intent.type)
}

/**
 * Launches a system picker, or tells [failed] when no app on the phone
 * handles it: launch throws then, and the result callback never comes.
 */
private inline fun launchOr(failed: (Message) -> Unit, launch: () -> Unit) {
    try {
        launch()
    } catch (e: ActivityNotFoundException) {
        failed(openFailed(e))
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

/**
 * Home's saved state, held by the activity: Home's own [Entry] is no
 * SavedStateRegistryOwner, so its view model can't make a handle itself.
 */
private class HomeSaved(val handle: SavedStateHandle) : ViewModel()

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
private fun App(app: HatchZipApp, version: String, shared: Shared?, onSharedTaken: () -> Unit) {
    // Built here, not by the default factory: that one uses reflection, which
    // cannot reach a private class and crashed the app on launch.
    val nav: Navigation = viewModel { Navigation() }
    val homeSaved: HomeSaved = viewModel { HomeSaved(createSavedStateHandle()) }
    val home = nav.stack.first()
    val homeVm: HomeViewModel = viewModel(home) {
        HomeViewModel(
            app.engine,
            app.grants,
            app.documents,
            app.orphanGrants,
            Dispatchers.IO,
            treeRootsRefused = Build.VERSION.SDK_INT >= Build.VERSION_CODES.R,
            saved = homeSaved.handle,
        ) { app.runs.running }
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
        ViewModelProvider(entry, factory { CheckViewModel(app.engine, app.grants, Dispatchers.IO, picked, app.outputs, app.documents) })[CheckViewModel::class.java]
    }

    // One extraction at a time: what would lead to a new run shows the one
    // going instead. Its Progress screen goes on Home, so a Check screen
    // under it is popped and lets go of its archive.
    val showGoing = { run: StartedRun ->
        val shown = nav.stack.last().screen
        if (shown !is Screen.Progress || shown.run.run != run.run) {
            nav.home()
            nav.push(Screen.Progress(run))
        }
    }

    LaunchedEffect(shared) {
        shared ?: return@LaunchedEffect
        if (shared.uri != null) {
            app.runs.startIfIdle(showGoing) { homeVm.openShared(shared.uri, shared.type) }
        } else {
            shared.refusal?.let { homeVm.showMessage(Message.Text(it)) }
        }
        onSharedTaken()
    }

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) homeVm.open(uri.toString(), takeGrant = true, continuing = false)
    }

    // A split set's volumes are opened through one grant on their folder.
    val folderPicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        homeVm.folderChosen(uri?.toString())
    }

    BackHandler(enabled = nav.stack.size > 1) { nav.pop() }

    when (val screen = top.screen) {
        Screen.Home -> {
            // Again when the service's run stops, so Home offers it at once.
            val active by app.runs.state.collectAsStateWithLifecycle()
            LaunchedEffect(top, active?.running) { homeVm.refresh() }
            HomeScreen(
                state = homeState,
                onPick = {
                    app.runs.startIfIdle(showGoing) {
                        launchOr({ homeVm.showMessage(it) }) { picker.launch(Incoming.PICK_TYPES) }
                    }
                },
                onContinue = { run -> app.runs.startIfIdle(showGoing) { homeVm.continueRun(run) } },
                onRestore = homeVm::restore,
                onForget = homeVm::forget,
                onKeepRun = homeVm::keepRun,
                onChooseFolder = {
                    launchOr({
                        homeVm.folderChosen(null)
                        homeVm.showMessage(it)
                    }) { folderPicker.launch(homeState.askFolder?.uri?.let(Uri::parse)) }
                },
                onSkipFolder = { homeVm.folderChosen(null) },
                onAbout = { nav.push(Screen.About) },
                onMessageShown = homeVm::messageShown,
            )
        }
        Screen.About -> AboutScreen(version, onLicenseTexts = { nav.push(Screen.LicenseTexts) }, onBack = nav::pop)
        Screen.LicenseTexts -> LicenseTextsScreen()
        is Screen.Check -> {
            val vm: CheckViewModel = viewModel(top) {
                CheckViewModel(app.engine, app.grants, Dispatchers.IO, screen.picked, app.outputs, app.documents)
            }
            val state by vm.state.collectAsStateWithLifecycle()
            // Another output folder than Download/HatchZip, through a grant of its own.
            val outputPicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
                vm.folderChosen(uri?.toString())
            }
            CheckScreen(
                state = state,
                onPassword = vm::submitPassword,
                onChooseFolder = {
                    if (vm.choosingFolder()) {
                        // Without this Check would stay "choosing" for good.
                        launchOr({
                            vm.folderChosen(null)
                            homeVm.showMessage(it)
                        }) { outputPicker.launch(null) }
                    }
                },
                onDefaultFolder = vm::useDefaultFolder,
                onExtract = extract@{
                    // The routes to this screen are guarded already; checked
                    // again where a run actually starts.
                    if (!app.runs.startIfIdle(showGoing) {}) return@extract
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
