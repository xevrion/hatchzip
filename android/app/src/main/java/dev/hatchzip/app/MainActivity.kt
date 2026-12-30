package dev.hatchzip.app

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.net.Uri
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.annotation.StringRes
import androidx.activity.compose.PredictiveBackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.SharedTransitionLayout
import androidx.compose.animation.core.CubicBezierEasing
import androidx.compose.animation.core.SeekableTransitionState
import androidx.compose.animation.core.rememberTransition
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.remember
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.unit.LayoutDirection
import dev.hatchzip.app.ui.LocalNavScope
import dev.hatchzip.app.ui.LocalSharedScope
import dev.hatchzip.app.ui.LocalStill
import java.util.concurrent.atomic.AtomicLong
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import androidx.compose.runtime.DisposableEffect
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
import androidx.activity.compose.LocalActivity
import dev.hatchzip.app.ui.AboutScreen
import dev.hatchzip.app.ui.AppearanceScreen
import dev.hatchzip.app.ui.ProScreen
import dev.hatchzip.app.ui.wallpaperColors
import dev.hatchzip.app.ui.CheckScreen
import dev.hatchzip.app.ui.CheckViewModel
import dev.hatchzip.app.ui.HatchZipTheme
import dev.hatchzip.app.ui.isDark
import dev.hatchzip.app.ui.HomeScreen
import dev.hatchzip.app.ui.HomeViewModel
import dev.hatchzip.app.ui.Message
import dev.hatchzip.app.ui.openFailed
import dev.hatchzip.app.ui.LicenseTextsScreen
import dev.hatchzip.app.ui.ProgressScreen
import dev.hatchzip.app.ui.QueueScreen
import dev.hatchzip.app.ui.QueueScreenState
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import kotlinx.coroutines.launch
import dev.hatchzip.app.ui.ProgressViewModel
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.Dispatchers

// The navigation bar scrims enableEdgeToEdge() uses by default.
private val LightScrim = Color.argb(0xe6, 0xFF, 0xFF, 0xFF)
private val DarkScrim = Color.argb(0x80, 0x1b, 0x1b, 0x1b)

/** The documents another app handed over and the type it said they were, or why they can't be taken. */
private data class Shared(val uris: List<String>, val type: String?, @StringRes val refusal: Int? = null)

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
            val pro by app.pro.state.collectAsStateWithLifecycle()
            val appearance by app.appearance.state.collectAsStateWithLifecycle()
            val shown = appearance.shown(pro.owned)
            // The bar icons follow the app's light or dark, which can differ from the system's.
            val dark = shown.isDark()
            DisposableEffect(dark) {
                enableEdgeToEdge(
                    statusBarStyle = SystemBarStyle.auto(Color.TRANSPARENT, Color.TRANSPARENT) { dark },
                    navigationBarStyle = SystemBarStyle.auto(LightScrim, DarkScrim) { dark },
                )
                onDispose {}
            }
            HatchZipTheme(appearance = shown) {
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
    if (intent.action == Incoming.SEND_MULTIPLE) {
        val streams = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)
        }.orEmpty().map { it.toString() }
        val uris = Incoming.uris(streams)
        if (uris.isEmpty()) return Incoming.refusal(streams)?.let { Shared(emptyList(), null, it) }
        return Shared(uris, intent.type)
    }
    val stream = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
    } else {
        @Suppress("DEPRECATION")
        intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)
    }
    val uri = Incoming.uri(intent.action, intent.dataString, stream?.toString())
        ?: return Incoming.refusal(intent.action, intent.dataString, stream?.toString())?.let { Shared(emptyList(), null, it) }
    return Shared(listOf(uri), intent.type)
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

    data object Appearance : Screen

    data object Pro : Screen

    data object Pack : Screen

    data object Queue : Screen

    data class Check(val picked: PickedArchive) : Screen

    data class Progress(val run: StartedRun) : Screen
}

/**
 * One screen on the stack, owning its view models; they are cleared once it
 * is popped and its exit animation has ended. [order] grows with each new
 * entry, so a transition knows whether it goes forward or back.
 */
private class Entry(val screen: Screen) : ViewModelStoreOwner {
    override val viewModelStore = ViewModelStore()
    val order = next.getAndIncrement()

    private companion object {
        val next = AtomicLong()
    }
}

/**
 * Home's saved state, held by the activity: Home's own [Entry] is no
 * SavedStateRegistryOwner, so its view model can't make a handle itself.
 */
private class HomeSaved(val handle: SavedStateHandle) : ViewModel()

/** The back stack. A view model itself, so it survives rotation. */
private class Navigation : ViewModel() {
    val stack = mutableStateListOf(Entry(Screen.Home))

    /**
     * Entries popped while their screen still animates out. Their view
     * models live until [settle]: clearing them at once would have the
     * leaving screen make new ones, opening its archive again.
     */
    private val leaving = mutableListOf<Entry>()

    fun push(screen: Screen): Entry = Entry(screen).also { stack.add(it) }

    fun pop() {
        if (stack.size > 1) leaving += stack.removeAt(stack.lastIndex)
    }

    fun replaceTop(screen: Screen) {
        val old = stack.removeAt(stack.lastIndex)
        stack.add(Entry(screen))
        leaving += old
    }

    fun home() {
        while (stack.size > 1) pop()
    }

    /** The screen transition has ended: the popped entries' view models go. */
    fun settle() {
        leaving.forEach { it.viewModelStore.clear() }
        leaving.clear()
    }

    override fun onCleared() {
        settle()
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

    val pack by app.packs.state.collectAsStateWithLifecycle()
    val queue by app.queue.state.collectAsStateWithLifecycle()

    // Back in the app while the service is extracting: show that run, not
    // Start, or the queue it belongs to.
    LaunchedEffect(Unit) {
        withContext(Dispatchers.IO) { app.queue.load() }
        if (nav.stack.size != 1) return@LaunchedEffect
        if (app.packs.state.value.running) {
            nav.push(Screen.Pack)
            return@LaunchedEffect
        }
        if (app.queue.state.value?.going == true) {
            nav.push(Screen.Queue)
            return@LaunchedEffect
        }
        // Not one already pausing (Pause or onTimeout): it is about to stop.
        val going = app.runs.state.value?.takeIf { it.running && !it.pausing }?.run
        if (going != null) nav.push(Screen.Progress(going))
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

    // A queue going is shown in place of anything that would start a run,
    // as a run going is (RunController.startIfIdle).
    val showQueue = {
        if (nav.stack.last().screen != Screen.Queue) {
            nav.home()
            nav.push(Screen.Queue)
        }
    }
    val startIfIdle = { start: () -> Unit ->
        // Also while the queue is still letting go of an archive it was
        // opening when paused: a run started then would be a second one.
        if (app.packs.state.value.running) {
            if (nav.stack.last().screen != Screen.Pack) nav.push(Screen.Pack)
            false
        } else if (app.queue.state.value?.going == true || app.queue.working.value) {
            showQueue()
            false
        } else {
            app.runs.startIfIdle(showGoing, start)
        }
    }

    // Several archives at once make a queue, which is Pro; one is opened
    // for the Check screen by [one], free.
    val scope = rememberCoroutineScope()
    val several = { uris: List<String>, one: (String) -> Unit ->
        when {
            uris.isEmpty() -> Unit
            uris.size == 1 -> one(uris.single())
            !Pro.allows(ProFeature.Batch, app.pro.state.value.owned) -> homeVm.askPro(uris.size)
            // An unfinished queue is shown; a new one replaces one that finished.
            else -> scope.launch {
                // An unfinished queue stays: Start says why, under its card.
                if (app.queue.create(uris)) showQueue() else homeVm.showMessage(Message.Text(R.string.queue_busy))
            }
        }
    }

    LaunchedEffect(shared) {
        shared ?: return@LaunchedEffect
        if (shared.uris.isNotEmpty()) {
            startIfIdle { several(shared.uris) { homeVm.openShared(it, shared.type) } }
        } else {
            shared.refusal?.let { homeVm.showMessage(Message.Text(it)) }
        }
        onSharedTaken()
    }

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        several(uris.map { it.toString() }) { homeVm.open(it, takeGrant = true, continuing = false) }
    }

    // A split set's volumes are opened through one grant on their folder.
    val folderPicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        homeVm.folderChosen(uri?.toString())
    }

    val packPicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) {
            app.packs.pick(uri)
            if (nav.stack.last().screen != Screen.Pack) nav.push(Screen.Pack)
        }
    }
    val packDestination = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) {
        val job = app.packs.state.value.job
        if (it != null && job != null) app.packs.options(job.remove, job.compress, destination = it)
    }
    val pickPack = {
        launchOr({ homeVm.showMessage(it) }) {
            packPicker.launch(android.provider.DocumentsContract.buildDocumentUri(
                "com.android.externalstorage.documents", "primary:DCIM"))
        }
    }
    val startPack: (PackAction) -> Unit = { action ->
        startIfIdle {
            if (app.packs.state.value.job?.allowed(app.pro.state.value.owned) == false) {
                nav.push(Screen.Pro)
                return@startIfIdle
            }
            if (nav.stack.last().screen != Screen.Pack) nav.push(Screen.Pack)
            if (Build.VERSION.SDK_INT >= 33 && app.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                notifications.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
            app.packs.start(action)
        }
    }
    LaunchedEffect(top, pack.busy) {
        if (top.screen == Screen.Home && !pack.busy && !pack.running && pack.job?.resume == false) app.packs.dismiss()
    }

    // Back follows the finger (predictive back): the screen below is drawn
    // as the gesture goes, and letting go either pops or springs back.
    val screens = remember { SeekableTransitionState(top) }
    val still = LocalStill.current
    LaunchedEffect(top, still) {
        if (still) screens.snapTo(top) else screens.animateTo(top)
    }
    PredictiveBackHandler(enabled = nav.stack.size > 1) { events ->
        val below = nav.stack[nav.stack.lastIndex - 1]
        try {
            events.collect { if (!still) screens.seekTo(it.progress.coerceIn(0f, 1f), below) }
            nav.pop()
        } catch (e: CancellationException) {
            withContext(NonCancellable) { screens.animateTo(screens.currentState) }
            throw e
        }
    }
    val transition = rememberTransition(screens, label = "screens")
    LaunchedEffect(transition.currentState, transition.targetState, transition.isRunning) {
        if (!transition.isRunning && transition.currentState == transition.targetState) nav.settle()
    }
    val rtl = LocalLayoutDirection.current == LayoutDirection.Rtl

    SharedTransitionLayout {
        transition.AnimatedContent(
            transitionSpec = {
                // Material's shared axis: forward slides in from the end, back from the start.
                val forward = targetState.order > initialState.order
                val sign = (if (forward) 1 else -1) * (if (rtl) -1 else 1)
                val enter = slideInHorizontally(tween(400, easing = EmphasizedDecelerate)) { sign * it / 6 } +
                    fadeIn(tween(250, delayMillis = 80))
                val exit = slideOutHorizontally(tween(400, easing = EmphasizedDecelerate)) { -sign * it / 6 } +
                    fadeOut(tween(150)) +
                    (if (forward) scaleOut(tween(400), targetScale = 1f) else scaleOut(tween(400), targetScale = 0.92f))
                (enter togetherWith exit).apply { targetContentZIndex = if (forward) 1f else 0f }
            },
            contentKey = { it.order },
        ) { entry ->
            CompositionLocalProvider(LocalSharedScope provides this@SharedTransitionLayout, LocalNavScope provides this) {
    when (val screen = entry.screen) {
        Screen.Home -> {
            // Again when the service's run stops, so Home offers it at once.
            val active by app.runs.state.collectAsStateWithLifecycle()
            LaunchedEffect(entry, active?.running) { homeVm.refresh() }
            HomeScreen(
                state = homeState,
                onPack = if (pack.busy || pack.job?.resume == true && !pack.done) null else ({
                    startIfIdle {
                        if (Pro.allows(ProFeature.Pack, app.pro.state.value.owned)) pickPack() else nav.push(Screen.Pro)
                    }
                    Unit
                }),
                packActions = if (pack.job?.resume == true && !pack.done) ({
                    dev.hatchzip.app.ui.PackCard(pack, startPack, { nav.push(Screen.Pack) }, pickPack)
                }) else null,
                onPick = {
                    startIfIdle {
                        launchOr({ homeVm.showMessage(it) }) { picker.launch(Incoming.PICK_TYPES) }
                    }
                },
                onContinue = { run -> startIfIdle { homeVm.continueRun(run) } },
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
                onRestorePassword = homeVm::submitRestorePassword,
                onCancelRestorePassword = homeVm::cancelRestorePassword,
                onAbout = { nav.push(Screen.About) },
                onMessageShown = homeVm::messageShown,
                queue = queue,
                onOpenQueue = { startIfIdle { showQueue() } },
                onContinueQueue = {
                    startIfIdle {
                        app.queue.start()
                        showQueue()
                    }
                },
                onSeePro = {
                    homeVm.proAsked()
                    nav.push(Screen.Pro)
                },
                onDismissPro = homeVm::proAsked,
            )
        }
        Screen.Pack -> dev.hatchzip.app.ui.PackScreen(
            pack, app.packs, startPack, pickPack,
            onDestination = { launchOr({ homeVm.showMessage(it) }) { packDestination.launch(null) } },
            onBack = { app.packs.dismiss(); nav.pop() },
        )
        Screen.About -> {
            val pro by app.pro.state.collectAsStateWithLifecycle()
            AboutScreen(
                version,
                onLicenseTexts = { nav.push(Screen.LicenseTexts) },
                onBack = nav::pop,
                pro = pro,
                onAppearance = { nav.push(Screen.Appearance) },
                onPro = { nav.push(Screen.Pro) },
            )
        }
        Screen.Appearance -> {
            val pro by app.pro.state.collectAsStateWithLifecycle()
            val appearance by app.appearance.state.collectAsStateWithLifecycle()
            AppearanceScreen(
                appearance = appearance,
                locked = !Pro.allows(ProFeature.Themes, pro.owned),
                wallpaper = wallpaperColors(),
                onChange = app.appearance::set,
                onPro = { nav.push(Screen.Pro) },
                onBack = nav::pop,
            )
        }
        Screen.Pro -> {
            val pro by app.pro.state.collectAsStateWithLifecycle()
            val activity = LocalActivity.current
            // An error stays on the screen while it is open, not after. A
            // rotation rebuilds the screen without closing it.
            DisposableEffect(Unit) {
                onDispose { if (activity?.isChangingConfigurations != true) app.pro.problemShown() }
            }
            ProScreen(
                state = pro,
                onBuy = { activity?.let(app.pro::buy) },
                onRestore = app.pro::restore,
                onBack = nav::pop,
            )
        }
        Screen.LicenseTexts -> LicenseTextsScreen(onBack = nav::pop)
        is Screen.Check -> {
            val vm: CheckViewModel = viewModel(entry) {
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
                    if (!startIfIdle {}) return@extract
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
        Screen.Queue -> {
            val active by app.runs.state.collectAsStateWithLifecycle()
            val working by app.queue.working.collectAsStateWithLifecycle()
            // Kept while the screen animates out after Done cleared the queue.
            var last by remember { mutableStateOf(queue) }
            queue?.let { last = it }
            val q = last
            if (q == null) {
                LaunchedEffect(Unit) { nav.pop() }
            } else {
                val ours = active?.takeIf { a -> q.items.any { it.run == a.run.run.id } }
                QueueScreen(
                    state = QueueScreenState(
                        q,
                        progress = ours?.progress,
                        // Its run winds down, or the archive it was opening is let go.
                        pausing = (ours != null && ours.running && (ours.pausing || q.paused)) || (q.paused && working),
                    ),
                    onStart = {
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                            app.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
                        ) {
                            notifications.launch(Manifest.permission.POST_NOTIFICATIONS)
                        }
                        // A single run going (from Check) is shown instead.
                        startIfIdle { app.queue.start() }
                    },
                    onPause = app::pause,
                    onStop = {
                        app.queue.clear()
                        nav.home()
                    },
                    onDone = {
                        app.queue.clear()
                        nav.home()
                    },
                    onBack = {
                        // Picked and never started: the picks are let go.
                        if (!q.started) app.queue.clear()
                        nav.pop()
                    },
                )
            }
        }
        is Screen.Progress -> {
            val vm: ProgressViewModel = viewModel(entry) {
                ProgressViewModel(app.runs, screen.run)
            }
            val state by vm.state.collectAsStateWithLifecycle()
            ProgressScreen(state = state, onPause = vm::pause, onDone = nav::home)
        }
    }
            }
        }
    }
}

/** The easing Material uses for things coming to rest. */
private val EmphasizedDecelerate = CubicBezierEasing(0.05f, 0.7f, 0.1f, 1f)
