package app.cloudstorage.gui;

import android.app.NativeActivity;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ContentResolver;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.PersistableBundle;
import android.provider.OpenableColumns;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.URLConnection;
import java.nio.file.Files;
import java.util.concurrent.CompletableFuture;

public final class CloudStorageActivity extends NativeActivity {
    private static final int DOCUMENT_REQUEST = 1;
    // Accessed only by the activity thread. The calling Rust worker waits for
    // the URI and performs the provider queries and streaming copies itself.
    private CompletableFuture<Uri> pending;

    // Called on the Rust worker. Only ciphertext crosses the filesystem boundary.
    public byte[] protectSession(byte[] bytes, boolean encrypt) {
        try {
            return SessionKey.transform(bytes, encrypt);
        } catch (Exception error) {
            // Never propagate provider diagnostics or payloads through JNI.
            return null;
        }
    }

    // Like choose(), this is called from the Rust worker, not the UI thread.
    public boolean sendText(String text, boolean share) {
        CompletableFuture<Boolean> result = new CompletableFuture<>();
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed() || !hasWindowFocus()) {
                result.complete(false);
                return;
            }
            try {
                if (share) {
                    Intent send = new Intent(Intent.ACTION_SEND)
                        .setType("text/plain")
                        .putExtra(Intent.EXTRA_TEXT, text);
                    startActivity(Intent.createChooser(send, null));
                } else {
                    ClipboardManager clipboard = getSystemService(ClipboardManager.class);
                    ClipData data = ClipData.newPlainText("Cloud Storage", text);
                    // Suppress previews of private messages and access URLs on Android 13+.
                    PersistableBundle extras = new PersistableBundle();
                    extras.putBoolean("android.content.extra.IS_SENSITIVE", true);
                    data.getDescription().setExtras(extras);
                    clipboard.setPrimaryClip(data);
                }
                result.complete(true);
            } catch (RuntimeException error) {
                // Includes rejected intents and binder size limits. Never log the payload.
                result.complete(false);
            }
        });
        return result.join();
    }

    private Uri choose(Intent intent) {
        CompletableFuture<Uri> result = new CompletableFuture<>();
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed()) {
                result.complete(null);
            } else if (pending != null) {
                result.completeExceptionally(new IllegalStateException("A file dialog is already open"));
            } else {
                pending = result;
                try {
                    startActivityForResult(intent.addCategory(Intent.CATEGORY_OPENABLE), DOCUMENT_REQUEST);
                } catch (ActivityNotFoundException | SecurityException error) {
                    pending = null;
                    result.completeExceptionally(error);
                }
            }
        });
        return result.join();
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode != DOCUMENT_REQUEST || pending == null) {
            super.onActivityResult(requestCode, resultCode, data);
            return;
        }
        CompletableFuture<Uri> result = pending;
        pending = null;
        Uri uri = data == null ? null : data.getData();
        if (resultCode == RESULT_CANCELED) {
            result.complete(null);
        } else if (resultCode == RESULT_OK && uri != null && ContentResolver.SCHEME_CONTENT.equals(uri.getScheme())) {
            result.complete(uri);
        } else {
            result.completeExceptionally(new IOException("The document provider returned no valid document"));
        }
    }

    @Override
    protected void onDestroy() {
        if (pending != null) {
            pending.complete(null);
            pending = null;
        }
        super.onDestroy();
    }

    private String displayName(Uri uri) throws IOException {
        String[] columns = {OpenableColumns.DISPLAY_NAME};
        try (Cursor cursor = getContentResolver().query(uri, columns, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                String name = cursor.getString(cursor.getColumnIndexOrThrow(OpenableColumns.DISPLAY_NAME));
                // Provider metadata is untrusted. Never interpret it as a path.
                if (name != null && !name.trim().isEmpty() && !name.equals(".") && !name.equals("..")
                        && name.indexOf('/') < 0 && name.indexOf('\\') < 0
                        && name.chars().noneMatch(Character::isISOControl)) {
                    return name;
                }
            }
        }
        throw new IOException("The document provider returned an invalid file name");
    }

    public String importDocument(String directory) throws IOException {
        Uri uri = choose(new Intent(Intent.ACTION_OPEN_DOCUMENT).setType("*/*"));
        if (uri == null) {
            return null;
        }
        String name = displayName(uri);
        try (InputStream input = getContentResolver().openInputStream(uri)) {
            if (input == null) {
                throw new IOException("Cannot open the selected document");
            }
            Files.copy(input, new File(directory, name).toPath());
        }
        return name;
    }

    public boolean exportDocument(String path) throws IOException {
        File source = new File(path);
        String type = URLConnection.guessContentTypeFromName(source.getName());
        Uri uri = choose(new Intent(Intent.ACTION_CREATE_DOCUMENT)
                .setType(type == null ? "application/octet-stream" : type)
                .putExtra(Intent.EXTRA_TITLE, source.getName()));
        if (uri == null) {
            return false;
        }
        try (OutputStream output = getContentResolver().openOutputStream(uri, "wt")) {
            if (output == null) {
                throw new IOException("Cannot write to the selected destination");
            }
            Files.copy(source.toPath(), output);
        }
        return true;
    }
}
