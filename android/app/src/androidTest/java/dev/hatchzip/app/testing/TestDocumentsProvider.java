package dev.hatchzip.app.testing;

import android.database.Cursor;
import android.database.MatrixCursor;
import android.os.CancellationSignal;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.provider.DocumentsProvider;

import java.io.File;
import java.io.FileNotFoundException;

/**
 * A flat folder of files in the test package's private storage. Its documents
 * need MANAGE_DOCUMENTS to reach directly, so the app only gets at them
 * through a grant, as with the system's own providers.
 */
public final class TestDocumentsProvider extends DocumentsProvider {
    private static final String[] ROOT_COLUMNS = {
        Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_FLAGS, Root.COLUMN_ICON,
    };
    private static final String[] DOCUMENT_COLUMNS = {
        Document.COLUMN_DOCUMENT_ID,
        Document.COLUMN_MIME_TYPE,
        Document.COLUMN_DISPLAY_NAME,
        Document.COLUMN_SIZE,
        Document.COLUMN_LAST_MODIFIED,
        Document.COLUMN_FLAGS,
    };
    private static final String TITLE = "HatchZip test documents";

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public Cursor queryRoots(String[] projection) {
        MatrixCursor c = new MatrixCursor(projection != null ? projection : ROOT_COLUMNS);
        c.newRow()
            .add(Root.COLUMN_ROOT_ID, "root")
            .add(Root.COLUMN_DOCUMENT_ID, TestDocuments.ROOT_DOC)
            .add(Root.COLUMN_TITLE, TITLE)
            .add(Root.COLUMN_FLAGS, 0)
            .add(Root.COLUMN_ICON, android.R.drawable.ic_menu_save);
        return c;
    }

    @Override
    public Cursor queryDocument(String documentId, String[] projection) {
        MatrixCursor c = new MatrixCursor(projection != null ? projection : DOCUMENT_COLUMNS);
        addDocument(c, documentId);
        return c;
    }

    @Override
    public Cursor queryChildDocuments(String parentDocumentId, String[] projection, String sortOrder) {
        MatrixCursor c = new MatrixCursor(projection != null ? projection : DOCUMENT_COLUMNS);
        File[] files = new File(getContext().getFilesDir(), "docs").listFiles();
        if (files != null) {
            for (File f : files) {
                addDocument(c, f.getName());
            }
        }
        return c;
    }

    @Override
    public ParcelFileDescriptor openDocument(String documentId, String mode, CancellationSignal signal)
        throws FileNotFoundException {
        return ParcelFileDescriptor.open(TestDocuments.file(getContext(), documentId), ParcelFileDescriptor.parseMode(mode));
    }

    private void addDocument(MatrixCursor cursor, String id) {
        MatrixCursor.RowBuilder row = cursor.newRow().add(Document.COLUMN_DOCUMENT_ID, id);
        if (id.equals(TestDocuments.ROOT_DOC)) {
            row.add(Document.COLUMN_MIME_TYPE, Document.MIME_TYPE_DIR)
                .add(Document.COLUMN_DISPLAY_NAME, TITLE)
                .add(Document.COLUMN_FLAGS, 0);
        } else {
            File f = TestDocuments.file(getContext(), id);
            row.add(Document.COLUMN_MIME_TYPE, "application/octet-stream")
                .add(Document.COLUMN_DISPLAY_NAME, id)
                .add(Document.COLUMN_SIZE, f.length())
                .add(Document.COLUMN_LAST_MODIFIED, f.lastModified())
                .add(Document.COLUMN_FLAGS, Document.FLAG_SUPPORTS_WRITE);
        }
    }
}
