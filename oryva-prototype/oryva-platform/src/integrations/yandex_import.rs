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

impl Song {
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
    ) -> Result<Option<Track>, &'static str> {
        let query = format!("{} {}", self.artists[0], self.title);
        let mut failed = false;
        for (text, kind) in [(&query, "track"), (&query, "all"), (&self.title, "track")] {
            for attempt in 0..=4 {
                if cancelled() {
                    return Err("");
                }
                match catalog.search_catalog(text, kind) {
                    Ok(items) => {
                        let tracks = items.into_iter().filter_map(|i| match i {
                            oryva_core::catalog::SearchResult::Track { track, .. } => {
                                Some(catalog.oryva_track(track))
                            }
                            _ => None,
                        });
                        if let Some(track) = self.approve(tracks) {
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
            Err("Could not reach the Oryva catalog")
        } else {
            Ok(None)
        }
    }
}

pub fn match_songs(
    catalog: &Catalog,
    songs: &[Song],
    progress: impl Fn(usize, usize) -> bool + Sync,
) -> Result<Vec<Track>, &'static str> {
    run(
        songs.len(),
        |i, cancel| songs[i].lookup(catalog, &cancel),
        progress,
    )
}

fn run(
    count: usize,
    lookup: impl Fn(usize, &dyn Fn() -> bool) -> Result<Option<Track>, &'static str> + Sync,
    progress: impl Fn(usize, usize) -> bool + Sync,
) -> Result<Vec<Track>, &'static str> {
    let queue = Mutex::new(0..count);
    let results = Mutex::new((0, vec![None; count], None, None));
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
        let result = lookup(i, &cancelled);
        let mut state = results.lock().unwrap();
        match result {
            Ok(track) => state.1[i] = track,
            Err(error @ (LIMITED | "")) => {
                state.2.get_or_insert(error);
            }
            Err(error) => state.3 = Some(error),
        }
        state.0 += 1;
    };
    std::thread::scope(|s| {
        if count > 1 {
            s.spawn(worker);
        }
        worker();
    });
    let (done, tracks, fatal, failure) = results.into_inner().unwrap();
    if let Some(error) = fatal {
        return Err(error);
    }
    if done != count || !progress(done, count) {
        return Err("");
    }
    let mut ids = HashSet::new();
    let mut recordings = HashMap::<Key, Vec<f64>>::new();
    let tracks: Vec<_> = tracks
        .into_iter()
        .flatten()
        .filter(|t| {
            if !ids.insert(t.id.clone()) {
                return false;
            }
            let durations = recordings.entry(track_key(t)).or_default();
            if durations.iter().any(|d| (d - t.duration_ms).abs() <= 2000.) {
                return false;
            }
            durations.push(t.duration_ms);
            true
        })
        .collect();
    if tracks.is_empty()
        && let Some(error) = failure
    {
        return Err(error);
    }
    Ok(tracks)
}
