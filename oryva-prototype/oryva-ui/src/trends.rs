//! Public daily charts; all HTTP and catalog matching run off the UI thread.
use crate::{App, Auth, MainWindow, State, TrendRow};
use oryva_core::client_track::Track;
use oryva_platform::catalog::{AppleSong, TREND_TRACKS, Catalog};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MARKETS: [&str; 10] = ["us", "gb", "de", "fr", "br", "mx", "jp", "kr", "es", "it"];
const TTL: Duration = Duration::from_secs(3600);
const RETRY: Duration = Duration::from_secs(60);
const CACHE_LIMIT: u64 = 8 * 1024 * 1024;
const CACHE_FILE: &str = "public-trends-v1.json";

// One FIFO for cache loads and trend saves. Country saves run serially
// on their own network worker, using separate files. Never block
// the event loop on a slow disk or an earlier save.
type Job = Box<dyn FnOnce() + Send>;
pub(super) fn cache_job(job: impl FnOnce() + Send + 'static) -> bool {
    static IO: LazyLock<mpsc::SyncSender<Job>> = LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel::<Job>(8);
        std::thread::spawn(move || {
            for job in rx {
                job();
            }
        });
        tx
    });
    IO.try_send(Box::new(job)).is_ok()
}

pub(super) fn read_cache<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let read = |file: &Path| {
        if !file.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let file = std::fs::File::open(file).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > CACHE_LIMIT {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(CACHE_LIMIT + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > CACHE_LIMIT {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    };
    if let Some(value) = read(path) {
        return Some(value);
    }
    // A crash between sync_all and rename leaves <stem>.<pid>.tmp, not
    // <stem>.tmp. Limit both directory scanning and JSON attempts; another
    // instance may still own a candidate, so never rename/delete it here.
    let prefix = format!("{}.", path.file_stem()?.to_str()?);
    let mut candidates = Vec::new();
    for entry in path.parent()?.read_dir().ok()?.take(256).flatten() {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else { continue };
        if suffix != "tmp" && !suffix.strip_suffix(".tmp").is_some_and(|s| {
            !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit())
        }) {
            continue;
        }
        if let Ok(meta) = entry.path().symlink_metadata()
            && meta.is_file() && meta.len() <= CACHE_LIMIT
            && let Ok(modified) = meta.modified()
        {
            candidates.push((modified, entry.path()));
        }
    }
    candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    candidates.iter().take(3).find_map(|(_, path)| read(path))
}

pub(super) fn write_cache(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() as u64 > CACHE_LIMIT {
        return Err(std::io::Error::other("chart cache too large"));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Two clients can share this public cache, but must never truncate
    // one another's in-progress file. Each path has one writer per process.
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temp, path)
}

#[derive(Default)]
struct Feed {
    songs: Vec<AppleSong>,
    markets: usize,
    stale: bool,
    oldest: Option<u64>,
    retry: MarketResults,
}

// Independent network timestamps, never interpreted as a complete chart.
type MarketResults = HashMap<&'static str, (u64, Vec<AppleSong>)>;

fn key(value: &str) -> String {
    value
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn merge(charts: Vec<Vec<AppleSong>>) -> Vec<AppleSong> {
    let mut scores: Vec<(AppleSong, usize, usize)> = Vec::new();
    let mut positions = HashMap::new();
    for chart in charts {
        let n = chart.len();
        for (i, song) in chart.into_iter().enumerate() {
            let name = key(&format!("{}|{}", song.artist, song.title));
            let slot = *positions.entry(name).or_insert_with(|| {
                scores.push((song, 0, i));
                scores.len() - 1
            });
            scores[slot].1 += n - i;
            scores[slot].2 = scores[slot].2.min(i);
        }
    }
    scores.sort_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)));
    scores
        .into_iter()
        .take(TREND_TRACKS)
        .map(|(song, _, _)| song)
        .collect()
}

fn fetch(catalog: &Catalog, world: bool, retry: MarketResults) -> Feed {
    if !world {
        let mut feed = match catalog.apple_feed("ru", 50) {
            Ok(feed) => feed,
            Err(error) => {
                eprintln!("chart market=ru error={error}");
                return Feed::default();
            }
        };
        feed.songs.truncate(TREND_TRACKS);
        return Feed {
            songs: feed.songs,
            markets: 1,
            stale: feed.stale,
            ..Feed::default()
        };
    }
    fetch_world(retry, |country| {
        catalog.apple_feed(country, 100).map(|feed| (feed.songs, feed.stale))
    })
}

fn fetch_world(
    mut retry: MarketResults,
    load: impl Fn(&str) -> Result<(Vec<AppleSong>, bool), String> + Sync,
) -> Feed {
    let time = now();
    retry.retain(|_, (at, _)| time >= *at && time - *at < TTL.as_secs());
    let missing: Vec<_> = MARKETS.into_iter().filter(|m| !retry.contains_key(m)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (tx, rx) = mpsc::sync_channel(MARKETS.len());
    // Let the first free worker move on instead of blocking the next four
    // markets behind the slowest response of the previous batch.
    std::thread::scope(|scope| {
        for _ in 0..missing.len().min(4) {
            scope.spawn(|| {
                while let Some(&country) = missing.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    match load(country) {
                        Ok((songs, stale)) if valid_market(&songs) => {
                            let _ = tx.send((country, now(), songs, stale));
                        }
                        Ok(_) => eprintln!("chart market={country} error=incomplete"),
                        Err(error) => eprintln!("chart market={country} error={error}"),
                    }
                }
            });
        }
    });
    drop(tx);
    let mut fallback = HashMap::new();
    for (country, at, songs, stale) in rx {
        if stale {
            fallback.insert(country, songs);
        } else {
            retry.insert(country, (at, songs));
        }
    }
    // A cached result may expire while the missing markets are in flight.
    let time = now();
    retry.retain(|_, (at, _)| time >= *at && time - *at < TTL.as_secs());
    let oldest = retry.values().map(|(at, _)| *at).min();
    let mut stale = false;
    let mut charts = Vec::new();
    for country in MARKETS {
        if let Some((_, songs)) = retry.get(country) {
            charts.push(songs.clone());
        } else if let Some(songs) = fallback.remove(country) {
            stale = true;
            charts.push(songs);
        }
    }
    let count = charts.len();
    let songs = merge(charts);
    if retry.len() == MARKETS.len() && !complete(&songs) {
        retry.clear();
    }
    Feed {
        songs,
        markets: count,
        stale,
        oldest,
        retry,
    }
}

fn day() -> u64 {
    let local = chrono::Local::now();
    (local.timestamp() + i64::from(local.offset().local_minus_utc())).max(0) as u64 / 86400
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Snapshot {
    day: u64,
    current: Vec<String>,
    previous: Vec<String>,
}
impl Snapshot {
    fn movement(&mut self, today: u64, songs: &[AppleSong]) -> Vec<i32> {
        if self.day != today {
            self.previous = std::mem::take(&mut self.current);
            self.day = today;
        }
        self.current = songs.iter().map(|song| song.id.clone()).collect();
        songs
            .iter()
            .enumerate()
            .map(|(i, song)| {
                if self.previous.is_empty() {
                    return 0;
                }
                self.previous
                    .iter()
                    .position(|id| id == &song.id)
                    .map_or(2, |old| (old as i32 - i as i32).signum())
            })
            .collect()
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Match {
    track: Option<Track>,
    at: u64,
}
#[derive(Clone, Default, Deserialize, Serialize)]
struct Cache {
    #[serde(default)]
    world_parts: HashMap<String, Saved>,
    snapshots: [Snapshot; 2],
    #[serde(default)]
    feeds: [Option<Saved>; 2],
    matches: HashMap<String, Match>,
    #[serde(default)]
    matcher_version: u32,
}
impl Cache {
    fn read() -> Self {
        let mut cache: Self = crate::desktop::profile_dir()
            .ok()
            .and_then(|path| read_cache(&path.join(CACHE_FILE)))
            .unwrap_or_default();
        if cache.matcher_version < 3 {
            // Previous exact-only matching cached false negatives for a day.
            cache.matches.retain(|_, entry| entry.track.is_some());
            cache.matcher_version = 3;
        }
        cache
    }
    fn prune(&mut self) {
        if self.matches.len() > 800 {
            let mut keys: Vec<_> = self
                .matches
                .iter()
                .map(|(id, entry)| (id.clone(), entry.at))
                .collect();
            keys.sort_by_key(|(_, at)| *at);
            for (id, _) in keys.into_iter().take(self.matches.len() - 800) {
                self.matches.remove(&id);
            }
        }
    }
    fn save(&self) {
        if let Ok(path) = crate::desktop::profile_dir()
            && let Err(error) = write_cache(&path.join(CACHE_FILE), self)
        {
            eprintln!("Save public charts: {error}");
        }
    }
    fn known(&self, id: &str) -> bool {
        self.matches.get(id).is_some_and(|entry| {
            entry.track.is_some() || now().saturating_sub(entry.at) < 24 * 3600
        })
    }
}

#[derive(Default)]
struct Region {
    retry: MarketResults,
    songs: Vec<AppleSong>,
    movement: Vec<i32>,
    refreshed: Option<u64>,
    failed: Option<Instant>,
    partial: bool,
    pending: Option<Receiver<Feed>>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Saved {
    songs: Vec<AppleSong>,
    at: u64,
}

fn complete(songs: &[AppleSong]) -> bool {
    songs.len() == TREND_TRACKS && valid_market(songs)
}

fn valid_market(songs: &[AppleSong]) -> bool {
    let mut ids = HashSet::new();
    (TREND_TRACKS..=100).contains(&songs.len())
        && songs.iter().all(|song| {
            !song.id.trim().is_empty() && !song.title.trim().is_empty() && ids.insert(&song.id)
        })
}

impl Region {
    fn restore(&mut self, cache: &mut Cache, i: usize, time: u64) -> bool {
        if i == 1 {
            for country in MARKETS {
                if let Some(part) = cache.world_parts.get(country)
                    && part.at <= time && time - part.at < TTL.as_secs()
                    && valid_market(&part.songs)
                {
                    self.retry.insert(country, (part.at, part.songs.clone()));
                }
            }
        }
        let Some(saved) = &cache.feeds[i] else {
            return false;
        };
        if saved.at > time || !complete(&saved.songs) {
            return false;
        }
        self.songs.clone_from(&saved.songs);
        self.refreshed = Some(saved.at);
        let snapshot = &mut cache.snapshots[i];
        self.movement = snapshot.movement(snapshot.day, &self.songs);
        true
    }
    fn expired(&self, time: u64) -> bool {
        self.refreshed
            .is_none_or(|at| time < at || time - at >= TTL.as_secs())
    }
    fn due(&self, time: u64) -> bool {
        self.pending.is_none()
            && self.expired(time)
            && self.failed.is_none_or(|at| at.elapsed() >= RETRY * 5)
    }
    fn receive(&mut self, feed: Feed, cache: &mut Cache, i: usize, time: u64) -> bool {
        self.pending = None;
        self.retry = feed.retry;
        if i == 1 {
            cache.world_parts = self.retry.iter().map(|(&country, (at, songs))| {
                (country.to_owned(), Saved { at: *at, songs: songs.clone() })
            }).collect();
        }
        let expected = if i == 0 { 1 } else { MARKETS.len() };
        let full = feed.markets == expected && complete(&feed.songs);
        if !full || feed.stale {
            self.failed = Some(Instant::now());
            if self.refreshed.is_none()
                && !feed.songs.is_empty()
                && (self.songs.is_empty() || self.partial || full)
            {
                self.partial = !full;
                self.songs = feed.songs;
                self.movement = vec![0; self.songs.len()];
            }
            return false;
        }
        self.partial = false;
        self.failed = None;
        let time = feed.oldest.unwrap_or(time);
        self.refreshed = Some(time);
        self.songs = feed.songs;
        self.movement = cache.snapshots[i].movement(day(), &self.songs);
        cache.feeds[i] = Some(Saved {
            at: time,
            songs: self.songs.clone(),
        });
        true
    }
}

struct Resolve {
    id: String,
    receiver: Receiver<Result<Option<Track>, String>>,
}

#[derive(Default)]
pub(crate) struct Controller {
    regions: [Region; 2],
    cache: Option<Arc<Cache>>,
    loading: Option<Receiver<Cache>>,
    dirty: bool,
    resolved: HashMap<String, usize>,
    pending: Vec<Resolve>,
    play: Option<(usize, String, u64)>,
    likes: HashSet<usize>,
    failed_at: Option<Instant>,
    match_retry: HashMap<String, Instant>,
}

impl Controller {
    pub(super) fn retain_track_indices(&self, keep: &mut HashSet<usize>) {
        keep.extend(self.resolved.values().copied());
        keep.extend(self.likes.iter().copied());
    }
}

fn match_song(catalog: &Catalog, song: &AppleSong) -> Result<Option<Track>, String> {
    let mut matched = catalog.chart_track(&song.title, &song.artist)?;
    if let Some(track) = &mut matched {
        if track.cover_url.is_empty() {
            track.cover_url.clone_from(&song.cover);
        }
    }
    Ok(matched)
}

impl Controller {
    pub(crate) fn russia_updated(&self) -> Option<u64> {
        self.regions[0].refreshed
    }
}

fn publish(ui: &MainWindow, state: &mut State, charts: &Controller, region: usize) {
    let rows = charts.regions[region]
        .songs
        .iter()
        .enumerate()
        .map(|(i, song)| {
            let index = charts.resolved.get(&song.id).copied();
            let duration = index
                .and_then(|index| state.track(index))
                .map_or_else(|| "—".into(), |track| crate::time_text(track.duration_ms));
            let liked = index
                .and_then(|index| state.track(index))
                .is_some_and(|track| state.liked_ids.contains(&track.id));
            TrendRow {
                origin: index.and_then(|i| state.track(i)).map(|t| crate::track_origin(&t.id)).unwrap_or_default(),
                rank: i as i32 + 1,
                title: song.title.as_str().into(),
                artist: song.artist.as_str().into(),
                cover_slot: state.register_cover(&song.cover),
                duration: duration.into(),
                index: index.map_or(-1, |i| i as i32),
                movement: charts.regions[region].movement[i],
                liked,
            }
        })
        .collect::<Vec<_>>();
    let model = ModelRc::new(VecModel::from(rows));
    let app = ui.global::<App>();
    if region == 0 {
        app.set_trends_russia(model);
    } else {
        app.set_trends_world(model);
    }
}

fn play_resolved(
    ui: &MainWindow,
    state: &mut State,
    charts: &Controller,
    region: usize,
    id: &str,
) -> bool {
    if !charts.resolved.contains_key(id) {
        return false;
    }
    let songs = &charts.regions[region].songs;
    let Some(position) = songs.iter().position(|song| song.id == id) else {
        return false;
    };
    let queue: Vec<_> = songs[position..]
        .iter()
        .filter_map(|song| charts.resolved.get(&song.id).copied())
        .collect();
    state.play_catalog(
        &queue,
        0,
        if region == 0 {
            "trends:russia"
        } else {
            "trends:world"
        },
    );
    crate::publish_player(ui, state);
    true
}

pub(crate) fn play(ui: &MainWindow, state: &mut State, world: bool, position: i32) -> bool {
    let mut charts = std::mem::take(&mut state.charts);
    let region = usize::from(world);
    let handled = if let Some(song) = charts.regions[region].songs.get(position as usize) {
        let id = song.id.clone();
        charts.failed_at = None;
        charts.play = None;
        charts.match_retry.remove(&id);
        if !play_resolved(ui, state, &charts, region, &id) {
            // A deliberate click retries yesterday's miss immediately.
            if let Some(cache) = charts.cache.as_mut() {
                Arc::make_mut(cache).matches.remove(&id);
            }
            charts.play = Some((region, id, state.desktop.player.queue().session()));
        }
        true
    } else {
        false
    };
    state.charts = charts;
    handled
}

pub(crate) fn poll(ui: &MainWindow, state: &mut State) {
    if ui.global::<Auth>().get_locked() {
        return;
    }
    let Some(catalog) = state.catalog.clone() else {
        return;
    };
    let app = ui.global::<App>();
    let selected = usize::from(app.get_trends_worldwide());
    let mut charts = std::mem::take(&mut state.charts);
    let mut changed = [false; 2];
    let time = now();
    if charts.cache.is_none() {
        if charts.loading.is_none() {
            let (tx, rx) = mpsc::sync_channel(1);
            if cache_job(move || {
                let _ = tx.send(Cache::read());
            }) {
                charts.loading = Some(rx);
            }
        }
        let mut cache = match charts.loading.as_ref().map(Receiver::try_recv) {
            Some(Ok(cache)) => cache,
            Some(Err(TryRecvError::Disconnected)) => Cache::default(),
            _ => {
                state.charts = charts;
                return;
            }
        };
        charts.loading = None;
        for (i, region) in charts.regions.iter_mut().enumerate() {
            changed[i] = region.restore(&mut cache, i, time);
        }
        charts.cache = Some(Arc::new(cache));
    }
    let mut save = false;
    for (i, region) in charts.regions.iter_mut().enumerate() {
        let result = region.pending.as_ref().and_then(|r| match r.try_recv() {
            Ok(feed) => Some(feed),
            Err(TryRecvError::Disconnected) => Some(Feed::default()),
            Err(TryRecvError::Empty) => None,
        });
        if let Some(feed) = result {
            // Persist fresh parts even when receive rejects a partial chart.
            save |= i == 1 && !feed.retry.is_empty();
            save |= region.receive(feed, Arc::make_mut(charts.cache.as_mut().unwrap()), i, time);
            changed[i] = true;
        }
    }
    if app.get_page() == 0 {
        let r = &mut charts.regions[selected];
        if r.due(time) {
            let (tx, rx) = mpsc::sync_channel(1);
            let client = catalog.clone();
            let retry = std::mem::take(&mut r.retry);
            std::thread::spawn(move || {
                let _ = tx.send(fetch(&client, selected == 1, retry));
            });
            r.pending = Some(rx);
        }
    }
    for pending in std::mem::take(&mut charts.pending) {
        let result = match pending.receiver.try_recv() {
            Ok(track) => Some(track),
            Err(TryRecvError::Disconnected) => Some(Err("Chart lookup stopped".into())),
            Err(TryRecvError::Empty) => None,
        };
        if let Some(result) = result {
            match result {
                Ok(track) => {
                    charts.match_retry.remove(&pending.id);
                    Arc::make_mut(charts.cache.as_mut().unwrap())
                        .matches
                        .insert(pending.id, Match { track, at: now() });
                    save = true;
                }
                Err(_) => {
                    charts
                        .match_retry
                        .insert(pending.id.clone(), Instant::now());
                    if charts.match_retry.len() > 120 {
                        charts.match_retry.retain(|_, last| last.elapsed() < RETRY);
                    }
                    if charts
                        .play
                        .as_ref()
                        .is_some_and(|(_, id, _)| id == &pending.id)
                    {
                        charts.play = None;
                        charts.failed_at = Some(Instant::now());
                    }
                }
            }
        } else {
            charts.pending.push(pending);
        }
    }
    for i in 0..2 {
        for song in &charts.regions[i].songs {
            if !charts.resolved.contains_key(&song.id) {
                if let Some(track) = charts
                    .cache
                    .as_ref()
                    .unwrap()
                    .matches
                    .get(&song.id)
                    .and_then(|entry| entry.track.clone())
                {
                    let index = state.register_tracks(vec![track])[0];
                    charts.resolved.insert(song.id.clone(), index);
                    changed = [true; 2];
                }
            }
        }
    }
    if let Some((region, id, session)) = charts.play.clone() {
        if state.desktop.player.queue().session() != session
            || !charts.regions[region]
                .songs
                .iter()
                .any(|song| song.id == id)
        {
            charts.play = None;
        } else if play_resolved(ui, state, &charts, region, &id) {
            charts.play = None;
        } else if charts.cache.as_ref().unwrap().known(&id) {
            charts.play = None;
            charts.failed_at = Some(Instant::now());
        }
    }
    // Reserve a second worker for explicit playback. A background lookup
    // can take several provider timeouts; never queue clicks behind it.
    if (app.get_page() == 0 || charts.play.is_some()) && charts.pending.len() < 2 {
        let requested = charts.play.as_ref().and_then(|(region, id, _)| {
            charts.regions[*region]
                .songs
                .iter()
                .find(|song| &song.id == id)
        });
        let candidate = requested
            .or_else(|| {
                charts.regions[selected]
                    .songs
                    .iter()
                    .take(if app.get_trends_expanded() {
                        usize::MAX
                    } else {
                        10
                    })
                    .find(|song| {
                        !charts.cache.as_ref().unwrap().known(&song.id)
                            && charts
                                .match_retry
                                .get(&song.id)
                                .is_none_or(|last| last.elapsed() >= RETRY)
                    })
            })
            .cloned();
        if let Some(song) = candidate
            && (requested.is_some() || charts.pending.is_empty())
            && !charts.pending.iter().any(|job| job.id == song.id)
        {
            let id = song.id.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(match_song(&catalog, &song));
            });
            charts.pending.push(Resolve { id, receiver: rx });
        }
    }
    let likes: HashSet<_> = charts
        .resolved
        .values()
        .copied()
        .filter(|&index| {
            state
                .track(index)
                .is_some_and(|track| state.liked_ids.contains(&track.id))
        })
        .collect();
    if charts.likes != likes {
        charts.likes = likes;
        changed = [true; 2];
    }
    for (i, dirty) in changed.into_iter().enumerate() {
        if dirty {
            publish(ui, state, &charts, i);
        }
    }
    if save {
        Arc::make_mut(charts.cache.as_mut().unwrap()).prune();
        charts.dirty = true;
    }
    if charts.dirty {
        let cache = charts.cache.as_ref().unwrap().clone();
        charts.dirty = !cache_job(move || cache.save());
    }
    let r = &charts.regions[selected];
    app.set_trends_loading(r.songs.is_empty() && r.pending.is_some());
    let opening = charts
        .play
        .as_ref()
        .filter(|(region, _, _)| *region == selected)
        .and_then(|(_, id, _)| r.songs.iter().position(|song| song.id == *id));
    app.set_trend_opening(opening.map_or(-1, |position| position as i32));
    let status = if charts
        .failed_at
        .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
    {
        "This chart recording could not be matched."
    } else if r.songs.is_empty() && r.pending.is_some() {
        "Loading daily charts…"
    } else if r.songs.is_empty() && r.failed.is_some() {
        "Chart unavailable; retrying shortly."
    } else if r.partial {
        "Partial chart · some results unavailable"
    } else if !r.songs.is_empty() && r.refreshed.is_none() {
        "Older provider chart"
    } else if !r.songs.is_empty() && r.expired(time) && r.pending.is_some() {
        "Saved chart · refreshing…"
    } else if !r.songs.is_empty() && r.expired(time) {
        "Last complete chart · update unavailable"
    } else {
        ""
    };
    if app.get_trends_status().as_str() != status {
        app.set_trends_status(status.into());
    }
    state.charts = charts;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "public chart metadata only; requires network access"]
    fn live_public_top_thirty() {
        let catalog = Catalog::new().unwrap();
        for world in [false, true] {
            let feed = fetch(&catalog, world, MarketResults::new());
            println!("CHART world={world} markets={} rows={} stale={}", feed.markets, feed.songs.len(), feed.stale);
            assert!(complete(&feed.songs));
            assert_eq!(feed.markets, if world { MARKETS.len() } else { 1 });
            assert!(!feed.stale);
        }
    }
    fn song(id: &str, title: &str) -> AppleSong {
        AppleSong {
            id: id.into(),
            title: title.into(),
            artist: "Artist".into(),
            cover: "".into(),
        }
    }
    fn fixture(prefix: &str, markets: usize) -> Feed {
        let songs = (1..=35)
            .map(|n| {
                let id = format!("{prefix}-{n}");
                AppleSong {
                    cover: format!("https://example.invalid/{id}.jpg"),
                    ..song(&id, &id)
                }
            })
            .collect::<Vec<_>>();
        Feed {
            songs: merge(vec![songs]),
            markets,
            stale: false,
            ..Feed::default()
        }
    }

    #[test]
    fn world_retries_only_missing_stale_or_expired_markets_without_renewing_hits() {
        let first = fetch_world(MarketResults::new(), |country| {
            if country == "gb" { return Err("HTTP 429".into()); }
            Ok((fixture(country, 1).songs, country == "it"))
        });
        assert_eq!(first.markets, 9);
        assert!(first.stale);
        let mut region = Region::default();
        let mut cache = Cache::default();
        assert!(!region.receive(first, &mut cache, 1, now()));
        assert!(cache.feeds[1].is_none());
        let oldest = now() - 600;
        region.retry.get_mut("us").unwrap().0 = oldest;
        region.retry.get_mut("mx").unwrap().0 = now() - TTL.as_secs();
        let second = fetch_world(std::mem::take(&mut region.retry), |country| {
            assert!(matches!(country, "gb" | "it" | "mx"));
            Ok((fixture(country, 1).songs, false))
        });
        assert!(region.receive(second, &mut cache, 1, now()));
        assert_eq!(region.retry.len(), MARKETS.len());
        assert_eq!(cache.feeds[1].as_ref().unwrap().at, oldest);
        assert!(region.expired(oldest + TTL.as_secs()));
    }

    #[test]
    fn restart_after_brazil_failure_only_requests_brazil() {
        let first = fetch_world(MarketResults::new(), |country| {
            if country == "br" { return Err("HTTP 500".into()); }
            Ok((fixture(country, 1).songs, false))
        });
        let mut cache = Cache::default();
        assert!(!Region::default().receive(first, &mut cache, 1, now()));
        let mut restored: Cache = serde_json::from_slice(&serde_json::to_vec(&cache).unwrap()).unwrap();
        let mut region = Region::default();
        assert!(!region.restore(&mut restored, 1, now()));
        assert!(region.songs.is_empty());
        assert_eq!(region.retry.len(), 9);
        let oldest = region.retry.values().map(|(at, _)| *at).min().unwrap();
        let second = fetch_world(std::mem::take(&mut region.retry), |country| {
            assert_eq!(country, "br");
            Ok((fixture(country, 1).songs, false))
        });
        assert!(region.receive(second, &mut restored, 1, now()));
        assert_eq!(region.refreshed, Some(oldest));
    }

    #[test]
    fn restart_preserves_complete_display_and_expiry_after_timeout() {
        let dir = std::env::temp_dir().join(format!(
            "oryva-chart-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let file = dir.join(CACHE_FILE);
        let mut cache = Cache::default();
        let mut region = Region::default();
        assert!(region.due(100));
        assert!(region.receive(fixture("world", MARKETS.len()), &mut cache, 1, 100));
        assert_eq!(region.songs.len(), 30);
        write_cache(&file, &cache).unwrap();
        let mut restored: Cache = read_cache(&file).unwrap();
        let mut offline = Region::default();
        let expiry = 100 + TTL.as_secs();
        assert!(offline.restore(&mut restored, 1, expiry - 1));
        assert!(!offline.due(expiry - 1));
        assert!(offline.due(expiry));
        assert!(!offline.receive(Feed::default(), &mut restored, 1, expiry));
        assert!(offline.expired(expiry));
        assert!(!offline.due(expiry));
        assert_eq!(offline.songs, region.songs);
        assert_eq!(restored.feeds[1].as_ref().unwrap().at, 100);
        // An interrupted save cannot displace the committed version.
        std::fs::write(file.with_extension("tmp"), b"{").unwrap();
        assert!(read_cache::<Cache>(&file).is_some());
        std::fs::rename(&file, file.with_extension("tmp")).unwrap();
        std::fs::write(&file, b"broken").unwrap();
        assert!(read_cache::<Cache>(&file).is_some());
        std::fs::remove_file(file.with_extension("tmp")).unwrap();
        assert!(read_cache::<Cache>(&file).is_none());
        let interrupted = file.with_extension("1234.tmp");
        std::fs::write(&interrupted, serde_json::to_vec(&cache).unwrap()).unwrap();
        std::fs::write(file.with_extension("1235.tmp"), b"{").unwrap();
        let recovered = read_cache::<Cache>(&file).unwrap();
        assert_eq!(recovered.feeds[1].as_ref().unwrap().at, 100);
        assert!(read_cache::<Cache>(&dir.join("country-RU-v2.json")).is_none());
        std::fs::remove_file(interrupted).unwrap();
        std::fs::File::create(&file)
            .unwrap()
            .set_len(CACHE_LIMIT + 1)
            .unwrap();
        assert!(read_cache::<Cache>(&file).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn switching_regions_and_partial_updates_never_replace_complete_history() {
        let mut cache = Cache::default();
        let mut regions = [Region::default(), Region::default()];
        let (tx, rx) = mpsc::channel();
        regions[1].pending = Some(rx);
        assert!(regions[0].receive(fixture("ru", 1), &mut cache, 0, 10));
        assert!(!regions[1].due(11));
        tx.send(fixture("partial", 9)).unwrap();
        let partial = regions[1].pending.as_ref().unwrap().try_recv().unwrap();
        assert!(!regions[1].receive(partial, &mut cache, 1, 12));
        assert!(regions[1].partial);
        assert!(cache.feeds[1].is_none());
        assert!(regions[1].receive(fixture("full", 10), &mut cache, 1, 13));
        assert!(!regions[1].receive(fixture("partial", 9), &mut cache, 1, 4000));
        let mut stale = fixture("stale", 10);
        stale.stale = true;
        assert!(!regions[1].receive(stale, &mut cache, 1, 5000));
        assert_eq!(regions[0].songs[29].id, "ru-30");
        assert_eq!(regions[1].songs[29].id, "full-30");
        assert_eq!(cache.snapshots[1].current[29], "full-30");
        assert_eq!(cache.feeds[1].as_ref().unwrap().at, 13);
    }
    #[test]
    fn global_scores_combine_market_names_not_ids() {
        let result = merge(vec![
            vec![song("1", "One"), song("2", "Two")],
            vec![song("3", "Two"), song("4", "Three")],
        ]);
        assert_eq!(
            result
                .iter()
                .map(|song| song.title.as_str())
                .collect::<Vec<_>>(),
            ["Two", "One", "Three"]
        );
    }
    #[test]
    fn movement_keeps_previous_day_on_same_day_refresh() {
        let mut snapshot = Snapshot::default();
        assert_eq!(
            snapshot.movement(1, &[song("1", "One"), song("2", "Two")]),
            [0, 0]
        );
        assert_eq!(
            snapshot.movement(2, &[song("2", "Two"), song("3", "Three"), song("1", "One")]),
            [1, 2, -1]
        );
        assert_eq!(
            snapshot.movement(2, &[song("1", "One"), song("2", "Two")]),
            [0, 0]
        );
    }
}
