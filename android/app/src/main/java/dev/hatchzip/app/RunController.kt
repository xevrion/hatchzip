package dev.hatchzip.app

import dev.hatchzip.app.engine.Engine
import dev.hatchzip.app.engine.EngineError
import dev.hatchzip.app.engine.EngineResult
import dev.hatchzip.app.engine.Progress
import dev.hatchzip.app.engine.RunId
import dev.hatchzip.app.engine.RunState
import dev.hatchzip.app.ui.Message
import dev.hatchzip.app.ui.StartedRun
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

/** The run the app is watching, as the Progress screen and the notification show it. */
data class ActiveRun(
    val run: StartedRun,
    val progress: Progress,
    val pausing: Boolean = false,
    val message: Message? = null,
) {
    val running: Boolean get() = progress.state == RunState.Running
}

/**
 * Owns the run that is going: polls the engine and, once the run stops,
 * records its end and gives back what it held. It lives as long as the
 * process, so neither a screen nor the service has to be alive for a run
 * to end cleanly; ExtractionService keeps the process alive while it runs.
 *
 * Only the [Engine] interface is used, so the JNI bridge drops in for the
 * fake without changes here.
 */
class RunController(
    private val engine: Engine,
    private val grants: Grants,
    private val io: CoroutineDispatcher,
    private val scope: CoroutineScope,
    private val pollMillis: Long = 250,
    /** Deletes an archive a run emptied, only while it is still that file ([DocumentOpener.deleteIfEmptied]). */
    private val deleteEmptied: (uri: String, inode: Long) -> Deletion = { _, _ -> Deletion.Deleted(null) },
    /**
     * Hands paths to the media scanner (MediaScannerConnection.scanFile).
     * Files written by path are not in MediaStore until they are scanned,
     * and other apps (Google Photos) refuse to open them until then.
     */
    private val scan: (List<String>) -> Unit = {},
    /** Told once a run has stopped and settled, from the io dispatcher; the app posts a notification. */
    private val onSettled: (ActiveRun) -> Unit = {},
) {
    private val _state = MutableStateFlow<ActiveRun?>(null)

    /** The run being watched, or the last one until another starts. */
    val state: StateFlow<ActiveRun?> = _state.asStateFlow()

    /** One poll per run it watches, each settling its own run when it stops. */
    private val polls = mutableMapOf<RunId, Pair<Job, StartedRun>>()

    /** The run that is going right now, if any. */
    val running: RunId? get() = going?.run

    /** The run that is going right now, as the Progress screen shows it. */
    val going: StartedRun? get() = _state.value?.takeIf { it.running }?.run

    /**
     * One extraction at a time: a second run would be watched instead of the
     * first, and the service would stop when it ended while the first kept
     * going with no foreground service. So [start], which leads to a new
     * run, only runs when none is going; otherwise the going run is handed
     * to [show]. True when [start] ran.
     */
    fun startIfIdle(show: (StartedRun) -> Unit, start: () -> Unit): Boolean {
        val now = going
        if (now != null) {
            show(now)
            return false
        }
        start()
        return true
    }

    /** Takes over a run the engine has just started. */
    fun adopt(run: StartedRun) {
        // A run from before keeps its poll, so it is still settled and its
        // archive released. The same run adopted again (continued before
        // its pause was seen) replaces its poll, which gives back the
        // archive handle it held.
        synchronized(polls) {
            run.grantUris.forEach(GrantsInUse::hold)
            polls.remove(run.run)?.let { (job, old) ->
                job.cancel()
                old.grantUris.forEach(GrantsInUse::letGo)
                if (old.archive != run.archive) scope.launch(io + NonCancellable) { engine.release(old.archive) }
            }
            _state.value = ActiveRun(run, Progress(RunState.Running, 0, 0, 0, 0, 0))
            polls[run.run] = scope.launch { poll(run) } to run
        }
    }

    private suspend fun poll(run: StartedRun) {
        val deleted = mutableSetOf<String>()
        while (true) {
            val p = withContext(io) { engine.progress(run.run) }
            // A split set's volumes go as the run empties them, as on the
            // desktop. Each is deleted only while it is still the emptied
            // file; one left is named once, and the run goes on.
            p.partsEmptied.filter { deleted.add(it.uri) }.forEach { part ->
                when (val d = withContext(io) { deleteEmptied(part.uri, part.inode) }) {
                    is Deletion.Deleted -> d.path?.let { withContext(io) { scan(listOf(it)) } }
                    Deletion.NotTheArchive, Deletion.Failed ->
                        say(run, Message.Text(R.string.run_part_not_deleted, listOf(run.displayName)))
                }
            }
            _state.update { current ->
                if (current?.run != run) current
                else current.copy(progress = p, pausing = current.pausing && p.state == RunState.Running)
            }
            if (p.state != RunState.Running) {
                // NonCancellable: once the run has stopped, its end is
                // recorded even if the process is being wound down.
                withContext(io + NonCancellable) {
                    settle(run, p)
                    synchronized(polls) { if (polls[run.run]?.second == run) polls.remove(run.run) }
                    onSettled(_state.value?.takeIf { it.run == run } ?: ActiveRun(run, p))
                }
                return
            }
            delay(pollMillis)
        }
    }

    /**
     * Settles [run], which stopped without being watched (a queue's run
     * cancelled because another was going), as [poll] does at a watched
     * run's end, and tells [onSettled]. On io. [state] is left alone: it
     * shows the run being watched, so a failed [Engine.finish] is returned
     * for the caller to show instead.
     */
    fun settleUnwatched(run: StartedRun, p: Progress): EngineError? {
        // settle gives back holds as for an adopted run, which took them.
        run.grantUris.forEach(GrantsInUse::hold)
        val failed = settle(run, p)
        onSettled(ActiveRun(run, p))
        return failed
    }

    /** Settles [run] as it stopped; the error of a failed [Engine.finish], if any. */
    private fun settle(run: StartedRun, p: Progress): EngineError? {
        if (p.state != RunState.Running) run.grantUris.forEach(GrantsInUse::letGo)
        when (p.state) {
            RunState.Finished -> {
                // The engine stops at an emptied archive. The document goes
                // first, while the engine still holds the file, so its file
                // number can't belong to another file yet; then the run's
                // record. Killed in between, the run is listed as finished
                // on the next start, and the Start screen deletes it then.
                if (p.archiveEmptied) {
                    when (val d = deleteEmptied(run.uri, p.archiveInode)) {
                        Deletion.Failed ->
                            say(run, Message.Text(R.string.run_emptied_not_deleted, listOf(run.displayName)))
                        // MediaStore drops its row for the deleted archive.
                        is Deletion.Deleted -> d.path?.let { scan(listOf(it)) }
                        // Nothing deleted: the document is not the emptied
                        // file as far as the check can tell, and the person
                        // is the one who can.
                        Deletion.NotTheArchive ->
                            say(run, Message.Text(R.string.run_emptied_left, listOf(run.displayName)))
                    }
                } else if (p.archiveLeft) {
                    say(run, Message.Text(R.string.run_archive_left, listOf(run.displayName)))
                }
                engine.release(run.archive)
                val r = engine.finish(run.run)
                if (r is EngineResult.Err) _state.update { if (it?.run == run) it.copy(message = Message.Failed(r.error)) else it }
                // A split set's folder grant and a chosen output folder's go with the run.
                grants.releaseUnlessARunHolds(run.grantUris, engine)
                scan(filesUnder(run.outputDir))
                return (r as? EngineResult.Err)?.error
            }
            // A failed or paused run keeps its journal and its grant, so it
            // can be continued or restored from the Start screen.
            RunState.Failed, RunState.Paused -> engine.release(run.archive)
            RunState.Running -> Unit
        }
        return null
    }

    /**
     * Asks the run to stop at the next batch boundary, after the journal
     * commit. The poll sees it stop and settles it. The cancel is a flag the
     * engine reads, cheap enough for the main thread, which matters for
     * Service.onTimeout: the service has a few seconds to stop.
     */
    fun pause() {
        val current = _state.value ?: return
        if (!current.running) return
        _state.update { it?.copy(pausing = true) }
        engine.cancel(current.run.run)
    }

    private fun say(run: StartedRun, message: Message) =
        _state.update { if (it?.run == run) it.copy(message = message) else it }

    fun messageShown() = _state.update { it?.copy(message = null) }
}

/** Every file under [dir], for the media scanner; none when it is not there. */
internal fun filesUnder(dir: String): List<String> =
    File(dir).walkTopDown().filter { it.isFile }.map { it.path }.toList()
