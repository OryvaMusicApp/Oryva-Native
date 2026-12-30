//! Account-scoped cache of complete remote audio files.
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use oryva_core::{client_track::Track, player_state::AudioQuality};
use sha2::{Digest, Sha256};

use crate::catalog::{AudioFile, AudioStream};

#[derive(Clone)]
pub struct AudioCache {
    revision: Arc<std::sync::atomic::AtomicUsize>,
    root: PathBuf,
    config: Arc<Mutex<Config>>,
    // Only the worker handling this track carries metadata. Streaming
    // workers publish it together with the completed file, never a prefix.
    track: Option<Arc<Track>>,
}

struct Config {
    // Byte limits from Storage: 0 disables the cache, u64::MAX is unlimited.
    limit: u64,
    generation: u64,
}

impl Config {
    fn can_store(&self, size: u64, generation: u64) -> bool {
        generation == self.generation && size > 0 && size <= self.limit
    }
}

impl AudioCache {
    pub fn revision(&self) -> usize {
        self.revision.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn changed(&self) {
        self.revision.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn directory(&self) -> &Path {
        &self.root
    }

    pub fn contains(&self, id: &str, quality: AudioQuality) -> bool {
        fs::symlink_metadata(self.path(id, quality)).is_ok_and(|m| m.is_file() && m.len() > 0)
    }

    pub fn new(profile: &Path, owner: &str, limit: u64) -> Self {
        let owner = format!("{:x}", Sha256::digest(owner.as_bytes()));
        Self {
            root: profile.join("stream-cache").join(owner),
            revision: Default::default(),
            track: None,
            config: Arc::new(Mutex::new(Config {
                limit,
                generation: 0,
            })),
        }
    }

    fn path(&self, id: &str, quality: AudioQuality) -> PathBuf {
        let mut key = Sha256::new();
        key.update([match quality {
            AudioQuality::Low => 0,
            AudioQuality::Standard => 1,
            AudioQuality::High | AudioQuality::Lossless => 2,
            AudioQuality::Kbps320 => 3,
        }]);
        key.update(id.as_bytes());
        self.root.join(format!("{:x}.audio", key.finalize()))
    }

    pub fn generation(&self) -> u64 {
        self.config.lock().expect("cache lock").generation
    }

    pub fn for_track(&self, track: &Track) -> Self {
        let mut cache = self.clone();
        cache.track = Some(Arc::new(Track {
            id: track.id.clone(),
            title: track.title.clone(),
            artists: track.artists.clone(),
            duration_ms: track.duration_ms,
            album: track.album.clone(),
            artist_id: track.artist_id.clone(),
            artist_list: track.artist_list.clone(),
            explicit: track.explicit,
            cover_url: track.cover_url.clone(),
            ..Track::default()
        }));
        cache
    }

    fn write_metadata(&self, path: &Path) -> io::Result<()> {
        if let Some(track) = &self.track {
            let mut temp = tempfile::NamedTempFile::new_in(&self.root)?;
            serde_json::to_writer(&mut temp, track.as_ref())?;
            temp.persist(path.with_extension("json"))?;
            self.changed();
        }
        Ok(())
    }

    fn metadata(path: &Path) -> Option<Track> {
        let sidecar = path.with_extension("json");
        let meta = fs::symlink_metadata(&sidecar).ok()?;
        if !meta.is_file() || meta.len() > 256 * 1024 { return None; }
        serde_json::from_reader(File::open(sidecar).ok()?).ok()
    }

    // Index older entries and repair missing artwork without copying audio.
    pub fn index_existing(&self, generation: u64) -> io::Result<()> {
        let Some(track) = &self.track else { return Ok(()) };
        let config = self.config.lock().expect("cache lock");
        if generation != config.generation || config.limit == 0 { return Ok(()); }
        for quality in AudioQuality::CACHED {
            let path = self.path(&track.id, quality);
            if self.contains(&track.id, quality) && Self::metadata(&path).is_none_or(|old|
                old.id != track.id || old.cover_url.is_empty() && !track.cover_url.is_empty()) {
                self.write_metadata(&path)?;
            }
        }
        Ok(())
    }

    pub fn tracks(&self) -> io::Result<Vec<Track>> {
        let config = self.config.lock().expect("cache lock");
        if config.limit == 0 { return Ok(Vec::new()); }
        let mut entries = Vec::new();
        self.visit_entries(|name, meta| {
            if meta.len() > 0 && meta.len() <= config.limit {
                entries.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), self.root.join(name)));
            }
            Ok(())
        })?;
        let generation = config.generation;
        drop(config);
        entries.sort_unstable_by_key(|(time, _)| std::cmp::Reverse(*time));
        let mut seen = std::collections::HashSet::new();
        let tracks = entries.into_iter().filter_map(|(_, path)| {
            let track = Self::metadata(&path)?;
            let valid = AudioQuality::CACHED
                .into_iter().any(|q| self.path(&track.id, q) == path);
            (valid && seen.insert(track.id.clone())).then_some(track)
        }).collect();
        Ok(if generation == self.generation() { tracks } else { Vec::new() })
    }

    pub fn get(&self, id: &str, quality: AudioQuality) -> Option<AudioFile> {
        let config = self.config.lock().ok()?;
        if config.limit == 0 {
            return None;
        }
        let path = self.path(id, quality);
        if !fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        // Windows needs write access to update the LRU timestamp. Read-only
        // entries should still be playable if that access is unavailable.
        let mut input = if cfg!(windows) {
            File::options()
                .read(true)
                .write(true)
                .open(&path)
                .or_else(|_| File::open(path))
        } else {
            File::open(path)
        }
        .ok()?;
        let size = input.metadata().ok()?.len();
        if size == 0 || size > config.limit {
            return None;
        }
        drop(config);
        let mut output = tempfile::Builder::new()
            .prefix("oryva-audio-")
            .tempfile()
            .ok()?;
        if io::copy(&mut input, &mut output).ok()? != size {
            return None;
        }
        let _ = input.set_modified(SystemTime::now());
        Some(AudioFile(output, None, None))
    }

    /// Legacy entries may have been accepted only by HTTP headers. Validate
    /// the detached copy before using it, so a bad cache hit cannot prevent
    /// a fresh download. A successful replacement overwrites the bad entry.
    pub fn get_playable(&self, id: &str, quality: AudioQuality) -> Option<AudioFile> {
        let mut audio = self.get(id, quality)?;
        let mut current_label = crate::streaming::cached_format(audio.path())?;
        let current = self.path(id, quality);
        let mut choices = Vec::new();
        for candidate in AudioQuality::CACHED {
            let path = self.path(id, candidate);
            if path == current { continue; }
            if let Ok(meta) = fs::symlink_metadata(&path) && meta.is_file()
                && let Some(label) = crate::streaming::cached_format(&path)
                && label != current_label && !choices.iter().any(|(_, existing)| existing == &label) {
                choices.push((candidate, label));
            }
        }
        current_label.id = quality as u32 + 1;
        for (q, f) in &mut choices { f.id = *q as u32 + 1; }
        audio.1 = Some(AudioStream::Cached { cache: self.clone(), id: id.into(), current: current_label, choices });
        Some(audio)
    }

    pub fn put(
        &self,
        id: &str,
        quality: AudioQuality,
        audio: &AudioFile,
        generation: u64,
    ) -> io::Result<()> {
        if audio.alternate_id().is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Cannot store an alternate recording as the original"));
        }
        // A stream's temporary path may be an identity or an incomplete HLS prefix.
        if audio.is_streaming() { return Ok(()); }
        let input = File::open(audio.path())?;
        let size = input.metadata()?.len();
        self.put_complete_reader(id, quality, input, size, generation)
    }

    pub fn watch_stream(&self, id: &str, quality: AudioQuality, audio: &AudioFile, generation: u64) {
        if audio.alternate_id().is_some() { return; }
        match &audio.1 {
            Some(AudioStream::Element(remote)) => remote.attach_cache(self.clone(), id, quality, generation),
            Some(AudioStream::Ranges(remote, ..)) => remote.attach_cache(self.clone(), id, quality, generation),
            Some(AudioStream::Hls(hls)) => hls.attach_cache(self.clone(), id, quality, generation),
            None | Some(AudioStream::Cached { .. }) => {}
        }
    }

    pub(crate) fn can_store(&self, size: u64, generation: u64) -> bool {
        self.config
            .lock()
            .is_ok_and(|config| config.can_store(size, generation))
    }

    pub(crate) fn put_complete_reader(
        &self,
        id: &str,
        quality: AudioQuality,
        input: File,
        size: u64,
        generation: u64,
    ) -> io::Result<()> {
        if !self.can_store(size, generation) {
            return Ok(());
        }
        fs::create_dir_all(&self.root)?;
        let mut output = tempfile::NamedTempFile::new_in(&self.root)?;
        // Read at most one extra byte to detect a mismatched stream length.
        if io::copy(&mut input.take(size.saturating_add(1)), &mut output)? != size {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "Incomplete audio cache write",
            ));
        }
        let config = self.config.lock().expect("cache lock");
        if !config.can_store(size, generation) {
            return Ok(());
        }
        // A replacement consumes only one cache slot. Exclude its old
        // contents from eviction accounting until the atomic rename succeeds.
        let destination = self.path(id, quality);
        if config.limit != u64::MAX {
            self.trim(config.limit - size, destination.file_name())?;
        }
        output.persist(&destination)?;
        if self.track.as_ref().is_some_and(|track| track.id == id) {
            self.write_metadata(&destination)?;
        }
        Ok(())
    }

    pub fn set_limit(&self, limit: u64) {
        let mut config = self.config.lock().expect("cache lock");
        if config.limit != limit {
            config.limit = limit;
            config.generation = config.generation.wrapping_add(1);
            self.changed();
        }
    }

    pub fn enforce_limit(&self) -> io::Result<()> {
        let config = self.config.lock().expect("cache lock");
        self.trim(config.limit, None)?;
        self.changed();
        Ok(())
    }

    /// Reuse complete native cache entries once after the profile rename.
    /// Hard links never replace newer files and do not duplicate audio bytes.
    pub fn reuse_previous_profile(&self) -> io::Result<()> {
        let Some(profile) = self.root.parent().and_then(Path::parent) else { return Ok(()) };
        if !profile.ends_with("oryva-slint") { return Ok(()); }
        let marker = self.root.join(".profile-migrated");
        if marker.exists() { return Ok(()); }
        let mut old = self.clone();
        old.root = profile.with_file_name("lane-slint").join("stream-cache").join(self.root.file_name().unwrap());
        if !old.root.symlink_metadata().is_ok_and(|m| m.is_dir()) { return Ok(()); }
        let config = self.config.lock().expect("cache lock");
        if config.limit == 0 || config.generation != 0 { return Ok(()); }
        fs::create_dir_all(&self.root)?;
        old.visit_entries(|name, meta| {
            if meta.len() == 0 || meta.len() > config.limit { return Ok(()); }
            let path = old.root.join(&name);
            let Some(track) = Self::metadata(&path) else { return Ok(()) };
            if !AudioQuality::CACHED
                .into_iter().any(|q| old.path(&track.id, q) == path) { return Ok(()); }
            let dest = self.root.join(name);
            match fs::hard_link(&path, &dest) {
                Ok(()) => {
                    if let Err(error) = fs::hard_link(path.with_extension("json"), dest.with_extension("json")) {
                        let _ = fs::remove_file(dest);
                        if error.kind() != ErrorKind::AlreadyExists { return Err(error); }
                    }
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            Ok(())
        })?;
        self.trim(config.limit, None)?;
        File::create_new(marker).map(drop)
    }

    /// Delete all renditions of one track, including sidecars. Invalidate
    /// pending writes before deleting so a finishing stream cannot restore it.
    pub fn remove_track(&self, id: &str) -> io::Result<()> {
        let mut config = self.config.lock().expect("cache lock");
        config.generation = config.generation.wrapping_add(1);
        self.changed();
        for quality in AudioQuality::CACHED {
            let path = self.path(id, quality);
            self.remove_entry(path.file_name().expect("cache filename"))?;
        }
        Ok(())
    }

    pub fn clear(&self) -> io::Result<()> {
        let mut config = self.config.lock().expect("cache lock");
        config.generation = config.generation.wrapping_add(1);
        self.trim(0, None)?;
        self.changed();
        if self.root.is_dir() {
            let _ = File::create_new(self.root.join(".profile-migrated"));
        }
        Ok(())
    }

    pub fn usage(&self) -> io::Result<(usize, u64)> {
        let _config = self.config.lock().expect("cache lock");
        let mut count = 0;
        let mut bytes = 0u64;
        self.visit_entries(|_, metadata| {
            count += 1;
            bytes = bytes.saturating_add(metadata.len());
            Ok(())
        })?;
        Ok((count, bytes))
    }

    // Storage refreshes usage regularly. Neither counting nor clearing needs
    // to retain paths or read modification times for the entire account.
    fn visit_entries(
        &self,
        mut visit: impl FnMut(OsString, fs::Metadata) -> io::Result<()>,
    ) -> io::Result<()> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if !name
                .to_str()
                .and_then(|name| name.strip_suffix(".audio"))
                .is_some_and(|key| key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                continue;
            }
            // DirEntry::metadata does not follow symlinks.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if metadata.is_file() {
                visit(name, metadata)?;
            }
        }
        Ok(())
    }

    fn remove_entry(&self, name: &OsStr) -> io::Result<()> {
        let path = self.root.join(name);
        for file in [&path, &path.with_extension("json")] {
            if let Err(error) = fs::remove_file(file) && error.kind() != ErrorKind::NotFound {
                return Err(error);
            }
        }
        Ok(())
    }

    fn trim(&self, budget: u64, exclude: Option<&OsStr>) -> io::Result<()> {
        if budget == u64::MAX {
            return Ok(());
        }
        let mut entries = Vec::new();
        let mut total = 0u128;
        self.visit_entries(|name, metadata| {
            if exclude == Some(name.as_os_str()) {
                return Ok(());
            }
            let size = metadata.len();
            // An entry that cannot fit even by itself must not evict older,
            // usable tracks first. A zero budget also clears empty entries.
            if size == 0 || size > budget {
                return self.remove_entry(&name);
            }
            total += u128::from(size);
            let last_used = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((last_used, name, size));
            Ok(())
        })?;
        if total <= u128::from(budget) {
            return Ok(());
        }
        entries.sort_unstable_by_key(|(last_used, _, _)| *last_used);
        for (_, name, size) in entries {
            self.remove_entry(&name)?;
            total -= u128::from(size);
            if total <= u128::from(budget) {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Seek, Write},
        time::Duration,
    };

    fn stream(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.rewind().unwrap();
        file
    }

    #[test]
    fn renamed_cache_reuses_only_current_owner_and_respects_clear() {
        let dir = tempfile::tempdir().unwrap();
        let old = AudioCache::new(&dir.path().join("lane-slint"), "fixture:a", 1024)
            .for_track(&Track { id: "one".into(), ..Default::default() });
        fs::create_dir_all(&old.root).unwrap();
        let path = old.path("one", AudioQuality::Standard);
        fs::write(&path, b"fixture").unwrap();
        old.write_metadata(&path).unwrap();
        let new = |owner| AudioCache::new(&dir.path().join("oryva-slint"), owner, 1024);
        let other = new("fixture:b");
        other.reuse_previous_profile().unwrap();
        assert!(other.tracks().unwrap().is_empty());
        let current = new("fixture:a");
        current.reuse_previous_profile().unwrap();
        assert_eq!(current.tracks().unwrap()[0].id, "one");
        current.clear().unwrap();
        new("fixture:a").reuse_previous_profile().unwrap();
        assert!(current.tracks().unwrap().is_empty());
        assert!(path.exists());
    }

    #[test]
    fn unlimited_and_off_have_distinct_stream_and_eviction_behavior() {
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "account", u64::MAX);
        let quality = AudioQuality::Standard;
        let generation = cache.generation();
        cache.set_limit(u64::MAX);
        assert!(cache.can_store(1 << 40, generation));
        assert!(!cache.can_store(0, generation));
        cache
            .put_complete_reader("a", quality, stream(b"abc"), 3, generation)
            .unwrap();
        cache.enforce_limit().unwrap();
        assert!(cache.get("a", quality).is_some());

        cache.set_limit(0);
        assert!(!cache.can_store(1, cache.generation()));
        assert!(cache.get("a", quality).is_none());
        cache.enforce_limit().unwrap();
        cache
            .put_complete_reader("b", quality, stream(b"b"), 1, cache.generation())
            .unwrap();
        assert_eq!(cache.usage().unwrap(), (0, 0));

        cache.set_limit(u64::MAX);
        cache
            .put_complete_reader("late", quality, stream(b"abc"), 3, generation)
            .unwrap();
        assert_eq!(cache.usage().unwrap(), (0, 0));
    }

    #[test]
    fn remove_track_is_scoped_and_rejects_late_stream_writes() {
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "a", 100);
        let other = AudioCache::new(profile.path(), "b", 100);
        let downloads = AudioCache::new(&profile.path().join("downloads"), "a", 100);
        let generation = cache.generation();
        let write = |store: &AudioCache, id: &str, quality| {
            store.for_track(&Track { id: id.into(), ..Default::default() })
                .put_complete_reader(id, quality, stream(b"abc"), 3, generation).unwrap();
        };
        for store in [&cache, &other, &downloads] {
            write(store, "remove", AudioQuality::High);
        }
        write(&cache, "remove", AudioQuality::Standard);
        write(&cache, "keep", AudioQuality::Low);
        let before = cache.revision();
        cache.remove_track("remove").unwrap();
        write(&cache, "remove", AudioQuality::High);
        assert_ne!(before, cache.revision());
        assert_eq!(cache.usage().unwrap(), (1, 3));
        assert_eq!(cache.tracks().unwrap()[0].id, "keep");
        assert!(!cache.path("remove", AudioQuality::High).with_extension("json").exists());
        assert!(other.contains("remove", AudioQuality::High));
        assert!(downloads.contains("remove", AudioQuality::High));
    }

    #[test]
    fn badge_index_tracks_complete_files_eviction_and_clear_across_worker_clones() {
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "fixture", 3);
        let generation = cache.generation();
        for id in ["first", "second"] {
            let before = cache.revision();
            let worker = cache.for_track(&Track { id: id.into(), ..Default::default() });
            worker.put_complete_reader(id, AudioQuality::Standard, stream(b"abc"), 3, generation).unwrap();
            assert_ne!(before, cache.revision());
            let tracks = cache.tracks().unwrap();
            assert_eq!(tracks.len(), 1);
            assert_eq!(tracks[0].id, id);
        }
        let before = cache.revision();
        cache.clone().clear().unwrap();
        assert_ne!(before, cache.revision());
        assert!(cache.tracks().unwrap().is_empty());
    }

    #[test]
    fn lowering_limit_drops_oversized_entries_before_evicting_by_recent_use() {
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "account", u64::MAX);
        let quality = AudioQuality::High;
        fs::create_dir_all(&cache.root).unwrap();
        for (id, size, seconds) in [("played", 3, 10), ("old", 3, 20), ("large", 6, 30)] {
            let file = File::create(cache.path(id, quality)).unwrap();
            file.set_len(size).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }
        assert!(cache.get("played", quality).is_some());
        cache.set_limit(5);
        cache.enforce_limit().unwrap();
        assert_eq!(cache.usage().unwrap(), (1, 3));
        assert!(cache.get("played", quality).is_some());
        assert!(!cache.can_store(6, cache.generation()));
    }

    #[test]
    fn only_a_complete_exact_budget_stream_can_displace_cached_audio() {
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "account", 3);
        let quality = AudioQuality::Low;
        let generation = cache.generation();
        cache
            .put_complete_reader("a", quality, stream(b"a"), 1, generation)
            .unwrap();
        for input in [stream(b"ab"), stream(b"abcd")] {
            assert!(
                cache
                    .put_complete_reader("b", quality, input, 3, generation)
                    .is_err()
            );
            assert_eq!(cache.usage().unwrap(), (1, 1));
        }
        cache
            .put_complete_reader("b", quality, stream(b"abc"), 3, generation)
            .unwrap();
        assert_eq!(cache.usage().unwrap(), (1, 3));
        assert!(cache.get("a", quality).is_none());
    }

    #[test]
    fn clear_only_removes_account_entries_and_rejects_late_stream_commits() {
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "account", u64::MAX);
        let worker = cache.clone();
        let generation = worker.generation();
        let quality = AudioQuality::Standard;
        fs::create_dir_all(&cache.root).unwrap();
        fs::write(cache.path("empty", quality), b"").unwrap();
        fs::write(cache.path("audio", quality), b"abc").unwrap();
        let staging = tempfile::NamedTempFile::new_in(&cache.root).unwrap();
        let unrelated = cache.root.join("unrelated.audio");
        fs::write(&unrelated, b"keep").unwrap();
        let directory = cache.path("directory", quality);
        fs::create_dir(&directory).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&unrelated, cache.path("link", quality)).unwrap();
        assert_eq!(cache.usage().unwrap(), (2, 3));

        cache.clear().unwrap();
        worker
            .put_complete_reader("late", quality, stream(b"abc"), 3, generation)
            .unwrap();
        assert_eq!(cache.usage().unwrap(), (0, 0));
        assert!(staging.path().exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
        assert!(directory.is_dir());
        #[cfg(unix)]
        assert!(cache.path("link", quality).is_symlink());
    }

    #[test]
    fn invalid_cached_audio_is_a_miss_and_a_valid_replacement_works() {
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "account", 1024 * 1024);
        let mut invalid = AudioFile(tempfile::NamedTempFile::new().unwrap(), None, None);
        invalid.0.write_all(b"not audio").unwrap();
        let generation = cache.generation();
        cache
            .put("track", AudioQuality::Standard, &invalid, generation)
            .unwrap();
        assert!(
            cache
                .get_playable("track", AudioQuality::Standard)
                .is_none()
        );
        let mut valid = AudioFile(tempfile::NamedTempFile::new().unwrap(), None, None);
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../oryva-ui/assets/data/oryva-fixture.wav");
        valid.0.write_all(&fs::read(fixture).unwrap()).unwrap();
        valid.2 = Some("alternate".into());
        assert!(cache.put("original", AudioQuality::Standard, &valid, generation).is_err());
        assert!(cache.get("original", AudioQuality::Standard).is_none());
        valid.2 = None;
        cache
            .put("track", AudioQuality::Standard, &valid, generation)
            .unwrap();
        assert!(
            cache
                .get_playable("track", AudioQuality::Standard)
                .is_some()
        );
        let mut bytes = fs::read(valid.path()).unwrap();
        bytes[24..28].copy_from_slice(&16000u32.to_le_bytes());
        bytes[28..32].copy_from_slice(&32000u32.to_le_bytes());
        fs::write(valid.path(), bytes).unwrap();
        cache.put("track", AudioQuality::High, &valid, generation).unwrap();
        let current = cache.get_playable("track", AudioQuality::Lossless).unwrap();
        assert!(!current.is_streaming());
        assert_eq!(current.alternatives().count(), 1);
        assert_eq!(current.alternatives().next().unwrap().kbps, 128);
        let other = AudioCache::new(profile.path(), "other", 1024 * 1024);
        assert!(other.get_playable("track", AudioQuality::High).is_none());
    }

    #[test]
    fn replacing_an_entry_does_not_evict_unrelated_audio() {
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "account", 10);
        let mut old = AudioFile(tempfile::NamedTempFile::new().unwrap(), None, None);
        old.0.write_all(b"12345").unwrap();
        let mut new = AudioFile(tempfile::NamedTempFile::new().unwrap(), None, None);
        new.0.write_all(b"67890").unwrap();
        let generation = cache.generation();
        cache
            .put("a", AudioQuality::High, &old, generation)
            .unwrap();
        cache
            .put("b", AudioQuality::High, &old, generation)
            .unwrap();
        cache
            .put("b", AudioQuality::High, &new, generation)
            .unwrap();
        assert_eq!(cache.usage().unwrap(), (2, 10));
        assert_eq!(
            fs::read(cache.get("a", AudioQuality::High).unwrap().path()).unwrap(),
            b"12345"
        );
        assert_eq!(
            fs::read(cache.get("b", AudioQuality::High).unwrap().path()).unwrap(),
            b"67890"
        );
    }

    #[test]
    fn cache_partitions_by_account_and_quality_and_rejects_stale_writes() {
        let profile = tempfile::tempdir().unwrap();
        let first = AudioCache::new(profile.path(), "account-a", 512);
        let second = AudioCache::new(profile.path(), "account-b", 512);
        let mut audio = AudioFile(tempfile::NamedTempFile::new().unwrap(), None, None);
        audio.0.write_all(b"synthetic audio").unwrap();
        let generation = first.generation();

        first
            .put("track", AudioQuality::High, &audio, generation)
            .unwrap();
        assert_eq!(first.usage().unwrap(), (1, 15));
        assert!(second.get("track", AudioQuality::High).is_none());
        assert!(first.get("track", AudioQuality::Low).is_none());
        let track = Track { id: "track".into(), title: "Synthetic track".into(), ..Track::default() };
        let worker = first.for_track(&track);
        worker.index_existing(generation).unwrap();
        assert_eq!(first.tracks().unwrap(), vec![track.clone()]);
        let track = Track { cover_url: "https://example.invalid/fixture.jpg".into(), ..track };
        let with_art = first.for_track(&track);
        with_art.index_existing(generation).unwrap();
        worker.index_existing(generation).unwrap();
        assert_eq!(first.tracks().unwrap(), vec![track.clone()]);
        let worker = with_art;
        worker.put("track", AudioQuality::Low, &audio, generation).unwrap();
        assert_eq!(first.tracks().unwrap(), vec![track]);
        assert!(second.tracks().unwrap().is_empty());
        let playing = first.get("track", AudioQuality::High).unwrap();
        first.clear().unwrap();
        worker
            .put("track", AudioQuality::High, &audio, generation)
            .unwrap();
        assert!(first.tracks().unwrap().is_empty());
        assert!(!first.path("track", AudioQuality::High).with_extension("json").exists());
        assert_eq!(first.usage().unwrap(), (0, 0));
        assert_eq!(fs::read(playing.path()).unwrap(), b"synthetic audio");
    }
}
