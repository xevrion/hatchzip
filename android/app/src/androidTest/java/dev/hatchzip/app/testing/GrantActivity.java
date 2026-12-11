package dev.hatchzip.app.testing;

import android.app.Activity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.util.Log;

import java.io.FileOutputStream;
import java.io.IOException;

/**
 * Started from the shell with {@code --es name <file> --es how intent|grant}:
 * writes the document and gives the app a persistable read and write grant
 * on it, either by opening it in the app with the grant flags, as "Open with"
 * would ("intent"), or with Context.grantUriPermission ("grant"). It runs as
 * the test package, the provider's owner, which is what lets it grant.
 */
public final class GrantActivity extends Activity {
    private static final String TAG = "HatchZipGrant";

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        String name = getIntent().getStringExtra("name");
        if (name == null) name = "route-b.bin";
        String how = getIntent().getStringExtra("how");
        if (how == null) how = "intent";
        Uri uri = TestDocuments.uri(name);
        int flags = Intent.FLAG_GRANT_READ_URI_PERMISSION
            | Intent.FLAG_GRANT_WRITE_URI_PERMISSION
            | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION;
        try (FileOutputStream out = new FileOutputStream(TestDocuments.file(this, name))) {
            out.write(TestDocuments.content(name));
            if (how.equals("grant")) {
                grantUriPermission("dev.hatchzip.app", uri, flags);
            } else {
                startActivity(new Intent(Intent.ACTION_VIEW, uri)
                    .setClassName("dev.hatchzip.app", "dev.hatchzip.app.MainActivity")
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | flags));
            }
            Log.i(TAG, how + ": granted " + uri);
        } catch (IOException | RuntimeException e) {
            // The route's result line carries this; the test decides what it means.
            Log.w(TAG, how + ": could not grant " + uri, e);
        }
        finish();
    }
}
