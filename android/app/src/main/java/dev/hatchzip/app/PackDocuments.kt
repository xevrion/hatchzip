package dev.hatchzip.app

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import dev.hatchzip.app.engine.Native
import java.io.File
import java.nio.channels.FileChannel
import java.nio.file.StandardOpenOption
import java.util.UUID
import org.json.JSONArray
import org.json.JSONObject

internal fun packFile(context: Context) = File(context.noBackupFilesDir, "pack.json")

internal fun packArchive(parent: File, name: String): File {
    require(name.isNotBlank() && '/' !in name && name != "." && name != "..")
    var number = 1
    while (true) {
        val stem = if (number == 1) name else "$name ($number)"
        val zip = File(parent, "$stem.zip")
        if (listOf("", ".hatchzip-pack", ".hatchzip-pack.tmp", ".hatchzip-packing", ".hatchzip").none { File(zip.path + it).exists() }) return zip
        number++
    }
}

internal fun excludedFromPack(name: String): Boolean = with(name.lowercase()) {
    this == ".nomedia" || this == ".thumbnails" || startsWith(".trashed-") || startsWith(".pending-") ||
        endsWith(".hatchzip-pack") || endsWith(".hatchzip-packing")
}

internal data class PackDocument(
    val name: String,
    val id: String,
    val size: Long,
    val modified: Long,
    val directory: Boolean,
    val inode: Long,
    val present: Boolean = true,
    // Never loaded from the saved selection. Only a fresh open can vouch for a tail entry.
    val confirmed: Boolean = false,
) {
    fun json() = JSONObject().put("name", name).put("id", id).put("size", size)
        .put("inode", inode).put("modified", modified).put("directory", directory).put("present", present).put("confirmed", confirmed)
}

internal data class PackJob(
    val tree: String,
    val source: String,
    val archive: String,
    val documents: List<PackDocument>,
    val skipped: Int,
    val id: String = UUID.randomUUID().toString().replace("-", ""),
    val remove: Boolean = false,
    val compress: Boolean = false,
    val resume: Boolean = false,
    val outputTree: String? = null,
    val restoring: String? = null,
    val finalizing: Boolean = false,
) {
    fun allowed(owned: Boolean) = resume || Pro.allows(ProFeature.Pack, owned)
    val grants get() = listOfNotNull(tree, outputTree)
    val count get() = documents.count { !it.directory }
    val bytes get() = documents.sumOf { it.size }

    fun encode(unlisted: Boolean = false): String = JSONObject().put("unlisted", unlisted)
        .put("tree", tree).put("source", source).put("archive", archive)
        .put("id", id).put("remove", remove).put("compress", compress).put("skipped", skipped)
        .put("finalizing", finalizing).put("resume", resume).put("outputTree", outputTree).put("restoring", restoring)
        .put("documents", JSONArray(documents.map { it.json() })).toString()

    /** Keep the original selection across kills. Never add a new capture on resume. */
    fun relisted(current: List<PackDocument>): PackJob {
        val available = current.associateBy { it.id }
        return copy(documents = documents.map { original ->
            val now = available[original.id]?.takeIf {
                it.name == original.name && it.directory == original.directory
            }
            original.copy(
                present = now != null,
                confirmed = now != null && now.inode == original.inode &&
                    now.size == original.size && now.modified == original.modified,
            )
        })
    }

    /** A kill after native cleanup can leave the private record behind.
     * Never start another pack from that record after the journal is gone. */
    fun settled(): Boolean {
        if (!finalizing || File("$archive.hatchzip-pack").exists() || File("$archive.hatchzip-packing").exists()) return false
        return if (restoring == null) File(archive).isFile else !File(archive).exists() && File(restoring).isDirectory
    }

    fun save(file: File) {
        val temp = File(file.path + ".tmp")
        temp.outputStream().use {
            it.write(encode().toByteArray())
            it.fd.sync()
        }
        check(temp.renameTo(file))
        FileChannel.open(file.parentFile!!.toPath(), StandardOpenOption.READ).use { it.force(true) }
    }

    companion object {
        fun load(file: File): PackJob? {
            if (!file.isFile) return null
            val o = JSONObject(file.readText())
            val rows = o.getJSONArray("documents")
            return PackJob(
                o.getString("tree"), o.getString("source"), o.getString("archive"),
                List(rows.length()) { i ->
                    val row = rows.getJSONObject(i)
                    PackDocument(row.getString("name"), row.getString("id"), row.getLong("size"),
                        row.getLong("modified"), row.getBoolean("directory"), row.getLong("inode"), row.getBoolean("present"))
                },
                o.getInt("skipped"), o.getString("id"), o.getBoolean("remove"), o.getBoolean("compress"),
                o.getBoolean("resume") || File(o.getString("archive") + ".hatchzip-pack").isFile,
                o.optString("outputTree").ifEmpty { null }, o.optString("restoring").ifEmpty { null },
                o.optBoolean("finalizing"),
            )
        }
    }
}

internal class PackFailure(message: String) : Exception(message)

internal fun packCall(op: String, arg: String = "", fd: Int = -1): Any {
    val result = JSONObject(Native.pack(op, arg, fd))
    if (result.has("err")) throw PackFailure(result.getJSONObject("err").getString("message"))
    return result.get("ok")
}

internal class PackDocuments(private val resolver: ContentResolver, private val tree: Uri) {
    private val root = DocumentsContract.getTreeDocumentId(tree)
    private fun uri(id: String) = DocumentsContract.buildDocumentUriUsingTree(tree, id)

    fun list(parent: File): PackJob {
        val source = treeFolderPath(tree.authority, root, Environment.getExternalStorageDirectory().path)
        require(isPrimaryTree(root) && source != null && root != "primary:")
        val files = mutableListOf<PackDocument>()
        val pending = ArrayDeque<Pair<String, String>>()
        pending.add(root to "")
        val seen = mutableSetOf(root)
        var skipped = 0
        val columns = arrayOf(Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
            Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS)
        while (pending.isNotEmpty()) {
            val (id, prefix) = pending.removeFirst()
            val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, id)
            checkNotNull(resolver.query(children, columns, null, null, null)).use { cursor ->
                check(!cursor.extras.getBoolean(DocumentsContract.EXTRA_LOADING))
                while (cursor.moveToNext()) {
                    val child = cursor.getString(0)
                    val name = cursor.getString(1)
                    require(name !in listOf("", ".", "..") && '/' !in name && child == "$id/$name" && seen.add(child))
                    val directory = cursor.getString(2) == Document.MIME_TYPE_DIR
                    val flags = cursor.getInt(5)
                    val unavailable = cursor.isNull(3) || cursor.isNull(4) ||
                        flags and Document.FLAG_SUPPORTS_DELETE == 0 ||
                        flags and (Document.FLAG_VIRTUAL_DOCUMENT or Document.FLAG_PARTIAL) != 0
                    if (excludedFromPack(name) || (!directory && unavailable)) {
                        skipped++
                        continue
                    }
                    val relative = prefix + name
                    if (directory) pending.add(child to "$relative/")
                    val stat = if (directory) null else open(child).use {
                        android.system.Os.fstat(it.fileDescriptor)
                    }
                    val modified = stat?.st_mtim?.let { it.tv_sec * 1000L + it.tv_nsec / 1_000_000L }
                    files += PackDocument(relative, child, stat?.st_size ?: 0L,
                        modified ?: cursor.getLong(4), directory, stat?.st_ino ?: 0L)
                }
            }
        }
        return PackJob(tree.toString(), source, packArchive(parent, File(source).name).path, files, skipped)
    }

    /** Only reopen entries of an interrupted batch, never the whole tree. */
    fun resumeRequest(job: PackJob): String {
        val request = job.encode()
        val names = packCall("packTail", request) as JSONArray
        if (names.length() == 0) return request
        val selected = job.documents.filter { it.confirmed && !it.directory }.associateBy { it.name }
        val hashes = JSONObject()
        for (i in 0 until names.length()) {
            val entry = names.getJSONArray(i)
            val doc = selected[entry.getString(0)] ?: continue
            hashes.put(doc.name, packCall("packHash", entry.toString(), open(doc.id).detachFd()))
        }
        return JSONObject(request).put("hashes", hashes).toString()
    }

    private fun open(id: String) = checkNotNull(resolver.openFileDescriptor(uri(id), "r"))

    /** The native comparison is against the descriptor for this fresh open.
     * Keep it open until the provider answers the deletion request. */
    private fun remove(document: PackDocument): String? {
        val reopened = try { open(document.id) } catch (_: Exception) { return "unreadable" }
        return reopened.use {
            val fd = android.os.ParcelFileDescriptor.dup(it.fileDescriptor).detachFd()
            if (packCall("packMatches", document.name, fd) != true) return "changed"
            try {
                if (DocumentsContract.deleteDocument(resolver, uri(document.id))) null else "delete"
            } catch (_: Exception) {
                "delete"
            }
        }
    }

    fun drive(job: PackJob, paused: () -> Boolean, update: (JSONObject) -> Unit): Boolean {
        val byName = job.documents.filter { it.present && !it.directory }.associateBy { it.name }
        while (!paused()) {
            val step = packCall("packNeeds") as JSONObject
            update(step.getJSONObject("report"))
            val names = step.getJSONArray("names")
            if (names.length() == 0) return true
            for (i in 0 until names.length()) {
                if (paused()) return false
                val doc = byName.getValue(names.getString(i))
                packCall("packFeed", doc.name, open(doc.id).detachFd())
            }
            val removable = packCall("packRemovable") as JSONArray
            check(job.remove || removable.length() == 0)
            val results = JSONArray()
            for (i in 0 until removable.length()) {
                if (paused()) return false
                val doc = byName.getValue(removable.getString(i))
                results.put(remove(doc) ?: JSONObject.NULL)
            }
            packCall("packRemoved", results.toString())
        }
        return false
    }
}
