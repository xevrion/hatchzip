package dev.hatchzip.app.ui

import androidx.annotation.StringRes
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.hatchzip.app.DocumentOpener
import dev.hatchzip.app.Grants
import dev.hatchzip.app.GrantsInUse
import dev.hatchzip.app.Incoming
import dev.hatchzip.app.PickedArchive
import dev.hatchzip.app.R
import dev.hatchzip.app.OutputFolder
import dev.hatchzip.app.folderThePickerRefuses
import dev.hatchzip.app.isSplitSetPart
import dev.hatchzip.app.releaseUnlessARunHolds
import dev.hatchzip.app.isMisnamedSplitZipPart
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorDetail
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.RestoreResult
import dev.hatchzip.app.engine.Restored
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.UnfinishedRun
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

data class HomeState(
    val loading: Boolean = true,
    val runs: List<UnfinishedRun> = emptyList(),
    val message: Message? = null,
    /** True while a picked archive is being opened. */
    val opening: Boolean = false,
    /** An opened archive waiting for the Check screen to take it ([HomeViewModel.takeOpened]). */
    val opened: PickedArchive? = null,
    /**
     * A run extracted in place whose archive is gone, waiting for the person
     * to say whether to drop it ([HomeViewModel.forget]): what was left of
     * the archive can't be given back after that.
     */
    val forgetting: UnfinishedRun? = null,
    /**
     * A picked volume of a split set, waiting for the person to grant its
     * folder ([HomeViewModel.folderChosen]), which covers every volume with
     * one grant.
     */
    val askFolder: FolderAsk? = null,
    /**
     * A run whose restore needs the archive's password, which nothing keeps
     * after the app was closed: asked for, then [HomeViewModel.submitRestorePassword].
     */
    val askPassword: RestorePassword? = null,
    /** The person picked this many archives without Pro, which a queue of several needs: offered Pro. */
    val askPro: Int? = null,
)

/** [run]'s restore needs its archive's password; [wrong]: the one given didn't open it. */
data class RestorePassword(val run: UnfinishedRun, val wrong: Boolean)

/**
 * What to do when the volume [name] of a split set is in a folder the
 * folder picker can't grant ([folderThePickerRefuses]): move the parts
 * into a folder named after the archive.
 */
internal fun movePartsMessage(name: String): Message.Text =
    Message.Text(R.string.split_move_parts, listOf(name, OutputFolder.folderName(name.substringBeforeLast('.'))))

/** The picked volume [name] at [uri], where the folder picker starts. */
data class FolderAsk(val name: String, val uri: String)

/** Where [HomeViewModel] keeps [HomeState.askFolder]; two strings, so no Parcelable. */
internal const val ASK_NAME = "askFolder.name"
internal const val ASK_URI = "askFolder.uri"

private fun savedFolderAsk(saved: SavedStateHandle): FolderAsk? {
    val name = saved.get<String>(ASK_NAME) ?: return null
    val uri = saved.get<String>(ASK_URI) ?: return null
    return FolderAsk(name, uri)
}

/**
 * Releases every persisted grant no run names, once per process: a grant left
 * by a crash between "run ended" and "grant released" never counts against
 * Android's 512. Only once, at startup, because later a grant can be in use
 * without a run yet: one just taken by a pick, or held by the Check screen.
 */
class OrphanGrants(
    private val engine: Engine,
    private val grants: Grants,
    /** Grants no run names yet but a queue's archives still need. */
    private val queued: () -> Set<String> = { emptySet() },
) {
    private var done = false

    @Synchronized
    fun sweepOnce() {
        if (done) return
        grants.keepOnly(engine.listRuns().flatMap { it.grantUris }.toSet() + queued())
        done = true
    }
}

/**
 * The Start screen, and the opening of picked archives. Opening lives here,
 * in a view model that outlives rotation, because the descriptor it makes
 * must always reach an owner: a coroutine tied to the composition would be
 * cancelled by a rotation and drop it.
 */
class HomeViewModel(
    private val engine: Engine,
    private val grants: Grants,
    private val documents: DocumentOpener,
    private val orphans: OrphanGrants,
    private val io: CoroutineDispatcher,
    /**
     * The folder picker grants no storage root, `Download` itself or
     * `Android/data` (Android 11 and later), so a split set there is moved
     * into a folder of its own first ([folderThePickerRefuses]).
     */
    private val treeRootsRefused: Boolean = false,
    /**
     * Keeps [HomeState.askFolder] across process death: with "Don't keep
     * activities", or Android reclaiming the app while the folder picker is
     * open, the granted folder comes back to a new view model.
     */
    private val saved: SavedStateHandle = SavedStateHandle(),
    /** The run the service is extracting now, which is not offered to continue or restore. */
    private val running: () -> RunId? = { null },
) : ViewModel() {
    private val _state = MutableStateFlow(HomeState(askFolder = savedFolderAsk(saved)))
    val state: StateFlow<HomeState> = _state.asStateFlow()

    private val sweep: Job = viewModelScope.launch(io) { orphans.sweepOnce() }

    // The open runs on io and can't be interrupted; onCleared runs on main.
    // Whoever comes second discards the opened archive, decided under this lock.
    private val lock = Any()
    private var cleared = false
    private var pending: PickedArchive? = null

    init {
        // Written from the main thread, as SavedStateHandle wants, though
        // the ask is set by an open on io.
        viewModelScope.launch {
            _state.map { it.askFolder }.distinctUntilChanged().collect { ask ->
                saved[ASK_NAME] = ask?.name
                saved[ASK_URI] = ask?.uri
            }
        }
        refresh()
    }

    /**
     * Lists the unfinished runs, from the run records the engine keeps on
     * disk: after the process was killed, those are what says a run is
     * unfinished (#369), and the startup sweep reads them before it drops
     * any grant. The running run is not offered: the service is extracting it.
     */
    fun refresh() {
        viewModelScope.launch { refreshNow() }
    }

    private suspend fun refreshNow() {
        sweep.join()
        val runs = withContext(io) { engine.listRuns().filter { !it.finished || !settleFinished(it) } }
        val going = running()
        _state.update { it.copy(loading = false, runs = runs.filter { r -> r.run != going }) }
    }

    /**
     * Opens [uri] for the Check screen; [state]'s `opened` says when it is
     * ready. A picked volume of a split set asks for its folder first
     * ([HomeState.askFolder]); continuing a split set's run finds its
     * volumes again through the folder grant it kept.
     */
    fun open(uri: String, takeGrant: Boolean, continuing: Boolean) {
        val run = _state.value.runs.firstOrNull { continuing && it.documentUri == uri }
        // A run that goes on writes through the output folder grant it began with.
        val outputTree = run?.outputTreeUri
        openWith {
            val set = run?.takeIf { it.treeUri != null }
            if (set != null) {
                return@openWith openFromFolder(set.treeUri!!, set.displayName, set.partNames, continuing = true)
                    ?.copy(outputTreeUri = outputTree)
            }
            val picked = documents.open(uri, takeGrant, continuing).copy(outputTreeUri = outputTree)
            if (!continuing && isMisnamedSplitZipPart(picked.displayName)) {
                documents.discard(picked)
                throw OpenFailed(R.string.split_bad_zip_name)
            }
            if (continuing) return@openWith picked
            if (!isSplitSetPart(picked.displayName)) {
                // The picker offers gzip and the like for .tar.gz, so a
                // single compressed file can be picked too.
                if (!Incoming.supported(picked.displayName, null)) {
                    documents.discard(picked)
                    throw OpenFailed(R.string.open_not_archive, args = listOf(picked.displayName))
                }
                return@openWith picked
            }
            askForSetFolder(picked)
        }
    }

    /**
     * [picked] is one volume of a split set, whose volumes are opened through
     * one grant on their folder: this one's own grant goes back at once and
     * the folder is asked for. Returns null, so nothing goes to Check yet.
     */
    private fun askForSetFolder(picked: PickedArchive): PickedArchive? {
        documents.discard(picked)
        if (treeRootsRefused && folderThePickerRefuses(picked.sharedPath)) {
            _state.update { it.copy(message = movePartsMessage(picked.displayName)) }
            return null
        }
        _state.update { it.copy(askFolder = FolderAsk(picked.displayName, picked.uri)) }
        return null
    }

    /**
     * The person granted the folder [treeUri] for [HomeState.askFolder], or
     * declined when null.
     */
    fun folderChosen(treeUri: String?) {
        val name = _state.value.askFolder?.name ?: return
        _state.update { it.copy(askFolder = null) }
        if (treeUri == null) return
        openWith { openFromFolder(treeUri, name, null, continuing = false) }
    }

    /**
     * Finds the volumes of [name]'s set in the folder [treeUri] names, or
     * takes [names] when a run recorded them, and opens them. Null, with a
     * message the person can act on, when they are not a set the engine
     * can open; the folder grant it took is given back then.
     */
    private fun openFromFolder(treeUri: String, name: String, names: List<String>?, continuing: Boolean): PickedArchive? {
        val folder = documents.listFolder(treeUri, takeGrant = !continuing)
        val found = when {
            names != null -> EngineResult.Ok(names)
            name !in folder.files -> EngineResult.Ok(null)
            else -> engine.volumeNames(name, folder.files.keys.toList())
        }
        val volumes = (found as? EngineResult.Ok)?.value
            ?.takeIf { continuing || (name in it && it.all(folder.files::containsKey)) }
        if (volumes == null) {
            if (folder.grantModesTaken != 0) grants.release(treeUri, folder.grantModesTaken)
            val message = when (found) {
                is EngineResult.Err -> Message.Failed(found.error)
                // The part picked is not in the folder chosen, or not part of the resolved set.
                is EngineResult.Ok -> Message.Text(R.string.error_missing_part, listOf(name))
            }
            _state.update { it.copy(message = message) }
            return null
        }
        return documents.openSet(treeUri, volumes.map { it to folder.files[it] }, folder.grantModesTaken, continuing)
    }

    /** Opens [uri], which another app handed over ([Incoming.open]), for the Check screen. */
    fun openShared(uri: String, type: String?) = openWith {
        val picked = Incoming.open(uri, type, documents)
        // A volume of a set ("Open with" on game.r00 or game.part2.rar) is
        // opened with the rest of its set, as a picked one is.
        if (isSplitSetPart(picked.displayName)) askForSetFolder(picked) else picked
    }

    /**
     * Opens [run]'s document to continue it. A run that keeps its archive
     * never writes to it, so it is opened read only: a document another app
     * shared only gave read. If that fails without a persisted grant (the
     * one-time grant of a shared document is gone once the app was
     * stopped), nothing could ever open it again, and since the archive was
     * never touched, the progress is dropped with a message instead of
     * leaving the run stuck. With the grant still held, the document is
     * most likely on an SD card or USB drive that is out, so the run is
     * kept: the provider answers FileNotFoundException for a volume that
     * is not mounted, so that can't tell a removed drive from a deleted file.
     */
    fun continueRun(run: UnfinishedRun) {
        // Android writes a persisted grant down some seconds after it was
        // taken, so a phone that restarted right after the pick has lost it,
        // and nothing can open the document by its URI again. Picking the
        // archive again finds this run (open), so that is what is asked.
        if (run.inPlace && run.treeUri == null && !grants.holds(run.documentUri)) {
            _state.update { it.copy(message = Message.Text(R.string.home_pick_again, listOf(run.displayName))) }
            return
        }
        // A split set is found again through its folder grant, as open does.
        if (run.inPlace || run.treeUri != null) return open(run.documentUri, takeGrant = false, continuing = true)
        openWith(onFail = {
            if (grants.holds(run.documentUri)) {
                _state.update { it.copy(message = Message.Text(R.string.home_unreachable_kept, listOf(run.displayName))) }
            } else {
                dropProgress(run, R.string.home_unreadable_dropped)
            }
        }) {
            documents.openReadOnly(run.documentUri)
                .copy(continuing = true, sharedReadOnly = false, outputTreeUri = run.outputTreeUri)
        }
    }

    /**
     * Runs [opener], which makes a descriptor, and hands what it made to the
     * Check screen. A null pick hands over nothing.
     */
    private fun openWith(onFail: (suspend (Exception) -> Unit)? = null, opener: () -> PickedArchive?) {
        synchronized(lock) {
            if (_state.value.opening || pending != null) return
            _state.update { it.copy(opening = true) }
        }
        // ATOMIC and NonCancellable: once the descriptor exists it must be
        // handed over or discarded, even if the screen is gone by then.
        viewModelScope.launch(start = CoroutineStart.ATOMIC) {
            withContext(io + NonCancellable) {
                // The startup sweep must not see this pick's new grant.
                sweep.join()
                val picked = try {
                    opener()
                } catch (e: Exception) {
                    _state.update { it.copy(opening = false, message = openFailed(e)) }
                    if (onFail != null) {
                        onFail(e)
                        refreshNow()
                    }
                    return@withContext
                }
                if (picked == null) {
                    _state.update { it.copy(opening = false) }
                    return@withContext
                }
                synchronized(lock) {
                    if (cleared) {
                        documents.discard(picked)
                    } else {
                        pending = picked
                        // Until the Check screen lets go of it (CheckViewModel.onCleared).
                        picked.grantUris.forEach(GrantsInUse::hold)
                        _state.update { it.copy(opening = false, opened = picked) }
                    }
                }
            }
        }
    }

    /** Hands the opened archive over; the caller owns its descriptor and the grant modes it took. */
    fun takeOpened(): PickedArchive? = synchronized(lock) {
        pending.also {
            pending = null
            _state.update { it.copy(opened = null) }
        }
    }

    fun restore(run: UnfinishedRun, password: String? = null) {
        viewModelScope.launch {
            when (val attempt = withContext(io) { restoreOpen(run, password) }) {
                is RestoreAttempt.Done -> when (val result = attempt.result) {
                    is EngineResult.Ok -> {
                        withContext(io) { grants.releaseUnlessARunHolds(run.grantUris, engine) }
                        val r = result.value
                        val message = when {
                            r.how == Restored.Forgotten ->
                                Message.Text(R.string.home_only_progress_dropped, listOf(run.displayName, run.outputDir))
                            r.changed + r.unchecked > 0 -> Message.Text(
                                R.string.home_restored_left,
                                listOf(run.displayName, r.changed, r.unchecked, (r.changedNames + r.uncheckedNames).joinToString("\n")),
                            )
                            else -> Message.Text(R.string.home_restored, listOf(run.displayName))
                        }
                        _state.update { it.copy(message = message) }
                    }
                    is EngineResult.Err -> {
                        val kind = result.error.kind
                        if (kind == ErrorKind.PasswordNeeded || kind == ErrorKind.WrongPassword) {
                            _state.update { it.copy(askPassword = RestorePassword(run, wrong = kind == ErrorKind.WrongPassword)) }
                        } else {
                            _state.update { it.copy(message = Message.Failed(result.error)) }
                        }
                    }
                }
                RestoreAttempt.Gone -> _state.update { it.copy(forgetting = run) }
                // Opened, but not something the engine can restore (a
                // different file at the same URI). Nothing will make it so,
                // so it can be dropped: asked first for a cut archive.
                is RestoreAttempt.Unrestorable ->
                    if (run.inPlace) {
                        _state.update { it.copy(forgetting = run, message = attempt.message) }
                    } else {
                        dropProgress(run)
                    }
                is RestoreAttempt.Failed -> _state.update { it.copy(message = attempt.message) }
            }
            refresh()
        }
    }

    /** Restores [HomeState.askPassword]'s run with the password the person typed. */
    fun submitRestorePassword(entered: String) {
        val ask = _state.value.askPassword ?: return
        _state.update { it.copy(askPassword = null) }
        restore(ask.run, entered)
    }

    /** The person closed the password prompt: the run stays as it is. */
    fun cancelRestorePassword() = _state.update { it.copy(askPassword = null) }

    /** The person confirmed [run]'s archive is gone: drop its progress. */
    fun forget(run: UnfinishedRun) {
        _state.update { it.copy(forgetting = null) }
        viewModelScope.launch {
            dropProgress(run)
            refresh()
        }
    }

    /** Drops [run]'s progress; [why], when given, is the message to say it with. */
    private suspend fun dropProgress(run: UnfinishedRun, @StringRes why: Int? = null) {
        val result = withContext(io) { engine.forget(run.run) }
        val message = when (result) {
            is EngineResult.Ok -> {
                withContext(io) { grants.releaseUnlessARunHolds(run.grantUris, engine) }
                if (why == null) {
                    Message.Text(R.string.home_progress_dropped, listOf(run.displayName, run.outputDir))
                } else {
                    Message.Text(why, listOf(run.displayName, run.outputDir))
                }
            }
            is EngineResult.Err -> Message.Failed(result.error)
        }
        _state.update { it.copy(message = message) }
    }

    /** The person kept [HomeState.forgetting]: nothing changes. */
    fun keepRun() = _state.update { it.copy(forgetting = null) }

    /**
     * Ends a run that finished before the app was stopped, then forgets it.
     * True when it is gone from the list.
     *
     * Its emptied document is not deleted here. Once the engine let go of
     * the file, its number can be given to another, and a new download that
     * is still empty would pass every check left. The person is told
     * instead, which costs at most an empty file in Download.
     */
    private fun settleFinished(run: UnfinishedRun): Boolean {
        if (engine.finish(run.run) is EngineResult.Err) return false
        grants.releaseUnlessARunHolds(run.grantUris, engine)
        if (!run.started) {
            _state.update {
                it.copy(message = Message.Text(R.string.home_closed_before_start, listOf(run.displayName)))
            }
        } else if (run.inPlace) {
            _state.update {
                it.copy(message = Message.Text(R.string.home_finished_while_closed, listOf(run.displayName)))
            }
        }
        return true
    }

    private sealed interface RestoreAttempt {
        data class Done(val result: EngineResult<RestoreResult>) : RestoreAttempt

        /** The document is gone and the run cut its archive: ask before dropping it. */
        data object Gone : RestoreAttempt

        /** The document could not be opened or read for another reason; the run is kept. */
        data class Failed(val message: Message) : RestoreAttempt

        /** Opened, but the engine can't restore what it is: offered to drop. */
        data class Unrestorable(val message: Message) : RestoreAttempt
    }

    /**
     * Restores [run] with its archive open, which the engine needs to rebuild
     * an archive a run cut. Only a document confirmed gone counts as no
     * archive: a lost grant or a moved file can be put right, and moving the
     * archive back saves it, so those only say what went wrong.
     */
    private fun restoreOpen(run: UnfinishedRun, password: String?): RestoreAttempt {
        // A kept archive was never touched, so there is nothing to rebuild
        // and nothing to open: opening it "rw" would fail for a document
        // another app shared read only, and leave the run stuck.
        if (!run.inPlace) return RestoreAttempt.Done(engine.restoreWith(run.run, password))
        // A split archive extracted in place can't be rebuilt here: parts
        // emptied during the run are already gone, and opening its first
        // volume directly fails under a tree grant, which would wrongly
        // offer to forget the run.
        if (run.treeUri != null && run.partNames.size > 1) {
            return RestoreAttempt.Failed(Message.Text(R.string.error_split_cannot_restore))
        }
        val picked = try {
            documents.open(run.documentUri, takeGrant = false, continuing = true)
        } catch (e: Exception) {
            if (!isGone(e)) return RestoreAttempt.Failed(openFailed(e))
            // A kept archive was never touched, so its progress goes
            // without asking; a cut one is the person's call.
            return if (run.inPlace) RestoreAttempt.Gone else RestoreAttempt.Done(engine.restoreWith(run.run, password))
        }
        val handle = when (val opened = engine.open(picked.fd, picked.uri, picked.displayName, picked.onPrimaryStorage)) {
            is EngineResult.Ok -> opened.value.handle
            // Only a document that is not a file this app may change stays
            // that way; reading it can fail for a moment (Io), and a cut
            // archive is not offered to drop for that.
            is EngineResult.Err -> return if (opened.error.kind == ErrorKind.NotInPlace) {
                RestoreAttempt.Unrestorable(Message.Failed(opened.error))
            } else {
                RestoreAttempt.Failed(Message.Failed(opened.error, then = R.string.home_try_again_kept))
            }
        }
        try {
            val result = engine.restoreWith(run.run, password)
            // Every entry is out: nothing to put back, and nothing to drop
            // either, since Continue finishes it.
            if (result is EngineResult.Err && result.error.detail == ErrorDetail.AllExtracted) {
                return RestoreAttempt.Failed(Message.Text(R.string.error_all_extracted))
            }
            if (result is EngineResult.Err && result.error.detail == ErrorDetail.SplitCannotRestore) {
                return RestoreAttempt.Failed(Message.Text(R.string.error_split_cannot_restore))
            }
            val refused = result is EngineResult.Err &&
                result.error.kind in setOf(ErrorKind.Refused, ErrorKind.Mismatch, ErrorKind.NotInPlace)
            return if (refused) RestoreAttempt.Unrestorable(Message.Failed((result as EngineResult.Err).error)) else RestoreAttempt.Done(result)
        } finally {
            engine.release(handle)
        }
    }

    /** Whether opening failed because the document does not exist. */
    private fun isGone(e: Throwable): Boolean =
        generateSequence(e) { it.cause }.any { it is java.io.FileNotFoundException }

    fun showMessage(message: Message) = _state.update { it.copy(message = message) }

    /** [count] archives were picked at once without Pro: say a queue is Pro, and open nothing. */
    fun askPro(count: Int) = _state.update { it.copy(askPro = count) }

    fun proAsked() = _state.update { it.copy(askPro = null) }

    fun messageShown() = _state.update { it.copy(message = null) }

    override fun onCleared() {
        synchronized(lock) {
            cleared = true
            pending?.let {
                it.grantUris.forEach(GrantsInUse::letGo)
                documents.discard(it)
            }
            pending = null
        }
    }
}
