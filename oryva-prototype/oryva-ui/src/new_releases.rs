//! Weekly releases for the artists of the signed-in user's liked songs.
//! The Oryva catalog is authoritative for dates; year-only releases never qualify.
use crate::{App, Auth, CollectionRow, MainWindow, ShelfRow, State};
use oryva_core::{catalog::{ArtistRelease, DetailKind, Details}, client_track::Track};
use oryva_platform::catalog::Catalog;
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{cell::RefCell, rc::Rc};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc::{self, Receiver, TryRecvError}};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TTL: u64 = 30 * 60;
const MAX_ARTISTS: usize = 2000;
const CONCURRENT: usize = 6;
fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() }
fn leap(year: u64) -> bool { year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) }
fn year_start(year: u64) -> u64 {
    let count = |y: u64| y / 4 - y / 100 + y / 400;
    (year - 1970) * 365 + count(year - 1) - count(1969)
}
fn exact_day(input: &str) -> Option<u64> {
    let date = input.get(..10)?;
    let bytes = date.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || !bytes.iter().enumerate()
        .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit()) { return None; }
    if input.len() > 10 && !input.get(10..)?.starts_with('T') { return None; }
    let year: u64 = date.get(..4)?.parse().ok()?;
    let month: usize = date.get(5..7)?.parse().ok()?;
    let day: u64 = date.get(8..10)?.parse().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) { return None; }
    let months = [31, if leap(year) { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if day == 0 || day > months[month - 1] { return None; }
    Some(year_start(year) + months[..month - 1].iter().sum::<u64>() + day - 1)
}
fn in_week(date: &str, today: u64) -> bool {
    exact_day(date).is_some_and(|day| day >= today.saturating_sub(6) && day <= today)
}
fn oldest_year(today: u64) -> u64 {
    let mut year = 1970 + today / 366;
    while year < 9999 && year_start(year + 1) <= today.saturating_sub(6) { year += 1; }
    while year > 1970 && year_start(year) > today.saturating_sub(6) { year -= 1; }
    year
}

#[derive(Clone, Debug)]
struct Artist { id: Option<String>, name: String }
impl Artist {
    fn key(&self) -> String {
        self.id.as_ref().map_or_else(|| format!("name:{}", self.name.trim().to_lowercase()), |id| format!("id:{id}"))
    }
}
fn valid_id(id: &str) -> bool { !id.is_empty() && id != "unknown" }
fn artists<'a>(tracks: impl Iterator<Item = &'a Track>) -> Vec<Artist> {
    let mut ids = HashSet::new();
    let mut names_with_id = HashSet::new();
    let mut names = HashSet::new();
    let mut result = Vec::new();
    let mut by_name = Vec::new();
    for track in tracks {
        if track.id.starts_with("local:") || track.only_on_device.is_some() { continue; }
        let credits: Vec<_> = track.artist_list.as_ref().filter(|v| !v.is_empty()).map_or_else(
            || track.artists.split(',').enumerate().map(|(i, name)| (name, if i == 0 { track.artist_id.as_deref() } else { None })).collect(),
            |credits| credits.iter().map(|credit| (credit.name.as_str(), credit.id.as_deref())).collect());
        let has_id = credits.iter().any(|(_, id)| id.is_some_and(valid_id));
        for (i, (name, id)) in credits.into_iter().enumerate() {
            let name = name.trim();
            let normalized = name.to_lowercase();
            let id = id.filter(|id| valid_id(id)).or_else(|| if i == 0 && !has_id {
                track.artist_id.as_deref().filter(|id| valid_id(id)) } else { None });
            if let Some(id) = id {
                names_with_id.insert(normalized);
                if ids.insert(id.to_owned()) { result.push(Artist { id: Some(id.into()), name: name.into() }); }
            } else if !name.is_empty() && normalized != "unknown" && names.insert(normalized) {
                by_name.push(Artist { id: None, name: name.into() });
            }
        }
    }
    result.extend(by_name.into_iter().filter(|artist| !names_with_id.contains(&artist.name.to_lowercase())));
    result
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Release { item: ArtistRelease, artist: String, date: String, cover: String }

#[cfg(any(target_os = "android", test))]
fn notified_release(payload: &str, owner: &str) -> Option<Release> {
    let (recipient, release): (String, Release) = serde_json::from_str(payload).ok()?;
    (recipient == owner && valid_id(&release.item.id)).then_some(release)
}
#[derive(Clone, Serialize, Deserialize)]
struct Entry { checked: u64, releases: Vec<Release> }
type Cache = HashMap<String, Entry>;
type Batch = Vec<(String, Result<Vec<Release>, String>)>;

#[derive(Serialize, Deserialize)]
struct Stored { owner: String, cache: Cache }
fn cache_path(owner: &str) -> Option<std::path::PathBuf> {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    owner.hash(&mut hash);
    Some(crate::desktop::profile_dir().ok()?.join(format!("release-cache-v2-{:016x}.json", hash.finish())))
}
fn read_cache(owner: &str) -> Cache {
    cache_path(owner).and_then(|path| {
        if std::fs::metadata(&path).ok()?.len() > 8 * 1024 * 1024 { return None; }
        let stored: Stored = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        (stored.owner == owner).then_some(stored.cache)
    }).unwrap_or_default()
}
fn save_cache(owner: &str, cache: &Cache) {
    if let Some(path) = cache_path(owner) {
        let mut keys: Vec<_> = cache.iter().collect();
        keys.sort_by(|a, b| b.1.checked.cmp(&a.1.checked));
        let cache = keys.into_iter().take(MAX_ARTISTS).map(|(key, entry)| (key.clone(), entry.clone())).collect();
        if let Ok(bytes) = serde_json::to_vec(&Stored { owner: owner.to_owned(), cache }) {
            if bytes.len() <= 8 * 1024 * 1024 { let _ = std::fs::write(path, bytes); }
        }
    }
}

fn load_artist(catalog: &Catalog, artist: &Artist, today: u64, cancelled: &AtomicBool) -> Result<Vec<Release>, String> {
    let id = match &artist.id {
        Some(id) => id.clone(),
        None => match catalog.artist_id_by_name(&artist.name)? { Some(id) => id, None => return Ok(Vec::new()) },
    };
    if cancelled.load(Ordering::Relaxed) { return Ok(Vec::new()); }
    let (artist_name, shelves) = catalog.release_shelves(&id, &artist.name)?;
    let mut incomplete = false;
    let mut output = Vec::new();
    let mut seen = HashSet::new();
    let year = oldest_year(today) as f64;
    for shelf in shelves {
        let mut lookups = 0;
        for mut item in shelf {
            if cancelled.load(Ordering::Relaxed) { return Ok(output); }
            if item.id.is_empty() || !seen.insert(item.id.clone()) { continue; }
            let mut date = item.release_date.clone().filter(|date| exact_day(date).is_some());
            if date.is_none() && item.year.is_none_or(|value| value >= year) && lookups < 3 {
                lookups += 1;
                if let Ok(Details::Album(detail)) = catalog.details(DetailKind::Album, &item.id) {
                    date = detail.release_date.filter(|date| exact_day(date).is_some());
                    if date.is_none() && !cancelled.load(Ordering::Relaxed)
                        && let Some(first) = detail.tracks.iter().find(|t| !matches!(
                            t.track.music_video_type.as_deref(), Some("MUSIC_VIDEO_TYPE_OMV" | "MUSIC_VIDEO_TYPE_UGC"))) {
                        match catalog.track_release_date(&first.track.id) {
                            Ok(day) => date = day,
                            Err(_) => incomplete = true,
                        }
                    }
                    if item.cover.is_none() { item.cover = detail.album.cover; }
                } else { incomplete = true; }
            }
            if let Some(date) = date.filter(|date| in_week(date, today)) {
                let cover = item.cover.as_ref().map_or_else(String::new, |cover| catalog.media_url(&cover.url));
                output.push(Release { item, artist: artist_name.clone(), date: date[..10].into(), cover });
            }
        }
    }
    if incomplete && output.is_empty() { return Err("Release dates unavailable".into()); }
    Ok(output)
}

struct Work { receiver: Receiver<Batch>, cancel: Arc<AtomicBool>, total: usize, done: usize, errors: usize }
impl Drop for Work { fn drop(&mut self) { self.cancel.store(true, Ordering::Relaxed); } }

#[derive(Default)]
pub(crate) struct Controller {
    #[cfg(target_os = "android")]
    pending_alert: Option<Release>,
    highlighted: Option<Release>,
    cache: Cache,
    keys: HashSet<String>,
    last_scan: Option<Instant>,
    work: Option<Work>,
    had_error: bool,
    day: u64,
    owner: Option<String>,
    next_refresh: Option<Instant>,
    candidates: HashMap<String, Candidate>,
    opening: Option<Opening>,
    saving: Option<PendingSave>,
}
#[derive(Clone, Copy, Debug, Default)]
struct Candidate {
    count: f64,
    excluded: bool,
}
impl Candidate {
    fn from_release(release: &ArtistRelease) -> Self {
        let kind = release.release_type.as_deref().unwrap_or("").trim().to_lowercase();
        let kind = kind.replace('.', "");
        Self {
            count: release.total_tracks.unwrap_or(0.0).max(release.track_count.unwrap_or(0.0)),
            excluded: matches!(kind.as_str(), "ep" | "episode"),
        }
    }
    fn try_play(self) -> bool { !self.excluded && self.count <= 1.0 }
}

pub(crate) fn single_candidate(release: &ArtistRelease) -> bool {
    Candidate::from_release(release).try_play()
}

enum OpenResult { Play(Track), Album, Unavailable }
struct PendingSave {
    target: CollectionRow,
    receiver: Receiver<Result<oryva_core::catalog::Album, String>>,
}
struct Opening {
    target: CollectionRow,
    artist: Option<slint::SharedString>,
    session: u64,
    receiver: Receiver<OpenResult>,
}

fn normalized(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}
fn matches_release(album: &oryva_core::catalog::Album, id: &str, title: &str) -> bool {
    // The shelf owner can be a collaborator omitted from the album credits.
    valid_id(id) && album.id == id && !title.trim().is_empty() && normalized(&album.title) == normalized(title)
}

fn decide_release(id: &str, title: &str, details: Result<Details, String>, catalog: &Catalog) -> OpenResult {
    let Ok(Details::Album(detail)) = details else {
        return OpenResult::Album;
    };
    if !matches_release(&detail.album, id, title) || detail.track_count.unwrap_or(0.0) > 1.0 {
        return OpenResult::Album;
    }
    let Ok([entry]) = <[_; 1]>::try_from(detail.tracks) else { return OpenResult::Album };
    let track = entry.track;
    if !valid_id(track.id.trim()) || track.album.as_ref().is_some_and(|album| valid_id(&album.id) && album.id != id) {
        return OpenResult::Album;
    }
    if track.catalog_unavailable == Some(true) { return OpenResult::Unavailable; }
    OpenResult::Play(catalog.oryva_track(track))
}

fn open(ui: &MainWindow, state: &mut State, index: i32) {
    let app = ui.global::<App>();
    if app.get_page() != 0 { return; }
    let Ok(index) = usize::try_from(index) else { return };
    let Some(target) = app.get_release_targets().row_data(index) else { return };
    let candidate = state.releases.candidates.get(target.id.as_str()).copied();
    open_target(ui, state, target, candidate, index as i32);
}

fn open_target(ui: &MainWindow, state: &mut State, target: CollectionRow, candidate: Option<Candidate>, index: i32) {
    let app = ui.global::<App>();
    state.releases.opening = None;
    app.set_single_opening(Default::default());
    app.set_release_open_error("".into());
    app.set_release_opening(-1);
    if !candidate.is_some_and(Candidate::try_play) {
        crate::collections::open_home_release(ui, state, target);
        return;
    }
    start_open(state, target, None);
    app.set_release_opening(index);
}

pub(crate) fn start_open(state: &mut State, target: CollectionRow, artist: Option<slint::SharedString>) {
    let Some(catalog) = state.catalog.clone() else { return };
    let (sender, receiver) = mpsc::sync_channel(1);
    let (id, title) = (target.id.to_string(), target.title.to_string());
    std::thread::spawn(move || {
        if id.starts_with("apple-release:") {
            let result = match catalog.apple_release_tracks(&id, true).as_deref() {
                Some([track]) if valid_id(&track.id) && track.catalog_unavailable != Some(true) => OpenResult::Play(track.clone()),
                Some(rows) if rows.len() > 1 => OpenResult::Album,
                _ => OpenResult::Unavailable,
            };
            let _ = sender.send(result);
            return;
        }
        let details = catalog.details(DetailKind::Album, &id);
        let _ = sender.send(decide_release(&id, &title, details, &catalog));
    });
    state.releases.opening = Some(Opening { target, artist, session: state.desktop.player.queue().session(), receiver });
}

fn poll_open(ui: &MainWindow, state: &mut State, controller: &mut Controller) {
    let app = ui.global::<App>();
    let Some(opening) = controller.opening.as_ref() else { return };
    let current = match &opening.artist {
        Some(id) => app.get_page() == 9 && app.get_detail().kind == crate::collections::ARTIST && app.get_detail().id == *id,
        None => app.get_page() == 0,
    };
    if !current || state.desktop.player.queue().session() != opening.session {
        controller.opening = None;
        app.set_release_opening(-1);
        app.set_single_opening(Default::default());
        return;
    }
    let result = match opening.receiver.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Disconnected) => OpenResult::Album,
        Err(TryRecvError::Empty) => return,
    };
    let Opening { target, artist, .. } = controller.opening.take().unwrap();
    app.set_release_opening(-1);
    app.set_single_opening(Default::default());
    match result {
        OpenResult::Play(track) => {
            let context = format!("album:{}", target.id);
            let index = state.register_tracks(vec![track])[0];
            state.play_catalog(&[index], 0, &context);
            crate::publish_player(ui, state);
        }
        OpenResult::Album if artist.is_some() => crate::collections::open_artist_release(ui, state, target),
        OpenResult::Album => crate::collections::open_home_release(ui, state, target),
        OpenResult::Unavailable if artist.is_some() => app.set_detail_status("No playable tracks".into()),
        OpenResult::Unavailable => app.set_release_open_error(format!("Track unavailable: {}", target.title).into()),

    }
}

// A library mutation is independent of the current playback session and page.
fn poll_save(ui: &MainWindow, state: &mut State, controller: &mut Controller) {
    let auth = ui.global::<Auth>();
    if auth.get_busy() { return; }
    let Some(saving) = controller.saving.as_ref() else { return };
    let result = match saving.receiver.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Disconnected) => Err("Album lookup stopped".into()),
        Err(TryRecvError::Empty) => return,
    };
    let target = controller.saving.take().unwrap().target;
    let app = ui.global::<App>();
    app.set_release_saving(-1);
    match result {
        Ok(album) => {
            if state.saved_albums.iter().any(|entry| entry.id == target.id) { return; }
            if let Some(commands) = &state.account_commands {
                crate::account::begin(&auth, commands,
                    crate::account::Command::SaveCollection(oryva_core::catalog::SearchResult::Album(album), true),
                    "Updating Library…");
            }
        }
        Err(_) => app.set_release_open_error(format!("Album unavailable: {}", target.title).into()),
    }
}

pub(crate) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) {
    let weak = ui.as_weak();
    ui.global::<App>().on_save_release({
        let weak = weak.clone();
        let state = state.clone();
        move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let Some(target) = app.get_release_targets().iter().find(|row| row.id == id) else { return };
            let index = target.position;
            let mut state = state.borrow_mut();
            if app.get_page() != 0 || ui.global::<Auth>().get_busy() || state.account_commands.is_none() || state.releases.saving.is_some() { return; }
            if state.saved_albums.iter().any(|entry| entry.id == target.id) { return; }
            let Some(catalog) = state.catalog.clone() else { return };
            let (id, title) = (target.id.to_string(), target.title.to_string());
            let (sender, receiver) = mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let result = match catalog.details(DetailKind::Album, &id) {
                    Ok(Details::Album(detail)) if matches_release(&detail.album, &id, &title) => Ok(detail.album),
                    _ => Err("Album verification failed".to_owned()),
                };
                let _ = sender.send(result);
            });
            app.set_release_open_error("".into());
            state.releases.saving = Some(PendingSave { target, receiver });
            app.set_release_saving(index);
        }
    });
    ui.global::<App>().on_open_release(move |index| {
        if let Some(ui) = weak.upgrade() {
            open(&ui, &mut state.borrow_mut(), index);
        }
    });
}

fn start(catalog: Catalog, queue: Vec<Artist>, today: u64) -> Work {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let total = queue.len();
    // Publish each artist as soon as it finishes. One slow date lookup
    // must not hold back the entire shelf or idle the other five workers.
    let queue = Arc::new(std::sync::Mutex::new(queue.into_iter()));
    for _ in 0..CONCURRENT.min(total) {
        let (queue, cancelled, tx, catalog) = (queue.clone(), cancel.clone(), tx.clone(), catalog.clone());
        std::thread::spawn(move || {
            while !cancelled.load(Ordering::Relaxed) {
                let Some(artist) = queue.lock().unwrap().next() else { break };
                let result = load_artist(&catalog, &artist, today, &cancelled);
                if tx.send(vec![(artist.key(), result)]).is_err() { break; }
            }
        });
    }
    Work { receiver: rx, cancel, total, done: 0, errors: 0 }
}

fn release_target(release: &Release, index: i32, cover_slot: i32) -> CollectionRow {
    CollectionRow { kind: crate::collections::ALBUM, id: release.item.id.as_str().into(),
        title: release.item.title.as_str().into(), subtitle: release.artist.as_str().into(),
        cover_slot, cover_url: release.cover.as_str().into(), position: index, ..Default::default() }
}

fn publish(ui: &MainWindow, state: &mut State, controller: &mut Controller, today: u64) {
    let mut releases: Vec<_> = controller.cache.iter().filter(|(key, _)| controller.keys.contains(*key))
        .flat_map(|(_, entry)| &entry.releases).filter(|release| in_week(&release.date, today)).collect();
    releases.sort_by(|a,b| b.date.cmp(&a.date).then(a.item.id.cmp(&b.item.id)).then(a.artist.cmp(&b.artist)));
    if let Some(release) = controller.highlighted.as_ref().filter(|r| in_week(&r.date, today)) {
        releases.insert(0, release);
    }
    let mut seen = HashSet::new();
    releases.retain(|release| seen.insert(release.item.id.clone()));
    let mut cards = Vec::new();
    let mut targets = Vec::new();
    let mut candidates = HashMap::new();
    for release in releases {
        candidates.insert(release.item.id.clone(), Candidate::from_release(&release.item));
        let index = cards.len() as i32;
        let cover_slot = state.register_cover(&release.cover);
        cards.push(ShelfRow { title: release.item.title.as_str().into(), subtitle: release.artist.as_str().into(),
            credits: Default::default(),
            origin: Default::default(),
            metadata: release.date.as_str().into(),
            play_count: Default::default(),
            cover_slot, explicit: release.item.explicit.unwrap_or(false), index });
        targets.push(release_target(release, index, cover_slot));
    }
    let app = ui.global::<App>();
    app.set_release_model(ModelRc::new(VecModel::from(cards)));
    app.set_release_targets(ModelRc::new(VecModel::from(targets)));
    controller.candidates = candidates;
    if let Some(opening) = &controller.opening {
        let position = app.get_release_targets().iter().position(|target| target.id == opening.target.id);
        app.set_release_opening(position.map_or(-1, |index| index as i32));
    }
    if let Some(saving) = &controller.saving {
        let position = app.get_release_targets().iter().position(|target| target.id == saving.target.id);
        app.set_release_saving(position.map_or(-1, |index| index as i32));
    }
}

pub(crate) fn poll(ui: &MainWindow, state: &mut State) {
    if ui.global::<Auth>().get_locked() { return; }
    let Some(catalog) = state.catalog.clone() else { return };
    let app = ui.global::<App>();
    let mut controller = std::mem::take(&mut state.releases);
    let owner = state.desktop.account_owner().map(str::to_owned);
    if controller.owner != owner {
        controller = Controller::default();
        app.set_single_opening(Default::default());
        if let Some(owner) = owner.as_deref() { controller.cache = read_cache(owner); }
        controller.owner = owner;
    }
    poll_open(ui, state, &mut controller);
    if !app.get_likes_ready() {
        state.releases = controller;
        app.set_release_loading(true);
        if app.get_page() == 0 && app.get_release_status().as_str() != "Waiting for liked songs…" {
            app.set_release_status("Waiting for liked songs…".into());
        }
        return;
    }
    poll_save(ui, state, &mut controller);
    let at = now();
    let today = at / 86400;
    let mut dirty = controller.day != today;
    if dirty { controller.next_refresh = None; }
    controller.day = today;
    if app.get_page() == 0 && controller.last_scan.is_none_or(|last| last.elapsed() >= Duration::from_secs(3)) {
        controller.last_scan = Some(Instant::now());
        let artists = artists(state.liked_rows().filter_map(|index| state.track(index)));
        let keys: HashSet<_> = artists.iter().map(Artist::key).collect();
        if controller.keys != keys {
            controller.keys = keys;
            controller.work = None; // Drop signals old workers to stop between requests.
            controller.had_error = false;
            controller.next_refresh = None;
            controller.cache.retain(|key, _| controller.keys.contains(key));
            dirty = true;
        }
        if controller.work.is_none() && controller.next_refresh.is_none_or(|next| Instant::now() >= next) {
            controller.next_refresh = Some(Instant::now() + Duration::from_secs(TTL));
            let queue: Vec<_> = artists.into_iter().filter(|artist| controller.cache.get(&artist.key())
                .is_none_or(|entry| at < entry.checked || at - entry.checked >= TTL || entry.checked / 86400 != today)).collect();
            if !queue.is_empty() {
                controller.work = Some(start(catalog, queue, today));
                controller.had_error = false;
            }
        }
    }
    if let Some(work) = &mut controller.work {
        loop {
            match work.receiver.try_recv() {
                Ok(batch) => {
                    work.done += batch.len();
                    for (key, result) in batch {
                        match result {
                            Ok(releases) => {
                                #[cfg(target_os = "android")]
                                if controller.owner.is_some() && controller.pending_alert.is_none()
                                    && let Some(previous) = controller.cache.get(&key)
                                    && let Some(release) = releases.iter().find(|r| {
                                        in_week(&r.date, today) && !controller.cache.values()
                                            .flat_map(|entry| &entry.releases)
                                            .any(|old| old.item.id == r.item.id)
                                            && previous.checked <= at
                                    })
                                {
                                    // Never notify for the initial library import.
                                    controller.pending_alert = Some(release.clone());
                                }
                                let mut items: HashMap<_,_> = controller.cache.remove(&key).into_iter()
                                    .flat_map(|entry| entry.releases).filter(|release| in_week(&release.date, today))
                                    .map(|release| (release.item.id.clone(), release)).collect();
                                items.extend(releases.into_iter().map(|release| (release.item.id.clone(), release)));
                                controller.cache.insert(key, Entry { checked: at, releases: items.into_values().collect() });
                            }
                            Err(_) => {
                                work.errors += 1;
                                // Don't persist an outage as a successful empty scan.
                            }
                        }
                    }
                    dirty = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    controller.had_error = work.errors == work.total || work.done < work.total;
                    break;
                }
            }
        }
    }
    if controller.work.as_ref().is_some_and(|work| work.done >= work.total || controller.had_error) {
        controller.had_error |= controller.work.as_ref().is_some_and(|work| work.errors > 0);
        if controller.had_error { controller.next_refresh = Some(Instant::now() + Duration::from_secs(90)); }
        controller.work = None;
        if let Some(owner) = controller.owner.as_deref() { save_cache(owner, &controller.cache); }
        #[cfg(target_os = "android")]
        if let Some(release) = controller.pending_alert.take()
            && let Some(owner) = controller.owner.as_deref()
            && in_week(&release.date, today)
            && let Ok(payload) = serde_json::to_string(&(owner, &release))
            && payload.len() <= 16 * 1024 {
            let language = ui.global::<crate::Language>().get_selected() as usize;
            let body = format!("{} — {}", release.artist, release.item.title);
            crate::android_media::alert(crate::locale::lookup(language, "New releases"), &body,
                crate::android_media::Alert::Release(&payload));
            controller.highlighted = Some(release);
        }
        dirty = true;
    }
    #[cfg(target_os = "android")]
    let tapped = if !ui.get_loading() && let Some(owner) = controller.owner.as_deref()
        && let Some(payload) = crate::android_media::take_release()
        && let Some(release) = notified_release(&payload, owner) {
        state.desktop.player.fullscreen = false;
        ui.global::<crate::Shell>().set_queue_open(false);
        app.invoke_nav(0);
        controller.opening = None;
        if in_week(&release.date, today) {
            controller.highlighted = Some(release.clone());
            dirty = true;
        }
        Some(release)
    } else { None };
    if dirty { publish(ui, state, &mut controller, today); }
    app.set_release_loading(controller.work.is_some());
    let status = if controller.work.is_some() { "Finding new releases from liked artists…" }
        else if controller.had_error { "Release catalog unavailable. Try again later." }
        else { "" };
    if app.get_release_status().as_str() != status { app.set_release_status(status.into()); }
    state.releases = controller;
    #[cfg(target_os = "android")]
    if let Some(release) = tapped {
        let index = app.get_release_targets().iter().position(|row| row.id.as_str() == release.item.id)
            .map_or(-1, |i| i as i32);
        let target = release_target(&release, index, state.register_cover(&release.cover));
        open_target(ui, state, target, Some(Candidate::from_release(&release.item)), index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notification_preserves_release_identity_and_rejects_another_account() {
        let payload = serde_json::json!(["owner", {
            "item":{"id":"single-id","title":"Song","trackCount":1},
            "artist":"Artist","date":"2027-01-01","cover":""
        }]).to_string();
        assert!(notified_release(&payload, "other").is_none());
        assert!(notified_release("invalid", "owner").is_none());
        let release = notified_release(&payload, "owner").unwrap();
        assert_eq!(release_target(&release, 0, 0).id.as_str(), "single-id");
        assert!(single_candidate(&release.item));
    }
    #[test]
    fn exact_dates_accept_leap_day_and_cross_year_week() {
        assert!(exact_day("2024-02-29").is_some());
        assert!(exact_day("2025-02-29").is_none());
        assert!(exact_day("2026").is_none());
        let today = exact_day("2027-01-03").unwrap();
        assert!(in_week("2026-12-28", today));
        assert!(!in_week("2026-12-27", today));
        assert!(!in_week("2027-01-04", today));
        assert_eq!(oldest_year(today), 2026);
    }
    #[test]
    fn single_candidate_never_autoplays_known_multi_track_or_ep() {
        for (kind, expected) in [("single", true), ("EP", false), ("episode", false)] {
            let release = serde_json::from_value(serde_json::json!({
                "id": "test", "title": "Title", "releaseType": kind, "trackCount": 1
            })).unwrap();
            assert_eq!(single_candidate(&release), expected);
        }
        assert!(Candidate { count: 1.0, excluded: false }.try_play());
        assert!(!Candidate { count: 2.0, excluded: false }.try_play());
        assert!(!Candidate { count: 1.0, excluded: true }.try_play());
    }
    #[test]
    fn single_uses_release_identity_and_respects_availability() {
        let catalog = Catalog::new().unwrap();
        let mut detail: oryva_core::catalog::AlbumDetails = serde_json::from_value(serde_json::json!({
            "id":"release", "title":"Duet", "artists":[{"id":"a","name":"Lead"}],
            "tracks":[{"id":"song","title":"Duet","artists":[],"durationMs":1000}]
        })).unwrap();
        let decide = |id, title, detail| decide_release(id, title, Ok(Details::Album(detail)), &catalog);
        assert!(matches!(decide("release", " duet ", detail.clone()), OpenResult::Play(_)));
        assert!(matches!(decide("other", "Duet", detail.clone()), OpenResult::Album));
        assert!(matches!(decide("release", "Other", detail.clone()), OpenResult::Album));
        detail.tracks[0].track.catalog_unavailable = Some(true);
        assert!(matches!(decide("release", "Duet", detail.clone()), OpenResult::Unavailable));
        detail.tracks.clear();
        assert!(matches!(decide("release", "Duet", detail), OpenResult::Album));
    }
    #[test]
    fn names_with_ids_are_not_queried_twice() {
        let a = Track { artists: "Singer, Other".into(), ..Default::default() };
        let b = Track { artists: "Singer".into(), artist_id: Some("UC123".into()), ..Default::default() };
        let credits = artists([&a,&b].into_iter());
        assert_eq!(credits.iter().map(Artist::key).collect::<Vec<_>>(), ["id:UC123","name:other"]);
    }
}
