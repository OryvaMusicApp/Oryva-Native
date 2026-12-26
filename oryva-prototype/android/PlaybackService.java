package app.oryva;

import android.app.Notification;
import android.app.Service;
import android.content.Intent;
import android.os.IBinder;

// Only local playback needs foreground-service priority. The player and
// MediaSession stay owned by the Rust UI, including during activity pauses.
public final class PlaybackService extends Service {
    static final int ID = 1001;
    static volatile Notification current;
    static volatile PlaybackControls owner;

    @Override public IBinder onBind(Intent intent) { return null; }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        PlaybackControls controls = owner;
        Notification notification = current;
        if (notification == null) {
            stopSelf(startId);
        } else {
            try {
                startForeground(ID, notification);
            } catch (IllegalStateException | SecurityException denied) {
                if (controls != null) controls.serviceDenied();
                stopSelf(startId);
                return START_NOT_STICKY;
            }
            if (controls != null) controls.serviceReady();
        }
        return START_NOT_STICKY;
    }
}
