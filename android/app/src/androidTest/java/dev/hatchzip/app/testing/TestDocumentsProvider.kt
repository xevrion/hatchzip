package dev.hatchzip.app.testing

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.provider.DocumentsProvider
import android.util.Log
import java.io.File
import kotlin.random.Random

/** Documents served by the test package, with content both sides can recompute. */
object TestDocuments {
    const val AUTHORITY = "dev.hatchzip.app.test.documents"
    const val ROOT_DOC = "root"

    fun uri(name: String): Uri = DocumentsContract.buildDocumentUri(AUTHORITY, name)

    fun content(name: String, size: Int = 64 * 1024): ByteArray = Random(name.hashCode()).nextBytes(size)

    fun file(context: Context, name: String): File {
        require(name != ROOT_DOC && '/' !in name && name != "..") { "Bad document name $name" }
        return File(File(context.filesDir, "docs").apply { mkdirs() }, name)
    }
}

/**
 * A flat folder of files in the test package's private storage. Its documents
 * need MANAGE_DOCUMENTS to reach directly, so the app only gets at them
 * through a grant, as with the system's own providers.
 */
class TestDocumentsProvider : DocumentsProvider() {
    override fun onCreate() = true

    override fun queryRoots(projection: Array<out String>?): Cursor =
        MatrixCursor(projection ?: ROOT_COLUMNS).apply {
            newRow()
                .add(Root.COLUMN_ROOT_ID, "root")
                .add(Root.COLUMN_DOCUMENT_ID, TestDocuments.ROOT_DOC)
                .add(Root.COLUMN_TITLE, "HatchZip test documents")
                .add(Root.COLUMN_FLAGS, 0)
                .add(Root.COLUMN_ICON, android.R.drawable.ic_menu_save)
        }

    override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor =
        MatrixCursor(projection ?: DOCUMENT_COLUMNS).apply { addDocument(this, documentId) }

    override fun queryChildDocuments(parentDocumentId: String, projection: Array<out String>?, sortOrder: String?): Cursor =
        MatrixCursor(projection ?: DOCUMENT_COLUMNS).apply {
            File(requireContext().filesDir, "docs").listFiles()?.forEach { addDocument(this, it.name) }
        }

    override fun openDocument(documentId: String, mode: String, signal: CancellationSignal?): ParcelFileDescriptor =
        ParcelFileDescriptor.open(TestDocuments.file(requireContext(), documentId), ParcelFileDescriptor.parseMode(mode))

    private fun addDocument(cursor: MatrixCursor, id: String) {
        val row = cursor.newRow().add(Document.COLUMN_DOCUMENT_ID, id)
        if (id == TestDocuments.ROOT_DOC) {
            row.add(Document.COLUMN_MIME_TYPE, Document.MIME_TYPE_DIR)
                .add(Document.COLUMN_DISPLAY_NAME, "HatchZip test documents")
                .add(Document.COLUMN_FLAGS, 0)
        } else {
            val f = TestDocuments.file(requireContext(), id)
            row.add(Document.COLUMN_MIME_TYPE, "application/octet-stream")
                .add(Document.COLUMN_DISPLAY_NAME, id)
                .add(Document.COLUMN_SIZE, f.length())
                .add(Document.COLUMN_LAST_MODIFIED, f.lastModified())
                .add(Document.COLUMN_FLAGS, Document.FLAG_SUPPORTS_WRITE)
        }
    }

    private companion object {
        val ROOT_COLUMNS = arrayOf(Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_FLAGS, Root.COLUMN_ICON)
        val DOCUMENT_COLUMNS = arrayOf(
            Document.COLUMN_DOCUMENT_ID,
            Document.COLUMN_MIME_TYPE,
            Document.COLUMN_DISPLAY_NAME,
            Document.COLUMN_SIZE,
            Document.COLUMN_LAST_MODIFIED,
            Document.COLUMN_FLAGS,
        )
    }
}

/**
 * Started from the shell with `--es name <file> --es how intent|grant`:
 * writes the document and gives the app a persistable read and write grant
 * on it, either by opening it in the app with the grant flags, as "Open with"
 * would ("intent"), or with Context.grantUriPermission ("grant"). It runs as
 * the test package, the provider's owner, which is what lets it grant.
 */
class GrantActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val name = intent.getStringExtra("name") ?: "route-b.bin"
        val how = intent.getStringExtra("how") ?: "intent"
        TestDocuments.file(this, name).writeBytes(TestDocuments.content(name))
        val uri = TestDocuments.uri(name)
        val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or
            Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
            Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION
        try {
            if (how == "grant") {
                grantUriPermission("dev.hatchzip.app", uri, flags)
            } else {
                startActivity(
                    Intent(Intent.ACTION_VIEW, uri)
                        .setClassName("dev.hatchzip.app", "dev.hatchzip.app.MainActivity")
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or flags),
                )
            }
            Log.i(TAG, "$how: granted $uri")
        } catch (e: RuntimeException) {
            // The route's result line carries this; the test decides what it means.
            Log.w(TAG, "$how: could not grant $uri", e)
        }
        finish()
    }

    private companion object {
        const val TAG = "HatchZipGrant"
    }
}
