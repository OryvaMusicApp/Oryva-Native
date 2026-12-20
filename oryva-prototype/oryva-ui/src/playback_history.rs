//! Account-scoped playback outbox. Only actual decoded PCM contributes to time.
//! Persist before delivery; a failed network request leaves the record on disk.
use std::{collections::BTreeMap, fs, io::{Read, Write}, path::{Path, PathBuf}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use oryva_core::client_track::Track;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Report {
    pub owner: String,
    pub playback_id: String,
    pub listening_id: String,
    pub listened_at_ms: u64,
    pub track: Track,
    pub context: Option<String>,
    pub played_ms: u64,
    pub duration_ms: u64,
    pub completed: bool,
    pub skipped: bool,
    pub seek_backward: bool,
    #[serde(default)]
    pub loop_count: u32,
}

#[derive(Default)]
pub(crate) struct Recorder {
    active: Option<Report>,
    listening: Option<(String, String, Instant)>,
    last_saved: u64,
    revision: u64,
    offset_ms: u64,
    pending: BTreeMap<String, (u64, Report)>,
    retry_at: Option<Instant>,
    writing: Option<std::sync::mpsc::Receiver<WriteResult>>,
}

type WriteResult = (Vec<(String, u64)>, Result<(), String>);

fn persist_batch(pending: BTreeMap<String, (u64, Report)>) -> WriteResult {
    let mut saved = Vec::new();
    let result = directory().and_then(|dir| {
        for (key, (revision, report)) in pending {
            persist_at(&dir, &report, revision)?;
            saved.push((key, revision));
        }
        Ok(())
    }).map_err(|error| error.to_string());
    (saved, result)
}

fn id() -> String {
    let a = fastrand::u64(..);
    let b = fastrand::u64(..);
    format!("{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        a >> 32, (a >> 16) & 0xffff, (a & 0xfff) | 0x4000,
        ((b >> 48) & 0x3fff) | 0x8000, b & 0xffffffffffff)
}

impl Recorder {
    pub fn start(&mut self, owner: Option<&str>, track: Track, context: Option<String>, duration_ms: u64) {
        self.retry_pending();
        let Some(owner) = owner.filter(|_| !track.id.starts_with("local:")) else { self.active = None; return; };
        let now = Instant::now();
        if self.listening.as_ref().is_none_or(|(key, _, last)| key.as_str() != owner || now.duration_since(*last) >= Duration::from_secs(30 * 60)) {
            self.listening = Some((owner.into(), id(), now));
        }
        let listening_id = self.listening.as_ref().expect("listening session").1.clone();
        self.active = Some(Report {
            owner: owner.into(), playback_id: id(), listening_id,
            listened_at_ms: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
            track, context, played_ms: 0, duration_ms, completed: false, skipped: false, seek_backward: false, loop_count: 0,
        });
        self.last_saved = 0;
        self.revision = 0;
        self.offset_ms = 0;
    }

    pub fn seek_backward(&mut self) {
        if let Some(report) = &mut self.active { report.seek_backward = true; }
    }

    /// One repeat-one cycle keeps the same original playback session and
    /// accumulates actual submitted frames instead of counting a fresh track.
    pub fn looped(&mut self, played_ms: u64) {
        if let Some(report) = &mut self.active { report.loop_count = report.loop_count.saturating_add(1); }
        self.update(played_ms, true, false, true);
        if let Some(report) = &self.active { self.offset_ms = report.played_ms; }
    }

    pub fn restarted_output(&mut self, played_ms: u64) {
        self.update(played_ms, true, false, false);
        if let Some(report) = &self.active { self.offset_ms = report.played_ms; }
    }

    pub fn update(&mut self, played_ms: u64, force: bool, final_track: bool, completed: bool) {
        self.retry_pending();
        let Some(report) = &mut self.active else { return; };
        let played_ms = self.offset_ms.saturating_add(played_ms);
        if played_ms > report.played_ms {
            if let Some((_, _, last)) = &mut self.listening { *last = Instant::now(); }
        }
        let newly_completed = completed && !report.completed;
        report.played_ms = report.played_ms.max(played_ms);
        report.completed |= completed;
        report.skipped = !report.completed && report.played_ms < 30_000;
        if (report.played_ms >= 3_000 || report.completed) && (final_track
            || (force && (report.played_ms != self.last_saved || newly_completed || completed))
            || report.played_ms.saturating_sub(self.last_saved) >= 30_000) {
            self.revision += 1;
            // Keep the latest checkpoint in memory if a temporary disk error
            // prevents persistence; do not silently discard the final event.
            self.pending.insert(report.playback_id.clone(), (self.revision, report.clone()));
            self.last_saved = report.played_ms;
        }
        if final_track { self.active = None; }
        self.retry_pending();
    }

    pub fn has_pending(&self) -> bool { !self.pending.is_empty() }

    fn accept_write(&mut self, (saved, result): WriteResult) {
        for (key, revision) in saved {
            if self.pending.get(&key).is_some_and(|(current, _)| *current == revision) {
                self.pending.remove(&key);
            }
        }
        if let Err(error) = result {
            eprintln!("Save playback event: {error}");
            self.retry_at = Some(Instant::now() + Duration::from_secs(5));
        } else { self.retry_at = None; }
    }

    pub fn retry_pending(&mut self) {
        if let Some(worker) = &self.writing {
            match worker.try_recv() {
                Ok(result) => { self.writing = None; self.accept_write(result); }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.writing = None;
                    self.accept_write((Vec::new(), Err("Playback writer stopped".into())));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
            }
        }
        if self.pending.is_empty() || self.retry_at.is_some_and(|at| Instant::now() < at) { return; }
        let batch = self.pending.clone();
        let (send, receive) = std::sync::mpsc::channel();
        match std::thread::Builder::new().name("oryva-history-writer".into()).spawn(move || {
            let _ = send.send(persist_batch(batch));
        }) {
            Ok(_) => self.writing = Some(receive),
            Err(error) => self.accept_write((Vec::new(), Err(error.to_string()))),
        }
    }

    // Only on process exit, after the event loop has ended: retain durability
    // without joining a filesystem worker during ordinary transport actions.
    pub fn flush(&mut self) {
        if let Some(worker) = self.writing.take() {
            if let Ok(result) = worker.recv() { self.accept_write(result); }
        }
        if !self.pending.is_empty() {
            let result = persist_batch(self.pending.clone());
            self.accept_write(result);
        }
    }

}

fn directory() -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    Ok(crate::desktop::profile_dir()?.join("playback-outbox"))
}

fn persist_at(dir: &Path, report: &Report, revision: u64) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(dir)?;
    let name = format!("{}-{revision:08}", report.playback_id);
    let temporary = dir.join(format!("{name}-{:016x}.tmp", fastrand::u64(..)));
    let destination = dir.join(format!("{name}.json"));
    if destination.exists() {
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        return Ok(());
    }
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
    let mut file = options.open(&temporary)?;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        file.write_all(&serde_json::to_vec(report)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &destination)?;
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        // A cumulative newer checkpoint is now durable: obsolete revisions
        // can be pruned even offline. Delivery also coalesces older versions
        // left behind by a crash or a previous client.
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "json") { continue; }
                let Some((id, old)) = path.file_stem().and_then(|stem| stem.to_str()).and_then(|stem| stem.rsplit_once('-')) else { continue; };
                if id == report.playback_id && old.parse::<u64>().is_ok_and(|value| value < revision) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(temporary); }
    result
}

struct Pending {
    newest: Report,
    revision: u64,
    paths: Vec<PathBuf>,
}

fn read_pending(dir: &Path, owner: &str) -> BTreeMap<String, Pending> {
    let mut groups = BTreeMap::<String, Pending>::new();
    let Ok(entries) = fs::read_dir(dir) else { return groups; };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") { continue; }
        let Ok(file) = fs::File::open(&path) else { continue; };
        let mut bytes = Vec::new();
        if file.take(128 * 1024 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > 128 * 1024 { continue; }
        let Ok(report) = serde_json::from_slice::<Report>(&bytes) else { continue; };
        if report.owner != owner { continue; }
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else { continue; };
        let Some((id, revision)) = name.rsplit_once('-') else { continue; };
        let Ok(revision) = revision.parse::<u64>() else { continue; };
        if id != report.playback_id { continue; }
        let key = report.playback_id.clone();
        let group = groups.entry(key).or_insert_with(|| Pending {
            newest: report.clone(), revision, paths: Vec::new(),
        });
        if revision > group.revision {
            group.newest = report;
            group.revision = revision;
        }
        group.paths.push(path);
    }
    groups
}

fn acknowledge(group: Pending) {
    // Delete only paths captured before sending. A newer checkpoint persisted
    // while the network request was in flight must remain for the next flush.
    for path in group.paths { let _ = fs::remove_file(path); }
}

#[derive(Default)]
pub(crate) struct DeliveryState {
    owner: String,
    next_retry: Option<Instant>,
    delay_secs: u64,
    rejected: BTreeMap<String, (u64, Instant)>,
}

impl DeliveryState {
    /// Coalesce cumulative checkpoints, as in Electron's PlaybackOutbox.
    /// Only the worker handling the matching account may deliver its records.
    pub fn deliver(&mut self, client: &mut oryva_platform::account::AccountClient, owner: &str) {
        if self.owner != owner {
            self.owner = owner.to_owned();
            self.next_retry = None;
            self.delay_secs = 0;
            self.rejected.clear();
        }
        let now = Instant::now();
        if self.next_retry.is_some_and(|at| now < at) { return; }
        let Ok(dir) = directory() else { return; };
        let groups = read_pending(&dir, owner);
        self.rejected.retain(|id, _| groups.contains_key(id));
        let mut groups: Vec<_> = groups.into_values().collect();
        groups.sort_by_key(|group| group.newest.listened_at_ms);
        let mut attempted = 0;
        for group in groups {
            if attempted >= 5 || !client.has_session() { break; }
            let report = &group.newest;
            if self.rejected.get(&report.playback_id).is_some_and(|(revision, until)|
                *revision == group.revision && now < *until) { continue; }
            attempted += 1;
            match client.record_playback(
                &report.playback_id, &report.listening_id, report.listened_at_ms,
                &report.track, report.context.as_deref(), report.played_ms, report.duration_ms,
                report.completed, report.skipped, report.seek_backward, report.loop_count,
            ) {
                Ok(()) => {
                    self.rejected.remove(&report.playback_id);
                    acknowledge(group);
                    self.delay_secs = 0;
                    self.next_retry = None;
                }
                Err(oryva_platform::account::Error::Http { status: 400 | 404 | 422, .. }) => {
                    // Preserve rejected rows, but allow independent tracks to
                    // progress. Retry a newer revision or after a cooldown.
                    self.rejected.insert(report.playback_id.clone(), (group.revision, now + Duration::from_secs(300)));
                    eprintln!("Playback history event rejected; retained for retry");
                }
                Err(_) => {
                    self.delay_secs = (self.delay_secs.saturating_mul(2)).clamp(5, 300);
                    self.next_retry = Some(now + Duration::from_secs(self.delay_secs));
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
impl Recorder {
    // Keep synthetic checkpoints away from the real account outbox.
    pub(crate) fn in_memory() -> Self {
        Self { retry_at: Some(Instant::now() + Duration::from_secs(60)), ..Default::default() }
    }

    pub(crate) fn active_report(&self) -> Option<&Report> { self.active.as_ref() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Track {
        Track { id: "test-track".into(), ..Track::default() }
    }

    #[test]
    fn playback_ids_and_listening_ids_are_account_scoped() {
        let mut recorder = Recorder::default();
        recorder.start(Some("hyprr:a"), track(), None, 60_000);
        let first = recorder.active.clone().unwrap();
        recorder.start(Some("hyprr:a"), track(), None, 60_000);
        let second = recorder.active.clone().unwrap();
        assert_ne!(first.playback_id, second.playback_id);
        assert_eq!(first.listening_id, second.listening_id);
        recorder.start(Some("liner:a"), track(), None, 60_000);
        let third = recorder.active.clone().unwrap();
        assert_ne!(second.listening_id, third.listening_id);
        recorder.start(None, track(), None, 60_000);
        assert!(recorder.active.is_none());
    }

    #[test]
    fn seek_does_not_inflate_listened_duration() {
        let mut recorder = Recorder::default();
        recorder.start(Some("test:owner"), track(), Some("likes".into()), 180_000);
        recorder.update(1_500, false, false, false);
        recorder.seek_backward();
        recorder.update(500, false, false, false);
        let report = recorder.active.as_ref().unwrap();
        assert_eq!(report.played_ms, 1_500);
        assert!(report.seek_backward);
        assert!(report.skipped);
        assert!(!report.completed);
        recorder.update(1_500, true, true, false);
        assert!(recorder.active.is_none());
    }

    #[test]
    fn only_latest_checkpoint_is_sent_and_newer_revision_survives_ack() {
        let dir = std::env::temp_dir().join(format!("oryva-outbox-test-{}", id()));
        let mut recorder = Recorder::default();
        recorder.start(Some("hyprr:a"), track(), None, 60_000);
        let mut report = recorder.active.clone().unwrap();
        report.played_ms = 30_000;
        persist_at(&dir, &report, 1).unwrap();
        let previous = report.clone();
        report.played_ms = 40_000;
        report.completed = true;
        persist_at(&dir, &report, 2).unwrap();
        assert!(!dir.join(format!("{}-00000001.json", report.playback_id)).exists());
        // A simulated old client/crash leaves a stale checkpoint on disk.
        fs::write(dir.join(format!("{}-00000001.json", report.playback_id)),
            serde_json::to_vec(&previous).unwrap()).unwrap();
        let mut other = report.clone();
        other.owner = "liner:a".into();
        other.playback_id = id();
        persist_at(&dir, &other, 1).unwrap();
        let mut groups = read_pending(&dir, "hyprr:a");
        let group = groups.remove(&report.playback_id).unwrap();
        assert_eq!(group.newest.played_ms, 40_000);
        assert!(group.newest.completed);
        assert_eq!(group.paths.len(), 2);
        assert_eq!(groups.len(), 0);
        report.played_ms = 60_000;
        persist_at(&dir, &report, 3).unwrap();
        acknowledge(group);
        let pending = read_pending(&dir, "hyprr:a");
        assert_eq!(pending[&report.playback_id].newest.played_ms, 60_000);
        assert_eq!(read_pending(&dir, "liner:a").len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn background_ack_does_not_remove_newer_checkpoint() {
        let mut recorder = Recorder::default();
        recorder.start(Some("test:owner"), track(), None, 60_000);
        let mut report = recorder.active.clone().unwrap();
        report.played_ms = 40_000;
        let key = report.playback_id.clone();
        recorder.pending.insert(key.clone(), (2, report));
        recorder.accept_write((vec![(key.clone(), 1)], Ok(())));
        assert_eq!(recorder.pending[&key].0, 2);
        recorder.accept_write((vec![(key.clone(), 2)], Ok(())));
        assert!(!recorder.has_pending());
    }

    #[test]
    fn repeat_one_preserves_playback_id_and_accumulates_pcm() {
        let mut recorder = Recorder::in_memory();
        recorder.start(Some("hyprr:a"), track(), None, 60_000);
        let playback_id = recorder.active.as_ref().unwrap().playback_id.clone();
        recorder.looped(60_000);
        recorder.update(10_000, false, false, false);
        assert_eq!(recorder.active.as_ref().unwrap().played_ms, 70_000);
        recorder.update(10_000, true, true, false);
        let (_, final_event) = recorder.pending.get(&playback_id).unwrap();
        assert_eq!(final_event.played_ms, 70_000);
        assert_eq!(final_event.loop_count, 1);
        assert!(final_event.completed);
        assert!(!final_event.skipped);
    }
}
