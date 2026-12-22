package app.oryva;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import java.util.concurrent.atomic.AtomicInteger;

// Keep launcher shortcut task flags away from the single NativeActivity.
public final class ShortcutActivity extends Activity {
    static final AtomicInteger pending = new AtomicInteger(-1);

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        String action = getIntent().getAction();
        int page = "app.oryva.WAVE".equals(action) ? 0 : "app.oryva.LIKES".equals(action) ? 1 :
            "app.oryva.SEARCH".equals(action) ? 2 : "app.oryva.SETTINGS".equals(action) ? 4 : -1;
        if (page >= 0) {
            pending.set(page);
            Intent launch = getPackageManager().getLaunchIntentForPackage(getPackageName());
            if (launch != null) startActivity(launch.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP));
        }
        finish();
    }
}
