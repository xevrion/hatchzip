package dev.hatchzip.app.testing;

import android.content.Context;
import android.net.Uri;
import android.provider.DocumentsContract;

import java.io.File;
import java.util.Random;

/**
 * Documents served by the test package, with content both sides can recompute.
 *
 * Java, as are the provider and GrantActivity: those run in the test
 * package's own process, and the test APK leaves out the Kotlin standard
 * library because the app it normally runs inside already has it.
 */
public final class TestDocuments {
    public static final String AUTHORITY = "dev.hatchzip.app.test.documents";
    public static final String ROOT_DOC = "root";
    private static final int SIZE = 64 * 1024;

    private TestDocuments() {
    }

    public static Uri uri(String name) {
        return DocumentsContract.buildDocumentUri(AUTHORITY, name);
    }

    public static byte[] content(String name) {
        byte[] bytes = new byte[SIZE];
        new Random(name.hashCode()).nextBytes(bytes);
        return bytes;
    }

    static File file(Context context, String name) {
        if (name.equals(ROOT_DOC) || name.contains("/") || name.equals("..")) {
            throw new IllegalArgumentException("Bad document name " + name);
        }
        File dir = new File(context.getFilesDir(), "docs");
        dir.mkdirs();
        return new File(dir, name);
    }
}
