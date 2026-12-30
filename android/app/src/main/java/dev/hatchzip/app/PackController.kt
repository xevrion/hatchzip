package dev.hatchzip.app

import android.net.Uri
import android.provider.DocumentsContract
import dev.hatchzip.app.engine.Native
import java.io.File
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import org.json.JSONObject

internal enum class PackAction { Continue, Finish, Restore }

internal data class PackState(
    val job: PackJob? = null,
    val busy: Boolean = false,
    val running: Boolean = false,
    val pausing: Boolean = false,
    val needed: Long = 0,
    val free: Long = 0,
    val report: JSONObject? = null,
    val done: Boolean = false,
    val problem: String? = null,
    val missingGrant: String? = null,
) {
    val packed get() = report?.optInt("packed") ?: 0
    val work get() = job?.archive.orEmpty() + ".hatchzip-packing"
}

/** One pack at a time. The private record owns the grants and selection,
 * the adjacent native journal alone decides which entries are committed. */
internal class PackController(private val app: HatchZipApp, private val scope: CoroutineScope) {
    private val record = packFile(app)
    private val resolver = app.contentResolver
    val state = MutableStateFlow(PackState(busy = true))

    private var loaded = false

    init {
        scope.launch(Dispatchers.IO) { load() }
    }

    // The grant sweep and Home can arrive in either order. Register the
    // holds before either one can let another run release a shared tree.
    @Synchronized
    private fun load() {
        if (loaded) return
        loaded = true
        try {
            val job = PackJob.load(record)?.takeUnless { it.settled() && record.delete() }
            job?.grants?.forEach(GrantsInUse::hold)
            state.value = PackState(job, missingGrant = job?.grants?.firstOrNull { !app.grants.holds(it) })
        } catch (e: Exception) {
            state.value = PackState(problem = e.message)
        }
    }

    fun grantUris(): Set<String> {
        load()
        return state.value.job?.grants.orEmpty().toSet()
    }

    private fun release(uri: String) {
        GrantsInUse.letGo(uri)
        app.grants.releaseUnlessARunHolds(uri, app.engine)
    }

    private fun initialize() {
        Native.init(File(app.noBackupFilesDir, "state").path)
    }

    private fun plan(job: PackJob) {
        val answer = packCall("packPlan", job.encode()) as JSONObject
        state.value = PackState(job, needed = answer.getLong("needed"), free = answer.getLong("free"))
    }

    fun pick(uri: Uri) {
        val previous = state.value
        if (previous.busy || previous.running || previous.job?.resume == true && previous.missingGrant == null && !previous.done) return
        state.value = previous.copy(busy = true)
        scope.launch(Dispatchers.IO) {
            val key = uri.toString()
            val renewing = previous.missingGrant != null
            var held = false
            try {
                require(uri.authority == "com.android.externalstorage.documents" &&
                    isPrimaryTree(DocumentsContract.getTreeDocumentId(uri)) &&
                    (!renewing || key == previous.missingGrant)) { app.getString(R.string.pack_primary) }
                if (!renewing) {
                    check(!record.exists()) { previous.problem ?: app.getString(R.string.progress_stopped) }
                    GrantsInUse.hold(key)
                    held = true
                }
                resolver.takePersistableUriPermission(uri, GRANT_READ_WRITE)
                check(app.grants.holds(key))
                if (renewing) {
                    state.value = previous.copy(problem = null,
                        missingGrant = previous.job?.grants?.firstOrNull { !app.grants.holds(it) })
                } else {
                    initialize()
                    val parent = File(outputParent())
                    check(parent.isDirectory || parent.mkdirs())
                    val job = PackDocuments(resolver, uri).list(parent)
                    plan(job)
                    held = false
                }
            } catch (e: Exception) {
                if (held) release(key)
                state.value = previous.copy(problem = e.message ?: app.getString(R.string.pack_primary))
            }
        }
    }

    fun options(remove: Boolean, compress: Boolean, destination: Uri? = null, defaultFolder: Boolean = false) {
        val previous = state.value
        val job = previous.job ?: return
        if (previous.busy || previous.running || job.resume) return
        state.value = previous.copy(busy = true)
        scope.launch(Dispatchers.IO) {
            var chosen: ChosenFolder? = null
            try {
                var updated = job.copy(remove = remove, compress = compress)
                if (destination != null || defaultFolder) {
                    if (destination != null) {
                        chosen = app.documents.takeFolder(destination.toString())
                        require(chosen?.primary == true) { app.getString(R.string.check_folder_unwritable) }
                        GrantsInUse.hold(chosen.treeUri)
                    }
                    val parent = File(chosen?.path ?: outputParent())
                    require(!parent.path.equals(job.source, true) && !parent.path.startsWith(job.source + "/", ignoreCase = true)) { app.getString(R.string.pack_primary) }
                    updated = updated.copy(outputTree = chosen?.treeUri, archive = packArchive(parent, File(job.source).name).path)
                }
                plan(updated)
                if (destination != null || defaultFolder) job.outputTree?.let(::release)
            } catch (e: Exception) {
                chosen?.let { if (it.primary) release(it.treeUri) else app.grants.releaseChosen(it, app.engine) }
                state.value = previous.copy(problem = e.message)
            }
        }
    }

    fun dismiss() {
        val current = state.value
        if (current.busy || current.running || current.job?.resume == true && !current.done) return
        state.value = PackState()
        if (!current.done) scope.launch(Dispatchers.IO) { current.job?.grants?.forEach(::release) }
    }

    fun pause() {
        val current = state.value
        if (!current.running) return
        state.update { if (it.running) it.copy(pausing = true) else it }
        scope.launch(Dispatchers.IO) {
            initialize()
            if (state.value.pausing) packCall("packPause")
        }
    }

    fun start(action: PackAction) {
        val previous = state.value
        val job = previous.job ?: return
        if (previous.busy || previous.running || previous.done || app.runs.running != null ||
            app.queue.working.value || app.queue.state.value?.going == true) return
        if (!job.resume && !Pro.allows(ProFeature.Pack, app.pro.state.value.owned)) return
        state.value = previous.copy(running = true, problem = null, pausing = false)
        if (!ExtractionService.start(app)) {
            state.value = previous.copy(problem = app.getString(R.string.progress_stopped))
            return
        }
        scope.launch(Dispatchers.IO) {
            var active = job
            var opened = false
            try {
                initialize()
                val missing = job.grants.firstOrNull { !app.grants.holds(it) }
                if (missing != null) {
                    state.value = previous.copy(missingGrant = missing)
                    return@launch
                }
                val tree = PackDocuments(resolver, Uri.parse(job.tree))
                if (job.resume && job.restoring == null) {
                    active = job.relisted(tree.list(File(outputParent())).documents)
                }
                if (action == PackAction.Restore && active.restoring == null) {
                    active = active.copy(restoring = restoreFolder(active))
                }
                if (!job.resume || active.restoring != job.restoring) active.save(record)
                val settle = action != PackAction.Continue
                packCall(if (settle) "packSettle" else "packStart", active.encode())
                opened = true
                active = active.copy(resume = true)
                state.update { it.copy(job = active) }
                if (!settle) {
                    val complete = tree.drive(active, { state.value.pausing }) { report ->
                        state.update { it.copy(report = report) }
                    }
                    if (!complete) return@launch
                }
                if (state.value.pausing) return@launch
                active.copy(finalizing = true).save(record)
                val report = if (action == PackAction.Restore) {
                    packCall("packRestore", checkNotNull(active.restoring))
                } else packCall("packFinish")
                check(record.delete() || !record.exists())
                active.grants.forEach(::release)
                state.update { it.copy(done = true, report = report as JSONObject) }
            } catch (e: Exception) {
                if (!job.resume && !opened && !File(job.archive + ".hatchzip-pack").exists() &&
                    !File(job.archive + ".hatchzip-packing").exists()) record.delete()
                val stopped = state.value.pausing
                state.value = state.value.copy(
                    job = active.copy(resume = record.isFile),
                    missingGrant = active.grants.firstOrNull { !app.grants.holds(it) },
                    problem = if (stopped) null else e.message ?: app.getString(R.string.progress_stopped),
                )
            } finally {
                try {
                    if (opened) packCall("packClose")
                } finally {
                    state.update { it.copy(running = false, pausing = false) }
                    ExtractionService.showPackEnd(app, state.value)
                }
            }
        }
    }

    /** Probe each extension before extraction starts. Scoped storage can
     * allow photos in DCIM but refuse other file types in the same folder. */
    private fun restoreFolder(job: PackJob): String {
        val source = File(job.source)
        val writable = job.documents.filterNot { it.directory }.map { File(it.name).extension }.distinct().all { ext ->
            runCatching {
                val probe = File.createTempFile("hatchzip-", ".$ext", source)
                probe.delete()
            }.getOrDefault(false)
        }
        if (writable) return source.path
        val parent = File(outputParent())
        var folder = File(parent, source.name)
        var n = 2
        while (folder.exists()) folder = File(parent, "${source.name} (${n++})")
        return folder.path
    }
}
