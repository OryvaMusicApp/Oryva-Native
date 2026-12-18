package app.oryva;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.view.KeyEvent;

// One instance per Rust UI lifetime. Do not retain the Activity or its account.
final class PlaybackControls extends MediaSession.Callback {
    private final Context context;
    private final AudioManager audio;
    private final MediaSession session;
    private final AudioFocusRequest focus;
    private final Handler main = new Handler(Looper.getMainLooper());
    private boolean listening, closed;
    private String title, artist;
    private long duration;

    private native void command(int key, long position);

    PlaybackControls(Context context) {
        this.context = context;
        audio = context.getSystemService(AudioManager.class);
        session = new MediaSession(context, "Oryva");
        session.setCallback(this, main);
        AudioAttributes attributes = new AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC).build();
        session.setPlaybackToLocal(attributes);
        focus = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(attributes)
            .setOnAudioFocusChangeListener(change -> {
                if (change == AudioManager.AUDIOFOCUS_LOSS ||
                    change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) onPause();
            }, main).build();
    }

    private final BroadcastReceiver noisy = new BroadcastReceiver() {
        @Override public void onReceive(Context c, Intent intent) {
            if (AudioManager.ACTION_AUDIO_BECOMING_NOISY.equals(intent.getAction())) onPause();
        }
    };

    private void abandon() {
        if (!listening) return;
        listening = false;
        context.unregisterReceiver(noisy);
        audio.abandonAudioFocusRequest(focus);
    }

    // Called on the Slint thread; system callbacks are dispatched on the main looper.
    synchronized boolean update(String name, String by, long length, long position, int state, float speed) {
        boolean playing = state == PlaybackState.STATE_PLAYING || state == PlaybackState.STATE_BUFFERING;
        if (playing && !listening) {
            if (audio.requestAudioFocus(focus) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) return false;
            IntentFilter filter = new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY);
            if (Build.VERSION.SDK_INT >= 33)
                context.registerReceiver(noisy, filter, Context.RECEIVER_NOT_EXPORTED);
            else context.registerReceiver(noisy, filter);
            listening = true;
        } else if (!playing) abandon();
        if (state == PlaybackState.STATE_NONE) {
            session.setActive(false);
            session.setMetadata(null);
            session.setPlaybackState(null);
            title = artist = null;
            return true;
        }
        if (!name.equals(title) || !by.equals(artist) || duration != length) {
            title = name;
            artist = by;
            duration = length;
            session.setMetadata(new MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, name)
                .putString(MediaMetadata.METADATA_KEY_ARTIST, by)
                .putLong(MediaMetadata.METADATA_KEY_DURATION, length).build());
        }
        long actions = PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE |
            PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_SKIP_TO_NEXT |
            PlaybackState.ACTION_SKIP_TO_PREVIOUS | PlaybackState.ACTION_STOP;
        if (length > 0) actions |= PlaybackState.ACTION_SEEK_TO;
        session.setPlaybackState(new PlaybackState.Builder().setActions(actions)
            .setState(state, position, state == PlaybackState.STATE_PLAYING ? speed : 0).build());
        session.setActive(true);
        return true;
    }

    @Override public synchronized void onPlay() { if (!closed) command(KeyEvent.KEYCODE_MEDIA_PLAY, 0); }
    @Override public synchronized void onPause() { if (!closed) command(KeyEvent.KEYCODE_MEDIA_PAUSE, 0); }
    @Override public void onStop() { onPause(); }
    @Override public synchronized void onSkipToNext() { if (!closed) command(KeyEvent.KEYCODE_MEDIA_NEXT, 0); }
    @Override public synchronized void onSkipToPrevious() { if (!closed) command(KeyEvent.KEYCODE_MEDIA_PREVIOUS, 0); }
    @Override public synchronized void onSeekTo(long ms) { if (!closed) command(KeyEvent.KEYCODE_MEDIA_FAST_FORWARD, ms); }

    synchronized void close() {
        closed = true;
        abandon();
        session.release();
    }
}
