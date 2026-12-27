package app.oryva;

import android.app.Activity;
import android.app.Fragment;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.net.Uri;
import android.provider.MediaStore;
import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.util.concurrent.CompletableFuture;

// NativeActivity has no result callback for Rust. A headless fragment owns
// one request and releases the waiting worker if the activity goes away.
@SuppressWarnings("deprecation")
public final class ImagePicker extends Fragment {
    private final CompletableFuture<Intent> result = new CompletableFuture<>();

    private void openGallery() {
        // Try the framework (including Mainline backports), then Play services.
        // Launch directly: package visibility can hide a working picker.
        try {
            startActivityForResult(new Intent(MediaStore.ACTION_PICK_IMAGES).setType("image/*"), 1);
        } catch (ActivityNotFoundException unavailable) {
            try {
                startActivityForResult(new Intent("com.google.android.gms.provider.action.PICK_IMAGES")
                    .setPackage("com.google.android.gms").setType("image/*"), 1);
            } catch (ActivityNotFoundException noBackport) {
                startActivityForResult(new Intent(Intent.ACTION_PICK)
                    .setDataAndType(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, "image/*"), 1);
            }
        }
    }

    static byte[] pick(Activity activity) throws Exception {
        return pick(activity, false);
    }

    static byte[] pick(Activity activity, boolean csv) throws Exception {
        Intent data = select(activity, csv, false);
        Uri uri = data == null ? null : data.getData();
        return read(activity, uri, csv);
    }

    private static Intent select(Activity activity, boolean csv, boolean audio) throws Exception {
        CompletableFuture<Intent> selection = new CompletableFuture<>();
        activity.runOnUiThread(() -> {
            ImagePicker picker = new ImagePicker();
            picker.result.whenComplete((uri, error) -> {
                if (error == null) selection.complete(uri);
                else selection.completeExceptionally(error);
            });
            try {
                activity.getFragmentManager().beginTransaction().add(picker, audio ? "audio" : csv ? "csv" : "image").commitNow();
                if (audio) {
                    picker.startActivityForResult(new Intent(Intent.ACTION_OPEN_DOCUMENT)
                        .addCategory(Intent.CATEGORY_OPENABLE).setType("audio/*")
                        .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true), 1);
                } else if (csv) {
                    picker.startActivityForResult(new Intent(Intent.ACTION_OPEN_DOCUMENT)
                        .addCategory(Intent.CATEGORY_OPENABLE).setType("*/*")
                        .putExtra(Intent.EXTRA_MIME_TYPES, new String[]{"text/csv", "text/comma-separated-values",
                            "text/plain", "application/csv", "application/vnd.ms-excel", "application/octet-stream"}), 1);
                } else picker.openGallery();
            } catch (RuntimeException error) {
                selection.completeExceptionally(error);
                picker.remove();
            }
        });
        // Only the Rust picker thread waits or reads the selected document.
        return selection.get();
    }

    static byte[] pickAudio(Activity activity) throws Exception {
        Intent data = select(activity, false, true);
        if (data == null) return null;
        android.content.ClipData clips = data.getClipData();
        int count = clips == null ? 1 : clips.getItemCount();
        java.io.File dir = new java.io.File(activity.getCacheDir(), "audio-" + java.util.UUID.randomUUID());
        if (!dir.mkdir()) throw new java.io.IOException();
        try {
            long remaining = Math.min(2147483648L, dir.getUsableSpace() / 2);
            byte[] buffer = new byte[65536];
            for (int i = 0; i < count; ++i) {
                Uri uri = clips == null ? data.getData() : clips.getItemAt(i).getUri();
                if (uri == null || !"content".equals(uri.getScheme())) throw new java.io.IOException();
                String key = android.provider.OpenableColumns.DISPLAY_NAME;
                String name = null;
                try (android.database.Cursor cursor = activity.getContentResolver().query(uri, new String[]{key}, null, null, null)) {
                    if (cursor != null && cursor.moveToFirst()) name = cursor.getString(0);
                }
                if (name == null || name.isEmpty() || name.contains("/") || name.contains("\\")
                        || name.equals(".") || name.equals("..")) throw new java.io.IOException();
                java.io.File file = new java.io.File(dir, name);
                if (file.exists()) file = new java.io.File(dir, i + "-" + name);
                if (!file.createNewFile()) throw new java.io.IOException();
                try (InputStream input = activity.getContentResolver().openInputStream(uri);
                     java.io.FileOutputStream out = new java.io.FileOutputStream(file)) {
                    if (input == null) throw new java.io.IOException();
                    int n;
                    while ((n = input.read(buffer)) != -1) {
                        if ((remaining -= n) < 0) throw new java.io.IOException();
                        out.write(buffer, 0, n);
                    }
                }
            }
            return dir.getAbsolutePath().getBytes(java.nio.charset.StandardCharsets.UTF_8);
        } catch (Exception error) {
            java.io.File[] files = dir.listFiles();
            if (files != null) for (java.io.File file : files) file.delete();
            dir.delete();
            throw error;
        }
    }

    private static byte[] read(Activity activity, Uri uri, boolean csv) throws Exception {
        if (uri == null) return null;
        if (!"content".equals(uri.getScheme())) return new byte[0];
        try (InputStream input = activity.getContentResolver().openInputStream(uri)) {
            if (input == null) return new byte[0];
            ByteArrayOutputStream bytes = new ByteArrayOutputStream();
            if (csv) {
                String key = android.provider.OpenableColumns.DISPLAY_NAME;
                String name = "Spotify.csv";
                try (android.database.Cursor cursor = activity.getContentResolver().query(uri, new String[]{key}, null, null, null)) {
                    if (cursor != null && cursor.moveToFirst() && !cursor.isNull(0)) name = cursor.getString(0);
                } catch (RuntimeException ignored) { /* Optional metadata. */ }
                if (name.length() > 512 || name.indexOf(0) >= 0) name = "Spotify.csv";
                bytes.write(name.getBytes(java.nio.charset.StandardCharsets.UTF_8));
                bytes.write(0);
            }
            int limit = bytes.size() + (csv ? 16 : 20) * 1024 * 1024;
            byte[] chunk = new byte[16384];
            int n;
            while ((n = input.read(chunk)) != -1) {
                if (bytes.size() + n > limit) return csv ? new byte[]{0} : new byte[0];
                bytes.write(chunk, 0, n);
            }
            return bytes.toByteArray();
        }
    }

    @Override public void onActivityResult(int request, int code, Intent data) {
        result.complete(code == Activity.RESULT_OK ? data : null);
        remove();
    }

    private void remove() {
        if (isAdded()) getFragmentManager().beginTransaction().remove(this).commitAllowingStateLoss();
    }

    @Override public void onDestroy() {
        result.complete(null);
        super.onDestroy();
    }
}
