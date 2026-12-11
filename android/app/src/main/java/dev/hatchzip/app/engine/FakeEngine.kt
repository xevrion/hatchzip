package dev.hatchzip.app.engine

/**
 * A stand-in for the engine until the JNI bridge exists. It extracts nothing:
 * a run is a byte counter that advances with the clock. Its numbers (speed,
 * space needed) are invented and say nothing about the real engine.
 */
class FakeEngine(
    private val descriptors: Descriptors,
    private val freeBytes: (String) -> Long,
    private val clock: () -> Long = System::currentTimeMillis,
    private val bytesPerMilli: Long = 40_000,
    /** Archives whose runs fail halfway, to show the failed state. */
    private val failingNames: Set<String> = emptySet(),
) : Engine {
    /** What the fake needs from a descriptor; the app passes Android's, tests a map. */
    interface Descriptors {
        /** The size of the file behind [fd], or a negative number if it is not a regular file. */
        fun size(fd: Int): Long

        fun close(fd: Int)
    }

    private class Archive(val fd: Int, val uri: String, val name: String, val size: Long)

    private class Run(
        val id: RunId,
        val uri: String,
        val name: String,
        val outputDir: String,
        val total: Long,
    ) {
        var state = RunState.Paused
        var base = 0L
        var startedAt = 0L
        var error: EngineError? = null
    }

    private val lock = Any()
    private val archives = mutableMapOf<Long, Archive>()
    private val runs = linkedMapOf<String, Run>()
    private var nextHandle = 1L
    private var nextRun = 1L

    override fun open(fd: Int, documentUri: String, displayName: String): EngineResult<OpenedArchive> {
        val size = descriptors.size(fd)
        if (size < 0) {
            descriptors.close(fd)
            return err(ErrorKind.NotInPlace, "Copy the archive to this phone first")
        }
        synchronized(lock) {
            val handle = ArchiveHandle(nextHandle++)
            archives[handle.id] = Archive(fd, documentUri, displayName, size)
            return EngineResult.Ok(OpenedArchive(handle, displayName, size))
        }
    }

    override fun plan(archive: ArchiveHandle, outputParent: String): EngineResult<SpacePlan> {
        val a = synchronized(lock) { archives[archive.id] } ?: return unknownArchive()
        val done = synchronized(lock) { runFor(a.uri)?.let(::doneOf) } ?: 0L
        val remaining = a.size - done
        return EngineResult.Ok(
            SpacePlan(
                outputDir = outputDirFor(a, outputParent),
                // In place, the run needs room for about one batch plus the reserve.
                neededBytes = RESERVE + remaining / 8,
                freeBytes = freeBytes(outputParent),
            ),
        )
    }

    override fun start(archive: ArchiveHandle, outputParent: String): EngineResult<RunId> = synchronized(lock) {
        val a = archives[archive.id] ?: return unknownArchive()
        val run = runFor(a.uri) ?: Run(RunId("run-${nextRun++}"), a.uri, a.name, outputDirFor(a, outputParent), a.size)
            .also { runs[it.id.id] = it }
        if (run.state == RunState.Running) return err(ErrorKind.Internal, "This run is already going")
        run.state = RunState.Running
        run.error = null
        run.startedAt = clock()
        EngineResult.Ok(run.id)
    }

    override fun progress(run: RunId): Progress = synchronized(lock) {
        val r = runs[run.id] ?: return Progress(
            RunState.Failed, 0, 0, 0, 0, 0,
            EngineError(ErrorKind.Internal, "No run ${run.id}"),
        )
        val done = doneOf(r)
        val files = filesFor(r.total)
        Progress(
            state = r.state,
            bytesDone = done,
            bytesTotal = r.total,
            filesDone = if (r.total == 0L) files else files * done / r.total,
            filesTotal = files,
            bytesFreed = done,
            error = r.error,
        )
    }

    override fun cancel(run: RunId) {
        synchronized(lock) {
            val r = runs[run.id] ?: return
            // Settle first: a run that already ended stays finished or failed.
            r.base = doneOf(r)
            if (r.state != RunState.Running) return
            r.state = RunState.Paused
        }
    }

    override fun finish(run: RunId): EngineResult<Unit> = synchronized(lock) {
        val r = runs[run.id] ?: return err(ErrorKind.Internal, "No run ${run.id}")
        doneOf(r)
        if (r.state != RunState.Finished) return err(ErrorKind.Internal, "The run has not finished")
        runs.remove(run.id)
        EngineResult.Ok(Unit)
    }

    override fun listRuns(): List<UnfinishedRun> = synchronized(lock) {
        runs.values.onEach { doneOf(it) }
            .filter { it.state != RunState.Finished }
            .map { UnfinishedRun(it.id, it.name, it.uri, it.outputDir, doneOf(it), it.total) }
    }

    override fun restore(run: RunId): EngineResult<Unit> = synchronized(lock) {
        val r = runs[run.id] ?: return err(ErrorKind.Internal, "No run ${run.id}")
        if (r.state == RunState.Running) return err(ErrorKind.Internal, "Pause the run before restoring it")
        runs.remove(run.id)
        EngineResult.Ok(Unit)
    }

    override fun release(archive: ArchiveHandle) {
        val a = synchronized(lock) { archives.remove(archive.id) } ?: return
        descriptors.close(a.fd)
    }

    /** Moves a running run forward to now, settling it as finished or failed. */
    private fun doneOf(r: Run): Long {
        if (r.state != RunState.Running) return r.base
        val elapsed = (clock() - r.startedAt).coerceAtLeast(0)
        val done = (r.base + elapsed * bytesPerMilli).coerceAtMost(r.total)
        if (r.name in failingNames && done >= r.total / 2) {
            r.base = r.total / 2
            r.state = RunState.Failed
            r.error = EngineError(ErrorKind.Io, "Could not write to the output folder")
            return r.base
        }
        if (done >= r.total) {
            r.base = r.total
            r.state = RunState.Finished
        }
        return done
    }

    private fun runFor(uri: String): Run? = runs.values.firstOrNull { it.uri == uri && it.state != RunState.Finished }

    private fun outputDirFor(a: Archive, parent: String) = runFor(a.uri)?.outputDir ?: "$parent/${stem(a.name)}"

    private fun filesFor(total: Long) = (total / (1 shl 20)).coerceAtLeast(1)

    private fun unknownArchive() = err(ErrorKind.Internal, "The archive is no longer open")

    private fun err(kind: ErrorKind, message: String) = EngineResult.Err(EngineError(kind, message))

    companion object {
        const val RESERVE = 64L shl 20

        private val SUFFIXES = listOf(
            ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst", ".tgz", ".txz", ".tbz2",
            ".zip", ".7z", ".tar",
        )

        /** The folder name for an archive: its name without the archive suffix. */
        fun stem(name: String): String {
            val suffix = SUFFIXES.firstOrNull { name.endsWith(it, ignoreCase = true) && name.length > it.length }
            return if (suffix == null) name else name.dropLast(suffix.length)
        }
    }
}
