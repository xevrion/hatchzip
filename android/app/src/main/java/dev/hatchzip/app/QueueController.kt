package dev.hatchzip.app

import dev.hatchzip.app.engine.ArchiveHandle
import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.ErrorKind
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.ui.OpenFailed
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.CancellationException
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
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import java.io.FileNotFoundException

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
    private val packing: () -> Boolean = { false },
    /** Told once when the last archive of a queue has ended, for the notification. */
    private val onFinished: (Queue) -> Unit = {},
) {
    private val _state = MutableStateFlow<Queue?>(null)

    /** The queue, null when there is none. A finished one stays until [clear], so its results can be read. */
    val state: StateFlow<Queue?> = _state.asStateFlow()

    private var loaded = false
    private val loadLock = Any()
    private var loop: Job? = null

    /**
     * Held while the queue's state changes in a way a run depends on: pause,
     * clear, and the check that the queue still goes right before a run starts.
     * Pause takes it on the main thread (the notification, Service.onTimeout),
     * so nothing slow, no engine call that reads the archive, runs under it.
     */
    private val gate = Any()

    private val _working = MutableStateFlow(false)

    /**
     * The queue's loop is running: opening or planning the next archive, or
     * waiting on its run. True for a moment after a pause too, until what is
     * in flight has stopped. The service stays and Stop waits while it is.
     */
    val working: StateFlow<Boolean> = _working.asStateFlow()

    /** Counts [start] calls, so a run seen pausing after Continue was pressed doesn't pause the queue again. */
    @Volatile private var continues = 0
    private val saveLock = Any()

    /** The run each started item waits on, completed by [settled]. */
    private val waiting = mutableMapOf<String, CompletableDeferred<ActiveRun>>()

    /**
     * Runs the queue cancelled that still went after [STOP_WAIT_MILLIS], by
     * item, with their archive handles kept open: one that ends before
     * Continue is settled then, its emptied document deleted while the
     * handle still pins the file. For this process only; after a kill the
     * engine lists the run and [begin] goes on from that.
     */
    private val outlived = mutableMapOf<String, StartedRun>()

    /**
     * Reads the saved queue, once per process, on an io thread. A queue that
     * was going when the process died comes back paused: nothing goes on
     * unseen, as for a single run (docs/android.md).
     */
    fun load(): Unit = synchronized(loadLock) {
        // Every caller waits for the file to be read: the startup sweep keeps
        // only what this returns, and would drop a queue read a moment later.
        if (loaded) return
        val q = store.load()?.let { if (it.started && !it.finished) it.copy(paused = true) else it }
        loaded = true
        if (q != null && _state.compareAndSet(null, q)) q.grantUris.forEach(GrantsInUse::hold)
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
    fun start(): Unit = synchronized(gate) {
        val q = _state.value ?: return
        // Not while a run still winds down to its pause: the queue would
        // go on and then see that run stop.
        if (q.finished || q.going || runs.going != null || packing()) return
        continues++
        _state.value = q.copy(started = true, paused = false)
        if (!startService()) {
            _state.update { it?.copy(paused = true) }
            saveLater()
            return
        }
        saveLater()
        // A loop still in flight from before the pause goes on by itself.
        if (!_working.value) {
            _working.value = true
            loop = scope.launch { runLoop() }
        }
    }

    /** Runs the queue until it stops going; ends [working] under [gate], so [start] never finds a loop about to end. */
    private suspend fun runLoop() {
        try {
            while (true) {
                runQueue()
                synchronized(gate) {
                    if (_state.value?.going != true) {
                        _working.value = false
                        return
                    }
                }
            }
        } finally {
            _working.value = false
        }
    }

    /**
     * Pauses the queue: the run going stops at its next batch boundary, after
     * the journal commit, and no other starts. Cheap enough for the main
     * thread, as Service.onTimeout needs.
     */
    fun pause(): Unit = synchronized(gate) {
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
     * grant, to continue or restore there. Not while it is going, nor while
     * an archive it was opening when paused is still being let go.
     */
    fun clear(): Unit = synchronized(gate) {
        val q = _state.value ?: return
        if (q.going || _working.value) return
        _state.value = null
        val left = synchronized(outlived) { outlived.values.toList().also { outlived.clear() } }
        scope.launch(io + NonCancellable) {
            left.forEach { engine.release(it.archive) }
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
        // Written here, on the settling thread, before the loop hears of it:
        // the engine has dropped the run's record, and a process killed now
        // must not find the item still waiting on a run that is gone.
        if (waiter != null) {
            val ended = when (a.progress.state) {
                RunState.Finished -> ItemState.Extracted to null
                RunState.Failed -> ItemState.Skipped to Skip(SkipReason.Stopped, error = a.progress.error)
                RunState.Paused, RunState.Running -> null
            }
            ended?.let { (state, skip) ->
                _state.update { q -> q?.copy(items = q.items.map { if (it.run == a.run.run.id) it.copy(state = state, skip = skip) else it }) }
                save()
            }
        }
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
            // Continue pressed while this archive is opened (after a pause)
            // must not be undone by what the pause leads to below.
            val continuesBefore = continues
            // A run of the queue cancelled while another was going may still
            // be winding down to its batch boundary: it is waited for, with
            // the service up, before it is continued.
            val stopped = item.run?.let { waitUntilStopped(RunId(it)) } ?: true
            if (!stopped) {
                // Still going after STOP_WAIT_MILLIS: left paused, to try again on Continue.
                _state.update { it?.copy(paused = true) }
                saveLater()
                return
            }
            // That run outlived the last wait, and may have ended since.
            val left = synchronized(outlived) { outlived.remove(item.uri) }
            if (left != null && settleIfEnded(item.uri, left)) {
                if (finishedNow()) return
                continue
            }
            when (val b = withContext(io + NonCancellable) { beginOrSkip(item) }) {
                is Begun.Skipped -> end(item.uri, ItemState.Skipped, b.skip)
                Begun.Extracted -> end(item.uri, ItemState.Extracted)
                // Paused, or a run started elsewhere, while it was being
                // opened: it waits as it was, or with the run it began,
                // paused, to continue.
                is Begun.Deferred -> {
                    // Written first, so a kill during the wait below finds the run.
                    mark(item.uri) {
                        when {
                            b.run != null -> it.copy(run = b.run.run.id)
                            it.run == null -> it.copy(state = ItemState.Waiting)
                            else -> it
                        }
                    }
                    // The run cancelled for another one stops at its first
                    // batch boundary; until then the service stays (working).
                    if (b.run != null) {
                        if (waitUntilStopped(b.run.run)) {
                            if (settleIfEnded(item.uri, b.run)) {
                                if (finishedNow()) return
                                continue
                            }
                        } else {
                            synchronized(outlived) { outlived[item.uri] = b.run }
                        }
                    }
                    if (continues != continuesBefore && _state.value?.going == true && runs.going == null) continue
                    _state.update { it?.copy(paused = true) }
                    saveLater()
                    return
                }
                is Begun.Started -> {
                    val waiter = CompletableDeferred<ActiveRun>()
                    synchronized(waiting) { waiting[b.run.run.id] = waiter }
                    // Killed before this is written, the item has no run yet, and
                    // Continue opens its archive again, which the engine continues.
                    mark(item.uri) { it.copy(run = b.run.run.id) }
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
            if (finishedNow()) return
        }
    }

    /** Tells [onFinished] when the last item has ended; true then. */
    private fun finishedNow(): Boolean {
        val now = _state.value ?: return true
        if (now.finished) onFinished(now)
        return now.finished
    }

    /**
     * [run], cancelled and now stopped, unwatched: one that ended before it
     * saw the stop (within its first batch) is settled as a watched run is,
     * the emptied document deleted and its folder handed to the scanner, and
     * its item ended; true then. Otherwise its archive is let go, and the
     * run waits paused to be continued.
     */
    private suspend fun settleIfEnded(uri: String, run: StartedRun): Boolean {
        val p = withContext(io) { engine.progress(run.run) }
        when (p.state) {
            RunState.Finished -> {
                val failed = withContext(io + NonCancellable) { runs.settleUnwatched(run, p) }
                // Extracted, but its record could not be dropped: said under it.
                end(uri, ItemState.Extracted, failed?.let { Skip(SkipReason.Stopped, error = it) })
            }
            RunState.Failed -> {
                withContext(io + NonCancellable) { runs.settleUnwatched(run, p) }
                end(uri, ItemState.Skipped, Skip(SkipReason.Stopped, error = p.error))
            }
            RunState.Paused, RunState.Running -> {
                withContext(io) { engine.release(run.archive) }
                return false
            }
        }
        return true
    }

    private sealed interface Begun {
        data class Started(val run: StartedRun) : Begun

        data class Skipped(val skip: Skip) : Begun

        /** Its run finished while the app was closed; the Start screen settles it. */
        data object Extracted : Begun

        /**
         * The queue stopped going while the archive was opened: nothing
         * started, or [run] did and was cancelled at once, since another run
         * was going by then. Its archive handle is still open.
         */
        data class Deferred(val run: StartedRun? = null) : Begun
    }

    /**
     * Waits, off the main thread, for [run] to stop if the engine says it is
     * still going and nobody watches it; false if it still goes after
     * [STOP_WAIT_MILLIS], when the queue leaves it paused rather than wait on.
     */
    private suspend fun waitUntilStopped(run: RunId): Boolean {
        if (runs.going?.run == run) return true
        val since = System.nanoTime()
        var waited = 0L
        while (withContext(io) { engine.progress(run).state } == RunState.Running) {
            // The time gone, slow engine calls included, or the delays, as a test's virtual time counts.
            if (maxOf(waited, (System.nanoTime() - since) / 1_000_000) >= STOP_WAIT_MILLIS) return false
            delay(STOP_POLL_MILLIS)
            waited += STOP_POLL_MILLIS
        }
        return true
    }

    /** The archive [begin] has open and owns, released if something unexpected is thrown. */
    private var opening: ArchiveHandle? = null

    /**
     * [begin], with anything it throws (a bug, or the system failing under
     * it) turned into a skip with its reason, so the queue goes on instead of
     * being stuck with the item going and nothing running it.
     */
    private fun beginOrSkip(item: QueueItem): Begun = try {
        begin(item)
    } catch (e: Throwable) {
        opening?.let { runCatching { engine.release(it) } }
        if (e is CancellationException) throw e
        // An Error too (out of memory while planning): the item must not stay going.
        Begun.Skipped(Skip(SkipReason.Refused, detail = e.message ?: e.javaClass.simpleName))
    } finally {
        opening = null
    }

    /**
     * Opens, plans and starts [item], as the Check screen does with what it
     * shows: in Download/HatchZip, without a password, only when it fits.
     */
    private fun begin(item: QueueItem): Begun {
        val continuing = item.run != null
        if (continuing) {
            val record = engine.listRuns().firstOrNull { it.run.id == item.run }
                // Settled and its record dropped before the queue wrote it
                // down (killed in between): an archive emptied in place is
                // gone by then, so that is an extraction that ended.
                ?: return if (documentGone(item)) Begun.Extracted else Begun.Skipped(Skip(SkipReason.EndedElsewhere))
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
        opening = opened.handle
        val skipped = fun(skip: Skip): Begun {
            opening = null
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
        // A pause or a single run that came while this archive was planned
        // (which can take long) starts nothing. The gate is held for the
        // check only: Pause takes it on the main thread, and start can take
        // as long as reading the archive again.
        if (!synchronized(gate) { _state.value?.going == true && runs.going == null }) {
            opening = null
            engine.release(opened.handle)
            return Begun.Deferred()
        }
        val started = engine.start(opened.handle, dir, null)
        // A pause that came during the start is seen after adopt, which
        // pauses the run through RunController like any other. A run of
        // its own can't be adopted in place of the one watched: that one
        // stops at its first batch boundary and waits, paused, to continue.
        // The run holds the archive from here: released only below, or by RunController.
        opening = null
        if (started is EngineResult.Ok && synchronized(gate) { runs.going != null }) {
            engine.cancel(started.value)
            // The handle is released by the loop once the run has stopped, or settled with it.
            return Begun.Deferred(StartedRun(started.value, opened.handle, opened.displayName, item.uri, plan.outputDir, archiveBytes = opened.sizeBytes))
        }
        return when (val r = started) {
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

    /** Whether [item]'s document no longer exists. */
    private fun documentGone(item: QueueItem): Boolean = try {
        val picked = if (item.persisted) documents.open(item.uri, takeGrant = false, continuing = true) else documents.openReadOnly(item.uri)
        documents.discard(picked)
        false
    } catch (e: Exception) {
        generateSequence<Throwable>(e) { it.cause }.any { it is FileNotFoundException }
    }

    /**
     * Writes what the queue is now; saves made out of order still end with
     * the latest. A failed write (a full disk) keeps the queue in memory and
     * is tried again with the next change, rather than ending the app.
     */
    private fun save() = synchronized(saveLock) {
        try {
            store.save(_state.value)
        } catch (e: Exception) {
            System.err.println("HatchZip: could not save the queue: $e")
        }
    }
}

/** How often a queue checks a run it cancelled has stopped. */
private const val STOP_POLL_MILLIS = 250L

/** How long a queue waits for a run it cancelled to stop: well past one batch (512 units or 2 GiB). */
private const val STOP_WAIT_MILLIS = 3L * 60 * 1000
