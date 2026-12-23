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
    private final CompletableFuture<Uri> result = new CompletableFuture<>();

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
        CompletableFuture<Uri> selection = new CompletableFuture<>();
        activity.runOnUiThread(() -> {
            ImagePicker picker = new ImagePicker();
            picker.result.whenComplete((uri, error) -> {
                if (error == null) selection.complete(uri);
                else selection.completeExceptionally(error);
            });
            try {
                activity.getFragmentManager().beginTransaction().add(picker, csv ? "csv" : "image").commitNow();
                if (csv) {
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
        Uri uri = selection.get();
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
        result.complete(code == Activity.RESULT_OK && data != null ? data.getData() : null);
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
