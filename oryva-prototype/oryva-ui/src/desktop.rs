//! Desktop boundary: the fixture is loaded into Core, and Slint sends transport intents.
use std::{collections::HashMap, error::Error, path::{Path, PathBuf}};
use std::time::{Duration, Instant};
use std::sync::{Arc, atomic::{AtomicBool, AtomicU8, Ordering}, mpsc::{self, Receiver, TryRecvError}};

use oryva_core::{
    client_track::Track,
    library::{LikedLibrary, LikedSnapshot},
    models::RepeatMode,
    playback_queue::{ContextUpdate, PlayOptions, PlaybackAction, RefillRequest, ShuffleOrder},
    player_state::{PlayerEffect, PlayerState, SavedPlayer, Status},
    storage::{SaveResult, SnapshotKey, SnapshotStorage},
};
use oryva_platform::catalog::{AudioFile, AudioRecovery, Catalog, is_rate_limited as rate_limited};
use oryva_platform::audio_sources::stop as stop_resolution;

// Bound outstanding blocking requests across rapid track switches. Do not
// join a losing HTTP worker on the path to the first audio sample.
fn report_progress(progress: &AtomicU8, percent: u8) {
    progress.fetch_max(percent.min(99), Ordering::Relaxed);
}

type AudioJob<T> = Box<dyn FnOnce(Arc<AtomicBool>) -> Result<Option<T>, String> + Send>;

fn race_audio<T: Send + 'static>(
    cancelled: &AtomicBool,
    pending: Option<AudioJob<T>>,
    direct: impl FnOnce(Arc<AtomicBool>) -> Result<T, String> + Send + 'static,
    server: impl FnOnce(Arc<AtomicBool>) -> Result<Option<T>, String> + Send + 'static,
) -> Option<Result<T, String>> {
    use std::sync::atomic::AtomicUsize;
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    struct Permit;
    impl Drop for Permit {
        fn drop(&mut self) { ACTIVE.fetch_sub(1, Ordering::Relaxed); }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (send, receive) = mpsc::sync_channel(3);
    let mut account_failure = None;
    let jobs: [Option<AudioJob<T>>; 3] =
        [pending, Some(Box::new(move |stop| direct(stop).map(Some))), Some(Box::new(server))];
    for (name, job) in ["youtube_account", "direct", "server"].into_iter().zip(jobs) {
        let Some(job) = job else { continue };
        if cancelled.load(Ordering::Relaxed) { break; }
        let previous = ACTIVE.fetch_add(1, Ordering::Relaxed);
        let permit = Permit;
        if previous >= 4 { break; }
        let worker_stop = stop.clone();
        let send = send.clone();
        let worker = std::thread::Builder::new().name(format!("oryva-resolve-{name}")).spawn(move || {
            let _permit = permit;
            if !worker_stop.load(Ordering::Relaxed) {
                let _ = send.send((name, job(worker_stop)));
            }
        });
        if name == "youtube_account" && worker.is_ok() {
            // Give the account a head start, including vault sync and visitor lookup.
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    stop.store(true, Ordering::Relaxed);
                    return None;
                }
                match receive.recv_timeout(Duration::from_millis(25)) {
                    Ok((_, Ok(Some(audio)))) => {
                        playback_debug(format_args!("stage=resolver_winner source=youtube_account"));
                        return Some(Ok(audio));
                    }
                    Ok((_, Err(error))) => {
                        playback_debug(format_args!("stage=account_failed error={error}"));
                        if stop_resolution(&error) { return Some(Err(error)); }
                        account_failure = Some(format!("Account playback: {error}"));
                        break;
                    }
                    Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        }
    }
    drop(send);
    let mut failure = None;
    let mut server_failure = None;
    let winner = loop {
        if cancelled.load(Ordering::Relaxed) { break None; }
        match receive.recv_timeout(Duration::from_millis(25)) {
            Ok((name, Ok(Some(audio)))) => {
                playback_debug(format_args!("stage=resolver_winner source={name}"));
                break Some(Ok(audio));
            }
            Ok((name, Err(error))) => {
                playback_debug(format_args!("stage=resolver_failed source={name} error={error}"));
                if stop_resolution(&error) { break Some(Err(error)); }
                match name {
                    "direct" => failure = Some(error),
                    "server" => server_failure = Some(error),
                    _ => account_failure = Some(format!("Account playback: {error}")),
                }
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let errors: Vec<_> = [failure, server_failure, account_failure].into_iter().flatten().collect();
                break (!errors.is_empty()).then(|| Err(errors.join("; ")));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    stop.store(true, Ordering::Relaxed);
    winner
}

// Only public and server results carry a quality for the shared audio cache.
type ResolvedAudio = (AudioFile, Option<oryva_core::player_state::AudioQuality>);

fn wait_for_youtube_sync(sync: &std::sync::Weak<()>, stop: &AtomicBool, deadline: Instant) -> Result<bool, String> {
    while sync.strong_count() > 0 {
        if stop.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return Ok(false); }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
    Ok(true)
}

#[test]
fn youtube_sync_wait_is_bounded_and_cancellable() {
    let active = Arc::new(());
    let sync = Arc::downgrade(&active);
    let stop = AtomicBool::new(false);
    assert_eq!(wait_for_youtube_sync(&sync, &stop, Instant::now()), Ok(false));
    stop.store(true, Ordering::Relaxed);
    assert!(wait_for_youtube_sync(&sync, &stop, Instant::now()).is_err());
    drop(active);
    stop.store(false, Ordering::Relaxed);
    assert_eq!(wait_for_youtube_sync(&sync, &stop, Instant::now()), Ok(true));
}

fn resolve_audio(
    catalog: Catalog, track: Track, quality: oryva_core::player_state::AudioQuality,
    account: Option<(mpsc::Sender<crate::account::Command>, String)>,
    pending: Option<AudioJob<ResolvedAudio>>,
    recovery: Option<AudioRecovery>, cancelled: Arc<AtomicBool>, progress: Arc<AtomicU8>,
) -> Result<ResolvedAudio, String> {
    let public = {
        let catalog = catalog.clone();
        let track = track.clone();
        let recovery = recovery.clone();
        let progress = progress.clone();
        move |stop: Arc<AtomicBool>| match &recovery {
            Some(previous) => catalog.recover_track_audio_with_progress(&track, quality, &stop, &progress, previous),
            None => catalog.playable_track_audio_with_progress(&track, quality, &stop, &progress),
        }.map(|(audio, quality)| (audio, Some(quality)))
    };
    if (account.is_some() || pending.is_some())
        && let Some(id) = oryva_platform::catalog::youtube_video_id(&track.id) {
        let video_id = id.to_owned();
        let server = move |stop: Arc<AtomicBool>| {
            let Some((commands, owner)) = account else { return Ok(None); };
            let deadline = Instant::now() + Duration::from_secs(5);
            let (result, response) = mpsc::sync_channel(1);
            if commands.send(crate::account::Command::PlaybackUrl {
                owner, video_id, deadline, cancelled: stop.clone(), result,
            }).is_err() { return Err("Oryva server playback: worker unavailable".into()); }
            while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                match response.recv_timeout(Duration::from_millis(50)) {
                    Ok(Ok(Some(stream))) => {
                        let audio = match &recovery {
                            Some(previous) => catalog.recover_liner_audio(&stream, track.duration_ms, &stop, &progress, previous),
                            None => catalog.download_liner_audio_with_progress(&stream, track.duration_ms, &stop, Some(&progress)),
                        };
                        return audio.map(|(audio, quality)| Some((audio, Some(quality))));
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Ok(Ok(None)) => return Err("Oryva server playback: unavailable".into()),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            Err("Oryva server playback: interrupted or timed out".into())
        };
        if let Some(result) = race_audio(&cancelled, pending, public.clone(), server) { return result; }
    }
    if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
    public(cancelled)
}

#[test]
fn media_race_does_not_wait_for_a_stalled_source() {
    let (done, finished) = mpsc::channel();
    let (started, ready) = mpsc::channel();
    let winner = race_audio(&AtomicBool::new(false), None, move |stop| {
        started.send(()).unwrap();
        let start = Instant::now();
        while !stop.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        done.send(stop.load(Ordering::Relaxed)).unwrap();
        Err("cancelled".into())
    }, move |_| { ready.recv().unwrap(); Ok(Some(42)) });
    assert_eq!(winner, Some(Ok(42)));
    assert!(finished.recv_timeout(Duration::from_secs(1)).unwrap());

    let active = Arc::new(());
    let sync = Arc::downgrade(&active);
    let pending = Box::new(move |stop: Arc<AtomicBool>| {
        let ready = wait_for_youtube_sync(&sync, &stop, Instant::now() + Duration::from_secs(2))?;
        Ok(ready.then_some(7))
    });
    let winner = race_audio(&AtomicBool::new(false), Some(pending),
        move |_| { drop(active); Err("HTTP 502".into()) },
        |_| Err("no stream".into()));
    assert_eq!(winner, Some(Ok(7)));

    let active = Arc::new(());
    let sync = Arc::downgrade(&active);
    let (done, finished) = mpsc::channel();
    let pending = Box::new(move |stop: Arc<AtomicBool>| {
        let ready = wait_for_youtube_sync(&sync, &stop, Instant::now() + Duration::from_secs(2));
        done.send(ready.is_err()).unwrap();
        ready.map(|ready| ready.then_some(7))
    });
    let winner = race_audio(&AtomicBool::new(false), Some(pending),
        |_| Err("LOGIN_REQUIRED".into()), |_| Err("no stream".into()));
    assert_eq!(winner, Some(Err("LOGIN_REQUIRED".into())));
    assert!(finished.recv_timeout(Duration::from_secs(1)).unwrap());
}

#[test]
fn media_race_preserves_a_terminal_error_and_does_not_repeat_the_public_chain() {
    let active = AtomicBool::new(false);
    let result = race_audio::<u8>(&active, None, |_| Err("Remote audio range: HTTP 403".into()),
        |_| Err("Oryva server playback: HTTP 502".into()));
    assert_eq!(result, Some(Err("Remote audio range: HTTP 403; Oryva server playback: HTTP 502".into())));
    let result = race_audio::<u8>(&active, None, |_| Err("YouTube direct player: UNPLAYABLE".into()),
        |_| Err("Oryva server playback: HTTP 403".into()));
    assert_eq!(result, Some(Err("YouTube direct player: UNPLAYABLE; Oryva server playback: HTTP 403".into())));
    let result = race_audio::<u8>(&active, None, |_| Err("YouTube direct audio: HTTP 403".into()),
        |_| Err("Oryva server playback: HTTP 429".into()));
    assert_eq!(result, Some(Err("Oryva server playback: HTTP 429".into())));
    active.store(true, Ordering::Relaxed);
    assert!(race_audio::<u8>(&active, None, |_| panic!("cancelled"), |_| panic!("cancelled")).is_none());
}

use oryva_platform::audio_cache::AudioCache;
use oryva_platform::catalog::playback_debug;
use oryva_platform::streaming::StreamingPlayer;
use oryva_storage::SqliteStorage;
use crate::audio_lifecycle::{Lifecycle, Pending as AudioOpening, Ready as AudioReady, Source as AudioSource};
mod crossfade;

const OWNER: &str = "visible-migration-fixture";

/// Reproducible, entirely synthetic offline library; external developer-only
/// fixtures can still be supplied through ORYVA_UI_ASSETS.
fn synthetic_liked_snapshot() -> Result<Vec<u8>, serde_json::Error> {
    use oryva_core::client_track::{ArtistCredit, TrackDate};
    let tracks: Vec<_> = (0..1850).map(|i| {
        let artist = format!("Fixture Artist {}", i % 60 + 1);
        let artist_id = format!("fixture-artist-{}", i % 60);
        Arc::new(Track {
            id: format!("fixture-{:04}", i + 1),
            title: if i == 0 { "Окей — synthetic test track".into() } else { format!("Fixture Track {:04}", i + 1) },
            artists: artist.clone(),
            artist_id: Some(artist_id.clone()),
            artist_list: Some(vec![ArtistCredit { id: Some(artist_id), name: artist }]),
            cover_url: format!("https://example.invalid/fixture-cover-{}.png", i % 25),
            duration_ms: (120_000 + (i % 13) * 10_000) as f64,
            play_count: ((i * 17) % 173) as f64,
            liked_at: Some(TrackDate::Number((i + 1) as f64)),
            ..Track::default()
        })
    }).collect();
    serde_json::to_vec(&LikedSnapshot::Record { tracks, revision: Some("synthetic-v1".into()) })
}

#[cfg(test)]
mod synthetic_fixture_tests {
    use super::*;

    fn vibe_song(id: &str, artist: &str) -> Track {
        Track {
            id: id.into(), title: id.into(), artists: artist.into(), duration_ms: 185_000.,
            cover_url: format!("https://example.invalid/{id}.png"),
            music_video_type: Some("MUSIC_VIDEO_TYPE_ATV".into()), recommended: Some(true),
            ..Default::default()
        }
    }

    fn station() -> crate::vibe_session::Profile {
        crate::vibe_session::Profile::new(vec![], vec![], vec![],
            Default::default(), Default::default(), Default::default())
    }

    #[test]
    fn artist_radio_label_follows_the_active_station() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let mut profile = station();
        profile.artist = Some("Artist".into());
        desktop.play_vibe(profile, vec![vibe_song("song-1", "Artist")]);
        assert_eq!(desktop.vibe_artist(), Some("Artist"));
        desktop.play_vibe(station(), vec![vibe_song("song-2", "Other")]);
        assert_eq!(desktop.vibe_artist(), None);
    }

    #[test]
    fn vibe_refill_schedules_at_fifteen_and_debounces_again_when_skipping() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let tracks = (0..20).map(|i| vibe_song(&format!("song-{i}"), "Test")).collect();
        desktop.play_vibe(station(), tracks);
        desktop.player.preferences.autoplay_similar = false;
        desktop.player.set_status(Status::Playing, None);
        desktop.catalog = Some(Catalog::new().unwrap());
        let advance = |desktop: &mut Desktop, index| {
            let _ = desktop.player.edit_queue(0., |queue| {
                assert!(queue.select(index));
                PlaybackAction::Unchanged
            });
            desktop.maybe_refill_early();
        };
        advance(&mut desktop, 3);
        assert!(desktop.refill_due.is_none());
        let now = Instant::now();
        advance(&mut desktop, 4);
        let (initial, due) = desktop.refill_due.unwrap();
        assert!(due >= now + Duration::from_millis(400));
        advance(&mut desktop, 5);
        let (next, new_due) = desktop.refill_due.unwrap();
        assert_ne!(initial, next);
        assert!(new_due >= due);
        assert!(desktop.radio_refill.is_none());
        desktop.player.set_status(Status::Paused, None);
        desktop.maybe_refill_early();
        assert!(desktop.refill_due.is_none());
    }

    #[test]
    fn vibe_hiding_prunes_only_future_picks_in_both_orders_and_keeps_user_additions() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let now = vibe_song("current", "Hidden");
        let guest = vibe_song("duet", "One, Hidden");
        let manual = vibe_song("manual", "Hidden");
        let other = vibe_song("other", "Other");
        desktop.play_vibe(station(), vec![now.clone(), guest, other]);
        assert_eq!(desktop.player.queue().context_cover(), Some(now.cover_url.as_str()));
        desktop.enqueue_tracks(vec![manual], false);
        let session = desktop.player.queue().session();
        desktop.toggle_recommendation(&now, true);
        let queue = desktop.player.queue();
        assert_eq!(queue.session(), session);
        assert_eq!(queue.current().unwrap().id, now.id);
        assert!(queue.entries().iter().any(|t| t.id == "manual" && t.queued_by_user == Some(true)));
        assert!(!queue.entries().iter().any(|t| t.id == "duet"));
        desktop.toggle_shuffle();
        desktop.toggle_shuffle();
        assert!(!desktop.player.queue().entries().iter().any(|t| t.id == "duet"));
        desktop.toggle_recommendation(&now, true);
        assert!(!desktop.player.queue().entries().iter().any(|t| t.id == "duet"));
    }

    #[test]
    fn vibe_resume_prunes_old_untagged_recommendations_and_keeps_the_current_position() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let mut tracks = vec![
            vibe_song("current", "One"), vibe_song("Подкаст", "Two"),
            vibe_song("valid", "Three"), vibe_song("unknown", "Four"), vibe_song("hidden", "Five"),
        ];
        tracks[3].music_video_type = None;
        for track in &mut tracks { track.recommended = None; }
        desktop.play_tracks_at(tracks, 0, "radio:vibe:favorite:calm:english:native", 5432.);
        desktop.player.preferences.hidden_recommendation_artists.insert("five".into());
        desktop.enqueue_tracks(vec![vibe_song("AI cover", "One")], true);
        let mut value = serde_json::to_value(desktop.session_snapshot(false)).unwrap();
        value.as_object_mut().unwrap().remove("vibeMemory");
        let old: NativeSession = serde_json::from_value(value).unwrap();
        let mut player = PlayerState::restore(old.player);
        assert_eq!(Desktop::prune_recommendations(&mut player, true), 3);
        assert_eq!(player.position_ms, 5432.);
        assert_eq!(player.status, Status::Paused);
        assert_eq!(player.queue().cursor(), 0);
        let entries = player.queue().entries();
        assert_eq!(entries.iter().map(|t| &*t.id).collect::<Vec<_>>(), ["current", "AI cover", "valid"]);
        assert_eq!(entries[1].queued_by_user, Some(true));
        assert_eq!(entries[2].recommended, Some(true));
        assert_eq!(player.queue().context(), Some("radio:vibe:favorite:calm:english:native"));
        let PlayerEffect::Load { session, position_ms } = player.resume(false) else { panic!("expected resume") };
        assert_eq!((session, position_ms), (0, 5432.));
        desktop.audio_request = Some((session, player.queue().current().unwrap().clone()));
        desktop.start_audio_download();
        assert_eq!(desktop.audio_downloads.active.as_ref().unwrap().session, Some(0));
    }

    #[test]
    fn vibe_late_refill_rechecks_preferences_and_skips_duplicate_releases_and_old_waves() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let request = |desktop: &Desktop| {
            let queue = desktop.player.queue();
            let (send, result) = mpsc::sync_channel(1);
            send.send(Ok(vec![
                vibe_song("yt:fixture0001", "Other"), vibe_song("hidden", "Hidden"),
                vibe_song("Podcast", "Test"), vibe_song("new", "Next"),
                Track { title: "new".into(), ..vibe_song("alternate", "Next") },
            ])).unwrap();
            RadioRefill { request: queue.refill_request(false).unwrap(), session: queue.session(),
                context: queue.context().map(str::to_owned), waiting: false, result }
        };
        let seed = vibe_song("fixture0001", "Seed");
        let second = vibe_song("second", "Second");
        let profile = station();
        desktop.play_vibe(profile.clone(), vec![seed.clone(), second.clone()]);
        desktop.radio_refill = Some(request(&desktop));
        desktop.skip(true, false);
        desktop.toggle_recommendation(&vibe_song("test", "Hidden"), true);
        desktop.poll_radio_refill();
        assert_eq!(desktop.player.queue().entries().iter().map(|t| &*t.id).collect::<Vec<_>>(),
            ["fixture0001", "second", "new"]);
        let stale = request(&desktop);
        desktop.play_vibe(station(), vec![second, seed]);
        assert!(profile.cancellation().load(Ordering::Relaxed));
        desktop.radio_refill = Some(stale);
        desktop.poll_radio_refill();
        assert_eq!(desktop.player.queue().entries().len(), 2);
    }

    #[test]
    fn resuming_shuffled_keeps_the_original_order_and_selected_duplicate() {
        use oryva_core::player_state::DefaultPlaybackContext;
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        desktop.player.preferences.default_playback_context = DefaultPlaybackContext::Resume;
        let mut first = vibe_song("a", "Artist");
        first.playlist_item_id = Some("first".into());
        let mut second = first.clone();
        second.playlist_item_id = Some("second".into());
        desktop.play_tracks_at(vec![first.clone(), vibe_song("b", "Artist"), second.clone()], 2, "likes", 5432.);
        desktop.toggle_shuffle();
        let bytes = serde_json::to_vec(&desktop.session_snapshot(false)).unwrap();
        let saved: NativeSession = serde_json::from_slice(&bytes).unwrap();
        desktop.player = restore_player(saved.player, saved.shuffle_order);
        assert_eq!(desktop.player.queue().entries().len(), 2);
        assert_eq!(desktop.player.status, Status::Paused);
        desktop.toggle_shuffle();
        let queue = desktop.player.queue();
        assert_eq!(queue.entries().len(), 3);
        assert_eq!(queue.entries()[0].as_ref(), &first);
        assert_eq!(queue.current(), Some(&second));
        assert_eq!(queue.cursor(), 2);
        assert_eq!(desktop.player.position_ms, 5432.);

        desktop.toggle_shuffle();
        desktop.player.preferences.default_playback_context = DefaultPlaybackContext::Empty;
        let empty = serde_json::to_value(desktop.session_snapshot(false)).unwrap();
        assert!(empty.get("shuffleOrder").is_none());
        assert!(empty["queue"].as_array().unwrap().is_empty());
    }

    #[test]
    fn muted_session_restores_its_own_gain_and_legacy_sessions_keep_the_fallback() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let quiet = 0.1_f32.powi(2);
        desktop.set_volume(quiet);
        desktop.toggle_mute();
        desktop.set_volume(0.);
        let saved = serde_json::to_vec(&desktop.session_snapshot(false)).unwrap();
        let muted: NativeSession = serde_json::from_slice(&saved).unwrap();
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        desktop.player = PlayerState::restore(muted.player);
        assert_eq!(desktop.player.preferences.volume, 0.);
        desktop.toggle_mute();
        assert_eq!(desktop.player.preferences.volume, f64::from(quiet));
        assert!(desktop.player.preferences.last_unmuted_volume.is_none());

        let legacy: NativeSession = serde_json::from_str(r#"{"volume":0}"#).unwrap();
        desktop.player = PlayerState::restore(legacy.player);
        desktop.toggle_mute();
        assert_eq!(desktop.player.preferences.volume, f64::from(0.7_f32 * 0.7));
    }

    #[test]
    fn background_session_writer_preserves_account_and_order() {
        let directory = std::env::temp_dir().join(format!("oryva-session-test-{:016x}", fastrand::u64(..)));
        std::fs::create_dir_all(&directory).unwrap();
        let db_path = directory.join("snapshots.sqlite3");
        let storage = SqliteStorage::open(&db_path).unwrap();
        let mut writer = SessionWriter::new(storage, None, Some("test:owner".into())).unwrap();
        let mut desktop = Desktop::open(&directory, None, false, None, false).unwrap();
        for i in 0..100 {
            desktop.player.preferences.volume = i as f64 / 100.;
            writer.save(desktop.session_snapshot(false), false).unwrap();
        }
        desktop.player.preferences.volume = 0.75;
        desktop.player.preferences.library_scroll[2] = 160;
        desktop.player.preferences.library_scroll[6] = 480;
        desktop.player.preferences.profile_pins.push(crate::collections::to_pin(&crate::CollectionRow {
            kind: crate::collections::USER, id: "liner:fixture".into(), title: "Test listener".into(),
            ..Default::default()
        }).unwrap());
        writer.save(desktop.session_snapshot(true), true).unwrap();
        let storage = SqliteStorage::open(&db_path).unwrap();
        let saved = storage.load(SnapshotKey::AccountPlayer { owner: "test:owner" }).unwrap().unwrap();
        let session: NativeSession = serde_json::from_slice(&saved.bytes).unwrap();
        assert!(session.sidebar_expanded);
        let preferences = PlayerState::restore(session.player).preferences;
        assert_eq!(preferences.volume, 0.75);
        assert_eq!(preferences.library_scroll, [0, 0, 160, 0, 0, 0, 480, 0]);
        let target = crate::collections::from_pin(&preferences.profile_pins[0]);
        assert_eq!(target.kind, crate::collections::USER);
        assert_eq!(target.id, "liner:fixture");
        assert!(storage.load(SnapshotKey::AccountPlayer { owner: "other:owner" }).unwrap().is_none());
        drop(storage);
        drop(writer);
        let _ = std::fs::remove_dir_all(directory);
    }
    #[test]
    fn synthetic_library_is_deterministic_and_has_expected_size() {
        let first = synthetic_liked_snapshot().unwrap();
        assert_eq!(first, synthetic_liked_snapshot().unwrap());
        let snapshot: LikedSnapshot = serde_json::from_slice(&first).unwrap();
        assert_eq!(snapshot.tracks().len(), 1850);
        assert!(snapshot.tracks()[0].title.contains("Окей"));
        assert!(snapshot.tracks().iter().all(|track| track.cover_url.starts_with("https://example.invalid/")));
    }
    #[test]
    fn recommendation_menu_roundtrips_votes_and_matches_guest_credits() {
        use crate::vibe_session::Exclusions;
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let song = Track { id: "one".into(), artists: "Cafe\u{301}  Club".into(), ..Default::default() };
        let duet = Track { id: "two".into(), artists: "Guest, CAFÉ Club".into(),
            artist_list: Some(vec![]), ..Default::default() };
        desktop.toggle_recommendation(&song, true);
        desktop.toggle_recommendation(&song, false);
        let saved = serde_json::to_vec(&desktop.player.preferences).unwrap();
        desktop.player.preferences = serde_json::from_slice(&saved).unwrap();
        let menu = Exclusions::from_preferences(&desktop.player.preferences);
        assert_eq!(desktop.player.preferences.hidden_credits["café club"].name, song.artists);
        assert_eq!(desktop.player.preferences.hidden_songs["one"].primary.name, song.artists);
        assert!(menu.track_hidden(&song));
        assert!(menu.artist_hidden(&song));
        assert!(!menu.artist_hidden(&duet));
        assert!(!menu.allows(&duet));
        desktop.toggle_recommendation(&song, true);
        let menu = Exclusions::from_preferences(&desktop.player.preferences);
        assert!(menu.allows(&duet));
        assert!(!menu.allows(&song));
        assert!(desktop.player.preferences.hidden_track_labels.contains_key("one"));
        desktop.restore_recommendation("one", false);
        assert!(desktop.player.preferences.hidden_track_labels.is_empty());
        assert!(desktop.player.preferences.hidden_songs.is_empty());
        assert!(desktop.player.preferences.hidden_credits.is_empty());
        assert!(Exclusions::from_preferences(&desktop.player.preferences).allows(&song));
    }

    #[test]
    fn vibe_survives_100_sequential_skips_without_replaying_or_clustering() {
        use crate::vibe_taste::{Character, Mood, Taste};
        use std::collections::HashSet;
        let pool = (0..400).map(|i| Track {
            id: format!("fixture-{i}"), title: format!("Song {i}"),
            artists: format!("Artist {}", i % 20), duration_ms: 180_000.,
            music_video_type: Some("MUSIC_VIDEO_TYPE_ATV".into()), ..Default::default()
        }).collect::<Vec<_>>();
        let mut taste = Taste::build(&[], &[], &[], &[]);
        taste.downrank(&HashSet::new(), &HashSet::from([crate::vibe_taste::artist_key(&pool[0])]));
        let profile = crate::vibe_session::Profile::new(vec![], vec![], vec![],
            Character::Default, Mood::Any, Default::default());
        let tracks = taste.select(pool, Character::Default, 101, &HashSet::new(),
            &HashSet::new(), 0.15, &mut fastrand::Rng::with_seed(20261206));
        assert_eq!(tracks.len(), 101);
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        desktop.play_vibe(profile, tracks);
        let mut ids = HashSet::new();
        let mut artists = HashSet::new();
        let mut previous = String::new();
        for step in 0..=100 {
            if step > 0 { desktop.skip(true, false); }
            let current = desktop.player.queue().current().unwrap();
            assert!(ids.insert(current.id.clone()), "repeat at {step}");
            assert_ne!(current.artists, previous);
            assert_ne!(current.artists, "Artist 0");
            artists.insert(current.artists.clone());
            previous.clone_from(&current.artists);
        }
        assert_eq!(artists.len(), 19);
    }

    #[test]
    fn autoplay_prefetch_appends_without_restarting_playback_and_discards_stale_results() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let seed = Track { id: "seed".into(), ..Track::default() };
        let suggested = Track { id: "suggested".into(), ..Track::default() };
        desktop.play_tracks(vec![seed.clone()], 0, "test");
        desktop.player.preferences.autoplay_similar = true;
        desktop.player.set_status(Status::Playing, None);
        let session = desktop.player.queue().session();
        let pending = |desktop: &Desktop| {
            let request = desktop.player.queue().refill_request(true).unwrap();
            let (send, result) = mpsc::sync_channel(1);
            send.send(Ok(vec![suggested.clone()])).unwrap();
            RadioRefill { request, session: desktop.player.queue().session(), context: desktop.player.queue().context().map(str::to_owned), waiting: false, result }
        };
        desktop.radio_refill = Some(pending(&desktop));
        desktop.poll_radio_refill();
        assert_eq!(desktop.player.queue().entries().len(), 2);
        assert_eq!(desktop.player.queue().session(), session);
        assert_eq!(desktop.player.status, Status::Playing);
        assert_eq!(desktop.player.queue().current().unwrap().id, "seed");

        desktop.radio_refill = Some(pending(&desktop));
        desktop.play_tracks(vec![Track { id: "new".into(), ..Track::default() }], 0, "test");
        desktop.poll_radio_refill();
        assert_eq!(desktop.player.queue().entries().len(), 1);
        assert_eq!(desktop.player.queue().current().unwrap().id, "new");

        desktop.radio_refill = Some(pending(&desktop));
        desktop.player.preferences.autoplay_similar = false;
        desktop.poll_radio_refill();
        assert_eq!(desktop.player.queue().entries().len(), 1);

        desktop.player.preferences.autoplay_similar = true;
        let mut waiting = pending(&desktop);
        waiting.waiting = true;
        desktop.radio_refill = Some(waiting);
        desktop.player.set_status(Status::Loading, None);
        desktop.player.preferences.autoplay_similar = false;
        desktop.poll_radio_refill();
        assert_ne!(desktop.player.status, Status::Loading);
        assert!(desktop.player.queue().current().is_none());
    }

    #[test]
    fn bundled_home_fixture_matches_synthetic_library() {
        use slint::Model;
        let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let snapshot: LikedSnapshot = serde_json::from_slice(&synthetic_liked_snapshot().unwrap()).unwrap();
        let mut library = crate::library::Library::load(&assets, &snapshot).unwrap();
        let home = crate::home_snapshot::HomeSnapshot::load(&assets.join("home-fixture"), &mut library).unwrap();
        assert_eq!(library.len(), 1850);
        for (region, offset) in [(&home.russia, 0usize), (&home.world, 12)] {
            assert_eq!(region.row_count(), oryva_platform::catalog::TREND_TRACKS);
            for (position, row) in region.iter().enumerate() {
                let track = &library.tracks[offset + position];
                assert_eq!(row.rank, position as i32 + 1);
                assert_eq!(row.index, (offset + position) as i32);
                assert_eq!(row.title, track.title);
                assert_eq!(row.artist, track.artists);
                assert_eq!(row.duration, track.duration);
                assert_eq!(row.movement, if position < 6 { 1 } else if position < 12 { -1 } else { 2 });
                assert!(row.cover_slot > 0);
                assert!(library.covers[row.cover_slot as usize - 1].path(300).is_file());
            }
        }
        for (shelf, offset) in [(&home.weekly, 0usize), (&home.all_time, 12)] {
            assert_eq!(shelf.row_count(), 12);
            for (position, row) in shelf.iter().enumerate() {
                assert_eq!(row.index, (offset + position) as i32);
                assert_eq!(row.title, library.tracks[offset + position].title);
                assert!(row.play_count.parse::<u64>().is_ok());
                assert!(row.cover_slot > 0);
            }
        }
        assert_eq!(home.releases.row_count(), 12);
        assert!(home.releases.iter().all(|row| row.index == -1 && row.cover_slot > 0));
    }

}


pub struct Desktop {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    pub(crate) providers: crate::provider_accounts::Controller,
    pub library: LikedLibrary,
    pub player: PlayerState,
    pub audio: Option<StreamingPlayer>,
    switching_stream: bool,
    queued_variant: Option<(u64, u32)>,
    switch_backup: Option<AudioReady>,
    transition: Option<crossfade::Preparation>,
    outgoing: Option<AudioReady>,
    crossfade_output_ms: f64,
    output_monitor: oryva_platform::output_device::OutputDeviceMonitor,
    reopen_output: bool,
    output_retried: bool,
    // Some consumes the single source refresh for this load; retain history intent.
    source_retry_new_history: Option<bool>,
    failed_load: Option<u64>,
    range_recovery: Option<RangeRecovery>,
    pub(crate) playback_diagnostics: PlaybackDiagnostics,
    pub sidebar_expanded: bool,
    pub liked_view: i32,
    indices: HashMap<String, usize>,
    session_storage: Option<SessionWriter>,
    player_owner: Option<String>,
    pub(crate) account_commands: Option<mpsc::Sender<crate::account::Command>>,
    audio_fixture: Option<PathBuf>,
    audio_dir: Option<PathBuf>,
    catalog: Option<Catalog>,
    pub(crate) audio_cache: Option<AudioCache>,
    pub(crate) downloads: Option<AudioCache>,
    pub(crate) youtube: Option<Arc<oryva_platform::integrations::Access>>,
    remote_file: Option<Arc<AudioFile>>,
    audio_lifecycle: Lifecycle,
    audio_opening: Option<AudioOpening>,
    audio_request: Option<(u64, Track)>,
    audio_downloads: AudioDownloads,
    audio_progress: Arc<AtomicU8>,
    prefetch: Option<Prefetch>,
    adopted_prefetch: Option<(u64, Instant)>,
    play_requested: Option<(u64, Instant)>,
    radio_refill: Option<RadioRefill>,
    last_refill_session: Option<u64>,
    refill_due: Option<(u64, Instant)>,
    vibe_profile: Option<crate::vibe_session::Profile>,
    pub(crate) vibe_memory: Arc<crate::vibe_session::Memory>,
    history: crate::playback_history::Recorder,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionSnapshot {
    queue: Vec<Arc<Track>>,
    current_index: i32,
    current_track: Option<Track>,
    playback_context: Option<String>,
    playback_context_cover: Option<String>,
    repeat: RepeatMode,
    shuffle: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    shuffle_order: Option<ShuffleOrder>,
    sidebar_expanded: bool,
    liked_view: i32,
    vibe_memory: Arc<crate::vibe_session::Memory>,
    #[serde(flatten)]
    preferences: oryva_core::player_state::Preferences,
    playback_mode: Option<oryva_core::player_state::PlaybackMode>,
    position_ms: f64,
    duration_ms: f64,
}

// A single connection and CAS version belong to the worker. Synchronous
// barriers are reserved for shutdown, explicit fixture checks and sign-out.
type SessionWrite = (SessionSnapshot, Option<mpsc::Sender<Result<(), String>>>);
struct SessionWriter {
    wake: mpsc::SyncSender<()>,
    pending: Arc<std::sync::Mutex<Option<SessionWrite>>>,
}
impl SessionWriter {
    fn new(mut storage: SqliteStorage, mut version: Option<i64>, owner: Option<String>) -> Result<Self, Box<dyn Error>> {
        let (wake, receive) = mpsc::sync_channel(1);
        let pending = Arc::new(std::sync::Mutex::new(None::<SessionWrite>));
        let next = pending.clone();
        std::thread::Builder::new().name("oryva-session-writer".into()).spawn(move || {
            let mut last = None;
            while receive.recv().is_ok() {
                let Some((snapshot, reply)) = next.lock().unwrap().take() else { continue };
                let key = owner.as_deref().map_or(SnapshotKey::Player, |owner| SnapshotKey::AccountPlayer { owner });
                let result = serde_json::to_vec(&snapshot).map_err(|error| error.to_string()).and_then(|bytes| {
                    if last.as_ref() == Some(&bytes) { return Ok(()); }
                    match storage.save(key, version, &bytes) {
                        Ok(SaveResult::Saved(next)) => { version = Some(next); last = Some(bytes); Ok(()) }
                        Ok(SaveResult::Conflict) => Err("native session was updated by another window; skipped saving this one".into()),
                        Err(error) => Err(error.to_string()),
                    }
                });
                if let Some(reply) = reply { let _ = reply.send(result); }
                else if let Err(error) = result { eprintln!("Save playback checkpoint: {error}"); }
            }
        })?;
        Ok(Self { wake, pending })
    }
    fn save(&mut self, snapshot: SessionSnapshot, sync: bool) -> Result<(), Box<dyn Error>> {
        let (reply, result) = sync.then(mpsc::channel).unzip();
        // Only the latest complete state matters. Exclusive access protects a waiting barrier.
        *self.pending.lock().unwrap() = Some((snapshot, reply));
        if let Err(mpsc::TrySendError::Disconnected(_)) = self.wake.try_send(()) {
            return Err("Session writer stopped".into());
        }
        if let Some(result) = result {
            result.recv_timeout(Duration::from_secs(10))?.map_err(Box::<dyn Error>::from)?;
        }
        Ok(())
    }
}

struct RadioRefill {
    request: RefillRequest,
    session: u64,
    context: Option<String>,
    waiting: bool,
    result: Receiver<Result<Vec<Track>, String>>,
}

struct Prefetch {
    id: String,
    quality: oryva_core::player_state::AudioQuality,
    download: AudioDownload,
}

struct AudioDownload {
    // Restored queues start at session zero. Only None means speculative prefetch.
    session: Option<u64>,
    cancelled: Arc<AtomicBool>,
    result: Receiver<Result<Arc<AudioFile>, String>>,
    progress: Arc<AtomicU8>,
}

struct RangeRecovery {
    progress: u8,
    since: Instant,
    source: AudioRecovery,
}

// Included only in the user-initiated connectivity export. Do not retain
// errors, URLs, track IDs or titles. Reset when the account changes.
#[derive(Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlaybackDiagnostics {
    range_403: u32,
    resumed_after_403: u32,
    recovery_timeouts: u32,
    failed_loads: u32,
    failures_with_403: u32,
    failures_with_502: u32,
    rate_limits: u32,
    #[serde(skip)]
    awaiting_pcm: bool,
}

impl PlaybackDiagnostics {
    fn denied_range(&mut self) {
        self.range_403 += 1;
        self.awaiting_pcm = true;
    }

    fn started(&mut self) {
        if std::mem::take(&mut self.awaiting_pcm) { self.resumed_after_403 += 1; }
    }

    fn failed(&mut self, error: &str) {
        self.awaiting_pcm = false;
        self.failed_loads += 1;
        self.failures_with_403 += u32::from(error.contains("HTTP 403"));
        self.failures_with_502 += u32::from(error.contains("HTTP 502"));
        self.rate_limits += u32::from(rate_limited(error));
    }
}

// Blocking media requests cannot always be interrupted while waiting for
// headers or a socket read. Retire cancelled workers immediately, but retain
// their receivers until completion to bound resource use during rapid skips.
const MAX_AUDIO_WORKERS: usize = 3;
// Ready prefetches are free; give an in-flight one a short chance to
// finish, then retire it so a slow speculative request cannot stall Play.
const PREFETCH_ADOPTION_GRACE: Duration = Duration::from_millis(150);
const RANGE_RECOVERY_IDLE: Duration = Duration::from_secs(12);
const AUDIO_LOAD_IDLE: Duration = Duration::from_secs(45);

#[derive(Default)]
struct AudioDownloads {
    active: Option<AudioDownload>,
    last_progress: Option<(u8, Instant)>,
    retired: Vec<AudioDownload>,
}

impl AudioDownloads {
    fn prune(&mut self) {
        self.retired.retain(|download| {
            // A successful worker can still be writing the cache after
            // delivering its file. The sender's lifetime bounds that work too.
            loop {
                match download.result.try_recv() {
                    Ok(_) => continue,
                    Err(TryRecvError::Empty) => return true,
                    Err(TryRecvError::Disconnected) => return false,
                }
            }
        });
    }

    fn retire(&mut self, download: AudioDownload) {
        download.cancelled.store(true, Ordering::Relaxed);
        self.retired.push(download);
        self.prune();
    }
    fn cancel(&mut self) {
        self.last_progress = None;
        if let Some(download) = self.active.take() { self.retire(download); }
        self.prune();
    }

    fn can_start(&mut self) -> bool {
        self.prune();
        self.active.is_none() && self.retired.len() < MAX_AUDIO_WORKERS
    }

    fn busy(&self) -> bool {
        self.active.is_some() || !self.retired.is_empty()
    }

    fn take_ready(&mut self) -> Option<(u64, Result<Arc<AudioFile>, String>)> {
        self.prune();
        let download = self.active.as_ref()?;
        let result = match download.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err("Audio download stopped".into()),
            Err(TryRecvError::Empty) => return None,
        };
        self.last_progress = None;
        let download = self.active.take()?;
        let session = download.session;
        self.retired.push(download);
        self.prune();
        Some((session?, result))
    }
}

pub(crate) struct AccountPlayer {
    owner: String,
    writer: SessionWriter,
    player: PlayerState,
    sidebar_expanded: bool,
    liked_view: i32,
    vibe_memory: Arc<crate::vibe_session::Memory>,
}

impl AccountPlayer {
    pub(crate) fn load(owner: &str) -> Result<Box<Self>, Box<dyn Error>> {
        Self::load_with_legacy(owner, None)
    }

    pub(crate) fn load_with_legacy(owner: &str, legacy: Option<&[u8]>) -> Result<Box<Self>, Box<dyn Error>> {
        let directory = profile_dir()?;
        std::fs::create_dir_all(&directory)?;
        let mut storage = SqliteStorage::open(directory.join("snapshots.sqlite3"))?;
        if let Some(bytes) = legacy {
            storage.import_account_player(owner, bytes)?;
        }
        let saved = storage.load(SnapshotKey::AccountPlayer { owner })?;
        let (player, sidebar_expanded, liked_view, vibe_memory) = if let Some(snapshot) = &saved {
            let stored: NativeSession = serde_json::from_slice(&snapshot.bytes)?;
            let player = restore_player(stored.player, stored.shuffle_order);
            (player, stored.sidebar_expanded, stored.liked_view.clamp(0, 1),
                Arc::new(crate::vibe_session::Memory::restore(stored.vibe_memory)))
        } else {
            let mut player = PlayerState::default();
            player.preferences.theme_preset = "system".into();
            (player, false, 1, Arc::default())
        };
        let writer = SessionWriter::new(storage, saved.map(|entry| entry.version), Some(owner.to_owned()))?;
        Ok(Box::new(Self { owner: owner.to_owned(), writer, player, sidebar_expanded, liked_view, vibe_memory }))
    }
}

impl Desktop {
    pub fn open(
        assets: &Path, audio_fixture: Option<PathBuf>, remember_session: bool, catalog: Option<Catalog>, fixture: bool,
    ) -> Result<Self, Box<dyn Error>> {
        if !fixture {
            return Ok(Self {
                output_monitor: Default::default(), reopen_output: false,
                output_retried: false,
                source_retry_new_history: None,
                switching_stream: false, switch_backup: None, queued_variant: None,
                failed_load: None,
                range_recovery: None,
                playback_diagnostics: Default::default(),
                library: LikedLibrary::default(), player: PlayerState::default(), audio: None,
                transition: None, outgoing: None, crossfade_output_ms: 0.,
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                providers: Default::default(),
                sidebar_expanded: false, liked_view: 1, indices: HashMap::new(), session_storage: None, player_owner: None, account_commands: None,
                vibe_memory: Default::default(),
                audio_fixture: None, audio_dir: std::env::var_os("ORYVA_UI_AUDIO_DIR").map(PathBuf::from),
                catalog, audio_cache: None, downloads: None, youtube: None, remote_file: None, audio_lifecycle: Lifecycle::new(), audio_opening: None, audio_request: None, audio_downloads: Default::default(), audio_progress: Arc::new(AtomicU8::new(0)), prefetch: None, adopted_prefetch: None, play_requested: None, radio_refill: None, last_refill_session: None, refill_due: None, vibe_profile: None, history: Default::default(),
            });
        }
        let raw = match std::fs::read(assets.join("data/liked-tracks.json")) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => synthetic_liked_snapshot()?,
            Err(error) => return Err(error.into()),
        };
        let database = profile_dir()?.join("snapshots.sqlite3");
        std::fs::create_dir_all(database.parent().expect("profile directory"))?;
        let mut storage = SqliteStorage::open(database)?;
        storage.import_liked_snapshot(OWNER, &raw)?;
        let saved = storage.load(SnapshotKey::LikedSongs { owner: OWNER })?;
        // An explicitly supplied fixture is authoritative for this run, even
        // if the profile already has a different fixture snapshot.
        let bytes = saved.as_ref().filter(|snapshot| snapshot.bytes == raw)
            .map_or(raw.as_slice(), |snapshot| snapshot.bytes.as_slice());
        let snapshot: LikedSnapshot = serde_json::from_slice(bytes)?;
        let mut library = LikedLibrary::default();
        library.set_owner(OWNER.into());
        let token = library.begin_refresh(None);
        assert!(library.restore(token, snapshot));
        library.cancel_refresh(token);
        let indices: HashMap<_, _> = library.visible().iter().enumerate()
            .map(|(index, track)| (track.id.clone(), index)).collect();
        let saved = if remember_session { storage.load(SnapshotKey::Player)? } else { None };
        let mut player = PlayerState::default();
        let mut vibe_memory = Arc::default();
        let mut sidebar_expanded = false;
        let mut liked_view = 1;
        if let Some(snapshot) = &saved {
            let stored: NativeSession = serde_json::from_slice(&snapshot.bytes)?;
            sidebar_expanded = stored.sidebar_expanded;
            liked_view = stored.liked_view.clamp(0, 1);
            vibe_memory = Arc::new(crate::vibe_session::Memory::restore(stored.vibe_memory));
            player = restore_player(stored.player, stored.shuffle_order);
            if catalog.is_none() && player.queue().current().is_some_and(|track| !track.id.starts_with("local:") && !indices.contains_key(&track.id)) {
                let _ = player.stop_and_clear();
            }
        }
        Ok(Self {
            library, indices, audio_fixture, sidebar_expanded, liked_view,
            session_storage: if remember_session { Some(SessionWriter::new(storage, saved.map(|entry| entry.version), None)?) } else { None },
            player_owner: None,
            account_commands: None,
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
            providers: Default::default(),
            audio_dir: std::env::var_os("ORYVA_UI_AUDIO_DIR").map(PathBuf::from),
            audio: None,
            transition: None, outgoing: None, crossfade_output_ms: 0.,
            output_monitor: Default::default(),
            reopen_output: false,
            output_retried: false,
            source_retry_new_history: None,
            switching_stream: false, switch_backup: None, queued_variant: None,
            failed_load: None,
            range_recovery: None,
            playback_diagnostics: Default::default(),
            player,
            catalog,
            audio_cache: None,
            downloads: None,
            youtube: None,
            remote_file: None,
            audio_lifecycle: Lifecycle::new(),
            audio_opening: None,
            audio_request: None,
            audio_downloads: Default::default(),
            audio_progress: Arc::new(AtomicU8::new(0)),
            prefetch: None,
            adopted_prefetch: None,
            play_requested: None,
            radio_refill: None,
            last_refill_session: None,
            refill_due: None,
            vibe_profile: None,
            vibe_memory,
            history: Default::default(),
        })
    }

    pub fn save_session(&mut self, expanded: bool) -> Result<(), Box<dyn Error>> {
        self.write_session(expanded, true)
    }

    pub fn queue_session(&mut self, expanded: bool) -> Result<(), Box<dyn Error>> {
        self.write_session(expanded, false)
    }

    fn write_session(&mut self, expanded: bool, sync: bool) -> Result<(), Box<dyn Error>> {
        if self.session_storage.is_none() { return Ok(()) }
        let snapshot = self.session_snapshot(expanded);
        self.session_storage.as_mut().unwrap().save(snapshot, sync)
    }

    fn session_snapshot(&self, expanded: bool) -> SessionSnapshot {
        let mut queue = self.player.queue().snapshot();
        let resume = self.player.preferences.default_playback_context
            == oryva_core::player_state::DefaultPlaybackContext::Resume;
        if !resume {
            queue.queue = &[];
            queue.current_index = -1;
            queue.current_track = None;
            queue.playback_context = None;
            queue.playback_context_cover = None;
        }
        SessionSnapshot {
            queue: queue.queue.to_vec(),
            current_index: queue.current_index,
            current_track: queue.current_track.cloned(),
            playback_context: queue.playback_context.map(str::to_owned),
            playback_context_cover: queue.playback_context_cover.map(str::to_owned),
            repeat: queue.repeat,
            shuffle: queue.shuffle,
            shuffle_order: if resume { self.player.queue().shuffle_order() } else { None },
            sidebar_expanded: expanded,
            liked_view: self.liked_view,
            vibe_memory: self.vibe_memory.clone(),
            preferences: self.player.preferences.clone(),
            playback_mode: self.player.playback_mode.filter(|_| resume),
            position_ms: if resume { self.player.position_ms } else { 0.0 },
            duration_ms: if resume { self.player.duration_ms } else { 0.0 },
        }
    }

    pub(crate) fn account_owner(&self) -> Option<&str> { self.player_owner.as_deref() }

    pub fn restore_account_player(&mut self, owner: String, prepared: Option<Result<Box<AccountPlayer>, String>>) -> Result<bool, Box<dyn Error>> {
        if self.player_owner.as_deref() == Some(&owner) { return Ok(false); }
        let prepared = prepared.ok_or("missing account player")??;
        if prepared.owner != owner { return Err("account player owner mismatch".into()); }
        let directory = profile_dir()?;
        if let Some(catalog) = &mut self.catalog {
            catalog.reset_playback_search();
            catalog.element.reset();
        }
        self.cancel_vibe();
        self.vibe_memory = prepared.vibe_memory;
        self.radio_refill = None;
        self.last_refill_session = None;
        self.refill_due = None;
        self.sidebar_expanded = prepared.sidebar_expanded;
        self.liked_view = prepared.liked_view;
        self.player = prepared.player;
        self.audio_cache = Some(AudioCache::new(
            &directory, &owner, cache_limit_bytes(self.player.preferences.audio_cache_limit_gb),
        ));
        self.downloads = crate::downloads::storage(&owner);
        if let Some(catalog) = &self.catalog {
            catalog.element.restore(&owner);
        }
        self.youtube = None;
        self.session_storage = Some(prepared.writer);
        self.player_owner = Some(owner);
        self.playback_diagnostics = Default::default();
        Ok(true)
    }

    pub fn detach_account_player(&mut self, expanded: bool) -> Result<(), Box<dyn Error>> {
        if let Some(catalog) = &mut self.catalog {
            catalog.reset_playback_search();
            catalog.element.reset();
        }
        let saved = self.save_session(expanded);
        self.session_storage = None;
        self.player_owner = None;
        self.playback_diagnostics = Default::default();
        self.audio_cache = None;
        self.downloads = None;
        self.youtube = None;
        self.clear_playback();
        self.vibe_memory = Arc::default();
        self.player = PlayerState::default();
        self.sidebar_expanded = false;
        self.liked_view = 1;
        saved
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.indices.get(id).copied()
    }

    pub fn clear_playback(&mut self) {
        self.output_monitor.reset();
        self.cancel_vibe();
        let effect = self.player.stop_and_clear();
        self.apply(effect);
    }

    fn cancel_vibe(&mut self) {
        if let Some(profile) = self.vibe_profile.take() { profile.cancel(); }
    }

    pub fn select(&mut self, index: usize, shuffle: bool, play: bool) {
        self.radio_refill = None;
        self.last_refill_session = None; self.refill_due = None;
        let tracks = self.library.visible();
        let Some(track) = tracks.get(index) else { return };
        let effect = self.player.edit_queue(0.0, |queue| {
            let context = ContextUpdate { context: Some(Some("likes".into())), cover: None };
            if shuffle || (play && queue.is_shuffled()) {
                if !queue.play_shuffled(tracks.iter().map(|t| (**t).clone()).collect(),
                    Some(index), context, |n| fastrand::usize(..n)) {
                    return PlaybackAction::Unchanged;
                }
            } else if let Some(position) = queue.entries().iter().position(|t| t.id == track.id) {
                queue.select(position as i32);
            } else {
                queue.play_track((**track).clone(), tracks.iter().map(|t| (**t).clone()).collect(),
                    PlayOptions { index: Some(index as i32), context, ..Default::default() },
                    |n| fastrand::usize(..n));
            }
            PlaybackAction::Play
        });
        if crate::vibe_taste::Character::from_context(self.player.queue().context()).is_none() {
            self.cancel_vibe();
        }
        if play {
            self.apply(effect);
        } else {
            self.cancel_audio_request();
            self.retire_audio();
            self.player.set_status(Status::Paused, None);
        }
    }

    fn vibe_departure(&self) -> Option<(Arc<Track>, f64, f64, i32)> {
        self.vibe_profile.as_ref()?;
        crate::vibe_taste::Character::from_context(self.player.queue().context())?;
        let track = self.player.queue().current_shared()?;
        let duration = if self.player.duration_ms > 0.0 { self.player.duration_ms } else { track.duration_ms };
        Some((track, self.player.position_ms, duration, self.player.queue().cursor()))
    }

    fn finish_vibe_departure(&self, before: Option<(Arc<Track>, f64, f64, i32)>, completed: bool, refill: bool) {
        let Some((track, position, duration, cursor)) = before else { return };
        if !refill && self.player.queue().current().is_some_and(|current| current.id == track.id) { return; }
        let backwards = !refill && self.player.queue().cursor() >= 0 && self.player.queue().cursor() < cursor;
        if let Some(profile) = &self.vibe_profile {
            profile.record_departure(track, position, duration, backwards || completed);
        }
    }

    pub fn sync_vibe_likes(&self, ids: &std::collections::HashSet<String>, tracks: Vec<Track>) {
        if let Some(profile) = &self.vibe_profile { profile.update_likes(ids, tracks); }
    }

    fn prune_recommendations(player: &mut PlayerState, restoring: bool) -> usize {
        let exclusions = crate::vibe_session::Exclusions::from_preferences(&player.preferences);
        let vibe = crate::vibe_taste::Character::from_context(player.queue().context()).is_some();
        let mut removed = 0;
        let _ = player.edit_queue(0., |queue| {
            removed = queue.prune_recommendations(restoring, |track| {
                exclusions.allows(track) && (!vibe || crate::vibe_taste::is_vibe_track(track))
            });
            PlaybackAction::Unchanged
        });
        removed
    }

    pub fn restore_recommendation(&mut self, key: &str, artist: bool) {
        let prefs = &mut self.player.preferences;
        if artist {
            prefs.hidden_recommendation_artists.remove(key);
            prefs.hidden_credits.remove(key);
        }
        else {
            prefs.hidden_recommendation_tracks.remove(key);
            prefs.hidden_track_labels.remove(key);
            prefs.hidden_songs.remove(key);
        }
        if let Some(profile) = &self.vibe_profile {
            profile.set_exclusions(crate::vibe_session::Exclusions::from_preferences(prefs));
        }
    }

    pub fn toggle_recommendation(&mut self, track: &Track, artist: bool) {
        let mut exclusions = crate::vibe_session::Exclusions::from_preferences(&self.player.preferences);
        let prefs = &mut self.player.preferences;
        let primary = crate::vibe_session::primary(track);
        let credit = oryva_core::client_track::ArtistCredit {
            name: primary.into(),
            id: track.artist_list.as_ref().and_then(|list| list.first())
                .and_then(|a| a.id.clone()).or_else(|| track.artist_id.clone())
                .filter(|id| !id.is_empty() && id != "unknown"),
        };
        if artist {
            let key = crate::vibe_session::name_key(primary);
            if exclusions.toggle_artist(track) {
                prefs.hidden_credits.insert(key, credit);
            } else {
                prefs.hidden_credits.remove(&key);
            }
        } else {
            if exclusions.toggle_track(track) {
                prefs.hidden_track_labels.insert(track.id.clone(), format!("{} · {}", track.title, track.artists));
                prefs.hidden_songs.insert(track.id.clone(), oryva_core::player_state::HiddenSong {
                    title: track.title.clone(), artists: track.artists.clone(), primary: credit,
                    cover: track.cover_url.clone(), album: track.album.clone(),
                });
            } else {
                let id = crate::vibe_taste::track_key(&track.id);
                prefs.hidden_track_labels.retain(|key, _| crate::vibe_taste::track_key(key) != id);
                prefs.hidden_songs.retain(|key, _| crate::vibe_taste::track_key(key) != id);
            }
        }
        exclusions.save_hidden(&mut self.player.preferences);
        if let Some(profile) = &self.vibe_profile {
            profile.set_exclusions(exclusions);
        }
        if Self::prune_recommendations(&mut self.player, false) > 0 {
            if self.radio_refill.is_none() {
                self.last_refill_session = None;
                self.refill_due = None;
            }
            let queue = self.player.queue();
            let next = queue.next_index(true).and_then(|i| queue.entries().get(i as usize));
            if self.prefetch.as_ref().is_some_and(|p| next.is_none_or(|t| t.id != p.id)) {
                self.cancel_prefetch();
            }
        }
    }

    pub fn has_vibe_profile(&self) -> bool { self.vibe_profile.is_some() }

    pub fn vibe_artist(&self) -> Option<&str> {
        crate::vibe_taste::Character::from_context(self.player.queue().context())?;
        self.vibe_profile.as_ref()?.artist.as_deref()
    }

    pub fn skip(&mut self, next: bool, auto_end: bool) {
        if next && self.player.queue().next_index(auto_end).is_none() {
            if !self.player.queue().is_radio() && !self.player.preferences.autoplay_similar {
                self.radio_refill = None;
            }
            if self.radio_refill.is_some() {
                if self.radio_refill.as_ref().is_some_and(|refill| !refill.waiting) {
                    self.finish_vibe_departure(self.vibe_departure(), auto_end, true);
                    self.wait_for_refill();
                    if let Some(refill) = self.radio_refill.as_mut() { refill.waiting = true; }
                }
                return;
            }
            if self.catalog.is_some()
                && let Some(request) = self.player.queue().refill_request(self.player.preferences.autoplay_similar)
            {
                self.finish_vibe_departure(self.vibe_departure(), auto_end, true);
                self.begin_refill(request, true);
                return;
            }
        }
        // Keep a background radio refill while advancing within the same
        // context; an explicit new queue cancels it in play_tracks/select.
        if self.radio_refill.as_ref().is_some_and(|refill| refill.waiting) {
            self.radio_refill = None;
        }
        self.skip_without_refill(next, auto_end);
    }

    fn skip_without_refill(&mut self, next: bool, auto_end: bool) {
        let effect = self.advance_queue(next, auto_end);
        self.apply(effect);
    }

    fn advance_queue(&mut self, next: bool, auto_end: bool) -> PlayerEffect {
        let before = self.vibe_departure();
        let position = self.player.position_ms;
        let effect = self.player.edit_queue(0.0, |queue| {
            if !next { return queue.skip_previous(position, false); }
            // Keep the prefetched first track at the cycle boundary, but
            // randomize the remaining rows again for the new pass.
            if queue.is_shuffled() && queue.cursor() > 0 && queue.next_index(auto_end) == Some(0)
                && queue.select_manually(0, |n| fastrand::usize(..n)) {
                return PlaybackAction::Play;
            }
            queue.skip_next(auto_end, false)
        });
        self.finish_vibe_departure(before, auto_end, false);
        effect
    }

    pub fn play_queue_position(&mut self, position: i32) {
        let before = self.vibe_departure();
        let effect = self.player.edit_queue(0.0, |queue| {
            // A jump inside the existing queue (including swipe back) keeps
            // the surrounding history and upcoming tracks in place.
            if queue.select(position) {
                PlaybackAction::Play
            } else { PlaybackAction::Unchanged }
        });
        self.finish_vibe_departure(before, false, false);
        self.apply(effect);
    }

    pub fn remove_queue_position(&mut self, position: i32) {
        let before = self.vibe_departure();
        let effect = self.player.edit_queue(0.0, |queue| {
            queue.remove(position).unwrap_or(PlaybackAction::Unchanged)
        });
        self.finish_vibe_departure(before, false, false);
        self.apply(effect);
    }

    pub(crate) fn remove_local_from_queue(&mut self, id: &str) {
        let effect = self.player.edit_queue(0.0, |queue| {
            queue.discard_unavailable(|track| track.id == id)
        });
        self.apply(effect);
    }

    pub fn play_vibe(&mut self, profile: crate::vibe_session::Profile, tracks: Vec<Track>) {
        if tracks.is_empty() { return; }
        let context = profile.character.context(profile.mood, profile.language);
        self.play_tracks(tracks, 0, &context);
        self.vibe_profile = Some(profile);
    }

    pub fn needs_vibe_profile(&self) -> Option<(crate::vibe_taste::Character, crate::vibe_taste::Mood, crate::vibe_language::Language)> {
        if self.vibe_profile.is_some() { return None; }
        crate::vibe_taste::Character::from_context(self.player.queue().context())
            .map(|character| (character, crate::vibe_taste::Mood::from_context(self.player.queue().context()), crate::vibe_language::Language::from_context(self.player.queue().context())))
    }

    pub fn restore_vibe_profile(&mut self, profile: crate::vibe_session::Profile) {
        if self.needs_vibe_profile() == Some((profile.character, profile.mood, profile.language)) {
            self.vibe_profile = Some(profile);
        }
    }

    pub fn play_tracks(&mut self, tracks: Vec<Track>, start: usize, context: &str) {
        self.play_tracks_at(tracks, start, context, 0.0);
    }

    pub(crate) fn play_tracks_at(&mut self, tracks: Vec<Track>, start: usize, context: &str, position_ms: f64) {
        self.radio_refill = None;
        self.last_refill_session = None; self.refill_due = None;
        if start >= tracks.len() { return; }
        let position = tracks.iter().skip(start).position(|track| track.only_on_device.is_none()).map(|offset| start + offset)
            .or_else(|| tracks.iter().position(|track| track.only_on_device.is_none()));
        let Some(position) = position else { return; };
        let start = tracks[..position].iter().filter(|track| track.only_on_device.is_none()).count();
        let tracks: Vec<_> = tracks.into_iter().filter(|track| track.only_on_device.is_none()).collect();
        self.cancel_vibe();
        let Some(first) = tracks.get(start).cloned() else { return };
        let cover = crate::vibe_taste::Character::from_context(Some(context)).map(|_| {
            (!first.cover_url.is_empty()).then(|| first.cover_url.clone())
        });
        let position_ms = position_ms.max(0.0).min(if first.duration_ms > 0.0 { first.duration_ms } else { position_ms.max(0.0) });
        let effect = self.player.edit_queue(position_ms, |queue| {
            queue.play_track(first, tracks, PlayOptions {
                index: Some(start as i32),
                context: ContextUpdate { context: Some(Some(context.into())), cover },
                ..Default::default()
            }, |n| fastrand::usize(..n));
            PlaybackAction::Play
        });
        self.apply(effect);
    }

    pub fn shuffle_tracks(&mut self, tracks: Vec<Track>, context: &str) {
        self.radio_refill = None;
        self.last_refill_session = None; self.refill_due = None;
        let tracks = tracks.into_iter().filter(|track| track.only_on_device.is_none()).collect();
        let effect = self.player.edit_queue(0.0, |queue| {
            let context = ContextUpdate { context: Some(Some(context.into())), cover: None };
            if queue.play_shuffled(tracks, None, context, |n| fastrand::usize(..n)) {
                PlaybackAction::Play
            } else {
                PlaybackAction::Unchanged
            }
        });
        if matches!(effect, PlayerEffect::Load { .. }) { self.cancel_vibe(); }
        self.apply(effect);
    }

    pub fn enqueue_tracks(&mut self, tracks: Vec<Track>, play_next: bool) {
        let tracks: Vec<_> = tracks.into_iter().filter(|track| track.only_on_device.is_none()).collect();
        let effect = self.player.edit_queue(0.0, |queue| {
            if play_next {
                return tracks.into_iter().next().map_or(PlaybackAction::Unchanged, |track| queue.play_next(track));
            }
            for track in tracks.into_iter().rev() {
                queue.add_to_queue(track);
            }
            PlaybackAction::Unchanged
        });
        self.apply(effect);
    }

    pub fn toggle(&mut self) {
        if self.player.queue().current().is_none() {
            return;
        }
        let effect = if matches!(self.player.status, Status::Playing | Status::Loading) {
            self.player.pause(self.audio.as_ref().map(|audio| audio.position().as_millis() as f64))
        } else {
            self.player.resume(self.audio.as_ref().is_some_and(|audio| {
                self.reopen_output || !audio.finished() && !audio.failed()
            }))
        };
        self.apply(effect);
    }

    pub fn seek(&mut self, fraction: f32) {
        if self.player.queue().current().is_some() {
            let target = f64::from(fraction) * self.player.timeline_duration_ms();
            if target < self.player.position_ms { self.history.seek_backward(); }
            let effect = self.player.seek(target);
            self.apply(effect);
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        let volume = volume.clamp(0.0, 1.0);
        let prefs = &mut self.player.preferences;
        if volume > 0.0 {
            prefs.last_unmuted_volume = None;
        } else if prefs.volume > 0.0 {
            prefs.last_unmuted_volume = Some(prefs.volume as f32);
        }
        prefs.volume = f64::from(volume);
        if let Some(audio) = &self.audio {
            audio.set_volume(volume);
        }
        if let Some(old) = &self.outgoing { old.audio.set_volume(volume); }
        if let Some(old) = &self.switch_backup { old.audio.set_volume(volume); }
    }

    pub fn toggle_mute(&mut self) {
        if self.player.preferences.volume > 0.0 {
            self.set_volume(0.0);
        } else {
            let gain = self.player.preferences.last_unmuted_volume
                .filter(|&v| v > 0.0 && v <= 1.0).unwrap_or(0.7 * 0.7);
            self.set_volume(gain);
        }
    }

    pub fn sync_mix(&self) {
        for audio in self.audio.iter().chain(self.outgoing.iter().map(|old| &old.audio)) {
            let prefs = &self.player.preferences;
            audio.set_mix(prefs.mono_audio, prefs.channel_balance, prefs.normalize_volume.then_some(prefs.normalization_level));
        }
    }

    pub fn sync_effects(&self) {
        for audio in self.audio.iter().chain(self.outgoing.iter().map(|old| &old.audio)) {
            let prefs = &self.player.preferences;
            audio.set_effects(prefs.is_eq_enabled, &prefs.eq_gains, prefs.is_reverb_enabled, prefs.reverb_level as f32);
            audio.set_rate(prefs.playback_rate as f32, prefs.pitch_semitones as f32, prefs.is_pitch_linked);
        }
    }

    pub fn toggle_shuffle(&mut self) {
        let _ = self.player.edit_queue(0.0, |queue| {
            queue.set_shuffle(!queue.is_shuffled(), |n| fastrand::usize(..n));
            PlaybackAction::Unchanged
        });
    }

    pub fn cycle_repeat(&mut self) {
        let _ = self.player.edit_queue(0.0, |queue| {
            queue.cycle_repeat();
            PlaybackAction::Unchanged
        });
    }

    pub fn repeat_index(&self) -> i32 {
        match self.player.queue().repeat() {
            RepeatMode::Off => 0,
            RepeatMode::All => 1,
            RepeatMode::One => 2,
        }
    }

    pub fn listen_for_audio(&mut self, ui: slint::Weak<crate::MainWindow>) {
        self.audio_lifecycle.listen(ui);
    }

    pub fn accept_ready_audio(&mut self) {
        if self.queued_variant.is_some() && self.audio_downloads.can_start()
            && let Some((session, id)) = self.queued_variant.take() {
            let index = self.stream_choices().position(|f| f.id == id);
            if let Some(index) = index { self.switch_stream(session, index); }
        }
        self.poll_audio_download();
        self.poll_audio_open();
        if let (Some(_), Some(new)) = (&self.switch_backup, &self.audio) {
            if new.failed() || (new.finished() && new.first_output_at().is_none()) {
                let old = self.switch_backup.take().unwrap();
                old.audio.cancel_replacement();
                if matches!(self.player.status, Status::Playing | Status::Loading) { old.audio.play(); }
                self.audio_lifecycle.retire(AudioReady { audio: self.audio.replace(old.audio).unwrap(), file: self.remote_file.take() });
                self.remote_file = old.file;
                let restored = self.audio.as_ref().unwrap();
                self.player.position_ms = restored.position().as_millis() as f64;
                if !restored.duration().is_zero() { self.player.duration_ms = restored.duration().as_millis() as f64; }
            } else if let Some(start) = new.first_output_at() {
                if start.elapsed() >= Duration::from_millis(300) {
                    self.audio_lifecycle.retire(self.switch_backup.take().unwrap());
                }
            }
        }
    }

    pub fn change_output(&mut self, id: String) {
        if self.player.preferences.audio_output_id == id { return; }
        self.player.preferences.audio_output_id = id;
        self.output_monitor.reset();
        if self.audio.is_none() { return; }
        self.reopen_output = true;
        if self.player.status == Status::Playing && self.player.preferences.pause_on_device_change {
            self.toggle();
        } else if matches!(self.player.status, Status::Playing | Status::Loading) {
            self.apply(PlayerEffect::Resume);
        }
    }

    pub fn tick(&mut self, advance: bool) {
        if self.output_monitor.changed(self.audio.is_some() && self.player.status == Status::Playing
            && self.player.preferences.audio_output_id.is_empty() && self.player.preferences.pause_on_device_change)
        {
            self.toggle();
            // CPAL retains the old endpoint. Keep the loaded source for
            // resume, but open a fresh output stream when playback restarts.
            self.reopen_output = true;
        }
        self.accept_ready_audio();
        if self.player.status == Status::Playing && self.audio.as_ref()
            .is_some_and(|audio| audio.is_playing() && !audio.failed() && !audio.output_active()) {
            self.audio_progress.store(90, Ordering::Relaxed);
            self.player.set_status(Status::Loading, None);
        }
        // Device initialization is not playback: the decoder can still be
        // waiting for its first network packet. Publish Playing only once
        // PCM has actually been accepted by the output sink.
        if self.player.status == Status::Loading {
            if let Some(audio) = self.audio.as_ref() {
                if audio.output_active() || (audio.finished() && audio.submitted_ms() > 0) {
                    let session = self.player.queue().session();
                    if let Some((_, requested)) = self.play_requested.take().filter(|(id, _)| *id == session) {
                        if let Some(at) = audio.first_output_at() {
                            playback_debug(format_args!("stage=startup_pcm session={session} elapsed_s={:.6} observed_lag_us={}",
                                at.saturating_duration_since(requested).as_secs_f64(), at.elapsed().as_micros()));
                        }
                    }
                    self.audio_progress.store(100, Ordering::Relaxed);
                    self.player.set_status(Status::Playing, None);
                    self.playback_diagnostics.started();
                    if let Some(profile) = &self.vibe_profile { profile.playback_started(); }
                    playback_debug(format_args!("stage=playing session={} duration_ms={:.0}", self.player.queue().session(), self.player.duration_ms));
                } else if audio.finished() {
                    self.failed_load = Some(self.player.queue().session());
                    let error = "Audio ended before the first samples";
                    self.playback_diagnostics.failed(error);
                    self.player.set_status(Status::Error, Some(error.into()));
                }
            }
        }
        self.poll_radio_refill();
        self.maybe_refill_early();
        if !self.switching_stream && self.switch_backup.is_none() && self.crossfade(advance) { return; }
        self.maybe_prefetch_audio();
        self.history.retry_pending();
        self.checkpoint_history(false, false, false);
        if let Some(audio) = self.audio.as_ref().filter(|_| !self.reopen_output) {
            self.player.position_ms = audio.position().as_millis() as f64;
            if audio.failed() {
                let device = audio.output_failed();
                let limited = audio.rate_limited();
                let submitted = audio.submitted_ms();
                if audio.needs_source_refresh() && self.refresh_audio_source(false) { return; }
                if device && !self.output_retried && submitted > 0
                    && matches!(self.player.status, Status::Playing | Status::Paused | Status::Loading)
                {
                    self.output_retried = true;
                    self.reopen_output = true;
                    if self.player.status != Status::Paused {
                        self.apply(PlayerEffect::Resume);
                    }
                    return;
                }
                self.checkpoint_history(true, true, false);
                self.retire_audio();
                let message = if device { "Audio output failed" }
                    else if limited { oryva_platform::streaming::RATE_LIMITED_SOURCE }
                    else { "Could not read or decode audio" };
                self.playback_diagnostics.failed(message);
                if limited { self.cancel_prefetch(); }
                if !limited && !device && self.player.status != Status::Paused && submitted == 0 {
                    self.failed_load = Some(self.player.queue().session());
                }
                self.player.set_status(Status::Error, Some(message.into()));
            } else if audio.finished() && self.player.status == Status::Playing {
                if advance && self.player.queue().repeat() == RepeatMode::One {
                    let path = audio.path().map(Path::to_path_buf);
                    let submitted = audio.submitted_ms();
                    self.history.looped(submitted);
                    let file = self.remote_file.clone();
                    self.retire_audio();
                    if let Some(path) = path {
                        self.output_retried = false;
                        self.player.position_ms = 0.0;
                        self.player.set_status(Status::Loading, None);
                        self.schedule_audio(self.player.queue().session(), 0.0, path, file, false);
                    } else {
                        self.history.update(0, true, true, false);
                        self.player.set_status(Status::Error, Some("Audio source unavailable for repeat".into()));
                    }
                    return;
                }
                self.checkpoint_history(true, true, true);
                self.retire_audio();
                if advance {
                    self.skip(true, true);
                } else {
                    self.player.set_status(Status::Paused, None);
                }
            }
        }
    }

    // Report exhausted retries once. Only normal end-of-track may auto-advance.
    pub fn take_failed_load(&mut self) -> bool {
        let Some(session) = self.failed_load.take() else { return false };
        session == self.player.queue().session() && self.player.status == Status::Error
    }

    // Element outages are external; surface the failure and keep the queue moving.
    pub fn skip_unavailable_element(&mut self) -> bool {
        let unavailable = self.player.status == Status::Error
            && self.player.error.as_deref().is_some_and(|error| error.contains("Element unavailable"));
        if unavailable { self.skip(true, false); }
        unavailable
    }

    pub fn needs_tick(&self) -> bool {
        self.failed_load.is_some() || self.audio.is_some() || self.audio_opening.is_some() || self.audio_request.is_some() || self.audio_downloads.busy() || self.prefetch.is_some() || self.radio_refill.is_some() || self.history.has_pending()
    }

    pub fn flush_history(&mut self) { self.history.flush(); }

    pub fn checkpoint_history(&mut self, force: bool, final_track: bool, completed: bool) {
        if let Some(audio) = &self.audio {
            self.history.update(audio.submitted_ms(), force, final_track, completed);
        }
    }

    fn apply(&mut self, effect: PlayerEffect) {
        match effect {
            PlayerEffect::Load { session, position_ms } => {
                let requested = Instant::now();
                self.audio_progress = Arc::new(AtomicU8::new(3));
                self.failed_load = None;
                self.source_retry_new_history = None;
                self.reopen_output = false;
                self.output_retried = false;
                self.checkpoint_history(true, true, false);
                if self.radio_refill.as_ref().is_some_and(|refill| refill.waiting ||
                    !self.player.queue().is_radio() ||
                    refill.context.as_deref() != self.player.queue().context()) {
                    self.radio_refill = None;
                }
                self.cancel_audio_request();
                self.retire_audio();
                let Some(track) = self.player.queue().current().cloned() else { return };
                self.play_requested = Some((session, requested));
                playback_debug(format_args!("stage=request session={session} track={:?} title={:?} position_ms={position_ms:.0}", track.id, track.title));
                if self.prefetch.as_ref().is_some_and(|p| p.id != track.id || p.quality != self.player.preferences.audio_quality) {
                    self.cancel_prefetch();
                }
                if track.id.starts_with("local:") {
                    let file = crate::local_media::root().and_then(|root| oryva_platform::local_media::audio_path(&root, &track.id));
                    if let Some(file) = file { self.schedule_audio(session, position_ms, file, None, true); }
                    else {
                        self.failed_load = Some(session);
                        self.player.update_from_audio(session, Status::Error, Some("This audio file is not on this device".into()));
                    }
                    return;
                }
                let id = Path::new(&track.id);
                let local = (id.file_name() == Some(id.as_os_str())).then_some(id)
                    .and_then(|id| self.audio_dir.as_ref().map(|dir| dir.join(id).with_extension("m4a")))
                    .filter(|file| file.is_file());
                let fixture = self.indices.contains_key(&track.id).then(|| self.audio_fixture.clone()).flatten();
                if let Some(file) = local.or(fixture) {
                    self.schedule_audio(session, position_ms, file, None, true);
                } else if self.catalog.is_some() || self.audio_cache.is_some() {
                    self.audio_request = Some((session, track.clone()));
                    self.player.set_status(Status::Loading, None);
                    self.start_audio_download();
                } else {
                    self.player.update_from_audio(session, Status::Paused,
                        Some("Audio is unavailable offline".into()));
                }
            }
            PlayerEffect::Pause | PlayerEffect::CancelLoad => {
                self.checkpoint_history(true, self.player.queue().current().is_none(), false);
                if self.radio_refill.take().is_some() { self.last_refill_session = None; self.refill_due = None; }
                self.cancel_audio_request();
                if let Some(audio) = &self.audio { audio.pause(); }
                if let Some(old) = &self.outgoing { old.audio.pause(); }
                if let Some(old) = &self.switch_backup { old.audio.pause(); }
                if self.player.queue().current().is_none() {
                    self.cancel_prefetch();
                    self.reopen_output = false;
                    self.retire_audio();
                }
            }
            PlayerEffect::Resume => {
                if std::mem::take(&mut self.reopen_output) {
                    if let Some(audio) = &self.audio {
                        let source = audio.path().map(Path::to_path_buf);
                        self.history.restarted_output(audio.submitted_ms());
                        let file = self.remote_file.clone();
                        self.retire_audio();
                        if let Some(path) = source {
                            self.player.set_status(Status::Loading, None);
                            self.schedule_audio(self.player.queue().session(), self.player.position_ms, path, file, false);
                        } else {
                            self.history.update(0, true, true, false);
                            self.player.set_status(Status::Error, Some("Audio source unavailable".into()));
                        }
                    }
                } else if let Some(audio) = &self.audio {
                    if !audio.output_active() {
                        self.audio_progress.store(90, Ordering::Relaxed);
                        self.player.set_status(Status::Loading, None);
                    }
                    audio.play();
                    if let Some(old) = &self.outgoing { old.audio.play(); }
                }
            }
            PlayerEffect::Seek(position) => {
                self.cancel_transition();
                if let Some(old) = self.switch_backup.take() { self.audio_lifecycle.retire(old); }
                if let Some(audio) = self.audio.as_ref().filter(|_| !self.reopen_output) {
                    if self.player.duration_ms > 0.0 {
                        audio.seek_to_ms(position as u64);
                    }
                }
            }
            PlayerEffect::Stop => {
                self.cancel_prefetch();
                self.reopen_output = false;
                self.checkpoint_history(true, true, false);
                self.radio_refill = None;
                self.cancel_audio_request();
                self.retire_audio();
            }
            PlayerEffect::Refill(request) => self.begin_refill(request, true),
            PlayerEffect::None => {}
        }
    }

    fn maybe_refill_early(&mut self) {
        let queue = self.player.queue();
        if self.player.status != Status::Playing || self.radio_refill.is_some() ||
            self.last_refill_session == Some(queue.session()) || self.catalog.is_none() ||
            queue.cursor() < 0 || !queue.refill_due(self.player.preferences.autoplay_similar) ||
            (!queue.is_radio() && queue.next_index(true).is_some()) || self.needs_vibe_profile().is_some() {
            self.refill_due = None;
            return;
        }
        // Debounce per selection, as in playerEngine.scheduleAppendSimilarTracks.
        // An explicit Next at the tail goes straight through begin_refill.
        let session = queue.session();
        let now = Instant::now();
        match self.refill_due {
            Some((s, due)) if s == session && now >= due => {}
            Some((s, _)) if s == session => return,
            _ => { self.refill_due = Some((session, now + Duration::from_millis(400))); return; }
        }
        self.refill_due = None;
        if let Some(request) = queue.refill_request(self.player.preferences.autoplay_similar) {
            self.begin_refill(request, false);
        }
    }

    fn wait_for_refill(&mut self) {
        self.checkpoint_history(true, true, false);
        self.cancel_audio_request();
        self.retire_audio();
        self.audio_progress.store(3, Ordering::Relaxed);
        self.player.set_status(Status::Loading, None);
    }

    fn begin_refill(&mut self, request: RefillRequest, waiting: bool) {
        if request.seed_id.starts_with("local:") && self.vibe_profile.is_none() {
            if waiting { self.skip_without_refill(true, false); }
            return;
        }
        let Some(catalog) = self.catalog.clone() else {
            if waiting { self.skip_without_refill(true, false); }
            return;
        };
        let session = self.player.queue().session();
        self.last_refill_session = Some(session);
        let context = self.player.queue().context().map(str::to_owned);
        let seed = request.seed_id.clone();
        let history: Vec<_> = self.player.queue().entries().iter().rev().take(100)
            .map(|track| track.id.clone()).collect();
        let vibe_character = crate::vibe_taste::Character::from_context(self.player.queue().context());
        let vibe_mood = crate::vibe_taste::Mood::from_context(self.player.queue().context());
        let vibe_language = crate::vibe_language::Language::from_context(self.player.queue().context());
        let profile = self.vibe_profile.clone().filter(|profile| Some(profile.character) == vibe_character && profile.mood == vibe_mood && profile.language == vibe_language);
        let exclude = self.player.queue().entries().iter().map(|track| track.id.clone()).collect::<std::collections::HashSet<_>>();
        let (sender, result) = mpsc::sync_channel(1);
        if waiting { self.wait_for_refill(); }
        match std::thread::Builder::new().name("oryva-radio-fetch".into()).spawn(move || {
            let batch = if let Some(profile) = profile {
                let tracks = profile.batch(&catalog, &exclude, false);
                if tracks.is_empty() { Err("No matching My Vibe recommendations. Try another setting.".into()) }
                else { Ok(tracks) }
            } else if vibe_character.is_some() {
                Err("My Vibe is waiting for your library to sync.".into())
            } else { catalog.radio(&seed, &history) };
            let _ = sender.send(batch);
        }) {
            Ok(_) => self.radio_refill = Some(RadioRefill { request, session, context, waiting, result }),
            Err(error) if waiting => self.player.set_status(Status::Error, Some(format!("Start radio: {error}"))),
            Err(_) => {},
        }
    }

    fn poll_radio_refill(&mut self) {
        let Some(refill) = &self.radio_refill else { return };
        let result = match refill.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err("Radio request stopped".into()),
            Err(TryRecvError::Empty) => return,
        };
        let Some(refill) = self.radio_refill.take() else { return };
        let queue = self.player.queue();
        let same_session = queue.session() == refill.session;
        let same_radio = queue.is_radio() && queue.context() == refill.context.as_deref();
        if !(same_session || same_radio) || (refill.waiting && self.player.status != Status::Loading) {
            return;
        }
        // Preferences can change while a recommendation is in flight. If
        // transport already stopped to await the response, settle it instead
        // of dropping the reply and leaving the player stuck in Loading.
        if !queue.is_radio() && (queue.repeat() != RepeatMode::Off || !self.player.preferences.autoplay_similar) {
            if refill.waiting {
                let effect = self.player.edit_queue(0.0, |queue| queue.skip_next(true, false));
                self.apply(effect);
            }
            return;
        }
        match result {
            Ok(mut tracks) => {
                let exclusions = crate::vibe_session::Exclusions::from_preferences(&self.player.preferences);
                tracks.retain(|track| exclusions.allows(track));
                if crate::vibe_taste::Character::from_context(queue.context()).is_some() {
                    use crate::vibe_taste::{is_vibe_track, recording_key, track_key};
                    let mut ids = queue.entries().iter().map(|t| track_key(&t.id).to_owned())
                        .collect::<std::collections::HashSet<_>>();
                    let mut recordings = queue.entries().iter().map(|t| recording_key(t))
                        .collect::<std::collections::HashSet<_>>();
                    tracks.retain(|t| is_vibe_track(t) && ids.insert(track_key(&t.id).to_owned())
                        && recordings.insert(recording_key(t)));
                }
                let autoplay = self.player.preferences.autoplay_similar;
                let _ = self.player.edit_queue(0.0, |queue| {
                    queue.finish_refill(refill.request, tracks, autoplay, |track| track.catalog_unavailable != Some(true));
                    PlaybackAction::Unchanged
                });
                if refill.waiting {
                    // The departure was already recorded when we began waiting.
                    let effect = self.player.edit_queue(0.0, |queue| queue.skip_next(true, false));
                    self.apply(effect);
                }
            }
            Err(error) if refill.waiting => self.player.set_status(Status::Error, Some(error)),
            Err(_) => {},
        }
    }

    fn schedule_audio(&mut self, session: u64, position_ms: f64, path: PathBuf, file: Option<Arc<AudioFile>>, new_history: bool) {
        playback_debug(format_args!("stage=device_open session={session} position_ms={position_ms:.0} remote={}", file.is_some()));
        self.audio_progress.store(90, Ordering::Relaxed);
        if let Some(pending) = self.audio_opening.take() { self.audio_lifecycle.cancel(pending); }
        self.audio_opening = Some(self.audio_lifecycle.open(
            AudioSource { path, file }, &self.player.preferences, session, position_ms, new_history,
        ));
    }

    pub(crate) fn invalidate_alternatives(&mut self) {
        self.cancel_prefetch();
        if let Some(catalog) = &self.catalog { catalog.clear_alternatives(); }
    }

    pub(crate) fn audio_source_name(&self) -> &'static str {
        if let Some(file) = &self.remote_file {
            if let Some(id) = file.alternate_id() { return Catalog::source_name(id); }
            if self.downloads.as_ref().is_some_and(|cache| file.cached_in(cache)) { return "Downloads"; }
            if self.audio_cache.as_ref().is_some_and(|cache| file.cached_in(cache)) { return "Cached songs"; }
        }
        self.player.queue().current().map_or("Oryva", |track| Catalog::source_name(&track.id))
    }

    pub fn stream_choices(&self) -> impl Iterator<Item = &oryva_platform::streaming::StreamFormat> {
        self.remote_file.iter().flat_map(|file| file.alternatives())
    }

    pub fn apply_stream_quality(&mut self, quality: oryva_core::player_state::AudioQuality) {
        self.player.preferences.audio_quality = quality;
        if let Some(index) = self.remote_file.as_ref().and_then(|f| f.preferred_alternative(quality)) {
            self.switch_stream(self.player.queue().session(), index);
        }
    }

    pub fn switch_stream(&mut self, session: u64, index: usize) {
        let Some(id) = self.stream_choices().nth(index).map(|f| f.id) else { return };
        if session != self.player.queue().session()
            || !(matches!(self.player.status, Status::Playing | Status::Paused)
                || self.player.status == Status::Loading && self.switch_backup.is_some())
            || self.audio.is_none() { return; }
        if self.switching_stream { self.cancel_audio_request(); }
        if self.audio_opening.is_some() { return; }
        self.queued_variant = None;
        if !self.audio_downloads.can_start() {
            self.queued_variant = Some((session, id));
            return;
        }
        let (Some(catalog), Some(file)) = (self.catalog.clone(), self.remote_file.clone()) else { return };
        let (sender, result) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let wake = self.audio_lifecycle.wake.clone();
        if std::thread::Builder::new().name("oryva-stream-switch".into()).spawn(move || {
            let next = catalog.switch_stream(&file, index, &flag).map(Arc::new);
            if sender.send(next).is_ok() { wake.notify(); }
        }).is_err() { return; }
        self.cancel_transition();
        self.switching_stream = true;
        self.audio_downloads.active = Some(AudioDownload { session: Some(session), cancelled, result, progress: Default::default() });
    }

    fn retire_audio(&mut self) {
        self.queued_variant = None;
        if let Some(old) = self.switch_backup.take() { self.audio_lifecycle.retire(old); }
        if self.switching_stream { self.cancel_audio_request(); }
        self.cancel_transition();
        if let Some(audio) = self.audio.take() {
            self.audio_lifecycle.retire(AudioReady { audio, file: self.remote_file.take() });
        } else {
            self.remote_file = None;
        }
    }

    fn refresh_audio_source(&mut self, new_history: bool) -> bool {
        if self.source_retry_new_history.is_some()
            || !matches!(self.player.status, Status::Playing | Status::Loading) { return false; }
        let Some(track) = self.player.queue().current().cloned() else { return false };
        let session = self.player.queue().session();
        self.source_retry_new_history = Some(new_history);
        self.audio_progress = Arc::new(AtomicU8::new(5));
        self.range_recovery = self.audio.as_ref().is_some_and(|audio| audio.range_denied())
            .then(|| RangeRecovery {
                progress: 5, since: Instant::now(),
                source: self.remote_file.as_ref().map(|file| file.recovery(self.player.position_ms as u64)).unwrap_or_default(),
            });
        if self.range_recovery.is_some() { self.playback_diagnostics.denied_range(); }
        playback_debug(format_args!("stage=stream_refresh session={session} position_ms={:.0}", self.player.position_ms));
        if let Some(audio) = &self.audio { self.history.restarted_output(audio.submitted_ms()); }
        self.retire_audio();
        self.cancel_prefetch();
        self.audio_request = Some((session, track));
        self.player.set_status(Status::Loading, None);
        self.start_audio_download();
        true
    }

    fn poll_audio_open(&mut self) {
        let Some(result) = self.audio_opening.as_ref().and_then(AudioOpening::take_ready) else { return };
        let Some(pending) = self.audio_opening.take() else { return };
        let session = pending.session;
        if self.switching_stream {
            self.switching_stream = false;
            if self.player.queue().session() != session || !matches!(self.player.status, Status::Playing | Status::Paused | Status::Loading) {
                if let Ok(ready) = result { self.audio_lifecycle.retire(ready); }
                return;
            }
            // Keep the old stream playing through probe, seek and device setup.
            if let Ok(ready) = result {
                if let Some(old) = &self.audio {
                    self.player.position_ms = old.position().as_millis() as f64;
                    self.history.restarted_output(old.submitted_ms());
                }
                if ready.audio.failed() || ready.audio.output_id != self.player.preferences.audio_output_id {
                    self.audio_lifecycle.retire(ready);
                    return;
                }
                if self.audio.as_ref().is_some_and(|a| a.first_output_at().is_none()) && self.switch_backup.is_some() {
                    if let Some(unheard) = self.audio.take() {
                        self.audio_lifecycle.retire(AudioReady { audio: unheard, file: self.remote_file.take() });
                    }
                    let old = self.switch_backup.as_ref().unwrap();
                    old.audio.cancel_replacement();
                    ready.audio.replace_after_first_pcm(&old.audio);
                } else if let Some(old) = self.switch_backup.take() { self.audio_lifecycle.retire(old); }
                if let Some(audio) = self.audio.take() {
                    ready.audio.replace_after_first_pcm(&audio);
                    self.switch_backup = Some(AudioReady { audio, file: self.remote_file.take() });
                }
                self.accept_opened(pending, Ok(ready));
            }
            return;
        }
        if self.player.status != Status::Loading || self.player.queue().session() != session {
            if let Ok(ready) = result { self.audio_lifecycle.retire(ready); }
            return;
        }
        self.accept_opened(pending, result);
    }

    fn accept_opened(&mut self, pending: AudioOpening, result: Result<AudioReady, String>) {
        let session = self.player.queue().session();
        match result {
            Ok(ready) => {
                let AudioReady { audio, file } = ready;
                let prefs = &self.player.preferences;
                if audio.output_id != prefs.audio_output_id && let Some(path) = audio.path().map(Path::to_path_buf) {
                    self.audio_lifecycle.retire(AudioReady { audio, file: file.clone() });
                    self.schedule_audio(session, self.player.position_ms, path, file, pending.new_history);
                    return;
                }
                // Settings and seek can change while the device is opening.
                audio.set_volume(prefs.volume as f32);
                audio.set_mix(prefs.mono_audio, prefs.channel_balance, prefs.normalize_volume.then_some(prefs.normalization_level));
                audio.set_effects(prefs.is_eq_enabled, &prefs.eq_gains, prefs.is_reverb_enabled, prefs.reverb_level as f32);
                audio.set_rate(prefs.playback_rate as f32, prefs.pitch_semitones as f32, prefs.is_pitch_linked);
                let duration = audio.duration().as_millis() as f64;
                if duration > 0.0 { self.player.duration_ms = duration; }
                if (self.player.position_ms - pending.position_ms).abs() > 0.5 {
                    audio.seek_to_ms(self.player.position_ms as u64);
                }
                if pending.new_history {
                    if let Some(track) = self.player.queue().current().cloned() {
                        self.history.start(self.player_owner.as_deref(), track, self.player.queue().context().map(str::to_owned), self.player.duration_ms.max(0.0) as u64);
                    }
                }
                if self.player.status != Status::Paused { audio.play(); }
                self.audio = Some(audio);
                self.remote_file = file;
                report_progress(&self.audio_progress, 96);
                playback_debug(format_args!("stage=device_ready session={session} duration_ms={duration:.0}"));

            }
            Err(error) => {
                if error == oryva_platform::streaming::EXPIRED_PROGRESSIVE_SOURCE
                    && self.refresh_audio_source(pending.new_history) { return; }
                self.playback_diagnostics.failed(&error);
                self.history.update(0, true, true, false);
                playback_debug(format_args!("stage=device_failed session={session} error={error}"));
                if !rate_limited(&error) && ["open audio:", "probe audio:", "no supported audio track", "unsupported audio sample rate",
                    "read audio packet:", "decode audio packet:", "No decodable audio samples found",
                    oryva_platform::streaming::EXPIRED_PROGRESSIVE_SOURCE].iter().any(|prefix| error.starts_with(prefix)) {
                    self.failed_load = Some(session);
                }
                self.player.update_from_audio(session, Status::Error, Some(error));
            }
        }
    }

    fn cancel_prefetch(&mut self) {
        if let Some(prefetch) = self.prefetch.take() { self.audio_downloads.retire(prefetch.download); }
    }

    fn youtube_account_first(&self, id: &str) -> Option<(String, std::sync::Weak<()>)> {
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
        {
            if !self.player.preferences.youtube_account_playback { return None; }
            oryva_platform::catalog::youtube_video_id(id)?;
            let owner = self.player_owner.as_ref()?;
            Some((owner.clone(), self.providers.youtube_playback(owner)?))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
        { let _ = id; None }
    }

    fn skip_public_prefetch(&self, id: &str) -> bool {
        self.youtube_account_first(id).is_some() || (self.player.preferences.youtube_account_playback
            && oryva_platform::catalog::youtube_video_id(id).is_some()
            && self.youtube.as_ref().is_some_and(|access| !access.is_native_youtube() && access.active()))
    }

    fn maybe_prefetch_audio(&mut self) {
        if self.transition.is_some() { return; }
        if self.player.status != Status::Playing || self.catalog.is_none() ||
            self.audio_fixture.is_some() || self.audio_request.is_some() ||
            self.audio_downloads.active.is_some() || self.audio.as_ref().is_some_and(StreamingPlayer::failed) { return; }
        let queue = self.player.queue();
        let next = queue.next_index(true).and_then(|index| queue.entries().get(index as usize))
            .filter(|track| queue.current().is_some_and(|current| current.id != track.id))
            .filter(|track| !track.id.starts_with("local:") && track.only_on_device.is_none())
            .map(|track| (**track).clone());
        if self.player.preferences.audio_alternatives && self.player.preferences.audio_soundcloud && let Some(catalog) = &self.catalog {
            catalog.prefetch_playback_search(next.as_ref());
        }
        let Some(track) = next else { self.cancel_prefetch(); return };
        if self.skip_public_prefetch(&track.id) { self.cancel_prefetch(); return; }
        let quality = self.player.preferences.audio_quality;
        if self.prefetch.as_ref().is_some_and(|p| p.id == track.id && p.quality == quality) { return; }
        self.cancel_prefetch();
        if !self.audio_downloads.can_start() { return; }
        let id = track.id.clone();
        if let Ok(download) = self.spawn_audio_download(None, track, Arc::new(AtomicU8::new(3))) {
            self.prefetch = Some(Prefetch { id, quality, download });
        }
    }

    fn start_audio_download(&mut self) {
        if !self.audio_downloads.can_start() { return; }
        let Some((session, track)) = self.audio_request.take() else { return };
        if !self.skip_public_prefetch(&track.id) && self.prefetch.as_ref().is_some_and(|p| p.id == track.id && p.quality == self.player.preferences.audio_quality) {
            let mut download = self.prefetch.take().expect("checked prefetch").download;
            download.session = Some(session);
            self.audio_progress = download.progress.clone();
            self.audio_downloads.active = Some(download);
            self.adopted_prefetch = Some((session, Instant::now() + PREFETCH_ADOPTION_GRACE));
            return;
        }
        self.cancel_prefetch();
        let progress = self.audio_progress.clone();
        progress.store(5, Ordering::Relaxed);
        match self.spawn_audio_download(Some(session), track, progress) {
            Ok(download) => self.audio_downloads.active = Some(download),
            Err(error) => self.player.set_status(Status::Error, Some(error)),
        }
    }

    pub fn audio_loading_percent(&self) -> u8 {
        self.audio_progress.load(Ordering::Relaxed).min(100)
    }

    pub fn audio_notice_percent(&self) -> u8 {
        let Some((session, start)) = self.play_requested else { return 0 };
        if session != self.player.queue().session() || start.elapsed() < Duration::from_secs(5) {
            return 0;
        }
        let percent = self.audio_loading_percent();
        if percent == 100 { 0 } else { percent }
    }

    fn spawn_audio_download(&self, playback: Option<u64>, track: Track, progress: Arc<AtomicU8>) -> Result<AudioDownload, String> {
        let session = playback.unwrap_or_default();
        let id = track.id.clone();
        let recovery = self.range_recovery.as_ref().filter(|_| playback.is_some()).map(|retry| retry.source.clone());
        let prefs = &self.player.preferences;
        let catalog = self.catalog.as_ref().map(|catalog| catalog.with_audio_sources(prefs));
        let account = self.account_commands.clone().zip(self.player_owner.clone());
        let youtube_owner = self.youtube_account_first(&id);
        let element_backup = if prefs.audio_alternatives && prefs.audio_element && playback.is_some() && recovery.is_none()
            && (oryva_platform::catalog::youtube_video_id(&id).is_some()
                || oryva_platform::catalog::soundcloud_track_id(&id).is_some()) {
            catalog.as_ref().zip(self.player_owner.as_ref())
                .filter(|(catalog, _)| catalog.element.connected())
                .map(|(catalog, owner)| (catalog.element.clone(), owner.clone(), catalog.element.epoch()))
        } else { None };
        let cache = self.audio_cache.as_ref().map(|cache| cache.for_track(&track));
        let downloads = self.downloads.clone();
        // Native playback reads the current vault grant in youtube_account_stream.
        let youtube = self.youtube.clone().filter(|access|
            self.player.preferences.youtube_account_playback && !access.is_native_youtube());
        let quality = self.player.preferences.audio_quality;
        // Capture at scheduling time: a clear/limit change before the worker
        // starts must invalidate this request too.
        let generation = cache.as_ref().map(AudioCache::generation);
        let wake = self.audio_lifecycle.wake.clone();
        let (sender, result) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let worker_progress = progress.clone();
        std::thread::Builder::new().name("oryva-audio-fetch".into()).spawn(move || {
            let started = Instant::now();
            playback_debug(format_args!("stage=fetch session={session} track={id:?} quality={quality:?}"));
            let recovering = recovery.is_some();
            let cached = if let Some(previous) = &recovery {
                // Prefer any local quality that decodes at the resume point.
                [downloads.as_ref(), cache.as_ref()].into_iter().flatten().find_map(|files| {
                    std::iter::once(quality)
                        .chain(crate::downloads::QUALITIES.into_iter().filter(|q| *q != quality))
                        .find_map(|q| previous.cached_audio(files, &id, q))
                })
            } else {
                downloads.as_ref().and_then(|files| crate::downloads::get(files, &id, quality))
                    .or_else(|| cache.as_ref().and_then(|cache| {
                        cache.get_playable(&id, quality).or_else(|| {
                            // High can resolve to a Standard AAC cache entry.
                            if matches!(quality, oryva_core::player_state::AudioQuality::High | oryva_core::player_state::AudioQuality::Lossless) && oryva_platform::catalog::youtube_video_id(&id).is_some() {
                                cache.get_playable(&id, oryva_core::player_state::AudioQuality::Standard)
                            } else if id.starts_with("el:") {
                                crate::downloads::QUALITIES.into_iter().filter(|q| *q != quality)
                                    .find_map(|q| cache.get_playable(&id, q))
                            } else { None }
                        })
                    }))
            };
            playback_debug(format_args!("stage=cache session={session} track={id:?} hit={} elapsed_ms={}", cached.is_some(), started.elapsed().as_millis()));
            if cached.is_some() { report_progress(&worker_progress, 85); }
            if flag.load(Ordering::Relaxed) {
                let _ = sender.send(Err("Audio load cancelled".into()));
                return;
            }
            let mut store_quality = None;
            let mut account_failure = None;
            let audio = match (cached, catalog) {
                (Some(audio), _) => Ok(audio),
                (None, Some(catalog)) => {
                    let mut pending: Option<AudioJob<ResolvedAudio>> = None;
                    let mut preferred = || -> Result<Option<AudioFile>, String> {
                        if playback.is_none() || oryva_platform::catalog::youtube_video_id(&id).is_none() {
                            return Ok(None);
                        }
                        if youtube.is_none() && youtube_owner.is_none() {
                            account_failure = Some("no active YouTube playback account".into());
                        }
                        if let Some(access) = &youtube {
                            match catalog.linked_youtube_playback(access, &id, quality, &flag, Some(&worker_progress), recovery.as_ref()) {
                                Ok((audio, _)) => {
                                    playback_debug(format_args!("stage=resolver_winner session={session} source=linked"));
                                    return Ok(Some(audio));
                                }
                                Err(error) if stop_resolution(&error) || flag.load(Ordering::Relaxed) => return Err(error),
                                Err(error) => {
                                    playback_debug(format_args!("stage=linked_failed session={session} track={id:?} error={error}"));
                                    account_failure = Some(format!("linked: {error}"));
                                }
                            }
                        }
                        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                        if let Some((owner, sync)) = &youtube_owner {
                            playback_debug(format_args!("stage=account session={session} track={id:?} owner_matches=true pending={}", sync.strong_count() > 0));
                            let start = Instant::now();
                            let (owner, sync) = (owner.clone(), sync.clone());
                            let (catalog, track) = (catalog.clone(), track.clone());
                            let (progress, recovery) = (worker_progress.clone(), recovery.clone());
                            pending = Some(Box::new(move |stop| {
                                if !wait_for_youtube_sync(&sync, &stop, start + Duration::from_secs(20))? {
                                    return Err("YouTube account sync timed out".into());
                                }
                                playback_debug(format_args!("stage=account_sync_ready session={session} elapsed_ms={}", start.elapsed().as_millis()));
                                catalog.youtube_account_playback(&owner, &track, quality, &stop, Some(&progress), recovery.as_ref())
                                    .map(|audio| Some((audio, None)))
                            }));
                        }
                        Ok(None)
                    };
                    preferred().and_then(|direct| {
                        if let Some(audio) = direct { return Ok(audio); }
                        let resolved = if playback.is_none() {
                            catalog.prefetch_track_audio_with_progress(&track, quality, &flag, &worker_progress)
                                .map(|(audio, quality)| (audio, Some(quality)))
                        } else {
                            resolve_audio(catalog, track.clone(), quality, account, pending, recovery, flag.clone(), worker_progress.clone())
                        };
                        resolved.map(|(audio, retrieved_quality)| {
                            if let Some(other) = audio.alternate_id() {
                                playback_debug(format_args!("stage=alternate_ready session={session} track={id:?} actual={other:?}"));
                            } else {
                                store_quality = retrieved_quality;
                            }
                            audio
                        })
                    })
                }
                (None, None) => Err("Audio is unavailable offline".into()),
            };
            let audio = audio.or_else(|error| {
                let fallback = cache.as_ref().filter(|_| !recovering && !flag.load(Ordering::Relaxed)).and_then(|cache| {
                    crate::downloads::QUALITIES.into_iter()
                        .filter(|candidate| *candidate != quality)
                        .find_map(|candidate| cache.get_playable(&id, candidate))
                });
                if let Some(audio) = fallback { return Ok(audio); }
                if stop_resolution(&error) { return Err(error); }
                if let Some((element, owner, epoch)) = element_backup
                    && !rate_limited(&error) && !flag.load(Ordering::Relaxed)
                    && (error.contains("SoundCloud has no supported clear")
                        || oryva_platform::catalog::youtube_unplayable(&error)
                        || error.contains("Invidious audio: HTTP 5")
                        || error.contains("Invidious audio: request timed out"))
                    && let Some(audio) = element.matching_audio(&owner, epoch, &track, &flag) {
                    // Keep the queue identity; never cache a linked stream as
                    // an unauthenticated file under the original provider ID.
                    playback_debug(format_args!("stage=resolver_winner source=Element"));
                    return Ok(audio);
                }
                Err(error)
            });
            if flag.load(Ordering::Relaxed) {
                let _ = sender.send(Err("Audio load cancelled".into()));
                return;
            }
            match audio {
                Ok(audio) => {
                    playback_debug(format_args!("stage=fetch_ready session={session} track={id:?} elapsed_ms={}", started.elapsed().as_millis()));
                    report_progress(&worker_progress, 90);
                    let audio = Arc::new(audio);
                    if let (Some(retrieved_quality), Some(cache), Some(generation)) = (store_quality, cache.as_ref(), generation) {
                        if audio.is_streaming() { cache.watch_stream(&id, retrieved_quality, &audio, generation); }
                    }
                    // Device preparation may start as soon as the validated
                    // file is available; disk cache copying is not on its path.
                    if sender.send(Ok(audio.clone())).is_err() { return; }
                    wake.notify();
                    if !audio.is_streaming()
                        && let (Some(cache), Some(generation)) = (cache, generation)
                        && !flag.load(Ordering::Relaxed) {
                        if let Some(retrieved_quality) = store_quality {
                            let _ = cache.put(&id, retrieved_quality, &audio, generation);
                        } else {
                            let _ = cache.index_existing(generation);
                        }
                    }
                }
                Err(error) => {
                    let error = match account_failure {
                        Some(reason) => format!("{error}; Account playback: {reason}"),
                        None => error,
                    };
                    playback_debug(format_args!("stage=fetch_failed session={session} track={id:?} elapsed_ms={} error={error}", started.elapsed().as_millis()));
                    if sender.send(Err(error)).is_ok() { wake.notify(); }
                }
            }
        }).map_err(|error| format!("Start audio download: {error}"))?;
        Ok(AudioDownload { session: playback, cancelled, result, progress })
    }

    fn expire_audio_load(&mut self, message: &str) {
        self.cancel_audio_request();
        self.playback_diagnostics.failed(message);
        if self.source_retry_new_history == Some(false) { self.history.update(0, true, true, false); }
        self.failed_load = Some(self.player.queue().session());
        self.player.set_status(Status::Error, Some(message.into()));
    }

    fn poll_audio_download(&mut self) {
        if self.switching_stream {
            if let Some((session, result)) = self.audio_downloads.take_ready() {
                if session == self.player.queue().session() && let Ok(file) = result {
                    self.schedule_audio(session, self.player.position_ms, file.path().to_owned(), Some(file), false);
                } else {
                    self.switching_stream = false;
                }
            }
            return;
        }
        if let Some((session, result)) = self.audio_downloads.take_ready()
            && self.player.status == Status::Loading && self.player.queue().session() == session {
            self.range_recovery = None;
            let adopted = self.adopted_prefetch.take().is_some_and(|(id, _)| id == session);
            match result {
                Ok(file) => {
                    if let Some(catalog) = &self.catalog
                        && let Some(id) = self.player.queue().current().and_then(|t|t.id.strip_prefix("el:"))
                        && let Ok(id) = id.parse()
                        && let Some(song) = catalog.element.cached(id) {
                        let _ = self.player.edit_queue(0., |queue| {
                            queue.enrich_metadata(&song.track);
                            oryva_core::playback_queue::PlaybackAction::Unchanged
                        });
                    }
                    let path = file.path().to_path_buf();
                    self.schedule_audio(session, self.player.position_ms, path, Some(file),
                        self.source_retry_new_history.unwrap_or(true));
                }
                // A look-ahead only attempts directly playable ranges, so
                // a miss resumes the full foreground chain exactly once.
                Err(ref error) if adopted && !stop_resolution(error) => {
                    playback_debug(format_args!("stage=prefetch_miss session={session} error={error}"));
                    if let Some(track) = self.player.queue().current().cloned() {
                        self.audio_request = Some((session, track));
                    }
                }
                Err(error) => {
                    eprintln!("Remote playback: {error}");
                    self.playback_diagnostics.failed(&error);
                    if self.source_retry_new_history == Some(false) { self.history.update(0, true, true, false); }
                    // Account prompts and provider throttling require user action or time.
                    if !rate_limited(&error) && !error.contains("LOGIN_REQUIRED") && error != "Audio load cancelled" {
                        self.failed_load = Some(session);
                    }
                    self.player.update_from_audio(session, Status::Error, Some(error));
                }
            }
        }
        if let Some(recovery) = &mut self.range_recovery && self.player.status == Status::Loading {
            let percent = self.audio_progress.load(Ordering::Relaxed);
            if recovery.source.take_progress() || percent > recovery.progress {
                recovery.progress = percent;
                recovery.since = Instant::now();
            } else if recovery.since.elapsed() >= RANGE_RECOVERY_IDLE {
                self.playback_diagnostics.recovery_timeouts += 1;
                return self.expire_audio_load("Audio recovery timed out");
            }
        } else if self.adopted_prefetch.is_none()
            && self.player.status == Status::Loading
            && let Some(download) = &self.audio_downloads.active
            && download.session == Some(self.player.queue().session()) {
            let percent = download.progress.load(Ordering::Relaxed);
            if let Some((last, since)) = self.audio_downloads.last_progress && last == percent {
                if since.elapsed() >= AUDIO_LOAD_IDLE {
                    return self.expire_audio_load("Audio load timed out");
                }
            } else {
                self.audio_downloads.last_progress = Some((percent, Instant::now()));
            }
        }
        // Poll the completed value above before expiring an adoption.
        // Never retire an already-ready speculative result at the deadline.
        if let Some((session, deadline)) = self.adopted_prefetch
            && Instant::now() >= deadline && self.player.status == Status::Loading
            && self.player.queue().session() == session {
            self.adopted_prefetch = None;
            self.audio_downloads.cancel();
            playback_debug(format_args!("stage=prefetch_deadline session={session}"));
            if let Some(track) = self.player.queue().current().cloned() {
                self.audio_request = Some((session, track));
            }
        }
        self.start_audio_download();
    }

    fn cancel_audio_request(&mut self) {
        self.switching_stream = false;
        self.queued_variant = None;
        self.range_recovery = None;
        self.playback_diagnostics.awaiting_pcm = false;
        if let Some(pending) = self.audio_opening.take() { self.audio_lifecycle.cancel(pending); }
        self.audio_request = None;
        self.adopted_prefetch = None;
        self.play_requested = None;
        self.audio_downloads.cancel();
    }

}

#[cfg(test)]
mod audio_download_tests {
    use super::*;
    use std::sync::mpsc::SyncSender;

    fn start(set: &mut AudioDownloads, session: u64) -> (SyncSender<Result<Arc<AudioFile>, String>>, Arc<AtomicBool>) {
        assert!(set.can_start());
        let (sender, result) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        set.active = Some(AudioDownload { session: Some(session), cancelled: cancelled.clone(), result, progress: Arc::new(AtomicU8::new(0)) });
        (sender, cancelled)
    }

    #[test]
    fn cancelled_slow_worker_does_not_block_latest_or_publish_stale_result() {
        let mut set = AudioDownloads::default();
        let (old, cancelled) = start(&mut set, 7);
        set.cancel();
        assert!(cancelled.load(Ordering::Relaxed));
        // Resuming can reuse the same queue session; the retired receiver
        // must never be treated as the new active request.
        let (latest, _) = start(&mut set, 7);
        old.send(Err("stale result".into())).unwrap();
        drop(old);
        assert!(set.take_ready().is_none());
        latest.send(Err("latest result".into())).unwrap();
        drop(latest);
        let (session, result) = set.take_ready().unwrap();
        assert_eq!(session, 7);
        assert!(matches!(result, Err(error) if error == "latest result"));
        assert!(!set.busy());
    }

    #[test]
    fn delivered_worker_remains_counted_until_cache_copy_finishes() {
        let mut set = AudioDownloads::default();
        let (sender, _) = start(&mut set, 7);
        sender.send(Err("test delivery".into())).unwrap();
        assert!(set.take_ready().is_some());
        assert!(set.busy());
        assert_eq!(set.retired.len(), 1);
        drop(sender);
        assert!(set.can_start());
        assert!(!set.busy());
    }

    #[test]
    fn stream_switch_preserves_queue_position_and_old_source_on_network_error() {
        use oryva_platform::catalog::audio_test_fixtures::offline_tone;
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        desktop.play_tracks(vec![Track { id: "original".into(), ..Track::default() },
            Track { id: "next".into(), ..Track::default() }], 0, "test");
        desktop.cancel_audio_request();
        desktop.player.set_status(Status::Paused, None);
        desktop.player.position_ms = 420.;
        let session = desktop.player.queue().session();
        let original = Arc::new(offline_tone());
        desktop.remote_file = Some(original.clone());
        for error in ["HTTP 403", "HTTP 429", "timeout"] {
            let (sender, _) = start(&mut desktop.audio_downloads, session);
            desktop.switching_stream = true;
            sender.send(Err(error.into())).unwrap();
            desktop.poll_audio_download();
            assert!(!desktop.switching_stream);
            assert!(Arc::ptr_eq(&original, desktop.remote_file.as_ref().unwrap()));
            assert_eq!(desktop.player.position_ms, 420.);
            assert_eq!(desktop.player.queue().session(), session);
            assert_eq!(desktop.player.queue().current().unwrap().id, "original");
            assert_eq!(desktop.player.status, Status::Paused);
        }
        let (sender, _) = start(&mut desktop.audio_downloads, session);
        desktop.switching_stream = true;
        sender.send(Ok(Arc::new(offline_tone()))).unwrap();
        desktop.poll_audio_download();
        let opening = desktop.audio_opening.as_ref().unwrap();
        assert_eq!((opening.session, opening.position_ms, opening.new_history), (session, 420., false));
        desktop.cancel_audio_request();
        assert!(!desktop.switching_stream && desktop.audio_opening.is_none());
    }

    #[test]
    fn audio_notice_only_for_slow_current_load() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let session = desktop.player.queue().session();
        desktop.audio_progress.store(42, Ordering::Relaxed);
        desktop.play_requested = Some((session, Instant::now()));
        assert_eq!(desktop.audio_notice_percent(), 0);
        let earlier = Instant::now() - Duration::from_secs(5);
        desktop.play_requested = Some((session.wrapping_add(1), earlier));
        assert_eq!(desktop.audio_notice_percent(), 0);
        desktop.play_requested = Some((session, earlier));
        assert_eq!(desktop.audio_notice_percent(), 42);
        desktop.audio_progress.store(100, Ordering::Relaxed);
        assert_eq!(desktop.audio_notice_percent(), 0);
    }

    #[test]
    fn upcoming_download_is_adopted_for_current_session() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let track = Track { id: "next".into(), ..Track::default() };
        let (sender, cancelled) = start(&mut desktop.audio_downloads, 0);
        desktop.audio_downloads.active.as_ref().unwrap().progress.store(42, Ordering::Relaxed);
        desktop.prefetch = Some(Prefetch {
            id: track.id.clone(),
            quality: desktop.player.preferences.audio_quality,
            download: desktop.audio_downloads.active.take().unwrap(),
        });
        desktop.audio_request = Some((99, track));
        desktop.start_audio_download();
        assert!(desktop.prefetch.is_none());
        assert_eq!(desktop.adopted_prefetch.map(|(session, _)| session), Some(99));
        assert!(!cancelled.load(Ordering::Relaxed));
        assert_eq!(desktop.audio_loading_percent(), 42);
        sender.send(Err("prefetched result".into())).unwrap();
        assert!(matches!(desktop.audio_downloads.take_ready(), Some((99, Err(message))) if message == "prefetched result"));
    }

    #[test]
    #[ignore = "requires a configured output device (CI uses ALSA null)"]
    fn actual_output_transport_switch_while_paused() {
        use oryva_platform::catalog::audio_test_fixtures::switchable_tone;
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        desktop.play_tracks(vec![Track { id: "original".into(), duration_ms: 15000., ..Track::default() }], 0, "test");
        desktop.cancel_audio_request();
        let (catalog, file, server) = switchable_tone();
        desktop.catalog = Some(catalog);
        let session = desktop.player.queue().session();
        let mut audio = StreamingPlayer::new().unwrap();
        audio.prepare_audio_file_at(&file, 3200).unwrap();
        desktop.remote_file = Some(Arc::new(file));
        desktop.audio = Some(audio);
        desktop.player.set_status(Status::Paused, None);
        desktop.player.position_ms = 3200.;
        let preference = desktop.player.preferences.audio_quality;
        for expected in ["requested", "current"] {
            desktop.switch_stream(session, 0);
            assert!(desktop.switching_stream);
            let started = Instant::now();
            while desktop.switching_stream {
                desktop.accept_ready_audio();
                assert!(started.elapsed() < Duration::from_secs(8));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(desktop.stream_choices().next().unwrap().codec, expected);
            assert_eq!(desktop.player.queue().session(), session);
            assert_eq!(desktop.player.preferences.audio_quality, preference);
            assert_eq!(desktop.player.status, Status::Paused);
            assert_eq!(desktop.player.position_ms, 3200.);
            assert!(!desktop.audio.as_ref().unwrap().is_playing());
        }
        assert_eq!(server.join().unwrap().len(), 4);
    }

    #[test]
    #[ignore = "requires a configured output device (CI uses ALSA null)"]
    fn actual_output_transport_vibe_start_and_next() {
        use crate::vibe_session::Profile;
        use oryva_platform::catalog::audio_test_fixtures::{recovery_track, vibe_and_tone};
        let directory = tempfile::tempdir().unwrap();
        let (catalog, tone, server) = vibe_and_tone();
        let mut desktop = Desktop::open(directory.path(), None, false, Some(catalog.clone()), false).unwrap();
        desktop.history = crate::playback_history::Recorder::in_memory();
        desktop.audio_dir = None;
        let mut seed = recovery_track();
        seed.music_video_type = Some("MUSIC_VIDEO_TYPE_ATV".into());
        let profile = Profile::new(vec![seed], vec![], vec![], Default::default(), Default::default(), Default::default());
        let start = Instant::now();
        let batch = profile.initial_batch(&catalog, &Default::default());
        let batch_ms = start.elapsed().as_secs_f64() * 1000.;
        assert_eq!(batch.len(), 20);
        let ids = [batch[0].id.clone(), batch[1].id.clone()];
        let cache = AudioCache::new(directory.path(), "fixture:vibe", 8 << 20);
        cache.put(&ids[1], desktop.player.preferences.audio_quality, &tone, cache.generation()).unwrap();
        desktop.audio_cache = Some(cache);
        let until_pcm = |desktop: &mut Desktop, id: &str, requested: Instant| {
            loop {
                desktop.tick(false);
                assert_eq!(desktop.player.queue().current().unwrap().id, id);
                assert_ne!(desktop.player.status, Status::Error, "{:?}", desktop.player.error);
                if let Some(audio) = &desktop.audio && let Some(at) = audio.first_output_at() {
                    if desktop.player.status == Status::Playing && audio.submitted_ms() > 0 {
                        assert_eq!(desktop.audio_loading_percent(), 100);
                        return at.duration_since(requested).as_secs_f64() * 1000.;
                    }
                }
                assert!(requested.elapsed() < Duration::from_secs(8), "missing first PCM");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let requested = Instant::now();
        desktop.play_vibe(profile, batch);
        let cold = until_pcm(&mut desktop, &ids[0], requested);
        let prefetch = desktop.prefetch.as_ref().expect("next song was not scheduled");
        assert_eq!(prefetch.id, ids[1]);
        let prefetch_started = Instant::now();
        while prefetch.download.progress.load(Ordering::Relaxed) < 90 {
            assert!(prefetch_started.elapsed() < Duration::from_secs(3), "cache did not load");
            std::thread::sleep(Duration::from_millis(2));
        }
        let requested = Instant::now();
        desktop.skip(true, false);
        assert!(desktop.adopted_prefetch.is_some());
        let warm = until_pcm(&mut desktop, &ids[1], requested);
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("POST /v1/tracks/"));
        assert!(requests[1].starts_with(&format!("GET /v1/public/youtube/stream/{}", ids[0])));
        eprintln!("VIBE_PCM synthetic=true loopback_batch_ms={batch_ms:.2} http_first_pcm_ms={cold:.2} prefetched_cache_pcm_ms={warm:.2}");
    }

    #[test]
    #[ignore = "requires a configured output device (CI uses ALSA null)"]
    fn actual_output_transport_desktop_recovers_prefetched_audio_without_advancing() {
        use oryva_platform::catalog::audio_test_fixtures::{denied_stream_and_replacement, recovery_track};
        for (start_ms, seek) in [(0, false), (0, true), (7_500, false)] {
            let (catalog, file, server) = denied_stream_and_replacement();
            let mut desktop = Desktop::open(Path::new("."), None, false, Some(catalog), false).unwrap();
            desktop.player.preferences.autoplay_similar = false;
            desktop.player_owner = Some("fixture:listener".into());
            desktop.history = crate::playback_history::Recorder::in_memory();
            let track = recovery_track();
            // Supply a completed look-ahead. Everything from adoption through
            // device teardown, re-resolution, and PCM runs via Desktop::tick.
            let (sender, _) = start(&mut desktop.audio_downloads, 0);
            desktop.prefetch = Some(Prefetch {
                id: track.id.clone(), quality: desktop.player.preferences.audio_quality,
                download: desktop.audio_downloads.active.take().unwrap(),
            });
            sender.send(Ok(Arc::new(file))).unwrap();
            drop(sender);
            let next = Track { id: "local:next".into(), ..Default::default() };
            desktop.play_tracks_at(vec![track.clone(), next], 0, "test", f64::from(start_ms));
            let session = desktop.player.queue().session();
            assert!(desktop.adopted_prefetch.is_some());
            let mut saw_pcm = false;
            let mut interrupted = None;
            let mut playback_id = None;
            let deadline = Instant::now() + Duration::from_secs(12);
            loop {
                desktop.tick(true);
                assert!(!desktop.take_failed_load(), "{:?}", desktop.player.error);
                assert_ne!(desktop.player.status, Status::Error, "{:?}", desktop.player.error);
                assert_eq!(desktop.player.queue().session(), session);
                assert_eq!(desktop.player.queue().current().unwrap().id, track.id);
                assert_eq!(desktop.player.queue().entries()[1].id, "local:next");
                if let Some(report) = desktop.history.active_report() {
                    let original = playback_id.get_or_insert_with(|| report.playback_id.clone());
                    assert_eq!(&report.playback_id, original);
                    assert_eq!(report.track.id, track.id);
                    assert_eq!(report.loop_count, 0);
                }
                if !saw_pcm && desktop.player.status == Status::Playing && desktop.player.position_ms >= 300.0 {
                    saw_pcm = true;
                    if seek { desktop.seek(0.5); }
                }
                if desktop.range_recovery.is_some() {
                    assert!(saw_pcm || start_ms > 0);
                    assert_eq!(desktop.player.status, Status::Loading);
                    interrupted = Some((desktop.player.position_ms as u64, desktop.history.active_report().unwrap().played_ms));
                }
                if desktop.playback_diagnostics.resumed_after_403 == 1
                    && desktop.audio.as_ref().is_some_and(|audio| audio.submitted_ms() >= 400) {
                    break;
                }
                assert!(Instant::now() < deadline, "desktop did not resume: {:?}", desktop.player.status);
                std::thread::sleep(Duration::from_millis(10));
            }
            let (at, prior_pcm) = interrupted.expect("missing recovery transition");
            if seek || start_ms > 0 { assert_eq!(at, 7_500); } else { assert!((3_500..4_100).contains(&at)); }
            if start_ms > 0 { assert_eq!(prior_pcm, 0); }
            let audio = desktop.audio.as_ref().unwrap();
            assert!(audio.output_active());
            let played = desktop.history.active_report().unwrap().played_ms - prior_pcm;
            // The decoder can advance one 144 ms WAV packet between UI reads.
            assert!((desktop.player.position_ms as u64).abs_diff(at + played) <= 144);
            assert!(played.abs_diff(audio.submitted_ms()) <= 144);
            assert!(!desktop.remote_file.as_ref().unwrap().is_streaming());
            assert_eq!(desktop.source_retry_new_history, Some(false));
            assert_eq!(desktop.playback_diagnostics.range_403, 1);
            assert_eq!(desktop.playback_diagnostics.failed_loads, 0);
            assert_eq!(server.join().unwrap().len(), 5);
            println!("DESKTOP_AUDIO_RECOVERY_OK start_ms={start_ms} seek={seek} resume_ms={at} session_unchanged=true history_unchanged=true pcm=true");
        }
    }

    #[test]
    fn loading_progress_is_monotonic_and_reserves_full_for_playback() {
        let progress = AtomicU8::new(3);
        report_progress(&progress, 42);
        report_progress(&progress, 18);
        assert_eq!(progress.load(Ordering::Relaxed), 42);
        report_progress(&progress, 100);
        assert_eq!(progress.load(Ordering::Relaxed), 99);
        progress.store(100, Ordering::Relaxed);
        assert_eq!(progress.load(Ordering::Relaxed), 100);
    }

    #[test]
    fn expiry_refresh_preserves_position_is_bounded_and_cancels_on_pause() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        desktop.play_tracks(vec![Track { id: "sc:1".into(), ..Track::default() }], 0, "test");
        let session = desktop.player.queue().session();
        desktop.player.position_ms = 42_500.0;
        desktop.player.set_status(Status::Paused, None);
        assert!(!desktop.refresh_audio_source(false));
        desktop.player.set_status(Status::Playing, None);
        assert!(desktop.refresh_audio_source(false));
        assert_eq!(desktop.player.position_ms, 42_500.0);
        assert_eq!(desktop.player.status, Status::Loading);
        let active = desktop.audio_downloads.active.as_ref().unwrap();
        assert_eq!(active.session, Some(session));
        let cancelled = active.cancelled.clone();
        assert!(!desktop.refresh_audio_source(false));
        desktop.apply(PlayerEffect::CancelLoad);
        assert!(cancelled.load(Ordering::Relaxed));
    }

    #[test]
    fn transport_failure_keeps_the_current_track_for_retry() {
        for error in [
            "Remote audio range: HTTP 403",
            "YouTube direct audio: HTTP 403",
            "YouTube direct player: UNPLAYABLE (no supported direct audio)",
            "Oryva YouTube audio: network failure",
            "Oryva YouTube audio: network request failed",
            "Remote audio range: HTTP 403; Oryva YouTube audio: HTTP 502; Invidious audio: request timed out",
            "Invidious audio: audio transfer failed (123 bytes received)",
            "Oryva YouTube audio: HTTP 502",
            "Audio recovery timed out",
        ] {
            let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
            let tracks = ["yt:abcdefghij1", "yt:abcdefghij2"].map(|id| Track { id: id.into(), ..Default::default() });
            desktop.play_tracks(tracks.to_vec(), 0, "test");
            let session = desktop.player.queue().session();
            desktop.failed_load = Some(session);
            desktop.player.set_status(Status::Error, Some(error.into()));
            assert!(desktop.take_failed_load());
            assert_eq!(desktop.player.queue().session(), session);
            assert_eq!(desktop.player.queue().cursor(), 0);
            assert_eq!(desktop.player.status, Status::Error);
            assert_eq!(desktop.player.error.as_deref(), Some(error));
            assert!(!desktop.take_failed_load());
        }
    }

    #[test]
    fn unavailable_element_failure_advances_to_next_track() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let tracks = ["el:55158", "yt:abcdefghij1"].map(|id| Track { id: id.into(), ..Default::default() });
        desktop.play_tracks(tracks.to_vec(), 0, "test");
        desktop.failed_load = Some(desktop.player.queue().session());
        desktop.player.set_status(Status::Error, Some("Element unavailable".into()));
        assert!(desktop.take_failed_load());
        assert!(desktop.skip_unavailable_element());
        assert_eq!(desktop.player.queue().cursor(), 1);
        assert_eq!(desktop.player.queue().current().map(|t| t.id.as_str()), Some("yt:abcdefghij1"));
    }

    #[test]
    fn stalled_initial_load_expires_only_after_progress_stops() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        desktop.play_tracks(vec![Track { id: "yt:abcdefghij1".into(), ..Default::default() }], 0, "test");
        desktop.player.set_status(Status::Loading, None);
        let session = desktop.player.queue().session();
        let (_sender, cancelled) = start(&mut desktop.audio_downloads, session);
        desktop.audio_downloads.active.as_ref().unwrap().progress.store(18, Ordering::Relaxed);
        desktop.audio_downloads.last_progress = Some((5, Instant::now() - AUDIO_LOAD_IDLE));
        desktop.poll_audio_download();
        assert_eq!(desktop.player.status, Status::Loading);
        desktop.audio_downloads.last_progress = Some((18, Instant::now() - AUDIO_LOAD_IDLE));
        desktop.poll_audio_download();
        assert!(cancelled.load(Ordering::Relaxed));
        assert_eq!(desktop.player.status, Status::Error);
        assert_eq!(desktop.player.queue().session(), session);
        assert!(desktop.take_failed_load());
    }

    #[test]
    fn rate_limited_prefetch_neither_relaunches_nor_skips_the_track() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let tracks = ["yt:abcdefghij1", "yt:abcdefghij2"].map(|id| Track { id: id.into(), ..Default::default() });
        desktop.play_tracks(tracks.to_vec(), 0, "test");
        desktop.player.set_status(Status::Loading, None);
        let session = desktop.player.queue().session();
        let (sender, _) = start(&mut desktop.audio_downloads, session);
        desktop.adopted_prefetch = Some((session, Instant::now()));
        sender.send(Err("Remote audio range: HTTP 429".into())).unwrap();
        desktop.poll_audio_download();
        assert_eq!(desktop.player.status, Status::Error);
        assert!(!desktop.take_failed_load());
        assert!(desktop.audio_request.is_none() && desktop.audio_downloads.active.is_none());
        assert_eq!(desktop.player.queue().cursor(), 0);
    }

    #[test]
    fn playback_export_counts_resumed_pcm_once_and_contains_no_failure_text() {
        let mut counters = PlaybackDiagnostics::default();
        counters.denied_range();
        assert_eq!(counters.resumed_after_403, 0);
        counters.started();
        counters.started();
        counters.denied_range();
        counters.failed("HTTP 403; HTTP 502; https://example.invalid/synthetic?track=fixture");
        counters.started();
        counters.failed("Remote audio range: HTTP 429");
        assert_eq!(serde_json::to_value(counters).unwrap(), serde_json::json!({
            "range403": 2, "resumedAfter403": 1, "recoveryTimeouts": 0, "failedLoads": 2,
            "failuresWith403": 1, "failuresWith502": 1, "rateLimits": 1,
        }));
    }

    #[test]
    fn stalled_range_recovery_expires_only_after_progress_stops() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let tracks = ["first", "next"].map(|id| Track { id: id.into(), ..Track::default() });
        desktop.play_tracks(tracks.to_vec(), 0, "test");
        desktop.player.set_status(Status::Loading, None);
        let session = desktop.player.queue().session();
        let (sender, cancelled) = start(&mut desktop.audio_downloads, session);
        desktop.audio_progress.store(55, Ordering::Relaxed);
        desktop.range_recovery = Some(RangeRecovery {
            progress: 5, since: Instant::now() - RANGE_RECOVERY_IDLE, source: AudioRecovery::default(),
        });
        desktop.poll_audio_download();
        assert_eq!(desktop.player.status, Status::Loading);
        assert_eq!(desktop.range_recovery.as_ref().unwrap().progress, 55);
        desktop.range_recovery.as_mut().unwrap().since = Instant::now() - RANGE_RECOVERY_IDLE;
        desktop.poll_audio_download();
        assert!(cancelled.load(Ordering::Relaxed));
        assert_eq!(desktop.player.status, Status::Error);
        assert_eq!(desktop.playback_diagnostics.recovery_timeouts, 1);
        assert_eq!(desktop.playback_diagnostics.failed_loads, 1);
        sender.send(Err("late".into())).unwrap();
        assert!(desktop.take_failed_load());
        desktop.poll_audio_download();
        assert_eq!(desktop.player.queue().session(), session);
        assert_eq!(desktop.player.queue().current().unwrap().id, "first");
        assert_eq!(desktop.player.status, Status::Error);
    }

    #[test]
    fn terminal_source_failure_reports_once_and_keeps_track_for_manual_retry() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let first = Track { id: "sc:1".into(), ..Track::default() };
        let next = Track { id: "next".into(), ..Track::default() };
        desktop.play_tracks(vec![first, next], 0, "test");
        desktop.player.set_status(Status::Loading, None);
        let session = desktop.player.queue().session();
        let (sender, _) = start(&mut desktop.audio_downloads, session);
        sender.send(Err("Unsupported source".into())).unwrap();
        desktop.poll_audio_download();
        assert_eq!(desktop.player.queue().session(), session);
        assert_eq!(desktop.player.queue().current().unwrap().id, "sc:1");
        assert_eq!(desktop.player.status, Status::Error);
        assert!(desktop.take_failed_load());
        assert_eq!(desktop.player.queue().current().unwrap().id, "sc:1");
        assert_eq!(desktop.player.status, Status::Error);
        assert!(!desktop.take_failed_load());
    }

    #[test]
    fn expired_adopted_prefetch_retires_pending_worker_without_waiting_for_it() {
        let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
        let track = Track { id: "next".into(), ..Track::default() };
        desktop.play_tracks(vec![track.clone()], 0, "test");
        desktop.player.set_status(Status::Loading, None);
        let session = desktop.player.queue().session();
        let (sender, cancelled) = start(&mut desktop.audio_downloads, 0);
        desktop.prefetch = Some(Prefetch {
            id: track.id.clone(),
            quality: desktop.player.preferences.audio_quality,
            download: desktop.audio_downloads.active.take().unwrap(),
        });
        desktop.audio_request = Some((session, track));
        desktop.start_audio_download();
        desktop.adopted_prefetch = Some((session, Instant::now()));
        desktop.poll_audio_download();
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(desktop.adopted_prefetch.is_none());
        assert_eq!(desktop.audio_downloads.active.as_ref().and_then(|download| download.session), Some(session));
        // Retired worker still exists, but cannot delay or overwrite the new one.
        sender.send(Err("late prefetch".into())).unwrap();
    }

    #[test]
    fn rapid_skips_are_bounded_and_resume_when_any_worker_finishes() {
        let mut set = AudioDownloads::default();
        let mut senders = Vec::new();
        for session in 0..MAX_AUDIO_WORKERS {
            senders.push(start(&mut set, session as u64).0);
            set.cancel();
        }
        assert!(!set.can_start());
        drop(senders.pop());
        assert!(set.can_start());
        let (_latest, _) = start(&mut set, 99);
        assert!(!set.can_start());
        assert_eq!(set.retired.len(), MAX_AUDIO_WORKERS - 1);
    }
}

// Zero in existing Native snapshots explicitly disables caching. Do not turn
// it into unlimited disk usage when adding the desktop Unlimited choice.
pub(crate) const UNLIMITED_CACHE: u8 = u8::MAX;

pub(crate) fn cache_limit_gb(limit: u8) -> u8 {
    match limit {
        0 | 1 | 3 | 10 | UNLIMITED_CACHE => limit,
        _ => 1,
    }
}

pub(crate) fn cache_limit_bytes(limit: u8) -> u64 {
    match cache_limit_gb(limit) {
        UNLIMITED_CACHE => u64::MAX,
        gb => u64::from(gb) << 30,
    }
}

#[test]
fn cache_limits_preserve_disabled_snapshots_and_require_explicit_unlimited() {
    assert_eq!(cache_limit_bytes(0), 0);
    assert_eq!(cache_limit_bytes(UNLIMITED_CACHE), u64::MAX);
    assert_eq!(cache_limit_bytes(10), 10 << 30);
    assert_eq!(cache_limit_bytes(42), 1 << 30);
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.cancel_vibe();
        self.cancel_audio_request();
        self.cancel_prefetch();
        self.retire_audio();
    }
}

pub(crate) fn profile_dir() -> Result<PathBuf, Box<dyn Error>> {
    if let Some(path) = std::env::var_os("ORYVA_SLINT_DATA_DIR") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("ORYVA_SLINT_DATA_DIR must be absolute".into());
        }
        return Ok(path.join("oryva-slint"));
    }
    #[cfg(target_os = "windows")]
    let base = oryva_platform::portable_data().map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from));
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"));
    #[cfg(target_os = "android")]
    let base = crate::ANDROID_DATA.get().cloned();
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "android")))]
    let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    Ok(base.ok_or("could not locate the native data directory")?.join("oryva-slint"))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeSession {
    #[serde(flatten)]
    player: SavedPlayer,
    shuffle_order: Option<ShuffleOrder>,
    #[serde(default)]
    sidebar_expanded: bool,
    #[serde(default)]
    liked_view: i32,
    #[serde(default)]
    vibe_memory: crate::vibe_session::SavedMemory,
}

fn restore_player(saved: SavedPlayer, order: Option<ShuffleOrder>) -> PlayerState {
    let mut player = PlayerState::restore(saved);
    if player.preferences.default_playback_context == oryva_core::player_state::DefaultPlaybackContext::Resume
        && let Some(order) = order
    {
        let _ = player.edit_queue(0., |queue| {
            queue.restore_shuffle_order(order);
            PlaybackAction::Unchanged
        });
    }
    crate::local_media::discard_missing(&mut player);
    Desktop::prune_recommendations(&mut player, true);
    player
}
