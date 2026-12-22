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
        CompletableFuture<Uri> selection = new CompletableFuture<>();
        activity.runOnUiThread(() -> {
            ImagePicker picker = new ImagePicker();
            picker.result.whenComplete((uri, error) -> {
                if (error == null) selection.complete(uri);
                else selection.completeExceptionally(error);
            });
            try {
                activity.getFragmentManager().beginTransaction().add(picker, "image").commitNow();
                picker.openGallery();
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
            byte[] chunk = new byte[16384];
            int n;
            while ((n = input.read(chunk)) != -1) {
                if (bytes.size() + n > 20 * 1024 * 1024) return new byte[0];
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
