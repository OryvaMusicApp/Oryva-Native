package app.oryva;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import java.util.concurrent.atomic.AtomicReference;

// Only the app's immutable notification intent may request playback.
public final class ReleaseActivity extends Activity {
    static final AtomicReference<String> pending = new AtomicReference<>("");

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        String release = getIntent().getStringExtra("release");
        Intent launch = getPackageManager().getLaunchIntentForPackage(getPackageName());
        if (state == null && release != null && launch != null) {
            pending.set(release);
            startActivity(launch.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP));
        }
        finish();
    }
}
