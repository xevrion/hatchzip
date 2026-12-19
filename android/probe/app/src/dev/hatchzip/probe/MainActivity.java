package dev.hatchzip.probe;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.UriPermission;
import android.database.Cursor;
import android.graphics.Typeface;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.os.StatFs;
import android.os.SystemClock;
import android.os.storage.StorageManager;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import android.provider.MediaStore;
import android.provider.Settings;
import android.system.Os;
import android.system.OsConstants;
import android.util.Log;
import android.view.View;
import android.view.ViewGroup;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * The whole probe app: a few buttons and a log. Each button answers one
 * question about what Android lets an app do to files without All files
 * access. Every answer is one JSON line, shown here and written to logcat
 * under one tag, so `adb logcat -s HatchZipProbe` collects them.
 *
 * Started with extras (auto, auto_pick, auto_pack, auto_grants, auto_delete) it runs
 * the same steps without taps, which is how the emulator job in CI uses it.
 */
public final class MainActivity extends Activity {
    static final String TAG = "HatchZipProbe";

    private static final int PICK_ONE = 1;
    private static final int PICK_MANY = 2;
    private static final int PICK_PACK = 3;
    private static final int PICK_REAL = 4;
    private static final int READ_WRITE =
            Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION;
    /** The folder the app makes for itself in Download/. */
    private static final String FOLDER = "hatchzip-probe-app";
    private static final String EXTERNAL_STORAGE = "com.android.externalstorage.documents";
    private static final String SAVED_URI = "uri";
    /** More than any limit on persisted grants Android has had (128, then 512). */
    private static final int GRANT_FILES = 600;

    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final StringBuilder logText = new StringBuilder();
    private final List<Button> buttons = new ArrayList<>();
    private TextView logView;
    private ScrollView logScroll;
    private SharedPreferences prefs;

    private int largeMb;
    private int smallFiles;
    private String autoPick;
    private boolean autoGrants;
    private boolean autoDelete;
    private boolean autoFlush;
    private boolean autoPack;
    private PackProbe pack;
    private boolean automatic;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        prefs = getSharedPreferences("probe", MODE_PRIVATE);
        Intent intent = getIntent();
        largeMb = intent.getIntExtra("large_mb", 64);
        smallFiles = intent.getIntExtra("small_files", 2000);
        boolean auto = intent.getBooleanExtra("auto", false);
        autoPick = intent.getStringExtra("auto_pick");
        autoGrants = intent.getBooleanExtra("auto_grants", false);
        autoDelete = intent.getBooleanExtra("auto_delete", false);
        autoFlush = intent.getBooleanExtra("auto_flush", false);
        autoPack = intent.getBooleanExtra("auto_pack", false);
        automatic = auto || autoPick != null || autoGrants || autoDelete || autoFlush || autoPack;
        pack = new PackProbe(this, this::log, prefs);

        buildScreen();
        log(device());
        if (automatic) {
            submit(() -> {
                if (auto) {
                    folderChecks();
                }
                if (autoFlush) {
                    flushBench();
                }
                if (autoPick != null) {
                    ui.post(this::pickDocument);
                } else if (autoPack) {
                    ui.post(this::pickPackFolder);
                } else {
                    finishAutomatic();
                }
            });
        }
    }

    @Override
    protected void onDestroy() {
        worker.shutdown();
        super.onDestroy();
    }

    // ---- screen ----------------------------------------------------------

    private void buildScreen() {
        int pad = (int) (12 * getResources().getDisplayMetrics().density);
        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setFitsSystemWindows(true);

        LinearLayout column = new LinearLayout(this);
        column.setOrientation(LinearLayout.VERTICAL);
        column.setPadding(pad, pad, pad, pad);
        TextView warning = new TextView(this);
        warning.setText(
                "A measuring tool, not the HatchZip app. Step 2 overwrites the file you pick"
                        + " and leaves it empty, so pick only a throwaway file. Step 7 deletes the"
                        + " files in DCIM/" + PackProbe.FOLDER + " and refuses any other folder.");
        column.addView(warning);
        button(column, "1. Folder checks", () -> submit(this::folderChecks));
        button(column, "2. Pick a throwaway file", this::pickDocument);
        button(column, "3. Check grants", () -> submit(() -> {
            grantsCheck();
            pack.reopenKept();
        }));
        button(column, "4. Delete the picked file", () -> submit(() -> {
            deleteDocument();
            pack.cleanup();
        }));
        button(column, "5. Grant limit (optional)", this::grantLimit);
        button(column, "6. Flush speed", () -> submit(this::flushBench));
        button(column, "7. Pack checks (test folder)", this::pickPackFolder);
        button(column, "8. Read a photo folder (read only)", this::pickRealFolder);
        button(column, "Copy log", this::copyLog);
        button(column, "Share log", this::shareLog);
        ScrollView top = new ScrollView(this);
        top.addView(column);
        root.addView(top, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));

        logView = new TextView(this);
        logView.setTypeface(Typeface.MONOSPACE);
        logView.setTextSize(10);
        logView.setTextIsSelectable(true);
        logView.setPadding(pad, pad, pad, pad);
        logScroll = new ScrollView(this);
        logScroll.addView(logView);
        root.addView(
                logScroll, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));
        setContentView(root);
    }

    private void button(LinearLayout column, String label, Runnable action) {
        Button button = new Button(this);
        button.setText(label);
        button.setAllCaps(false);
        button.setOnClickListener(view -> action.run());
        column.addView(button);
        buttons.add(button);
    }

    /** Any thread. One line to the screen and one to logcat. */
    private void log(Object line) {
        String text = line.toString();
        Log.i(TAG, text);
        ui.post(() -> {
            logText.append(text).append('\n');
            logView.append(text + "\n");
            logScroll.post(() -> logScroll.fullScroll(View.FOCUS_DOWN));
        });
    }

    /** Runs a step off the main thread, one at a time, with the buttons off. */
    private void submit(Runnable step) {
        ui.post(() -> setBusy(true));
        worker.execute(() -> {
            try {
                step.run();
            } catch (Throwable error) {
                log(new Json("unexpected").fail(error));
            } finally {
                ui.post(() -> setBusy(false));
            }
        });
    }

    private void setBusy(boolean busy) {
        for (Button button : buttons) {
            button.setEnabled(!busy);
        }
    }

    private void copyLog() {
        ClipboardManager clipboard = getSystemService(ClipboardManager.class);
        clipboard.setPrimaryClip(ClipData.newPlainText("HatchZip probe log", logText.toString()));
    }

    private void shareLog() {
        Intent send = new Intent(Intent.ACTION_SEND);
        send.setType("text/plain");
        send.putExtra(Intent.EXTRA_SUBJECT, "HatchZip probe log");
        send.putExtra(Intent.EXTRA_TEXT, logText.toString());
        startActivity(Intent.createChooser(send, "Share log"));
    }

    // ---- what is this device ----------------------------------------------

    private Json device() {
        Json line = new Json("device")
                .ok()
                .str("manufacturer", Build.MANUFACTURER)
                .str("model", Build.MODEL)
                .str("device", Build.DEVICE)
                .str("release", Build.VERSION.RELEASE)
                .num("sdk", Build.VERSION.SDK_INT)
                .str("security_patch", Build.VERSION.SECURITY_PATCH)
                .str("abis", String.join(",", Build.SUPPORTED_ABIS))
                .num("target_sdk", getApplicationInfo().targetSdkVersion)
                .num("uptime_ms", SystemClock.elapsedRealtime())
                .num(
                        "boot_count",
                        Settings.Global.getInt(getContentResolver(), Settings.Global.BOOT_COUNT, -1))
                .flag("all_files_access", Environment.isExternalStorageManager())
                .flag("legacy_storage", Environment.isExternalStorageLegacy());
        try {
            line.num("page_size", Os.sysconf(OsConstants._SC_PAGESIZE));
        } catch (RuntimeException ignored) {
            // Not worth failing the line for.
        }
        return line;
    }

    // ---- the native checks -------------------------------------------------

    /**
     * Runs one hatchzip-probe command line inside this process. The
     * arguments go in through one pipe and the result lines come back
     * through another, read as they are written so a long run shows progress.
     */
    private void runNative(String... args) {
        try {
            ParcelFileDescriptor[] argPipe = ParcelFileDescriptor.createPipe();
            ParcelFileDescriptor[] outPipe = ParcelFileDescriptor.createPipe();
            try (OutputStream out = new ParcelFileDescriptor.AutoCloseOutputStream(argPipe[1])) {
                out.write(String.join("\n", args).getBytes(StandardCharsets.UTF_8));
            }
            Thread reader = new Thread(() -> {
                try (BufferedReader in = new BufferedReader(new InputStreamReader(
                        new ParcelFileDescriptor.AutoCloseInputStream(outPipe[0]),
                        StandardCharsets.UTF_8))) {
                    String line;
                    while ((line = in.readLine()) != null) {
                        log(line);
                    }
                } catch (IOException error) {
                    log(new Json("native_output").fail(error));
                }
            });
            reader.start();
            int code;
            try {
                code = Native.run(argPipe[0].getFd(), outPipe[1].getFd());
            } finally {
                argPipe[0].close();
                outPipe[1].close();
            }
            reader.join();
            if (code != 0) {
                log(new Json("native_exit").ok(false).num("code", code).str("command", args[0]));
            }
        } catch (IOException | InterruptedException error) {
            log(new Json("native_run").fail(error));
        }
    }

    private String[] sizes(String... args) {
        List<String> all = new ArrayList<>(Arrays.asList(args));
        all.add("--large-mb");
        all.add(String.valueOf(largeMb));
        all.add("--small-files");
        all.add(String.valueOf(smallFiles));
        return all.toArray(new String[0]);
    }

    // ---- step 1: folders the app may write by path --------------------------

    private File downloadFolder() {
        return new File(
                Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS),
                FOLDER);
    }

    /**
     * Can an app create a folder of its own in Download/ by plain path and
     * work in it like an extractor's output folder, with no permission? The
     * same checks then run in the app's private folder, where a journal
     * would live, and in its folder under Android/data.
     */
    private void folderChecks() {
        File folder = downloadFolder();
        boolean existed = folder.isDirectory();
        boolean made = existed || folder.mkdirs();
        log(new Json("download_mkdir")
                .ok(made)
                .str("path", folder.getPath())
                .flag("existed", existed));
        mediaStore();
        // The MediaStore insert above creates the folder where mkdirs could not.
        if (folder.isDirectory()) {
            runNative(sizes("run", "--dir", folder.getPath(), "--label", "app-download"));
            space("space_download", folder);
        } else {
            log(new Json("download_folder").skipped("no folder in Download/ to run in"));
        }

        runNative(sizes(
                "run",
                "--dir",
                new File(getFilesDir(), "hatchzip-probe").getPath(),
                "--label",
                "app-private"));
        space("space_private", getFilesDir());

        File external = getExternalFilesDir(null);
        if (external != null) {
            runNative(
                    "run",
                    "--dir",
                    new File(external, "hatchzip-probe").getPath(),
                    "--label",
                    "app-external",
                    "--large-mb",
                    "1",
                    "--no-bench");
        }
        log(new Json("folder_checks_done").ok());
    }

    /**
     * How fast many files can be made durable, flushed in the ways the
     * engine could flush them, in the app's folder in Download/ (through
     * FUSE) and in its private folder (no FUSE). Several minutes on a phone.
     */
    private void flushBench() {
        File folder = downloadFolder();
        if (folder.isDirectory() || folder.mkdirs()) {
            runNative("flush-bench", "--dir", folder.getPath(), "--label", "app-download");
        } else {
            log(new Json("flush_download").skipped("no folder in Download/ to run in"));
        }
        runNative(
                "flush-bench",
                "--dir",
                new File(getFilesDir(), "hatchzip-probe").getPath(),
                "--label",
                "app-private");
        log(new Json("flush_bench_done").ok());
    }

    /**
     * The documented way to put a file in Download/: insert it through
     * MediaStore. Reports whether the file is then reachable by path too,
     * and runs the descriptor checks on the descriptor MediaStore hands out.
     */
    private void mediaStore() {
        ContentResolver resolver = getContentResolver();
        ContentValues values = new ContentValues();
        values.put(MediaStore.MediaColumns.DISPLAY_NAME, "hatchzip-probe-mediastore.bin");
        values.put(MediaStore.MediaColumns.MIME_TYPE, "application/octet-stream");
        values.put(
                MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/" + FOLDER);
        Uri uri = null;
        try {
            uri = resolver.insert(
                    MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY), values);
            if (uri == null) {
                throw new IOException("insert returned nothing");
            }
            String path = column(uri, MediaStore.MediaColumns.DATA);
            File file = path == null ? null : new File(path);
            log(new Json("mediastore_insert")
                    .ok()
                    .str("uri", uri.toString())
                    .str("path", path)
                    .flag("path_exists", file != null && file.exists())
                    .flag("path_writable", file != null && file.canWrite()));
            try (ParcelFileDescriptor descriptor = resolver.openFileDescriptor(uri, "rw")) {
                if (descriptor == null) {
                    throw new IOException("the provider returned no descriptor");
                }
                log(new Json("mediastore_open_rw").ok());
                runNative(
                        "fd",
                        "--fd",
                        String.valueOf(descriptor.getFd()),
                        "--label",
                        "mediastore",
                        "--destructive",
                        "--large-mb",
                        String.valueOf(largeMb));
            }
            // The same question once the file has been opened and written.
            log(new Json("mediastore_path_after_open")
                    .ok()
                    .flag("path_exists", file != null && file.exists())
                    .flag("path_writable", file != null && file.canWrite()));
        } catch (Exception error) {
            log(new Json("mediastore_insert").fail(error));
        } finally {
            if (uri != null) {
                try {
                    log(new Json("mediastore_delete")
                            .ok()
                            .num("rows", resolver.delete(uri, null, null)));
                } catch (Exception error) {
                    log(new Json("mediastore_delete").fail(error));
                }
            }
        }
    }

    /**
     * Free space two ways: what statvfs says is free now, and what Android
     * says it could make available by deleting caches.
     */
    private void space(String check, File folder) {
        try {
            StorageManager storage = getSystemService(StorageManager.class);
            UUID volume = storage.getUuidForPath(folder);
            StatFs stat = new StatFs(folder.getPath());
            long allocatable = storage.getAllocatableBytes(volume);
            log(new Json(check)
                    .ok()
                    .str("path", folder.getPath())
                    .str("volume", volume.toString())
                    .num("allocatable_bytes", allocatable)
                    .num("statfs_available_bytes", stat.getAvailableBytes())
                    .num("statfs_free_bytes", stat.getFreeBytes())
                    .num("statfs_total_bytes", stat.getTotalBytes())
                    .num("usable_space", folder.getUsableSpace())
                    .num("allocatable_minus_available", allocatable - stat.getAvailableBytes())
                    .num("cache_quota_bytes", storage.getCacheQuotaBytes(volume)));
        } catch (Exception error) {
            log(new Json(check).fail(error));
        }
    }

    // ---- step 2: a document from the picker ---------------------------------

    private void pickDocument() {
        Intent pick = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        pick.addCategory(Intent.CATEGORY_OPENABLE);
        pick.setType("*/*");
        pick.addFlags(READ_WRITE | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        pick.putExtra(
                DocumentsContract.EXTRA_INITIAL_URI,
                DocumentsContract.buildDocumentUri(EXTERNAL_STORAGE, "primary:Download"));
        startActivityForResult(pick, PICK_ONE);
    }

    @Override
    protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request == PICK_MANY) {
            grantLimitPicked(result == RESULT_OK ? data : null);
            return;
        }
        if (request == PICK_PACK || request == PICK_REAL) {
            treePicked(request, result == RESULT_OK && data != null ? data.getData() : null);
            return;
        }
        if (request != PICK_ONE) {
            return;
        }
        Uri uri = result == RESULT_OK && data != null ? data.getData() : null;
        if (uri == null) {
            log(new Json("picked").skipped("nothing was picked"));
            if (automatic) {
                submit(this::finishAutomatic);
            }
            return;
        }
        String name = column(uri, Document.COLUMN_DISPLAY_NAME);
        String size = column(uri, Document.COLUMN_SIZE);
        log(describe(new Json("picked").ok(), uri).num("intent_flags", data.getFlags()));

        if (automatic) {
            // Unattended runs only ever empty the file they were told to.
            if (autoPick != null && autoPick.equals(name)) {
                submit(() -> {
                    documentChecks(uri);
                    finishAutomatic();
                });
            } else {
                log(new Json("picked_refused").ok(false).str("err", "not the file named in auto_pick"));
                submit(this::finishAutomatic);
            }
            return;
        }
        new AlertDialog.Builder(this)
                .setTitle("Empty this file?")
                .setMessage(name + " (" + size + " bytes) will be overwritten and left empty."
                        + " Continue only if it is a throwaway file.")
                .setPositiveButton("Overwrite it", (dialog, which) -> submit(() -> documentChecks(uri)))
                .setNegativeButton("Cancel", null)
                .show();
    }

    private String column(Uri uri, String column) {
        try (Cursor cursor =
                getContentResolver().query(uri, new String[] {column}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst() && !cursor.isNull(0)) {
                return cursor.getString(0);
            }
        } catch (Exception ignored) {
            // The caller reports the missing value.
        }
        return null;
    }

    /** Adds what the document's provider says about it. */
    private Json describe(Json line, Uri uri) {
        String flagsText = column(uri, Document.COLUMN_FLAGS);
        long flags = flagsText == null ? 0 : Long.parseLong(flagsText);
        String size = column(uri, Document.COLUMN_SIZE);
        return line.str("authority", uri.getAuthority())
                .str("uri", uri.toString())
                .str("name", column(uri, Document.COLUMN_DISPLAY_NAME))
                .str("mime", column(uri, Document.COLUMN_MIME_TYPE))
                .num("provider_size", size == null ? -1 : Long.parseLong(size))
                .num("document_flags", flags)
                .flag("supports_write", (flags & Document.FLAG_SUPPORTS_WRITE) != 0)
                .flag("supports_delete", (flags & Document.FLAG_SUPPORTS_DELETE) != 0);
    }

    private int persistedCount() {
        return getContentResolver().getPersistedUriPermissions().size();
    }

    /**
     * The main question: does a descriptor opened "rw" through the Storage
     * Access Framework, on a file this app did not create, accept ftruncate
     * and fallocate? The grant is persisted first, as a real run would.
     */
    private void documentChecks(Uri uri) {
        ContentResolver resolver = getContentResolver();
        try {
            resolver.takePersistableUriPermission(uri, READ_WRITE);
            log(new Json("take_persistable").ok().num("persisted_grants", persistedCount()));
        } catch (Exception error) {
            log(new Json("take_persistable").fail(error));
        }
        prefs.edit().putString(SAVED_URI, uri.toString()).apply();

        // "rw" and nothing else: "rwt" would empty the file on open, and
        // plain "w" may.
        try (ParcelFileDescriptor descriptor = resolver.openFileDescriptor(uri, "rw")) {
            if (descriptor == null) {
                throw new IOException("the provider returned no descriptor");
            }
            log(new Json("open_rw").ok().num("stat_size", descriptor.getStatSize()));
            runNative(
                    "fd",
                    "--fd",
                    String.valueOf(descriptor.getFd()),
                    "--label",
                    "saf",
                    "--destructive",
                    "--large-mb",
                    String.valueOf(largeMb));
        } catch (Exception error) {
            log(new Json("open_rw").fail(error));
        }
        // What the provider believes after the file was cut to nothing.
        log(describe(new Json("after_checks").ok(), uri));
    }

    // ---- step 3: does the grant last ------------------------------------------

    /**
     * Lists the persisted grants and opens the picked document again through
     * the saved one. Tapped again after a reboot, it shows whether the grant
     * survived, and its fstat line shows whether the inode number did.
     */
    private void grantsCheck() {
        log(device());
        ContentResolver resolver = getContentResolver();
        String saved = prefs.getString(SAVED_URI, null);
        boolean held = false;
        for (UriPermission grant : resolver.getPersistedUriPermissions()) {
            if (grant.getUri().toString().equals(saved)) {
                held = grant.isReadPermission() && grant.isWritePermission();
            }
        }
        log(new Json("persisted_grants")
                .ok()
                .num("count", persistedCount())
                .flag("picked_document_known", saved != null)
                .flag("picked_document_held", held));
        if (saved == null) {
            log(new Json("grant_reopen").skipped("no document was picked yet"));
            return;
        }
        try (ParcelFileDescriptor descriptor =
                resolver.openFileDescriptor(Uri.parse(saved), "rw")) {
            if (descriptor == null) {
                throw new IOException("the provider returned no descriptor");
            }
            log(new Json("grant_reopen").ok());
            runNative(
                    "fd",
                    "--fd",
                    String.valueOf(descriptor.getFd()),
                    "--label",
                    "saf-reopen",
                    "--write-probe");
        } catch (Exception error) {
            log(new Json("grant_reopen").fail(error));
        }
    }

    // ---- step 4: deleting what was emptied -----------------------------------

    /** How an emptied volume would go away without All files access. */
    private void deleteDocument() {
        ContentResolver resolver = getContentResolver();
        String saved = prefs.getString(SAVED_URI, null);
        if (saved == null) {
            log(new Json("delete_document").skipped("no document was picked yet"));
            return;
        }
        Uri uri = Uri.parse(saved);
        log(describe(new Json("delete_target").ok(), uri));
        try {
            log(new Json("delete_document").ok(DocumentsContract.deleteDocument(resolver, uri)));
        } catch (Exception error) {
            log(new Json("delete_document").fail(error));
        }
        try {
            resolver.releasePersistableUriPermission(uri, READ_WRITE);
        } catch (Exception ignored) {
            // Deleting the document may already have dropped the grant.
        }
        log(new Json("release_grant").ok().num("persisted_grants", persistedCount()));
        prefs.edit().remove(SAVED_URI).apply();
    }

    // ---- step 5: how many grants can be kept ----------------------------------

    private File grantFolder() {
        return new File(downloadFolder(), "grants");
    }

    /**
     * A split archive needs one persisted grant per volume, and Android caps
     * how many an app may hold. This makes more empty files than any known
     * cap, has the user pick them all, and counts how many grants stick.
     */
    private void grantLimit() {
        new AlertDialog.Builder(this)
                .setTitle("Grant limit")
                .setMessage("This makes " + GRANT_FILES + " empty files in Download/" + FOLDER
                        + "/grants and opens the picker there. Long-press one file, choose Select all"
                        + " from the menu, then Select. The files are deleted afterwards.")
                .setPositiveButton("Continue", (dialog, which) -> submit(() -> {
                    File folder = grantFolder();
                    int made = 0;
                    if (folder.isDirectory() || folder.mkdirs()) {
                        for (int i = 0; i < GRANT_FILES; i++) {
                            try {
                                File file = new File(folder, String.format("grant-%04d.bin", i));
                                made += file.exists() || file.createNewFile() ? 1 : 0;
                            } catch (IOException ignored) {
                                // Counted by its absence.
                            }
                        }
                    }
                    log(new Json("grant_files").ok(made == GRANT_FILES).num("made", made));
                    if (made > 0) {
                        ui.post(this::pickMany);
                    }
                }))
                .setNegativeButton("Cancel", null)
                .show();
    }

    private void pickMany() {
        Intent pick = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        pick.addCategory(Intent.CATEGORY_OPENABLE);
        pick.setType("*/*");
        pick.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        pick.addFlags(READ_WRITE | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        pick.putExtra(
                DocumentsContract.EXTRA_INITIAL_URI,
                DocumentsContract.buildDocumentUri(
                        EXTERNAL_STORAGE, "primary:Download/" + FOLDER + "/grants"));
        startActivityForResult(pick, PICK_MANY);
    }

    private void grantLimitPicked(Intent data) {
        List<Uri> picked = new ArrayList<>();
        if (data != null && data.getClipData() != null) {
            ClipData clip = data.getClipData();
            for (int i = 0; i < clip.getItemCount(); i++) {
                picked.add(clip.getItemAt(i).getUri());
            }
        } else if (data != null && data.getData() != null) {
            picked.add(data.getData());
        }
        submit(() -> {
            ContentResolver resolver = getContentResolver();
            int before = persistedCount();
            int taken = 0;
            String firstError = "";
            for (Uri uri : picked) {
                try {
                    resolver.takePersistableUriPermission(uri, READ_WRITE);
                    taken++;
                } catch (Exception error) {
                    if (firstError.isEmpty()) {
                        firstError = error.getClass().getSimpleName() + ": " + error.getMessage();
                    }
                }
            }
            // Android drops the oldest grants past its cap without an error,
            // so what counts is how many of ours are still listed.
            List<String> held = new ArrayList<>();
            for (UriPermission grant : resolver.getPersistedUriPermissions()) {
                held.add(grant.getUri().toString());
            }
            int kept = 0;
            for (Uri uri : picked) {
                kept += held.contains(uri.toString()) ? 1 : 0;
            }
            String saved = prefs.getString(SAVED_URI, null);
            log(new Json("grant_limit")
                    .ok(!picked.isEmpty())
                    .num("picked", picked.size())
                    .num("taken_without_error", taken)
                    .num("kept", kept)
                    .num("persisted_before", before)
                    .num("persisted_after", held.size())
                    .flag("earlier_grant_survived", saved != null && held.contains(saved))
                    .str("first_error", firstError));

            for (Uri uri : picked) {
                try {
                    resolver.releasePersistableUriPermission(uri, READ_WRITE);
                } catch (Exception ignored) {
                    // Already dropped by the cap.
                }
            }
            int deleted = 0;
            File[] files = grantFolder().listFiles();
            if (files != null) {
                for (File file : files) {
                    deleted += file.delete() ? 1 : 0;
                }
            }
            boolean folderGone = grantFolder().delete();
            log(new Json("grant_limit_cleanup")
                    .ok(folderGone)
                    .num("files_deleted", deleted)
                    .num("persisted_grants", persistedCount()));
        });
    }

    // ---- steps 7 and 8: Pack's questions ----------------------------------------

    private void pickPackFolder() {
        startActivityForResult(PackProbe.pickTree(true), PICK_PACK);
    }

    private void pickRealFolder() {
        startActivityForResult(PackProbe.pickTree(false), PICK_REAL);
    }

    private void treePicked(int request, Uri tree) {
        if (tree == null) {
            log(new Json(request == PICK_PACK ? "pack_tree" : "pack_real_list")
                    .skipped("no folder was picked"));
        } else if (request == PICK_PACK) {
            submit(() -> pack.testFolder(tree));
        } else {
            submit(() -> pack.realFolder(tree));
        }
        if (automatic) {
            submit(this::finishAutomatic);
        }
    }

    // ---- unattended runs -------------------------------------------------------

    /** Worker thread. The last steps of a run started with extras. */
    private void finishAutomatic() {
        if (autoGrants) {
            grantsCheck();
            pack.reopenKept();
        }
        if (autoDelete) {
            deleteDocument();
            pack.cleanup();
        }
        log(new Json("auto_done").ok());
    }
}
