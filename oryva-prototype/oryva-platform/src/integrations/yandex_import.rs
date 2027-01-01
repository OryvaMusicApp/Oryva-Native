use super::*;
use crate::{
    catalog::Catalog,
    chart_match::{self, normalize},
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
    let reply = send_import(builder.timeout(Duration::from_secs(20)), cancelled, UNAVAILABLE)?;
    match reply.status().as_u16() {
        200..=299 => serde_json::from_reader(reply.take(16 * 1024 * 1024)).map_err(|_| UNAVAILABLE),
        401 => Err("Session expired. Sign in again."),
        403 => Err("Access denied"),
        _ => Err(UNAVAILABLE),
    }
}

pub(crate) fn send_import(
    builder: reqwest::blocking::RequestBuilder,
    cancelled: &impl Fn() -> bool,
    error: &'static str,
) -> Result<reqwest::blocking::Response, &'static str> {
    for attempt in 0..=3 {
        if cancelled() {
            return Err("");
        }
        let reply = builder
            .try_clone()
            .ok_or(error)?
            .send();
        let code = reply.as_ref().map_or(0, |r| r.status().as_u16());
        match code {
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
            _ => return reply.map_err(|_| error),
        }
    }
    Err(error)
}

pub type Song = ImportTrack;

#[derive(Clone, Default)]
pub struct ImportTrack {
    pub source: &'static str,
    pub source_id: Option<String>,
    pub source_url: Option<String>,
    pub position: Option<usize>,
    pub title: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub duration_ms: Option<f64>,
    pub isrc: Option<String>,
    pub release_date: Option<String>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub cover_url: Option<String>,
    pub explicit: Option<bool>,
    pub version: Option<String>,
    pub availability: Option<bool>,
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

type MatchKey = (String, Vec<String>, Option<u64>, Option<String>, Option<String>, Option<String>, Option<u32>, Option<u32>, Option<bool>, Option<String>);

/// One import source and account only. Keep proposals separate from confirmed likes.
#[derive(Clone, Default)]
pub struct MatchCache {
    hits: std::sync::Arc<Mutex<HashMap<MatchKey, Matched>>>,
    misses: std::sync::Arc<Mutex<HashMap<MatchKey, Instant>>>,
}

impl MatchCache {
    pub fn retry_missing(&self) {
        self.misses.lock().unwrap().clear();
    }

    fn lookup(&self, key: MatchKey,
        search: impl FnOnce() -> Result<Option<Matched>, &'static str>,
    ) -> Result<Option<Matched>, &'static str> {
        if let Some(row) = self.hits.lock().unwrap().get(&key).cloned() {
            return Ok(Some(row));
        }
        if self.misses.lock().unwrap().get(&key).is_some_and(|at| at.elapsed() < Duration::from_secs(30)) {
            return Ok(None);
        }
        let row = search()?;
        if let Some(found) = &row {
            self.hits.lock().unwrap().insert(key, found.clone());
        } else {
            let mut misses = self.misses.lock().unwrap();
            if misses.len() >= 4096 { misses.clear(); }
            misses.insert(key, Instant::now());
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
        if matches.any(|t| t.id != first.id) { return None; }
        Some(first.clone())
    }
}

#[test]
fn import_benchmark_candidates() {
    let song = Song::exportify("Track", vec!["Artist".into()], Some("Album"), Some(42000.));
    let row = |id: &str, artist: &str, title: &str, delta: f64| Track {
        id: id.into(), artists: artist.into(), title: title.into(), duration_ms: 42000.+delta,
        ..Default::default()
    };
    let good = row("good","Artist","Track",0.);
    let mut hits = 0;
    let mut wrong = 0;
    for candidates in [
        vec![good.clone()],
        vec![row("bad","Other","Track",0.),good.clone()],
        vec![row("bad","Artist","Track",2000.),good.clone()],
        vec![row("bad","Artist","Track",30000.)],
        vec![row("bad","Artist","Track (Live)",0.)],
        vec![row("bad","Artist","Track (Remix)",0.)],
        vec![row("good","Artist","Track",1000.)],
        vec![row("good","Artist","Track",2000.)],
        vec![row("bad","Artist","Track",0.),good.clone()],
    ] {
        if let Some(t) = song.approve(candidates.into_iter()) {
            if t.id == "good" { hits += 1; } else { wrong += 1; }
        }
    }
    eprintln!("candidates: {hits} hits, {wrong} wrong");
    assert_eq!((hits, wrong), (5, 0));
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
    fn recording_code(code: &str) -> Option<String> {
        let code = code.replace(['-', ' '], "").to_ascii_uppercase();
        (code.len() == 12 && code.bytes().enumerate().all(|(i,b)| match i {
            0..=1 => b.is_ascii_alphabetic(),
            2..=4 => b.is_ascii_alphanumeric(),
            _ => b.is_ascii_digit(),
        })).then_some(code)
    }

    fn match_key(&self) -> MatchKey {
        (self.title.clone(), self.artists.clone(), self.duration_ms.map(f64::to_bits),
         self.album.clone(), self.isrc.clone(), self.release_date.clone(), self.track_number, self.disc_number,
         self.explicit, self.version.clone())
    }

    pub fn exportify(title: &str, artists: Vec<String>, album: Option<&str>, duration: Option<f64>) -> Self {
        Self { title: title.into(), artists, album: album.filter(|s| !s.is_empty()).map(str::to_owned),
            duration_ms: duration.filter(|ms| ms.is_finite() && *ms > 0.),
            source: "exportify", ..Default::default() }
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
            id.clone(),
            Self {
                source: "yandex",
                source_id: Some(id),
                availability: entry["available"].as_bool(),
                version: entry["version"].as_str().map(str::to_owned),
                isrc: entry["isrc"].as_str().map(str::to_owned),
                release_date: entry["albums"][0]["releaseDate"].as_str().map(str::to_owned),
                cover_url: super::playlist::image(&entry["coverUri"]),
                title,
                artists,
                album,
                duration_ms: duration,
                ..Default::default()
            },
        ))
    }

    fn rank(&self, t: &Track, isrc: Option<&str>, number: Option<u32>) -> Option<i32> {
        if self.availability == Some(false) || self.explicit.zip(t.explicit).is_some_and(|(a,b)| a != b)
            || !chart_match::import_version_matches(&self.title, &t.title) {
            return None;
        }
        let artist = self.artists.join(", ");
        let title = [" — ", " – ", " - "].into_iter().find_map(|separator| {
            let (prefix, rest) = self.title.split_once(separator)?;
            chart_match::artist_name_matches(prefix, &artist).then_some(rest)
        }).unwrap_or(&self.title);
        let mut score = chart_match::import_score(title, &artist, t, self.duration_ms)? as i32;
        if let Some((a,b)) = self.isrc.as_deref().and_then(Self::recording_code).zip(isrc.and_then(Self::recording_code)) {
            if a != b { return None; }
            score += 40;
        }
        if let Some(ms) = self.duration_ms {
            let delta = (ms - t.duration_ms).abs();
            if delta > 2000. { return None; }
            score += if delta <= 500. { 6 } else if delta <= 1000. { 3 } else { 0 };
        }
        if let Some((a,b)) = self.album.as_ref().zip(t.album.as_ref()) {
            if normalize(a) == normalize(&b.title) { score += 10; }
        }
        if let Some((a,b)) = self.release_date.as_deref().zip(t.release_date.as_deref())
            && a.get(..4).is_some() && a.get(..4) == b.get(..4) { score += 2; }
        if self.track_number.is_some() && self.track_number == number { score += 4; }
        if let Some(lead) = self.artists.first()
            && chart_match::artist_name_matches(lead, t.artists.split(", ").next().unwrap_or_default()) {
            score += 4;
        }
        Some(score)
    }

    fn approve(&self, candidates: impl Iterator<Item = Track>) -> Option<Track> {
        self.best(candidates.map(|t| (t,None)))
    }

    fn best(&self, candidates: impl Iterator<Item = (Track, Option<String>)>) -> Option<Track> {
        let mut best = None;
        let mut runner = 0;
        let mut seen = std::collections::HashSet::new();
        for (t, isrc) in candidates {
            if !seen.insert(t.id.clone()) { continue; }
            let Some(score) = self.rank(&t, isrc.as_deref(), None) else { continue };
            if best.as_ref().is_none_or(|(s,_)| score > *s) {
                if let Some((old,_)) = best.replace((score,t)) { runner = old; }
            } else {
                runner = runner.max(score);
            }
        }
        let (score, t) = best?;
        (score >= 110 && score - runner >= 4).then_some(t)
    }

    fn lookup(
        &self,
        catalog: &Catalog,
        soundcloud: &Mutex<()>,
        cancelled: &impl Fn() -> bool,
        mut inspect: impl FnMut(&Track),
    ) -> Result<Option<Track>, &'static str> {
        let lead = self.artists.first().map_or("", String::as_str);
        let query = format!("{lead} {}", self.title);
        let reversed = format!("{} {lead}", self.title);
        let short = chart_match::import_query(&self.title, lead);
        let mut attempted = std::collections::HashSet::new();
        let mut pool = Vec::new();
        let mut successful = false;
        let isrc = self.isrc.as_deref().and_then(Self::recording_code).unwrap_or_default();
        for (text, kind) in [(&isrc, "soundcloud"), (&query, "track"), (&reversed, "track"), (&short, "track"),
            (&query, "all"), (&self.title, "track"), (&query, "audius"), (&query, "soundcloud"), (&query, "youtube")] {
            if text.trim().is_empty() || !attempted.insert((normalize(text), kind)) { continue; }
            for attempt in 0..=4 {
                if cancelled() {
                    return Err("");
                }
                let result = if kind == "soundcloud" {
                    let _permit = soundcloud.lock().map_err(|_| CATALOG_ERROR)?;
                    if cancelled() { return Err(""); }
                    catalog.soundcloud.import_search(text)
                } else {
                    catalog.import_candidates(text, kind, &self.title, lead)
                        .map(|tracks| tracks.into_iter().map(|t| (t,None)).collect())
                };
                match result {
                    Ok(tracks) => {
                        successful = true;
                        for (t,code) in tracks.into_iter().take(40) {
                            let candidate_code = code.as_deref().and_then(Self::recording_code);
                            if !isrc.is_empty() && (text == &isrc || candidate_code.is_some())
                                && candidate_code.as_ref() != Some(&isrc) { continue; }
                            inspect(&t);
                            if kind != "youtube" { pool.push((t,code)); }
                        }
                        if lead.is_empty() && text != &isrc { return Ok(None); }
                        if let Some(track) = self.best(pool.iter().cloned()) {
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
                        break;
                    }
                }
            }
        }
        if !successful {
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
    pub position: usize,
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
        if chart_match::import_version_matches(title, &track.title)
            && let Some(value) = crate::chart_match::review_score(title, artist, track)
            && value > score
        {
            score = value;
            best = Some(track.clone());
        }
    })?;
    if let Some(track) = approved {
        return Ok(Some(Matched {
            position,
            track,
            proposal: None,
        }));
    }
    Ok(best.map(|track| Matched {
        position,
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

fn grouped_recordings(catalog: &Catalog, songs: &[Song], pending: &[usize], progress: &impl Fn(usize, usize) -> bool)
    -> Result<HashMap<usize, Track>, &'static str> {
    let mut groups = HashMap::<(&str, &str), Vec<usize>>::new();
    for &i in pending {
        let song = &songs[i];
        if let (Some(album), Some(artist), Some(_)) = (song.album.as_deref(), song.album_artist.as_ref().or(song.artists.first()), song.duration_ms)
            && !album.trim().is_empty() {
            groups.entry((album, artist)).or_default().push(i);
        }
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(_, positions)| (std::cmp::Reverse(positions.len()), positions[0]));
    let mut matched = HashMap::new();
    let mut releases = HashMap::new();
    for ((title, artist), positions) in groups.into_iter().take(songs.len().div_ceil(20).clamp(3, 32)) {
        let cancelled = || !progress(0, songs.len());
        if cancelled() { return Err(""); }
        let mut album = super::playlist::ImportAlbum::new(title.into(), artist.into(),
            positions.iter().map(|&i| songs[i].preview()).collect(),
            positions.iter().map(|&i| songs[i].duration_ms.unwrap_or_default()).collect());
        album.numbers = positions.iter().map(|&i| songs[i].track_number.filter(|_| songs[i].disc_number.unwrap_or(1) == 1)).collect();
        album.resolve_cached(catalog, cancelled, &mut releases);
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
    match_rows(catalog, songs, None, saved, progress, preview)
}

fn match_rows(
    catalog: &Catalog, songs: &[Song], album: Option<&super::playlist::ImportAlbum>, saved: &SavedRecordings,
    progress: impl Fn(usize, usize) -> bool + Sync,
    preview: impl Fn(usize, &Track) + Sync,
) -> Result<Vec<Matched>, &'static str> {
    let mut jobs = HashMap::new();
    let mut unique = Vec::new();
    let mut positions = Vec::new();
    let mut ready = HashMap::new();
    let mut pending = Vec::new();
    for (i, song) in songs.iter().enumerate() {
        if i % 100 == 0 && !progress(0, songs.len()) { return Err(""); }
        if song.availability == Some(false) { continue; }
        let key = song.match_key();
        let job = *jobs.entry(key).or_insert_with(|| {
            let job = unique.len();
            unique.push(i);
        if let Some(track) = saved.find(&song.title, &song.artists, song.duration_ms)
            .filter(|t| song.rank(t, None, None).is_some())
                .or_else(|| album.and_then(|a| a.recordings[i].clone()).filter(|t| chart_match::import_version_matches(&song.title, &t.title))) {
                let row = Matched { position: i, track, proposal: None };
                saved.matches.hits.lock().unwrap().insert(song.match_key(), row.clone());
                ready.insert(i, row);
            } else if let Some(row) = saved.matches.hits.lock().unwrap().get(&song.match_key()).cloned() {
                ready.insert(i, row);
            } else {
                pending.push(i);
            }
            job
        });
        positions.push((i,job));
    }
    drop(jobs);
    let matched = if album.is_none() { grouped_recordings(catalog, songs, &pending, &progress)? } else { HashMap::new() };
    let soundcloud = Mutex::new(());
    let results = ordered(
        unique.len(),
        |job, cancel| {
            let i = unique[job];
            let song = &songs[i];
            if let Some(row) = ready.get(&i) {
                if i < 3 { preview(i, &row.track); }
                return Ok(Some((job, row.clone())));
            }
            let artist = song.artists.join(", ");
            let row = saved.matches.lookup(song.match_key(), || {
                if let Some(track) = matched.get(&i).and_then(|t| song.approve(std::iter::once(t.clone()))) {
                    return Ok(Some(Matched { position: i, track, proposal: None }));
                }
                choose(song.position.unwrap_or(i), &song.title, &artist, |inspect| song.lookup(catalog, &soundcloud, &cancel, inspect))
            })?;
            if i < 3 && let Some(row) = &row { preview(i, &row.track); }
            Ok(row.map(|row| (job,row)))
        },
        |done, count| progress(done.saturating_mul(songs.len()) / count.max(1), songs.len()),
    )?;
    let results: HashMap<_,_> = results.into_iter().collect();
    Ok(positions.into_iter().filter_map(|(i, job)| {
        let mut row = results.get(&job)?.clone();
        row.position = songs[i].position.unwrap_or(i);
        if let Some(p) = &mut row.proposal { p.position = row.position; }
        if i < 3 && i != unique[job] { preview(i, &row.track); }
        Some(row)
    }).collect())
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
    match_saved_songs(catalog, songs, saved, progress, preview)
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
    let rows = playlist_rows(songs, album);
    match_rows(catalog, &rows, album, saved, progress, preview)
}

pub fn playlist_rows(songs: &[(String, String)], album: Option<&super::playlist::ImportAlbum>) -> Vec<Song> {
    songs.iter().enumerate().map(|(i,(title, artist))| Song {
        title: title.clone(), position: Some(i),
        artists: artist.split(", ").filter(|s| !s.is_empty()).map(str::to_owned).collect(),
        album: album.map(|a| a.title.clone()), duration_ms: album.and_then(|a| a.durations.get(i).copied()).filter(|ms| *ms > 0.),
        ..Default::default()
    }).collect()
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
fn import_matches_guests_in_the_title_only_with_timing_and_all_credits() {
    let song = Song::exportify("Dancin - Krono Remix", vec!["Aaron Smith".into(), "Krono".into(), "Luvli".into()], None, Some(199000.));
    let mut t = Track { id: "x".into(), title: "Dancin (Krono Remix) (feat. Luvli)".into(),
        artists: "Aaron Smith, Krono".into(), duration_ms: 199000., ..Default::default() };
    assert!(song.approve([t.clone()].into_iter()).is_some());
    t.duration_ms += 3000.;
    assert!(song.rank(&t, None, None).is_none());
    t.duration_ms = 199000.;
    t.title = "Dancin (Krono Remix) (feat. Another)".into();
    assert!(song.rank(&t, None, None).is_none());
}

#[test]
fn import_ranking_rejects_conflicting_recordings() {
    let mut song = Song::exportify("Ёлка",vec!["Группа".into()],None,Some(39000.));
    song.isrc = Some("US-ABC-24-12345".into());
    let mut t = Track { id: "x".into(), title: "елка (Official Audio)".into(),
        artists: "ГРУППА".into(), duration_ms: 39000., ..Default::default() };
    assert!(song.rank(&t, Some("usabc2412345"), None) > song.rank(&t, None, None));
    assert!(song.rank(&t, Some("USABC2412346"), None).is_none());
    for delta in [1,2,5,10,30] {
        t.duration_ms = 39000. + f64::from(delta) * 1000.;
        assert_eq!(song.approve([t.clone()].into_iter()).is_some(), delta <= 2);
    }
    song.duration_ms = None;
    assert!(song.approve([t.clone()].into_iter()).is_some());
    t.music_video_type = Some("MUSIC_VIDEO_TYPE_OMV".into());
    assert!(song.rank(&t, None, None).is_none());
    t.music_video_type = None;
    for version in ["Live","Demo","VIP","Acoustic","Cover","Karaoke","Remastered","Slowed",
        "Reverb","Nightcore","Extended","Radio Edit","Sped Up","Bootleg","Instrumental","Mashup","кавер","концертная"] {
        t.title = format!("Ёлка ({version})");
        assert!(song.rank(&t,None,None).is_none(), "{version}");
    }
    song.title = "Ёлка (DJ A Remix)".into();
    t.title = "Ёлка (DJ B Remix)".into();
    assert!(song.rank(&t,None,None).is_none());
    t.title = song.title.clone();
    song.artists.clear();
    assert!(song.rank(&t,None,None).is_none());
}

#[test]
fn retry_keeps_proposals_but_rechecks_changed_and_missing_songs() {
    let cache = MatchCache::default();
    let found = Matched { position: 0, track: Track::default(), proposal: Some(Proposal {
        position: 0, original: "Song".into(), score: 75,
    }) };
    let key = |ms| Song::exportify("Song",vec!["Artist".into()],None,ms).match_key();
    cache.lookup(key(None), || Ok(Some(found))).unwrap();
    let row = cache.clone().lookup(key(None), || panic!("duplicate search")).unwrap().unwrap();
    assert_eq!(row.proposal.unwrap().score, 75);
    assert!(cache.lookup(key(Some(100.)), || Ok(None)).unwrap().is_none());
    assert!(cache.lookup(key(Some(100.)), || panic!("duplicate miss")).unwrap().is_none());
    cache.retry_missing();
    assert!(cache.lookup(key(Some(100.)), || Err(CATALOG_ERROR)).is_err());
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
        Ok(chart_match::select(title, artist, tracks.into_iter().inspect(inspect)))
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
