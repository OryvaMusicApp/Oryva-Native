package app.oryva;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.media.session.MediaController;
import android.media.session.MediaSession;
import android.view.KeyEvent;

// Explicit, immutable notification actions for pre-Android 13 devices.
public final class MediaAction extends BroadcastReceiver {
    @Override public void onReceive(Context context, Intent intent) {
        MediaSession.Token token = intent.getParcelableExtra("session");
        if (token == null) return;
        MediaController.TransportControls controls = new MediaController(context, token).getTransportControls();
        switch (intent.getIntExtra("key", 0)) {
            case -3: controls.sendCustomAction(PlaybackControls.MORE, null); break;
            case -2: controls.sendCustomAction(PlaybackControls.SPEED, null); break;
            case -1: controls.sendCustomAction(PlaybackControls.REPEAT, null); break;
            case KeyEvent.KEYCODE_BOOKMARK: controls.sendCustomAction(PlaybackControls.FAVORITE, null); break;
            case KeyEvent.KEYCODE_MEDIA_PREVIOUS: controls.skipToPrevious(); break;
            case KeyEvent.KEYCODE_MEDIA_NEXT: controls.skipToNext(); break;
            case KeyEvent.KEYCODE_MEDIA_PLAY: controls.play(); break;
            case KeyEvent.KEYCODE_MEDIA_PAUSE: controls.pause(); break;
        }
    }
}
