use super::*;
use crate::{
    catalog::Catalog,
    chart_match::{normalize, select},
};
use std::{
    collections::BTreeSet,
    sync::Mutex,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const LIMITED: &str = "Too many requests. Wait a bit and try again.";
const CATALOG_ERROR: &str = "Could not reach the Oryva catalog";
const UNAVAILABLE: &str =
    "Could not read the Yandex Music library. Check your connection and try again.";

fn delay(attempt: u32, header: Option<&str>, now: SystemTime) -> Result<Duration, &'static str> {
    let hint = header
        .and_then(|s| {
            if s.bytes().all(|c| c.is_ascii_digit()) {
                return Some(Duration::from_secs(s.parse().unwrap_or(u64::MAX)));
            }
            let timestamp = chrono::DateTime::parse_from_rfc2822(s).ok()?.timestamp();
            (UNIX_EPOCH + Duration::from_secs(timestamp.try_into().ok()?))
                .duration_since(now)
                .ok()
        })
        .unwrap_or_default();
    let wait = hint.max(Duration::from_millis(1500 << attempt));
    if wait > Duration::from_secs(60) {
        Err(LIMITED)
    } else {
        Ok(wait)
    }
}

fn wait(duration: Duration, cancelled: &impl Fn() -> bool) -> Result<(), &'static str> {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        if cancelled() {
            return Err("");
        }
        std::thread::sleep(
            end.saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100)),
        );
    }
    Ok(())
}

pub(super) fn request(
    builder: reqwest::blocking::RequestBuilder,
    cancelled: &impl Fn() -> bool,
) -> Result<Value, &'static str> {
    for attempt in 0..=3 {
        if cancelled() {
            return Err("");
        }
        let reply = builder
            .try_clone()
            .ok_or(UNAVAILABLE)?
            .timeout(Duration::from_secs(20))
            .send();
        let code = reply.as_ref().map_or(0, |r| r.status().as_u16());
        match code {
            200..=299 => {
                return serde_json::from_reader(reply.unwrap().take(16 * 1024 * 1024))
                    .map_err(|_| UNAVAILABLE);
            }
            401 => return Err("Session expired. Sign in again."),
            403 => return Err("Access denied"),
            429 if attempt == 3 => return Err(LIMITED),
            0 | 429 | 500..=599 if attempt < 3 => {
                let hint = reply
                    .as_ref()
                    .ok()
                    .and_then(|r| r.headers().get("retry-after")?.to_str().ok());
                let duration = delay(attempt, hint, SystemTime::now())?;
                drop(reply);
                wait(duration, cancelled)?;
            }
            _ => return Err(UNAVAILABLE),
        }
    }
    Err(UNAVAILABLE)
}

pub struct Song {
    title: String,
    artists: Vec<String>,
    album: Option<String>,
    duration: Option<f64>,
}

type Key = (String, BTreeSet<String>);
fn key<'a>(title: &str, artists: impl Iterator<Item = &'a str>) -> Key {
    (
        normalize(title),
        artists.map(normalize).filter(|s| !s.is_empty()).collect(),
    )
}

fn track_key(track: &Track) -> Key {
    match &track.artist_list {
        Some(names) if !names.is_empty() => {
            key(&track.title, names.iter().map(|a| a.name.as_str()))
        }
        _ => key(&track.title, track.artists.split(", ")),
    }
}

/// One import source and account only. Keep proposals separate from confirmed likes.
#[derive(Clone, Default)]
pub struct MatchCache(std::sync::Arc<Mutex<HashMap<(usize, String, String, Option<u64>), Matched>>>);

impl MatchCache {
    fn lookup(&self, position: usize, title: &str, artist: &str, duration: Option<f64>,
        search: impl FnOnce() -> Result<Option<Matched>, &'static str>,
    ) -> Result<Option<Matched>, &'static str> {
        let key = (position, title.to_owned(), artist.to_owned(), duration.map(f64::to_bits));
        if let Some(row) = self.0.lock().unwrap().get(&key).cloned() {
            return Ok(Some(row));
        }
        let row = search()?;
        if let Some(found) = &row {
            self.0.lock().unwrap().insert(key, found.clone());
        }
        Ok(row)
    }
}

#[derive(Default)]
pub struct SavedRecordings {
    likes: HashMap<Key, Vec<Track>>,
    pub matches: MatchCache,
}

impl SavedRecordings {
    pub fn new(tracks: impl IntoIterator<Item = Track>) -> Self {
        let mut saved = Self::default();
        for track in tracks {
            if !track.id.starts_with("local:") && crate::chart_match::is_playable(&track) {
                saved.likes.entry(track_key(&track)).or_default().push(track);
            }
        }
        saved
    }

    fn find(&self, title: &str, artists: &[String], duration: Option<f64>) -> Option<Track> {
        let expected = key(title, artists.iter().map(String::as_str));
        if expected.0.is_empty() || expected.1.is_empty() { return None; }
        let tracks = self.likes.get(&expected)?;
        let artist = artists.join(", ");
        let mut matches = tracks.iter().filter(|t| {
            duration.is_none_or(|ms| (ms - t.duration_ms).abs() <= 2000.)
                && crate::chart_match::same_recording_label(title, &artist, t)
        });
        let first = matches.next()?;
        if matches.any(|t| (first.duration_ms - t.duration_ms).abs() > 2000.) { return None; }
        Some(first.clone())
    }
}

#[test]
fn saved_recordings_require_matching_credits_version_and_timing() {
    let cat = Track { id: "el:cat".into(), title: "Культурный кот".into(),
        artists: "Нежное Это".into(), duration_ms: 150000., ..Default::default() };
    let saved = SavedRecordings::new([
        Track { id: "local:cat".into(), ..cat.clone() },
        Track { id: "sc:cat".into(), artists: "Mr. Puzzles, Нежное Это".into(), ..cat.clone() },
        cat,
    ]);
    let artist = ["нежное это".into()];
    assert_eq!(saved.find("Культурный кот", &artist, None).unwrap().id, "el:cat");
    assert!(saved.find("Культурный кот (Live)", &artist, None).is_none());
    assert!(saved.find("Культурный кот", &artist, Some(160000.)).is_none());
    assert!(saved.find("Культурный кот", &["Другой".into()], None).is_none());
}

#[derive(Default)]
pub struct RecordingIndex {
    ids: HashSet<String>,
    durations: HashMap<Key, Vec<f64>>,
}

impl RecordingIndex {
    // The existing library can contain distinct IDs for the same recording.
    // Keep every identity and duration when seeding, just like TrackIndex.add.
    pub fn remember(&mut self, track: &Track) {
        if track.id.is_empty() || !self.ids.insert(track.id.clone()) {
            return;
        }
        let key = track_key(track);
        if !key.0.is_empty() && !key.1.is_empty() && track.duration_ms > 0. {
            self.durations
                .entry(key)
                .or_default()
                .push(track.duration_ms);
        }
    }

    pub fn insert(&mut self, track: &Track) -> bool {
        if track.id.is_empty() || self.ids.contains(&track.id) {
            return false;
        }
        let key = track_key(track);
        if !key.0.is_empty() && !key.1.is_empty() && track.duration_ms > 0. {
            let durations = self.durations.entry(key).or_default();
            if durations
                .iter()
                .any(|d| (d - track.duration_ms).abs() <= 2000.)
            {
                return false;
            }
            durations.push(track.duration_ms);
        }
        self.ids.insert(track.id.clone());
        true
    }
}

impl Song {
    pub fn exportify(title: &str, artists: Vec<String>, album: Option<&str>, duration: Option<f64>) -> Self {
        Self { title: title.into(), artists, album: album.filter(|s| !s.is_empty()).map(str::to_owned),
            duration: duration.filter(|ms| ms.is_finite() && *ms > 0.) }
    }
    pub fn preview(&self) -> (String, String) {
        (self.title.clone(), self.artists.join(", "))
    }

    pub fn identity(&self) -> (&str, &[String]) {
        (&self.title, &self.artists)
    }

    pub(super) fn parse(entry: &Value) -> Option<(String, Self)> {
        let id = numeric(&entry["id"])?;
        let mut title = entry["title"].as_str()?.trim().to_owned();
        let artists: Vec<_> = entry["artists"]
            .as_array()?
            .iter()
            .filter_map(|a| a["name"].as_str())
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
            .collect();
        if title.is_empty() || artists.is_empty() || entry["available"] == false {
            return None;
        }
        if let Some(version) = entry["version"]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let suffix = format!("({version})");
            if !title.to_lowercase().ends_with(&suffix.to_lowercase()) {
                title.push(' ');
                title.push_str(&suffix);
            }
        }
        let album = entry["albums"][0]["title"]
            .as_str()
            .map(str::trim)
            .map(str::to_owned);
        let duration = entry["durationMs"].as_f64().filter(|d| *d > 0.);
        Some((
            id,
            Self {
                title,
                artists,
                album,
                duration,
            },
        ))
    }

    fn approve(&self, candidates: impl Iterator<Item = Track>) -> Option<Track> {
        let expected = key(&self.title, self.artists.iter().map(String::as_str));
        let mut candidates: Vec<_> = candidates
            .filter(|t| {
                self.duration
                    .is_none_or(|d| (t.duration_ms - d).abs() <= 2000.)
                    && track_key(t).1 == expected.1
            })
            .collect();
        candidates.sort_by_key(|t| {
            !self
                .album
                .as_ref()
                .zip(t.album.as_ref())
                .is_some_and(|(a, b)| normalize(a) == normalize(&b.title))
        });
        select(&self.title, &self.artists.join(", "), candidates)
    }

    fn lookup(
        &self,
        catalog: &Catalog,
        cancelled: &impl Fn() -> bool,
        mut inspect: impl FnMut(&Track),
    ) -> Result<Option<Track>, &'static str> {
        let query = format!("{} {}", self.artists[0], self.title);
        let mut failed = false;
        for (text, kind) in [(&query, "track"), (&query, "all"), (&self.title, "track")] {
            for attempt in 0..=4 {
                if cancelled() {
                    return Err("");
                }
                match catalog.recording_candidates(text, kind, &self.title, &self.artists[0]) {
                    Ok(tracks) => {
                        if let Some(track) = self.approve(tracks.into_iter().inspect(&mut inspect)) {
                            return Ok(Some(track));
                        }
                        break;
                    }
                    Err(e) if e.contains("429") => {
                        if attempt == 4 {
                            return Err(LIMITED);
                        }
                        wait(delay(attempt, None, SystemTime::now())?, cancelled)?;
                    }
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
        }
        if failed {
            Err(CATALOG_ERROR)
        } else {
            Ok(None)
        }
    }
}

#[derive(Clone)]
pub struct Proposal {
    pub position: usize,
    pub original: String,
    pub score: u32,
}

#[derive(Clone)]
pub struct Matched {
    pub track: Track,
    pub proposal: Option<Proposal>,
}

fn choose(
    position: usize,
    title: &str,
    artist: &str,
    search: impl FnOnce(&mut dyn FnMut(&Track)) -> Result<Option<Track>, &'static str>,
) -> Result<Option<Matched>, &'static str> {
    let mut best = None;
    let mut score = 0;
    let approved = search(&mut |track| {
        if let Some(value) = crate::chart_match::review_score(title, artist, track)
            && value > score
        {
            score = value;
            best = Some(track.clone());
        }
    })?;
    if let Some(track) = approved {
        return Ok(Some(Matched {
            track,
            proposal: None,
        }));
    }
    Ok(best.map(|track| Matched {
        track,
        proposal: Some(Proposal {
            position,
            original: if artist.is_empty() { title.to_owned() } else { format!("{title} — {artist}") },
            score,
        }),
    }))
}

pub fn match_songs(
    catalog: &Catalog,
    songs: &[Song],
    progress: impl Fn(usize, usize) -> bool + Sync,
) -> Result<Vec<Matched>, &'static str> {
    match_songs_with_preview(catalog, songs, progress, |_, _| {})
}

fn grouped_recordings(catalog: &Catalog, songs: &[Song], progress: &impl Fn(usize, usize) -> bool)
    -> Result<HashMap<usize, Track>, &'static str> {
    let mut groups = HashMap::<(&str, &str), Vec<usize>>::new();
    for (i, song) in songs.iter().enumerate() {
        if let (Some(album), Some(artist), Some(_)) = (song.album.as_deref(), song.artists.first(), song.duration)
            && !album.trim().is_empty() {
            groups.entry((album, artist)).or_default().push(i);
        }
    }
    let mut groups: Vec<_> = groups.into_iter().filter(|(_, positions)| positions.len() >= 3).collect();
    groups.sort_by_key(|(_, positions)| (std::cmp::Reverse(positions.len()), positions[0]));
    let mut matched = HashMap::new();
    for ((title, artist), positions) in groups.into_iter().take(3) {
        let cancelled = || !progress(0, songs.len());
        if cancelled() { return Err(""); }
        let mut album = super::playlist::ImportAlbum::new(title.into(), artist.into(),
            positions.iter().map(|&i| songs[i].preview()).collect(),
            positions.iter().map(|&i| songs[i].duration.unwrap_or_default()).collect());
        album.resolve(catalog, cancelled);
        for (i, track) in positions.into_iter().zip(album.recordings) {
            if let Some(track) = track { matched.insert(i, track); }
        }
    }
    Ok(matched)
}

pub fn match_songs_with_preview(
    catalog: &Catalog, songs: &[Song],
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    match_saved_songs(catalog, songs, &SavedRecordings::default(), progress, preview)
}

pub fn match_saved_songs(
    catalog: &Catalog, songs: &[Song], saved: &SavedRecordings,
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    let matched = grouped_recordings(catalog, songs, &progress)?;
    ordered(
        songs.len(),
        |i, cancel| {
            let song = &songs[i];
            if let Some(track) = matched.get(&i).and_then(|t| song.approve(std::iter::once(t.clone())))
                .or_else(|| saved.find(&song.title, &song.artists, song.duration)) {
                if i < 3 { preview(i, &track); }
                return Ok(Some(Matched { track, proposal: None }));
            }
            let artist = song.artists.join(", ");
            saved.matches.lookup(i, &song.title, &artist, song.duration, || choose(
                i,
                &song.title,
                &artist,
                |inspect| songs[i].lookup(catalog, &cancel, inspect),
            )).inspect(|row| {
                if i < 3 && let Some(row) = row { preview(i, &row.track); }
            })
        },
        progress,
    )
}

pub fn match_exportify(
    catalog: &Catalog, songs: &[Song],
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    match_saved_exportify(catalog, songs, &SavedRecordings::default(), progress, preview)
}

pub fn match_saved_exportify(
    catalog: &Catalog, songs: &[Song], saved: &SavedRecordings,
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    let mut album = super::playlist::ImportAlbum::new(String::new(), String::new(),
        songs.iter().map(Song::preview).collect(), songs.iter().map(|s| s.duration.unwrap_or_default()).collect());
    for (i, track) in grouped_recordings(catalog, songs, &progress)? {
        album.recordings[i] = Some(track);
    }
    match_saved_album(catalog, &album, saved, progress, preview)
}

pub fn match_playlist(
    catalog: &Catalog,
    songs: &[(String, String)],
    progress: impl Fn(usize, usize) -> bool + Sync,
) -> Result<Vec<Matched>, &'static str> {
    match_playlist_with_preview(catalog, songs, progress, |_, _| {})
}

pub fn match_playlist_with_preview(
    catalog: &Catalog, songs: &[(String, String)],
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    match_saved_playlist(catalog, songs, &SavedRecordings::default(), progress, preview)
}

pub fn match_album(
    catalog: &Catalog, album: &super::playlist::ImportAlbum,
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    match_saved_album(catalog, album, &SavedRecordings::default(), progress, preview)
}

pub fn match_saved_album(
    catalog: &Catalog, album: &super::playlist::ImportAlbum, saved: &SavedRecordings,
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    match_with_recordings(catalog, &album.songs, Some(album), saved, progress, preview)
}

pub fn match_saved_playlist(
    catalog: &Catalog, songs: &[(String, String)], saved: &SavedRecordings,
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    match_with_recordings(catalog, songs, None, saved, progress, preview)
}

fn match_with_recordings(
    catalog: &Catalog, songs: &[(String, String)], album: Option<&super::playlist::ImportAlbum>,
    saved: &SavedRecordings,
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    // Only collapse identical catalog requests. Keep the first source position.
    let mut keys = std::collections::HashSet::new();
    let unique: Vec<_> = songs
        .iter()
        .enumerate()
        .filter(|(_, pair)| album.is_some() || keys.insert(*pair))
        .collect();
    drop(keys);
    ordered(
        unique.len(),
        |i, cancelled| {
            let (position, (title, artist)) = unique[i];
            if let Some(track) = album.and_then(|a| a.recordings[position].as_ref()) {
                if position < 3 { preview(position, track); }
                return Ok(Some(Matched { track: track.clone(), proposal: None }));
            }
            let duration = album.map(|a| a.durations[position]).filter(|ms| *ms > 0.);
            if !artist.is_empty() && !saved.likes.is_empty() && let Some(track) = saved.find(title,
                &artist.split(", ").map(str::to_owned).collect::<Vec<_>>(), duration) {
                if position < 3 { preview(position, &track); }
                return Ok(Some(Matched { track, proposal: None }));
            }
            saved.matches.lookup(position, title, artist, duration, || choose(position, title, artist, |inspect| {
                for attempt in 0..=4 {
                    if cancelled() {
                        return Err("");
                    }
                    let result = if artist.is_empty() {
                        let query = crate::chart_match::import_query(title, artist);
                        if query.is_empty() { return Ok(None); }
                        catalog.recording_candidates(&query, "track", title, artist).map(|tracks| {
                            tracks.iter().for_each(&mut *inspect);
                            None
                        })
                    } else {
                        catalog.search_recording(title, artist, Instant::now() + Duration::from_secs(18), &mut *inspect)
                    };
                    match result {
                        Ok(track) => return Ok(track.filter(|t| album.is_none_or(|a| {
                            let ms = a.durations[position];
                            ms <= 0. || (t.duration_ms - ms).abs() <= 4000.
                        }))),
                        Err(e) if e.contains("429") => {
                            if attempt == 4 {
                                return Err(LIMITED);
                            }
                            wait(Duration::from_millis(1500 << attempt), &cancelled)?;
                        }
                        Err(_) => return Err(CATALOG_ERROR),
                    }
                }
                Err(LIMITED)
            })).inspect(|row| {
                if position < 3 && let Some(row) = row { preview(position, &row.track); }
            })
        },
        progress,
    )
}

#[cfg(test)]
fn run(
    count: usize,
    lookup: impl Fn(usize, &dyn Fn() -> bool) -> Result<Option<Track>, &'static str> + Sync,
    progress: impl Fn(usize, usize) -> bool + Sync,
) -> Result<Vec<Track>, &'static str> {
    let mut recordings = RecordingIndex::default();
    Ok(ordered(count, lookup, progress)?
        .into_iter()
        .filter(|t| recordings.insert(t))
        .collect())
}

fn ordered<T: Send>(
    count: usize,
    lookup: impl Fn(usize, &dyn Fn() -> bool) -> Result<Option<T>, &'static str> + Sync,
    progress: impl Fn(usize, usize) -> bool + Sync,
) -> Result<Vec<T>, &'static str> {
    let queue = Mutex::new(0..count);
    let results = Mutex::new((0, Vec::from_iter((0..count).map(|_| None)), None, 0));
    let worker = || loop {
        let cancelled = || {
            let state = results.lock().unwrap();
            state.2.is_some() || !progress(state.0, count)
        };
        if cancelled() {
            break;
        }
        let Some(i) = queue.lock().unwrap().next() else {
            break;
        };
        let result = match lookup(i, &cancelled) {
            Err(CATALOG_ERROR) => wait(Duration::from_millis(350), &cancelled)
                .and_then(|_| lookup(i, &cancelled)),
            other => other,
        };
        let mut state = results.lock().unwrap();
        match result {
            Ok(track) => state.1[i] = track,
            Err(CATALOG_ERROR) => {
                state.3 += 1;
                // Stop a complete outage after one batch; keep isolated misses for review.
                if state.3 >= 4 && state.3 == state.0 + 1 {
                    state.2.get_or_insert(CATALOG_ERROR);
                }
            }
            Err(error) => {
                state.2.get_or_insert(error);
            }
        }
        state.0 += 1;
    };
    std::thread::scope(|s| {
        for _ in 1..count.min(4) {
            s.spawn(worker);
        }
        worker();
    });
    let (done, tracks, fatal, failures) = results.into_inner().unwrap();
    if let Some(error) = fatal {
        return Err(error);
    }
    if done != count || !progress(done, count) {
        return Err("");
    }
    if failures > 0 && tracks.iter().all(Option::is_none) {
        return Err(CATALOG_ERROR);
    }
    Ok(tracks.into_iter().flatten().collect())
}

#[test]
fn retry_keeps_proposals_but_rechecks_changed_and_missing_songs() {
    let cache = MatchCache::default();
    let found = Matched { track: Track::default(), proposal: Some(Proposal {
        position: 0, original: "Song".into(), score: 75,
    }) };
    cache.lookup(0, "Song", "Artist", None, || Ok(Some(found))).unwrap();
    let row = cache.clone().lookup(0, "Song", "Artist", None, || panic!("duplicate search")).unwrap().unwrap();
    assert_eq!(row.proposal.unwrap().score, 75);
    assert!(cache.lookup(0, "Song", "Artist", Some(100.), || Ok(None)).unwrap().is_none());
    assert!(cache.lookup(0, "Song", "Artist", Some(100.), || Err(CATALOG_ERROR)).is_err());
}

#[test]
fn import_retries_catalog_failures_and_preserves_other_matches() {
    let first = std::sync::atomic::AtomicBool::new(true);
    let rows = ordered(4, |i, _| match i {
        1 if first.swap(false, std::sync::atomic::Ordering::Relaxed) => Err(CATALOG_ERROR),
        2 => Err(CATALOG_ERROR),
        _ => Ok(Some(i)),
    }, |_, _| true).unwrap();
    assert_eq!(rows, [0, 1, 3]);
    assert_eq!(ordered::<usize>(1, |_, _| Err(CATALOG_ERROR), |_, _| true), Err(CATALOG_ERROR));
}

#[test]
fn spotify_soundtrack_with_different_credits_is_offered_for_review() {
    let title = "Flower In A Hurricane (feat. Tame Impala, SZA)";
    let artist = "Justice, Tame Impala, SZA, Grand Theft Auto VI";
    assert_eq!(crate::chart_match::import_query(title, artist), "Justice flower in a hurricane");
    let song = "Flower In A Hurricane [From Grand Theft Auto VI]";
    let row = choose(0, title, artist, |inspect| {
        let tracks = [
            ("Other", song), ("Justice", "Flower In A Hurricane (Live)"),
            ("Justice", "Flower In A Hurricane [From Grand Theft Auto VI Remix]"),
            ("Justice, Tame Impala, SZA", song),
        ].map(|(artists, name)| Track { id: "1".into(), title: name.into(), artists: artists.into(),
            duration_ms: 224000., ..Default::default() });
        Ok(select(title, artist, tracks.into_iter().inspect(inspect)))
    }).unwrap().unwrap();
    assert_eq!(row.track.artists, "Justice, Tame Impala, SZA");
    assert_eq!(row.proposal.unwrap().position, 0);
}

#[test]
fn missing_artist_requires_review_and_preserves_version() {
    let title = "Flower In A Hurricane (feat. Tame Impala, SZA)";
    assert_eq!(crate::chart_match::base_title(title), "flower in a hurricane");
    let row = choose(0, title, "", |inspect| {
        for name in ["Flower In A Hurricane (Live)", "Flower In A Hurricane Again", "Flower In A Hurricane"] {
            inspect(&Track { id: "1".into(), title: name.into(), artists: "Justice".into(),
                duration_ms: 224000., ..Default::default() });
        }
        Ok(None)
    }).unwrap().unwrap();
    assert_eq!(row.track.title, "Flower In A Hurricane");
    assert_eq!(row.proposal.unwrap().original, title);
}

#[test]
fn recording_identity_requires_positive_duration_and_metadata() {
    let mut index = RecordingIndex::default();
    type Row = (String, String, Vec<String>, f64, bool);
    let rows: Vec<Row> =
        serde_json::from_str(include_str!("../../tests/fixtures/yandex-recordings.json")).unwrap();
    for (id, title, names, duration_ms, expected) in rows {
        let track = Track {
            id,
            title,
            artists: names.join(", "),
            duration_ms,
            ..Default::default()
        };
        assert_eq!(index.insert(&track), expected, "source {}", track.id);
    }
}

#[test]
fn matching_preserves_source_order_at_library_sizes() {
    for size in [0, 1, 100, 1000, 5000] {
        let started = Instant::now();
        let tracks = run(
            size,
            |i, _| {
                Ok(Some(Track {
                    id: i.to_string(),
                    title: format!("Трек {i}"),
                    artists: "Б, А".into(),
                    duration_ms: 10000.,
                    ..Default::default()
                }))
            },
            |done, total| done <= total && total == size,
        )
        .unwrap();
        assert_eq!(tracks.len(), size);
        assert!(
            tracks
                .iter()
                .enumerate()
                .all(|(i, track)| track.id == i.to_string())
        );
        eprintln!("synthetic {size}: {:?}", started.elapsed());
    }
}

#[test]
fn matching_cancellation_and_throttling_do_not_publish_partial_results() {
    assert_eq!(
        run(100, |_, _| Ok(None), |done, _| done < 10).err(),
        Some("")
    );
    assert_eq!(
        run(100, |_, _| Err(LIMITED), |_, _| true).err(),
        Some(LIMITED)
    );
    let now = UNIX_EPOCH + Duration::from_secs(1);
    assert_eq!(delay(0, Some("5"), now), Ok(Duration::from_secs(5)));
    assert_eq!(delay(2, Some("1"), now), Ok(Duration::from_secs(6)));
    assert_eq!(
        delay(0, Some("Thu, 01 Jan 1970 00:01:01 GMT"), now),
        Ok(Duration::from_secs(60))
    );
    assert_eq!(delay(0, Some("61"), now), Err(LIMITED));
}
