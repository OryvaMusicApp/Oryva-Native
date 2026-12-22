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

    @Override public IBinder onBind(Intent intent) { return null; }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        Notification notification = current;
        if (notification == null) {
            stopSelf(startId);
        } else {
            startForeground(ID, notification);
        }
        return START_NOT_STICKY;
    }
}
