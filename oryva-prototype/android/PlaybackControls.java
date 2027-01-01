package app.oryva;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.graphics.Bitmap;
import java.nio.ByteBuffer;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.media.MediaMetadata;
import android.media.VolumeProvider;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.view.KeyEvent;

// One instance per Rust UI lifetime. Do not retain the Activity or its account.
final class PlaybackControls extends MediaSession.Callback {
    // Android removes the service notification asynchronously on stopService.
    // Use a separate ID so that removal cannot also erase the paused session.
    private static final int SESSION_ID = 1004;
    private final Context context;

    String appVersion() throws android.content.pm.PackageManager.NameNotFoundException {
        return context.getPackageManager().getPackageInfo(context.getPackageName(), 0).versionName;
    }
    boolean installUpdate() {
        if (!context.getPackageManager().canRequestPackageInstalls()) {
            context.startActivity(new Intent(android.provider.Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                android.net.Uri.parse("package:" + context.getPackageName())).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            return false;
        }
        context.startActivity(new Intent(Intent.ACTION_VIEW)
            .setDataAndType(android.net.Uri.parse("content://" + context.getPackageName() + ".update/update.apk"),
                "application/vnd.android.package-archive")
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_GRANT_READ_URI_PERMISSION));
        return true;
    }
    String deviceModel() {
        // Local display only. Some Android builds put a model code in MODEL
        // but expose the familiar product name in the system device settings.
        try {
            String name = android.provider.Settings.Global.getString(context.getContentResolver(), "device_name");
            if (name != null && !name.trim().isEmpty()) return name.trim();
        } catch (SecurityException ignored) {}
        String brand = Build.BRAND.trim();
        String model = Build.MODEL.trim();
        return model.regionMatches(true, 0, brand, 0, brand.length()) ? model : brand + " " + model;
    }
    private final AudioManager audio;
    private final MediaSession session;
    private final AudioFocusRequest focus;
    private final AudioAttributes attributes;
    private VolumeProvider remoteVolume;
    private final Handler main = new Handler(Looper.getMainLooper());
    private boolean listening, closed;
    private boolean foregroundReady;
    private int pendingKey;
    private final NotificationManager notifications;
    private final PendingIntent open;
    private final int icon;
    private int lastState;
    private boolean lastRemote;
    private String title, artist;
    private long duration;
    private Bitmap artwork;
    private int favorite = -1;
    static final String FAVORITE = "app.oryva.FAVORITE";
    static final String MORE = "app.oryva.MORE";
    static final String REPEAT = "app.oryva.REPEAT";
    static final String SPEED = "app.oryva.SPEED";
    private int repeatMode = -1, rate = 100;
    private boolean expanded;
    private PlaybackState transport;
    private final Runnable expirePause = () -> {
        synchronized (PlaybackControls.this) {
            if (!closed && transport != null && !lastRemote && lastState == PlaybackState.STATE_PAUSED) {
                stopService();
                show(false, false);
            }
        }
    };
    private final Runnable collapse = () -> {
        synchronized (PlaybackControls.this) {
            if (!closed && expanded && transport != null) {
                expanded = false;
                refreshActions();
            }
        }
    };

    private int drawable(String name) {
        return context.getResources().getIdentifier(name, "drawable", context.getPackageName());
    }

    private String label(String name) {
        return context.getString(context.getResources().getIdentifier(name, "string", context.getPackageName()));
    }

    private int heartIcon() {
        return drawable(favorite == 1 ? "heart_full" : "heart_outline");
    }

    private String heartLabel() {
        return label(favorite == 1 ? "remove_favorite" : "add_favorite");
    }

    // Both MediaSession (Android 13+) and legacy notifications have two
    // extra slots after previous/play/next. Keep their actions identical.
    private void extras(PlaybackState.Builder playback, Notification.Builder notification) {
        boolean menu = favorite >= 0 && repeatMode >= 0;
        if (menu && !expanded) {
            extra(playback, notification, FAVORITE, KeyEvent.KEYCODE_BOOKMARK, heartLabel(), heartIcon());
            extra(playback, notification, MORE, -3, label("media_more"), drawable("media_more"));
            return;
        }
        if (repeatMode >= 0) {
            String mode = repeatMode == 0 ? "repeat_off" : repeatMode == 1 ? "repeat_all" : "repeat_one";
            extra(playback, notification, REPEAT, -1, label(mode), drawable(mode));
        } else if (favorite >= 0) {
            extra(playback, notification, FAVORITE, KeyEvent.KEYCODE_BOOKMARK, heartLabel(), heartIcon());
        }
        int icon = drawable("rate_" + rate);
        extra(playback, notification, SPEED, -2, label("media_speed") + " " + (rate / 100f) + "×",
            icon == 0 ? drawable("rate_other") : icon);
    }

    private void extra(PlaybackState.Builder playback, Notification.Builder notification,
                       String id, int key, String name, int icon) {
        if (playback != null) playback.addCustomAction(id, name, icon);
        if (notification != null) notification.addAction(action(key, icon, name));
    }

    private void publishTransport() {
        // Copy the original timestamp, so opening the controls cannot rewind the seek bar.
        PlaybackState.Builder builder = new PlaybackState.Builder(transport);
        extras(builder, null);
        session.setPlaybackState(builder.build());
    }

    private void refreshActions() {
        publishTransport();
        show(lastState == PlaybackState.STATE_PLAYING || lastState == PlaybackState.STATE_BUFFERING, lastRemote);
    }

    private native void command(int key, long position);

    PlaybackControls(Context context) {
        this.context = context;
        audio = context.getSystemService(AudioManager.class);
        session = new MediaSession(context, "Oryva");
        notifications = context.getSystemService(NotificationManager.class);
        notifications.createNotificationChannel(new NotificationChannel("playback", "Oryva Player", NotificationManager.IMPORTANCE_LOW));
        notifications.createNotificationChannel(new NotificationChannel("news", "Oryva", NotificationManager.IMPORTANCE_DEFAULT));
        icon = context.getResources().getIdentifier("ic_stat_lane", "drawable", context.getPackageName());
        open = PendingIntent.getActivity(context, 0,
            context.getPackageManager().getLaunchIntentForPackage(context.getPackageName()),
            PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        session.setSessionActivity(open);
        session.setCallback(this, main);
        attributes = new AudioAttributes.Builder()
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

    void requestNotifications(Activity activity) {
        if (Build.VERSION.SDK_INT < 33 || notifications.areNotificationsEnabled()) return;
        android.content.SharedPreferences prefs = context.getSharedPreferences("alerts", Context.MODE_PRIVATE);
        if (prefs.getBoolean("asked", false)) return;
        activity.runOnUiThread(() -> {
            if (activity.isFinishing() || activity.isDestroyed()) return;
            prefs.edit().putBoolean("asked", true).apply();
            activity.requestPermissions(new String[]{"android.permission.POST_NOTIFICATIONS"}, 1002);
        });
    }

    int takeShortcut() { return ShortcutActivity.pending.getAndSet(-1); }

    String takeRelease() { return ReleaseActivity.pending.getAndSet(""); }

    void alert(String heading, String body, String release, boolean follower) {
        if (!notifications.areNotificationsEnabled()) return;
        PendingIntent target = release.isEmpty() ? open : PendingIntent.getActivity(context, 1003,
            new Intent(context, ReleaseActivity.class).putExtra("release", release),
            PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        notifications.notify(follower ? 1004 : release.isEmpty() ? 1002 : 1003, new Notification.Builder(context, "news")
            .setSmallIcon(icon).setContentIntent(target).setAutoCancel(true)
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setContentTitle(heading).setContentText(body)
            .setStyle(new Notification.BigTextStyle().bigText(body)).build());
    }

    private Notification.Action action(int key, int drawable, String label) {
        Intent intent = new Intent(context, MediaAction.class)
            .putExtra("session", session.getSessionToken()).putExtra("key", key);
        return new Notification.Action.Builder(drawable, label, PendingIntent.getBroadcast(
            context, key, intent, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT)).build();
    }

    private void stopService() {
        main.removeCallbacks(expirePause);
        pendingKey = 0;
        foregroundReady = false;
        if (PlaybackService.owner == this) {
            PlaybackService.owner = null;
            PlaybackService.current = null;
            context.stopService(new Intent(context, PlaybackService.class));
        }
    }

    synchronized void serviceReady() {
        if (closed || PlaybackService.owner != this) return;
        foregroundReady = true;
        int key = pendingKey;
        pendingKey = 0;
        if (key != 0 && !lastRemote && transport != null) command(key, 0);
    }

    synchronized void serviceDenied() {
        if (PlaybackService.owner != this) return;
        stopService();
        if (!closed && transport != null) {
            if (listening) onPause();
            else show(false, lastRemote);
        }
    }

    // Android 15 requires a foreground service before a background app can
    // acquire audio focus. Starting the service is asynchronous.
    private void transportKey(int key) {
        if (closed || transport == null) return;
        if (lastRemote || foregroundReady || Build.VERSION.SDK_INT < 35) {
            command(key, 0);
            return;
        }
        pendingKey = key;
        show(false, false);
    }

    private void show(boolean playing, boolean remote) {
        Notification.Builder builder = new Notification.Builder(context, "playback")
            .setSmallIcon(icon).setContentTitle(title).setContentText(artist)
            .setContentIntent(open).setCategory(Notification.CATEGORY_TRANSPORT)
            .setOnlyAlertOnce(true).setShowWhen(false).setOngoing(playing)
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setStyle(new Notification.MediaStyle().setMediaSession(session.getSessionToken())
                .setShowActionsInCompactView(0, 1, 2))
            .addAction(action(KeyEvent.KEYCODE_MEDIA_PREVIOUS, android.R.drawable.ic_media_previous, "Previous"))
            .addAction(playing ? action(KeyEvent.KEYCODE_MEDIA_PAUSE, android.R.drawable.ic_media_pause, "Pause")
                : action(KeyEvent.KEYCODE_MEDIA_PLAY, android.R.drawable.ic_media_play, "Play"))
            .addAction(action(KeyEvent.KEYCODE_MEDIA_NEXT, android.R.drawable.ic_media_next, "Next"));
        if (artwork != null) builder.setLargeIcon(artwork).setColorized(true);
        extras(null, builder);
        Notification notification = builder.build();
        // Avoid removing and recreating the media card on rapid pause/resume.
        boolean foreground = !remote && (playing || pendingKey != 0 || PlaybackService.owner == this);
        if (foreground) {
            boolean start = PlaybackService.owner != this;
            PlaybackService.owner = this;
            PlaybackService.current = notification;
            main.removeCallbacks(expirePause);
            if (!playing) main.postDelayed(expirePause, 60000);
            if (start) {
                try {
                    context.startForegroundService(new Intent(context, PlaybackService.class));
                } catch (IllegalStateException | SecurityException unavailable) {
                    serviceDenied();
                    return;
                }
            }
            notifications.notify(PlaybackService.ID, notification);
            notifications.cancel(SESSION_ID);
        } else {
            stopService();
            notifications.notify(SESSION_ID, notification);
            notifications.cancel(PlaybackService.ID);
        }
    }

    synchronized void clear() {
        ReleaseActivity.pending.set("");
        notifications.cancel(1003);
        notifications.cancel(1004);
        clearPlayback();
    }

    private void clearPlayback() {
        stopService();
        notifications.cancel(PlaybackService.ID);
        notifications.cancel(SESSION_ID);
        abandon();
        session.setActive(false);
        routeVolume(false, 0);
        session.setMetadata(null);
        session.setPlaybackState(null);
        title = artist = null;
        artwork = null;
        favorite = -1;
        main.removeCallbacks(collapse);
        expanded = false;
        transport = null;
        lastState = PlaybackState.STATE_NONE;
    }

    private void routeVolume(boolean remote, int level) {
        if (!remote) {
            if (remoteVolume != null) {
                remoteVolume = null;
                session.setPlaybackToLocal(attributes);
            }
        } else if (remoteVolume == null) {
            remoteVolume = new VolumeProvider(VolumeProvider.VOLUME_CONTROL_ABSOLUTE, 100, level) {
                @Override public void onAdjustVolume(int direction) {
                    if (direction == AudioManager.ADJUST_LOWER || direction == AudioManager.ADJUST_RAISE)
                        onSetVolumeTo(getCurrentVolume() + 4 * direction);
                }
                @Override public void onSetVolumeTo(int value) {
                    synchronized (PlaybackControls.this) {
                        if (closed || remoteVolume != this) return;
                        int target = Math.max(0, Math.min(100, value));
                        setCurrentVolume(target);
                        command(KeyEvent.KEYCODE_VOLUME_UP, target);
                    }
                }
            };
            session.setPlaybackToRemote(remoteVolume);
        } else if (remoteVolume.getCurrentVolume() != level) {
            remoteVolume.setCurrentVolume(level);
        }
    }

    // Called on the Slint thread; system callbacks are dispatched on the main looper.
    synchronized boolean update(String name, String by, long length, long position, int state, float speed,
                                boolean remote, int level, boolean resetArt, byte[] rgba, int like, int repeat) {
        boolean playing = state == PlaybackState.STATE_PLAYING || state == PlaybackState.STATE_BUFFERING;
        if (playing && !remote && !listening) {
            if (audio.requestAudioFocus(focus) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) return false;
            IntentFilter filter = new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY);
            if (Build.VERSION.SDK_INT >= 33)
                context.registerReceiver(noisy, filter, Context.RECEIVER_NOT_EXPORTED);
            else context.registerReceiver(noisy, filter);
            listening = true;
        } else if (!playing || remote) abandon();
        if (remote || state == PlaybackState.STATE_NONE) {
            clearPlayback();
            return true;
        }
        routeVolume(remote, level);
        boolean changed = resetArt || rgba != null || !name.equals(title) || !by.equals(artist) || duration != length;
        if (resetArt) artwork = null;
        if (rgba != null && rgba.length == 256 * 256 * 4) {
            artwork = Bitmap.createBitmap(256, 256, Bitmap.Config.ARGB_8888);
            artwork.copyPixelsFromBuffer(ByteBuffer.wrap(rgba));
        }
        boolean controlsChanged = favorite != like || repeatMode != repeat || rate != Math.round(speed * 100);
        favorite = like;
        repeatMode = repeat;
        rate = Math.round(speed * 100);
        if (resetArt || favorite < 0 || repeatMode < 0) {
            main.removeCallbacks(collapse);
            expanded = false;
        }
        if (changed) {
            title = name;
            artist = by;
            duration = length;
            MediaMetadata.Builder metadata = new MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, name)
                .putString(MediaMetadata.METADATA_KEY_ARTIST, by)
                .putLong(MediaMetadata.METADATA_KEY_DURATION, length);
            if (artwork != null) metadata.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, artwork);
            session.setMetadata(metadata.build());
        }
        long actions = PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE |
            PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_SKIP_TO_NEXT |
            PlaybackState.ACTION_SKIP_TO_PREVIOUS | PlaybackState.ACTION_STOP;
        if (length > 0) actions |= PlaybackState.ACTION_SEEK_TO;
        transport = new PlaybackState.Builder().setActions(actions)
            .setState(state, position, state == PlaybackState.STATE_PLAYING ? speed : 0).build();
        publishTransport();
        session.setActive(true);
        if (changed || controlsChanged || lastState != state || lastRemote != remote) show(playing, remote);
        lastState = state;
        lastRemote = remote;
        return true;
    }

    @Override public synchronized void onCustomAction(String action, android.os.Bundle extras) {
        if (closed || transport == null) return;
        if (MORE.equals(action) && favorite >= 0 && repeatMode >= 0) {
            expanded = true;
            refreshActions();
        } else if (FAVORITE.equals(action) && favorite >= 0) command(KeyEvent.KEYCODE_BOOKMARK, 0);
        else if (REPEAT.equals(action) && repeatMode >= 0) command(-1, 0);
        else if (SPEED.equals(action)) command(-2, 0);
        if (expanded) {
            main.removeCallbacks(collapse);
            main.postDelayed(collapse, 8000);
        }
    }
    @Override public synchronized void onPlay() { transportKey(KeyEvent.KEYCODE_MEDIA_PLAY); }
    @Override public synchronized void onPause() {
        pendingKey = 0;
        if (!closed) command(KeyEvent.KEYCODE_MEDIA_PAUSE, 0);
    }
    @Override public void onStop() { onPause(); }
    @Override public synchronized void onSkipToNext() { transportKey(KeyEvent.KEYCODE_MEDIA_NEXT); }
    @Override public synchronized void onSkipToPrevious() { transportKey(KeyEvent.KEYCODE_MEDIA_PREVIOUS); }
    @Override public synchronized void onSeekTo(long ms) { if (!closed) command(KeyEvent.KEYCODE_MEDIA_FAST_FORWARD, ms); }

    synchronized void close() {
        closed = true;
        clear();
        session.release();
    }
}
