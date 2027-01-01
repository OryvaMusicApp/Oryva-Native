//! Explicit downloads are separate from the evictable streaming cache.

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub(super) fn export(source: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
    let mut input = std::fs::File::open(source)?;
    let mut output = tempfile::NamedTempFile::new_in(path.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
    std::io::copy(&mut input, &mut output)?;
    output.as_file().sync_all()?;
    output.persist_noclobber(path)?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
#[test]
fn export_never_overwrites_a_user_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input");
    let dest = dir.path().join("download");
    std::fs::write(&input, b"first").unwrap();
    export(&input, &dest).unwrap();
    std::fs::write(&input, b"second").unwrap();
    assert!(export(&input, &dest).is_err());
    assert_eq!(std::fs::read(dest).unwrap(), b"first");
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub(super) fn encode_mp3(source: &std::path::Path) -> Result<tempfile::NamedTempFile, String> {
    let output = tempfile::Builder::new().suffix(".mp3").tempfile()
        .map_err(|_| "Unable to write the download.".to_owned())?;
    let status = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-protocol_whitelist", "file", "-i"])
        .arg(source).args(["-map", "0:a:0", "-vn", "-c:a", "libmp3lame", "-q:a", "2"])
        .arg(output.path()).status();
    if status.is_ok_and(|s| s.success()) && output.as_file().metadata().is_ok_and(|m| m.len() > 0) {
        Ok(output)
    } else {
        Err("MP3 conversion failed. Check FFmpeg.".into())
    }
}
use crate::{MainWindow, Settings, State};
use oryva_core::player_state::AudioQuality;
use oryva_platform::{audio_cache::AudioCache, catalog::AudioFile};
use slint::{ComponentHandle, Timer, TimerMode};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub(super) fn storage(owner: &str) -> Option<AudioCache> {
    let path = crate::desktop::profile_dir().ok()?.join("downloads");
    Some(AudioCache::new(&path, owner, u64::MAX))
}

pub(super) const QUALITIES: [AudioQuality; 4] = AudioQuality::CACHED;

pub(super) fn get(files: &AudioCache, id: &str, quality: AudioQuality) -> Option<AudioFile> {
    files.get_playable(id, quality).or_else(|| {
        QUALITIES
            .into_iter()
            .filter(|q| *q != quality)
            .find_map(|q| files.get_playable(id, q))
    })
}

pub(super) fn save_offline(
    files: &AudioCache, cache: Option<&AudioCache>, catalog: &oryva_platform::catalog::Catalog,
    track: &oryva_core::client_track::Track, quality: AudioQuality, limit_gb: u8,
    cancel: &AtomicBool, generation: u64,
) -> Result<(), &'static str> {
    const FAILED: &str = "Unable to cache track";
    if get(files, &track.id, quality).is_some() { return Ok(()); }
    let limit = if limit_gb == 255 { u64::MAX } else { u64::from(limit_gb) << 30 };
    let cached = cache.and_then(|cache| {
        std::iter::once(quality).chain(AudioQuality::CACHED.into_iter()
            .filter(|&q| q != quality && !catalog.element.connected()))
            .find_map(|q| cache.get_playable(&track.id, q).map(|audio| (audio, q)))
    });
    let (audio, actual) = if let Some(cached) = cached {
        cached
    } else {
        if !catalog.element.connected() { return Err("Not signed in"); }
        catalog.download_track_audio_with_quality(track, quality, cancel).map_err(|_| FAILED)?
    };
    if cancel.load(Ordering::Acquire) || generation != files.generation() || audio.is_streaming() { return Err(FAILED); }
    let size = audio.path().metadata().map_err(|_| FAILED)?.len();
    if size > limit.saturating_sub(files.usage().map_err(|_| FAILED)?.1) { return Err("Download limit reached"); }
    oryva_platform::streaming::validate_audio_file(audio.path()).map_err(|_| FAILED)?;
    files.for_track(track).put(&track.id, actual, &audio, generation).map_err(|_| FAILED)?;
    files.contains(&track.id, actual).then_some(()).ok_or(FAILED)
}

#[test]
fn offline_element_survives_logout_restart_and_quality_change_only_for_owner() {
    use oryva_platform::catalog::{Catalog, audio_test_fixtures::offline_tone};
    let root = tempfile::tempdir().unwrap();
    let open = |owner| AudioCache::new(root.path(), owner, u64::MAX);
    let cache = open("stream");
    let files = open("downloads-a");
    let catalog = Catalog::new().unwrap();
    let track = oryva_core::client_track::Track { id: "el:42".into(), ..Default::default() };
    cache.put(&track.id, AudioQuality::Low, &offline_tone(), cache.generation()).unwrap();
    save_offline(&files, Some(&cache), &catalog, &track, AudioQuality::High, 2,
        &AtomicBool::new(false), files.generation()).unwrap();
    catalog.element.sign_out();
    assert!(files.contains(&track.id, AudioQuality::Low));
    cache.clear().unwrap();
    drop(files);
    assert!(get(&open("downloads-a"), &track.id, AudioQuality::Standard).is_some());
    assert!(get(&open("downloads-b"), &track.id, AudioQuality::Standard).is_none());
}

struct Job {
    owner: String,
    cancel: Arc<AtomicBool>,
    status: mpsc::Receiver<String>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut current: Option<Job> = None;
    let mut next = Instant::now();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let state = state.borrow();
        let owner = state.desktop.account_owner();
        if !settings.get_download_likes()
            || owner.is_none()
            || current
                .as_ref()
                .is_some_and(|job| Some(job.owner.as_str()) != owner)
        {
            current = None;
            settings.set_download_status("".into());
            next = Instant::now();
            return;
        }
        if let Some(job) = &current {
            match job.status.try_recv() {
                Ok(text) => settings.set_download_status(text.into()),
                Err(mpsc::TryRecvError::Disconnected) => {
                    current = None;
                    next = Instant::now() + Duration::from_secs(60);
                }
                _ => {}
            }
            return;
        }
        if ui.global::<crate::Auth>().get_busy() || Instant::now() < next || state.catalog_likes.is_empty() {
            return;
        }
        let (Some(owner), Some(catalog)) = (owner, state.catalog.as_ref()) else {
            return;
        };
        let catalog = catalog.with_audio_sources(&state.desktop.player.preferences);
        let Some(files) = state.desktop.downloads.clone() else {
            return;
        };
        let generation = files.generation();
        let quality = state.desktop.player.preferences.download_quality;
        let tracks = state.catalog_likes.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (send, status) = mpsc::sync_channel(2);
        current = Some(Job {
            owner: owner.to_owned(),
            cancel,
            status,
        });
        let weak = ui.as_weak();
        let _ = std::thread::Builder::new()
            .name("oryva-liked-downloads".into())
            .spawn(move || {
                let Ok((_, mut used)) = files.usage() else {
                    return;
                };
                let mut failed = false;
                for track in tracks {
                    if flag.load(Ordering::Acquire) || generation != files.generation() {
                        return;
                    }
                    if track.id.starts_with("local:")
                        || track.only_on_device.is_some()
                        || QUALITIES.into_iter().any(|q| files.contains(&track.id, q))
                    {
                        continue;
                    }
                    let (reply, budget) = mpsc::sync_channel(1);
                    if weak
                        .upgrade_in_event_loop(move |ui| {
                            let settings = ui.global::<Settings>();
                            let _ = reply.send(settings.get_download_limit());
                        })
                        .is_err()
                    {
                        return;
                    }
                    let Ok(gb) = budget.recv_timeout(Duration::from_secs(2)) else {
                        return;
                    };
                    let limit = if gb == 255 {
                        u64::MAX
                    } else {
                        (gb as u64) << 30
                    };
                    if used >= limit {
                        let _ = send.send("Download limit reached".into());
                        return;
                    }
                    let _ = send.try_send("Downloading…".into());
                    let Ok((audio, actual)) =
                        catalog.download_track_audio_with_quality(&track, quality, &flag)
                    else {
                        failed = true;
                        continue;
                    };
                    let Ok(meta) = audio.path().metadata() else {
                        continue;
                    };
                    if meta.len() > limit - used {
                        let _ = send.send("Download limit reached".into());
                        return;
                    }
                    if flag.load(Ordering::Acquire) {
                        return;
                    }
                    if files.put(&track.id, actual, &audio, generation).is_err() {
                        failed = true;
                        break;
                    }
                    used += meta.len();
                }
                let _ = send.send(
                    if failed {
                        "Some songs could not be downloaded. Retrying automatically."
                    } else {
                        ""
                    }
                    .into(),
                );
            });
    });
    timer
}
