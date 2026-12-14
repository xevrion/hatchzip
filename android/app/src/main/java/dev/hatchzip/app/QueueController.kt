package dev.hatchzip.app

import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.ui.OpenFailed
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Runs a [Queue]: each archive is opened, planned and started as its own
 * run, which [RunController] watches and settles as it does any other, and
 * the next one starts once it has settled. One that can't be extracted is
 * skipped with the reason; a run that stops with an error is skipped too and
 * stays on the Start screen. A run that pauses (Pause, Android's 6 hour
 * limit, the service refused) pauses the queue, and Continue goes on with
 * that run. The queue asks nothing: an archive that needs a password, a
 * folder or more space than there is is skipped and extracted on its own.
 *
 * It lives as long as the process; ExtractionService stays while [Queue.going].
 */
class QueueController(
    private val engine: Engine,
    private val grants: Grants,
    private val documents: DocumentOpener,
    private val outputs: OutputFolder,
    private val runs: RunController,
    private val store: QueueStore,
    private val io: CoroutineDispatcher,
    private val scope: CoroutineScope,
    /** Starts the foreground service; false when Android refused (the app is not in front). */
    private val startService: () -> Boolean = { true },
    /** Told once when the last archive of a queue has ended, for the notification. */
    private val onFinished: (Queue) -> Unit = {},
) {
    private val _state = MutableStateFlow<Queue?>(null)

    /** The queue, null when there is none. A finished one stays until [clear], so its results can be read. */
    val state: StateFlow<Queue?> = _state.asStateFlow()

    private var loaded = false
    private var loop: Job? = null

    /** Counts [start] calls, so a run seen pausing after Continue was pressed doesn't pause the queue again. */
    @Volatile private var continues = 0
    private val saveLock = Any()

    /** The run each started item waits on, completed by [settled]. */
    private val waiting = mutableMapOf<String, CompletableDeferred<ActiveRun>>()

    /**
     * Reads the saved queue, once per process, on an io thread. A queue that
     * was going when the process died comes back paused: nothing goes on
     * unseen, as for a single run (docs/android.md).
     */
    fun load() {
        synchronized(this) {
            if (loaded) return
            loaded = true
        }
        val q = store.load()?.let { if (it.started && !it.finished) it.copy(paused = true) else it } ?: return
        q.grantUris.forEach(GrantsInUse::hold)
        _state.compareAndSet(null, q)
    }

    /** The persisted grants the queue still needs; the startup sweep keeps them. */
    fun grantUris(): Set<String> {
        load()
        return _state.value?.grantUris.orEmpty().toSet()
    }

    /** Whether the run [run] belongs to the queue. */
    fun owns(run: String): Boolean = _state.value?.items?.any { it.run == run } == true

    /**
     * Makes a queue of [uris], taking a persisted grant on each, without
     * opening any. Not started: the Queue screen lists them first. Archives
     * past what Android's 512 persisted grants leave room for are left out
     * and counted. Replaces a queue that has finished or never started;
     * false when one is still unfinished. Runs on io.
     */
    suspend fun create(uris: List<String>): Boolean = withContext(io + NonCancellable) {
        load()
        val before = _state.value
        if (before != null && before.started && !before.finished) return@withContext false
        if (before != null) dropAll(before)
        val distinct = uris.distinct()
        val room = (Queue.MAX_GRANTS - grants.count()).coerceAtLeast(0)
        val items = distinct.take(room).map { uri ->
            try {
                val held = documents.hold(uri)
                QueueItem(uri, held.displayName, held.persisted)
            } catch (e: Exception) {
                QueueItem(
                    uri,
                    uri.substringAfterLast('/'),
                    persisted = false,
                    state = ItemState.Skipped,
                    skip = Skip(SkipReason.Unreadable, detail = (e.cause ?: e).message),
                )
            }
        }
        val q = Queue(items, leftOut = distinct.size - items.size)
        q.grantUris.forEach(GrantsInUse::hold)
        _state.value = q
        save()
        true
    }

    /** Starts the queue, or continues a paused one, with the service. From the app in front. */
    fun start() {
        val q = _state.value ?: return
        // Not while a run still winds down to its pause: the queue would
        // go on and then see that run stop.
        if (q.finished || q.going || runs.going != null) return
        continues++
        _state.value = q.copy(started = true, paused = false)
        if (!startService()) {
            _state.update { it?.copy(paused = true) }
            saveLater()
            return
        }
        saveLater()
        if (loop?.isActive != true) loop = scope.launch { runQueue() }
    }

    /**
     * Pauses the queue: the run going stops at its next batch boundary, after
     * the journal commit, and no other starts. Cheap enough for the main
     * thread, as Service.onTimeout needs.
     */
    fun pause() {
        val q = _state.value ?: return
        if (!q.going) return
        _state.value = q.copy(paused = true)
        val going = runs.going?.run?.id
        if (going != null && q.items.any { it.run == going }) runs.pause()
        saveLater()
    }

    /**
     * Ends the queue: archives that never started are let go, with their
     * grants. A paused run it started stays on the Start screen with its
     * grant, to continue or restore there. Not while it is going.
     */
    fun clear() {
        val q = _state.value ?: return
        if (q.going) return
        _state.value = null
        scope.launch(io + NonCancellable) {
            dropAll(q)
            save()
        }
    }

    /**
     * A run has stopped and settled ([RunController]'s onSettled, on io).
     * True when it was the queue's, whose own end notification says how
     * the queue went instead.
     */
    fun settled(a: ActiveRun): Boolean {
        val waiter = synchronized(waiting) { waiting.remove(a.run.run.id) }
        waiter?.complete(a)
        return waiter != null || owns(a.run.run.id)
    }

    private suspend fun runQueue() {
        while (true) {
            val q = _state.value ?: return
            if (!q.going) return
            val item = q.current ?: return
            // A run started outside the queue (the Check screen) would be
            // watched in place of the queue's: the queue waits instead.
            if (runs.going != null) {
                _state.update { it?.copy(paused = true) }
                saveLater()
                return
            }
            mark(item.uri) { it.copy(state = ItemState.Going) }
            when (val b = withContext(io + NonCancellable) { begin(item) }) {
                is Begun.Skipped -> end(item.uri, ItemState.Skipped, b.skip)
                Begun.Extracted -> end(item.uri, ItemState.Extracted)
                is Begun.Started -> {
                    val waiter = CompletableDeferred<ActiveRun>()
                    synchronized(waiting) { waiting[b.run.run.id] = waiter }
                    // Killed before this is written, the item has no run yet, and
                    // Continue opens its archive again, which the engine continues.
                    mark(item.uri) { it.copy(run = b.run.run.id) }
                    val continuesBefore = continues
                    runs.adopt(b.run)
                    if (_state.value?.paused == true) runs.pause()
                    val a = waiter.await()
                    when (a.progress.state) {
                        RunState.Finished -> end(item.uri, ItemState.Extracted)
                        RunState.Failed -> end(item.uri, ItemState.Skipped, Skip(SkipReason.Stopped, error = a.progress.error))
                        RunState.Paused, RunState.Running -> {
                            // Continue pressed as the run wound down: it goes on, continued.
                            if (continues != continuesBefore && _state.value?.going == true) continue
                            _state.update { it?.copy(paused = true) }
                            saveLater()
                            return
                        }
                    }
                }
            }
            val now = _state.value ?: return
            if (now.finished) {
                onFinished(now)
                return
            }
        }
    }

    private sealed interface Begun {
        data class Started(val run: StartedRun) : Begun

        data class Skipped(val skip: Skip) : Begun

        /** Its run finished while the app was closed; the Start screen settles it. */
        data object Extracted : Begun
    }

    /**
     * Opens, plans and starts [item], as the Check screen does with what it
     * shows: in Download/HatchZip, without a password, only when it fits.
     */
    private fun begin(item: QueueItem): Begun {
        val continuing = item.run != null
        if (continuing) {
            val record = engine.listRuns().firstOrNull { it.run.id == item.run }
                ?: return Begun.Skipped(Skip(SkipReason.EndedElsewhere))
            if (record.finished) return Begun.Extracted
        }
        val picked = try {
            if (item.persisted) {
                documents.open(item.uri, takeGrant = false, continuing = true)
            } else {
                documents.openReadOnly(item.uri).copy(continuing = continuing)
            }
        } catch (e: Exception) {
            return Begun.Skipped(Skip(SkipReason.Unreadable, detail = (if (e is OpenFailed) e.cause else e)?.message))
        }
        if (!continuing) {
            val name = picked.displayName
            val skip = when {
                isSplitSetPart(name) || isMisnamedSplitZipPart(name) -> SkipReason.SplitPart
                !Incoming.supported(name, null) -> SkipReason.NotArchive
                else -> null
            }
            if (skip != null) {
                documents.discard(picked)
                return Begun.Skipped(Skip(skip))
            }
        }
        // The engine owns the descriptor from here, failing or not.
        val opened = when (val r = engine.openPicked(picked)) {
            is EngineResult.Ok -> r.value
            is EngineResult.Err -> return Begun.Skipped(Skip(SkipReason.Refused, error = r.error))
        }
        val skipped = fun(skip: Skip): Begun {
            engine.release(opened.handle)
            return Begun.Skipped(skip)
        }
        val dir = outputs.choose(item.uri, opened.displayName, engine.listRuns())
        val plan = when (val r = engine.plan(opened.handle, dir, null)) {
            is EngineResult.Ok -> r.value
            is EngineResult.Err -> return skipped(
                if (r.error.kind == ErrorKind.PasswordNeeded || r.error.kind == ErrorKind.WrongPassword) {
                    Skip(SkipReason.PasswordNeeded)
                } else {
                    Skip(SkipReason.Refused, error = r.error)
                },
            )
        }
        if (plan.refusedNames.isNotEmpty()) return skipped(Skip(SkipReason.RefusedNames, detail = plan.refusedNames.joinToString("\n")))
        if (!plan.fits) return skipped(Skip(SkipReason.NoSpace, bytes = plan.shortBy))
        return when (val r = engine.start(opened.handle, dir, null)) {
            is EngineResult.Ok -> Begun.Started(
                StartedRun(r.value, opened.handle, opened.displayName, item.uri, plan.outputDir, archiveBytes = opened.sizeBytes),
            )
            is EngineResult.Err -> skipped(
                if (r.error.kind == ErrorKind.PasswordNeeded) Skip(SkipReason.PasswordNeeded) else Skip(SkipReason.Refused, error = r.error),
            )
        }
    }

    private fun mark(uri: String, change: (QueueItem) -> QueueItem) {
        _state.update { it?.update(uri, change) }
        saveLater()
    }

    /** [uri]'s item ended: its grant goes, unless a run it left (a stopped one) still names it. */
    private suspend fun end(uri: String, state: ItemState, skip: Skip? = null) {
        val item = _state.value?.items?.firstOrNull { it.uri == uri } ?: return
        mark(uri) { it.copy(state = state, skip = skip) }
        if (item.persisted) {
            withContext(io + NonCancellable) {
                GrantsInUse.letGo(uri)
                grants.releaseUnlessARunHolds(uri, engine)
            }
        }
    }

    /** Lets go of every grant [q] holds for items that never ended. On io. */
    private fun dropAll(q: Queue) {
        q.grantUris.forEach { uri ->
            GrantsInUse.letGo(uri)
            grants.releaseUnlessARunHolds(uri, engine)
        }
    }

    private fun saveLater() {
        scope.launch(io + NonCancellable) { save() }
    }

    /** Writes what the queue is now; saves made out of order still end with the latest. */
    private fun save() = synchronized(saveLock) { store.save(_state.value) }
}
