package dev.hatchzip.probe;

import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.UriPermission;
import android.database.Cursor;
import android.net.Uri;
import android.os.Environment;
import android.os.ParcelFileDescriptor;
import android.os.StatFs;
import android.os.SystemClock;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.system.StructStat;
import java.io.File;
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.IOException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.zip.Deflater;

/**
 * The questions Pack on Android depends on (docs/android.md, "Milestone 2:
 * Pack"): what a folder grant from ACTION_OPEN_DOCUMENT_TREE lets an app do
 * to files another app made in DCIM, with no permission.
 *
 * Two steps. {@link #testFolder} works on DCIM/hatchzip-probe-pack, a folder
 * of random files run.sh or the CI script made, and removes them: it refuses
 * any other folder. {@link #realFolder} reads a folder the person picks, such
 * as DCIM/Camera, and never writes, deletes or logs a name.
 */
final class PackProbe {
    static final String FOLDER = "hatchzip-probe-pack";
    private static final String EXTERNAL_STORAGE = "com.android.externalstorage.documents";
    private static final String TEST_TREE = "primary:" + Environment.DIRECTORY_DCIM + "/" + FOLDER;
    private static final int READ_WRITE =
            Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION;
    private static final String SAVED_TREE = "pack_tree";
    private static final String SAVED_KEPT = "pack_kept";
    private static final String SAVED_KEPT_STAT = "pack_kept_stat";
    /** The most the real-folder step reads of one file, and of one kind of file. */
    private static final long SAMPLE_FILE = 64L << 20;
    private static final long SAMPLE_KIND = 256L << 20;
    private static final int SAMPLE_FILES = 12;

    interface Log {
        void line(Object line);
    }

    private final Context context;
    private final Log log;
    private final SharedPreferences prefs;

    PackProbe(Context context, Log log, SharedPreferences prefs) {
        this.context = context;
        this.log = log;
        this.prefs = prefs;
    }

    /** The folder picker, opening at the test folder or at DCIM. */
    static Intent pickTree(boolean testFolder) {
        Intent pick = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
        pick.addFlags(READ_WRITE | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        pick.putExtra(
                DocumentsContract.EXTRA_INITIAL_URI,
                DocumentsContract.buildDocumentUri(
                        EXTERNAL_STORAGE,
                        testFolder ? TEST_TREE : "primary:" + Environment.DIRECTORY_DCIM));
        return pick;
    }

    private static final class Doc {
        final String id;
        final String mime;
        final long size;
        final long flags;

        Doc(String id, String mime, long size, long flags) {
            this.id = id;
            this.mime = mime == null ? "" : mime;
            this.size = size;
            this.flags = flags;
        }
    }

    private static final class Listing {
        final List<Doc> files = new ArrayList<>();
        int folders;
        long bytes;
        long ms;
        int deletable;
        int images;
        int videos;
    }

    private static long now() {
        return SystemClock.elapsedRealtime();
    }

    private static long microsEach(long ms, int count) {
        return count == 0 ? 0 : ms * 1000 / count;
    }

    private static String treeId(Uri tree) {
        try {
            return DocumentsContract.getTreeDocumentId(tree);
        } catch (IllegalArgumentException error) {
            return "";
        }
    }

    /** Every file under the tree, folders walked one query each. */
    private Listing list(Uri tree) {
        ContentResolver resolver = context.getContentResolver();
        Listing listing = new Listing();
        String[] columns = {
            Document.COLUMN_DOCUMENT_ID,
            Document.COLUMN_MIME_TYPE,
            Document.COLUMN_SIZE,
            Document.COLUMN_FLAGS,
        };
        long start = now();
        List<String> folders = new ArrayList<>();
        folders.add(treeId(tree));
        while (!folders.isEmpty()) {
            String folder = folders.remove(folders.size() - 1);
            Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, folder);
            try (Cursor cursor = resolver.query(children, columns, null, null, null)) {
                while (cursor != null && cursor.moveToNext()) {
                    String id = cursor.getString(0);
                    String mime = cursor.getString(1);
                    if (Document.MIME_TYPE_DIR.equals(mime)) {
                        listing.folders++;
                        folders.add(id);
                        continue;
                    }
                    Doc doc = new Doc(id, mime, cursor.isNull(2) ? 0 : cursor.getLong(2), cursor.getLong(3));
                    listing.files.add(doc);
                    listing.bytes += doc.size;
                    listing.deletable += (doc.flags & Document.FLAG_SUPPORTS_DELETE) != 0 ? 1 : 0;
                    listing.images += doc.mime.startsWith("image/") ? 1 : 0;
                    listing.videos += doc.mime.startsWith("video/") ? 1 : 0;
                }
            }
        }
        listing.ms = now() - start;
        return listing;
    }

    private Json listed(String check, Uri tree, Listing listing) {
        return new Json(check)
                .ok(!listing.files.isEmpty())
                .str("authority", tree.getAuthority())
                .str("tree", treeId(tree))
                .num("files", listing.files.size())
                .num("folders", listing.folders)
                .num("bytes", listing.bytes)
                .num("images", listing.images)
                .num("videos", listing.videos)
                .num("supports_delete", listing.deletable)
                .num("ms", listing.ms)
                .num("us_per_file", microsEach(listing.ms, listing.files.size()));
    }

    private Uri document(Uri tree, Doc doc) {
        return DocumentsContract.buildDocumentUriUsingTree(tree, doc.id);
    }

    private static String stat(StructStat st) {
        return st.st_ino + ":" + st.st_size + ":" + st.st_mtime;
    }

    // ---- step 7: the test folder ---------------------------------------------

    /**
     * Worker thread. Everything Pack does to a source, on the test folder
     * only: list, read by path, open each file, copy them into one file in
     * Download/ and compare, delete through the grant, and watch the space
     * come back. One file is kept for the check after a reboot.
     */
    void testFolder(Uri tree) {
        String id = treeId(tree);
        if (!TEST_TREE.equals(id)) {
            log.line(new Json("pack_tree").ok(false).str("tree", id)
                    .str("err", "not " + TEST_TREE + "; this step only works on the test folder"));
            return;
        }
        ContentResolver resolver = context.getContentResolver();
        try {
            resolver.takePersistableUriPermission(tree, READ_WRITE);
            log.line(new Json("pack_tree").ok().str("tree", id)
                    .num("persisted_grants", resolver.getPersistedUriPermissions().size()));
        } catch (Exception error) {
            log.line(new Json("pack_tree").fail(error).str("tree", id));
            return;
        }
        prefs.edit().putString(SAVED_TREE, tree.toString()).apply();

        Listing listing = list(tree);
        log.line(listed("pack_list", tree, listing));
        if (listing.files.size() < 3) {
            log.line(new Json("pack_checks").skipped("the test folder holds fewer than 3 files"));
            return;
        }
        File folder = new File(
                Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DCIM), FOLDER);
        pathAccess(folder, listing);
        openEach(tree, listing);
        storeCopy(tree, listing);
        createByPath(folder);
        deleteAll(tree, listing, folder);
    }

    /**
     * Does the grant open the folder to plain paths too? The last file is
     * the one unlinked, so the rest stay for the steps after.
     */
    private void pathAccess(File folder, Listing listing) {
        String[] names = folder.list();
        log.line(new Json("pack_path_list")
                .ok(names != null)
                .str("path", folder.getPath())
                .num("names", names == null ? -1 : names.length));
        String first = new File(folder, firstName(listing)).getPath();
        try {
            StructStat st = Os.stat(first);
            log.line(new Json("pack_path_stat").ok().num("size", st.st_size));
        } catch (ErrnoException error) {
            log.line(new Json("pack_path_stat").fail(error));
        }
        try {
            FileDescriptor fd = Os.open(first, OsConstants.O_RDONLY, 0);
            byte[] buf = new byte[4096];
            int read = Os.read(fd, buf, 0, buf.length);
            Os.close(fd);
            log.line(new Json("pack_path_read").ok().num("bytes", read));
        } catch (ErrnoException | IOException error) {
            log.line(new Json("pack_path_read").fail(error));
        }
        Doc last = listing.files.get(listing.files.size() - 1);
        String lastPath = new File(folder, nameOf(last)).getPath();
        try {
            Os.remove(lastPath);
            listing.files.remove(listing.files.size() - 1);
            listing.bytes -= last.size;
            log.line(new Json("pack_path_unlink").ok());
        } catch (ErrnoException error) {
            log.line(new Json("pack_path_unlink").fail(error));
        }
    }

    /** External storage's document IDs are "primary:<path>"; the name is the last part. */
    private static String nameOf(Doc doc) {
        return doc.id.substring(doc.id.lastIndexOf('/') + 1);
    }

    private static String firstName(Listing listing) {
        return nameOf(listing.files.get(0));
    }

    /**
     * Opens every file "r" through the grant, as Pack hands a batch to the
     * engine, and reads its identity. The first file is opened again to see
     * the identity does not change between opens.
     */
    private void openEach(Uri tree, Listing listing) {
        ContentResolver resolver = context.getContentResolver();
        long start = now();
        int opened = 0;
        String firstError = "";
        String firstStat = null;
        for (Doc doc : listing.files) {
            try (ParcelFileDescriptor pfd = resolver.openFileDescriptor(document(tree, doc), "r")) {
                StructStat st = Os.fstat(pfd.getFileDescriptor());
                if (firstStat == null) {
                    firstStat = stat(st);
                }
                opened++;
            } catch (Exception error) {
                if (firstError.isEmpty()) {
                    firstError = error.getClass().getSimpleName() + ": " + error.getMessage();
                }
            }
        }
        long ms = now() - start;
        log.line(new Json("pack_open")
                .ok(opened == listing.files.size())
                .num("files", listing.files.size())
                .num("opened", opened)
                .num("ms", ms)
                .num("us_per_file", microsEach(ms, opened))
                .str("first_error", firstError));
        try (ParcelFileDescriptor pfd =
                resolver.openFileDescriptor(document(tree, listing.files.get(0)), "r")) {
            String again = stat(Os.fstat(pfd.getFileDescriptor()));
            log.line(new Json("pack_identity_reopen").ok(again.equals(firstStat))
                    .flag("ino_size_mtime_same", again.equals(firstStat)));
        } catch (Exception error) {
            log.line(new Json("pack_identity_reopen").fail(error));
        }
    }

    private static void readFully(FileDescriptor fd, byte[] buf, long at, int len) throws Exception {
        int done = 0;
        while (done < len) {
            int n = Os.pread(fd, buf, done, len - done, at + done);
            if (n <= 0) {
                throw new IOException("short read at " + (at + done));
            }
            done += n;
        }
    }

    /**
     * The I/O a stored pack does, without the engine: every file read
     * through its descriptor and appended to one file in Download/ by path,
     * that file flushed, then each part read back and compared with its
     * source read again. Not a ZIP; the speed of the reads and writes only.
     */
    private void storeCopy(Uri tree, Listing listing) {
        ContentResolver resolver = context.getContentResolver();
        File dir = new File(
                Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS),
                "hatchzip-probe-app");
        File archive = new File(dir, "pack-probe.bin");
        byte[] buf = new byte[1 << 20];
        byte[] other = new byte[1 << 20];
        long bytes = 0;
        long writeMs;
        long syncMs;
        long verifyMs;
        boolean same = true;
        try {
            if (!dir.isDirectory() && !dir.mkdirs()) {
                throw new IOException("could not make " + dir);
            }
            long start = now();
            try (FileOutputStream out = new FileOutputStream(archive)) {
                for (Doc doc : listing.files) {
                    try (ParcelFileDescriptor pfd =
                            resolver.openFileDescriptor(document(tree, doc), "r")) {
                        FileDescriptor fd = pfd.getFileDescriptor();
                        long size = Os.fstat(fd).st_size;
                        for (long at = 0; at < size; at += buf.length) {
                            int len = (int) Math.min(buf.length, size - at);
                            readFully(fd, buf, at, len);
                            out.write(buf, 0, len);
                        }
                        bytes += size;
                    }
                }
                writeMs = now() - start;
                long syncStart = now();
                out.getFD().sync();
                syncMs = now() - syncStart;
            }
            long verifyStart = now();
            FileDescriptor back = Os.open(archive.getPath(), OsConstants.O_RDONLY, 0);
            try {
                long offset = 0;
                for (Doc doc : listing.files) {
                    try (ParcelFileDescriptor pfd =
                            resolver.openFileDescriptor(document(tree, doc), "r")) {
                        FileDescriptor fd = pfd.getFileDescriptor();
                        long size = Os.fstat(fd).st_size;
                        for (long at = 0; at < size; at += buf.length) {
                            int len = (int) Math.min(buf.length, size - at);
                            readFully(fd, buf, at, len);
                            readFully(back, other, offset + at, len);
                            same &= Arrays.equals(
                                    Arrays.copyOf(buf, len), Arrays.copyOf(other, len));
                        }
                        offset += size;
                    }
                }
            } finally {
                Os.close(back);
            }
            verifyMs = now() - verifyStart;
            long totalMs = writeMs + syncMs + verifyMs;
            log.line(new Json("pack_store_copy")
                    .ok(same)
                    .num("files", listing.files.size())
                    .num("bytes", bytes)
                    .num("write_ms", writeMs)
                    .num("sync_ms", syncMs)
                    .num("verify_ms", verifyMs)
                    .num("mib_per_s_x100", totalMs == 0 ? 0 : bytes * 100 * 1000 / totalMs >> 20)
                    .flag("content_ok", same));
        } catch (Exception error) {
            log.line(new Json("pack_store_copy").fail(error).num("bytes", bytes));
        } finally {
            if (archive.exists() && !archive.delete()) {
                log.line(new Json("pack_store_copy_cleanup").ok(false).str("path", archive.getPath()));
            }
        }
    }

    /**
     * Which files the app may create by path in a DCIM folder with no
     * permission, which decides where a restore can put files back.
     */
    private void createByPath(File folder) {
        String[] names = {
            "probe-create.jpg", "probe-create.heic", "probe-create.mp4", "probe-create.png",
            "probe-create.json", "probe-create.txt", "probe-create.bin", ".nomedia",
        };
        Json line = new Json("pack_create_by_path").ok();
        for (String name : names) {
            String path = new File(folder, name).getPath();
            String key = name.replace("probe-create.", "").replace(".", "dot_");
            try {
                FileDescriptor fd = Os.open(path,
                        OsConstants.O_CREAT | OsConstants.O_EXCL | OsConstants.O_WRONLY, 0644);
                Os.close(fd);
                line.num(key, 0);
                try {
                    Os.remove(path);
                } catch (ErrnoException error) {
                    line.num(key + "_remove_errno", error.errno);
                }
            } catch (ErrnoException error) {
                line.num(key, error.errno);
            }
        }
        log.line(line.str("note", "0 means created, otherwise the errno"));
    }

    /**
     * Deletes every file but the first through the grant, as Pack removes a
     * committed batch, and watches statvfs until the space comes back.
     */
    private void deleteAll(Uri tree, Listing listing, File folder) {
        ContentResolver resolver = context.getContentResolver();
        Doc kept = listing.files.get(0);
        try (ParcelFileDescriptor pfd = resolver.openFileDescriptor(document(tree, kept), "r")) {
            prefs.edit()
                    .putString(SAVED_KEPT, kept.id)
                    .putString(SAVED_KEPT_STAT, stat(Os.fstat(pfd.getFileDescriptor())))
                    .apply();
        } catch (Exception error) {
            log.line(new Json("pack_kept").fail(error));
        }
        StatFs fs = new StatFs(folder.getPath());
        long before = fs.getAvailableBytes();
        long start = now();
        int deleted = 0;
        long deletedBytes = 0;
        String firstError = "";
        for (Doc doc : listing.files.subList(1, listing.files.size())) {
            try {
                if (DocumentsContract.deleteDocument(resolver, document(tree, doc))) {
                    deleted++;
                    deletedBytes += doc.size;
                }
            } catch (Exception error) {
                if (firstError.isEmpty()) {
                    firstError = error.getClass().getSimpleName() + ": " + error.getMessage();
                }
            }
        }
        long ms = now() - start;
        long atOnce = new StatFs(folder.getPath()).getAvailableBytes() - before;
        long waited = 0;
        long freed = atOnce;
        while (freed < deletedBytes * 9 / 10 && waited < 10_000) {
            SystemClock.sleep(250);
            waited += 250;
            freed = new StatFs(folder.getPath()).getAvailableBytes() - before;
        }
        log.line(new Json("pack_delete")
                .ok(deleted == listing.files.size() - 1)
                .num("files", listing.files.size() - 1)
                .num("deleted", deleted)
                .num("deleted_bytes", deletedBytes)
                .num("ms", ms)
                .num("us_per_file", microsEach(ms, deleted))
                .str("first_error", firstError));
        log.line(new Json("pack_space_freed")
                .ok(freed >= deletedBytes * 9 / 10)
                .num("deleted_bytes", deletedBytes)
                .num("freed_at_once", atOnce)
                .num("freed", freed)
                .num("waited_ms", waited)
                .str("note", "statvfs moves with anything else writing; a small folder is noise"));
        String[] left = folder.list();
        log.line(new Json("pack_left_by_path")
                .ok()
                .num("names", left == null ? -1 : left.length)
                .num("trashed", left == null ? -1 : countPrefix(left, ".trashed-")));
    }

    private static int countPrefix(String[] names, String prefix) {
        int n = 0;
        for (String name : names) {
            n += name.startsWith(prefix) ? 1 : 0;
        }
        return n;
    }

    // ---- after a reboot, and cleaning up ---------------------------------------

    /** Worker thread. Does the tree grant hold, and is the kept file the same file? */
    void reopenKept() {
        String saved = prefs.getString(SAVED_TREE, null);
        String keptId = prefs.getString(SAVED_KEPT, null);
        if (saved == null || keptId == null) {
            log.line(new Json("pack_kept_reopen").skipped("no pack test ran yet"));
            return;
        }
        Uri tree = Uri.parse(saved);
        boolean held = false;
        for (UriPermission grant : context.getContentResolver().getPersistedUriPermissions()) {
            held |= grant.getUri().equals(tree) && grant.isWritePermission();
        }
        Uri kept = DocumentsContract.buildDocumentUriUsingTree(tree, keptId);
        try (ParcelFileDescriptor pfd = context.getContentResolver().openFileDescriptor(kept, "r")) {
            String now = stat(Os.fstat(pfd.getFileDescriptor()));
            boolean same = now.equals(prefs.getString(SAVED_KEPT_STAT, ""));
            log.line(new Json("pack_kept_reopen").ok(same).flag("tree_grant_held", held)
                    .flag("ino_size_mtime_same", same));
        } catch (Exception error) {
            log.line(new Json("pack_kept_reopen").fail(error).flag("tree_grant_held", held));
        }
    }

    /** Worker thread. Deletes the kept file and the test folder, and gives the grant back. */
    void cleanup() {
        String saved = prefs.getString(SAVED_TREE, null);
        if (saved == null) {
            return;
        }
        ContentResolver resolver = context.getContentResolver();
        Uri tree = Uri.parse(saved);
        Json line = new Json("pack_cleanup");
        try {
            Listing listing = list(tree);
            int deleted = 0;
            for (Doc doc : listing.files) {
                deleted += DocumentsContract.deleteDocument(resolver, document(tree, doc)) ? 1 : 0;
            }
            line.num("files_deleted", deleted);
            line.flag("folder_deleted", DocumentsContract.deleteDocument(resolver,
                    DocumentsContract.buildDocumentUriUsingTree(tree, treeId(tree))));
        } catch (Exception error) {
            line.str("err", error.getClass().getSimpleName() + ": " + error.getMessage());
        }
        try {
            resolver.releasePersistableUriPermission(tree, READ_WRITE);
        } catch (Exception ignored) {
            // Deleting the folder may already have dropped it.
        }
        prefs.edit().remove(SAVED_TREE).remove(SAVED_KEPT).remove(SAVED_KEPT_STAT).apply();
        log.line(line.ok().num("persisted_grants", resolver.getPersistedUriPermissions().size()));
    }

    // ---- step 8: a real folder, read only ---------------------------------------

    /**
     * Worker thread. Lists a folder of real photos and videos through the
     * grant, and deflates a sample of them to see what compressing would
     * save. Reads only; no name leaves the phone. The grant is not kept.
     */
    void realFolder(Uri tree) {
        Listing listing = list(tree);
        log.line(listed("pack_real_list", tree, listing));
        Map<String, long[]> kinds = new LinkedHashMap<>();
        kinds.put("jpeg", new long[4]);
        kinds.put("heic", new long[4]);
        kinds.put("mp4", new long[4]);
        ContentResolver resolver = context.getContentResolver();
        byte[] buf = new byte[1 << 20];
        byte[] sink = new byte[1 << 20];
        for (Doc doc : listing.files) {
            String kind = doc.mime.equals("image/jpeg") ? "jpeg"
                    : doc.mime.equals("image/heic") || doc.mime.equals("image/heif") ? "heic"
                    : doc.mime.equals("video/mp4") ? "mp4" : null;
            // [files, bytes in, bytes out, ms]
            long[] k = kind == null ? null : kinds.get(kind);
            if (k == null || k[0] >= SAMPLE_FILES || k[1] >= SAMPLE_KIND) {
                continue;
            }
            Deflater deflater = new Deflater(6, true);
            long start = now();
            try (ParcelFileDescriptor pfd = resolver.openFileDescriptor(document(tree, doc), "r")) {
                FileDescriptor fd = pfd.getFileDescriptor();
                long size = Math.min(Os.fstat(fd).st_size, SAMPLE_FILE);
                for (long at = 0; at < size; at += buf.length) {
                    int len = (int) Math.min(buf.length, size - at);
                    readFully(fd, buf, at, len);
                    deflater.setInput(buf, 0, len);
                    while (!deflater.needsInput()) {
                        k[2] += deflater.deflate(sink);
                    }
                }
                deflater.finish();
                while (!deflater.finished()) {
                    k[2] += deflater.deflate(sink);
                }
                k[0]++;
                k[1] += size;
            } catch (Exception error) {
                log.line(new Json("pack_real_deflate").fail(error).str("kind", kind));
            } finally {
                deflater.end();
                k[3] += now() - start;
            }
        }
        for (Map.Entry<String, long[]> e : kinds.entrySet()) {
            long[] k = e.getValue();
            log.line(new Json("pack_real_deflate")
                    .ok(k[0] > 0)
                    .str("kind", e.getKey())
                    .num("files", k[0])
                    .num("bytes", k[1])
                    .num("deflated", k[2])
                    .num("saved_pct_x100", k[1] == 0 ? 0 : (k[1] - k[2]) * 10000 / k[1])
                    .num("ms", k[3])
                    .str("note", "deflate level 6, raw; at most 64 MiB of a file, 256 MiB a kind"));
        }
    }
}
