use std::sync::Arc;
use std::{
    cell::RefCell,
    collections::HashSet,
    rc::Rc,
    sync::{
        LazyLock,
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use oryva_core::{
    account::{Pin, PinKind},
    catalog::{ArtistRelease, DetailKind, Details, SearchResult},
    client_track::Track,
};
use oryva_platform::{
    artwork_cache::ArtworkCache,
    account::{playlist_cover, playlist_description},
    catalog::{ArtistCatalog, ArtistStat, Catalog, MixSource, same_country_track},
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{App, Auth, CollectionRow, MainWindow, SidebarPin, State, publish_player};

pub const PLAYLIST: i32 = 1;
pub const ALBUM: i32 = 2;
pub const ARTIST: i32 = 3;
pub const OWNED: i32 = 4;
pub const COUNTRY: i32 = 5;
pub const USER: i32 = 6;
pub const LOCAL: i32 = 7;
const CACHED: i32 = 8;

const COUNTRY_CACHE_TTL: u64 = 24 * 60 * 60;

#[derive(Clone, serde::Deserialize, serde::Serialize)]
struct CountryEntry {
    at: u64,
    tracks: Vec<Track>,
    #[serde(default)]
    movement: Vec<i32>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn country_date(ui: &MainWindow, at: u64) -> slint::SharedString {
    if at == 0 { return Default::default(); }
    crate::track_search::date_label(
        Some(&oryva_core::client_track::TrackDate::Number(at as f64 * 1000.)),
        ui.global::<crate::Language>().get_selected(),
    )
}

fn valid_country_tracks(tracks: &[Track]) -> bool {
    tracks.len() == oryva_platform::catalog::COUNTRY_TRACKS && playable_country_tracks(tracks)
}

fn playable_country_tracks(tracks: &[Track]) -> bool {
    let mut seen = HashSet::with_capacity(tracks.len());
    tracks.iter().all(|track| {
        !track.id.is_empty()
            && track.catalog_unavailable != Some(true)
            && track.only_on_device.is_none()
            && seen.insert(track.id.as_str())
    })
}

impl CountryEntry {
    fn deduplicate(&mut self) {
        let mut unique = Vec::new();
        for track in self.tracks.drain(..) {
            if !unique.iter().any(|old| same_country_track(old, &track)) {
                unique.push(track);
            } else {
                self.movement.clear();
            }
        }
        unique.truncate(oryva_platform::catalog::COUNTRY_TRACKS);
        self.tracks = unique;
    }

    fn changes(&self, tracks: &[Track]) -> Vec<i32> {
        tracks.iter().enumerate().map(|(rank, track)| {
            self.tracks.iter().position(|old| same_country_track(old, track))
                // Match trends::Snapshot: 2 is new, ±1 is the direction.
                .map_or(2, |previous| (previous as i32 - rank as i32).signum())
        }).collect()
    }

    fn fresh(&self, time: u64) -> bool {
        time.checked_sub(self.at)
            .is_some_and(|age| age < COUNTRY_CACHE_TTL)
    }
}

enum CountryUpdate {
    Cached(CountryEntry, bool),
    Network(Result<(CountryEntry, MixSource), String>),
}

struct CountryRequest {
    updates: Receiver<CountryUpdate>,
    _active: Arc<()>,
}

// Keep slow provider lookups separate from the disk queue. Obsolete queued
// requests are discarded before they can start a batch of catalog lookups.
fn country_request(id: String, title: String, catalog: Option<Catalog>) -> CountryRequest {
    type Work = Box<dyn FnOnce() + Send>;
    static NETWORK: LazyLock<mpsc::SyncSender<Work>> = LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel::<Work>(8);
        std::thread::spawn(move || {
            for job in rx {
                job();
            }
        });
        tx
    });
    let (tx, updates) = mpsc::sync_channel(2);
    let active = Arc::new(());
    let current = Arc::downgrade(&active);
    crate::trends::cache_job(move || {
        if current.upgrade().is_none()
            || id.len() != 2
            || !id.bytes().all(|c| c.is_ascii_alphabetic())
        {
            return;
        }
        // v1 had no provenance: it could contain search results or a timestamp
        // advanced by a cache hit. Only store verified chart mixes in v2.
        let path = crate::desktop::profile_dir()
            .ok()
            .map(|dir| dir.join(format!("country-{}-v2.json", id.to_ascii_uppercase())));
        let mut previous = path
            .as_deref()
            .and_then(crate::trends::read_cache::<CountryEntry>)
            // Older v2 charts contain 30 ranked tracks. Keep reserves until deduplication.
            .filter(|entry| entry.at <= now_secs() && (oryva_platform::catalog::COUNTRY_TRACKS..=30).contains(&entry.tracks.len())
                && playable_country_tracks(&entry.tracks));
        if let Some(entry) = &mut previous {
            entry.deduplicate();
            let fresh = entry.fresh(now_secs()) && valid_country_tracks(&entry.tracks);
            if tx.send(CountryUpdate::Cached(entry.clone(), fresh)).is_err() || fresh {
                return;
            }
        }
        let Some(catalog) = catalog else { return };
        let _ = NETWORK.try_send(Box::new(move || {
            if current.upgrade().is_none() {
                return;
            }
            let name = crate::home::country_name(&id.to_ascii_uppercase())
                .unwrap_or_else(|| title.split_once(" · ").map_or(title.as_str(), |(_, name)| name));
            let result = catalog.country_mix_with_source(&id, name).map(|(tracks, source)| {
                let movement = previous.as_ref().filter(|_| source == MixSource::Chart)
                    .map_or_else(Vec::new, |old| old.changes(&tracks));
                let at = if source == MixSource::Stale { 0 } else { now_secs() };
                (CountryEntry { at, tracks, movement }, source)
            });
            if let Ok((entry, MixSource::Chart)) = &result
                && valid_country_tracks(&entry.tracks)
                && let Some(path) = path
            {
                if let Err(error) = crate::trends::write_cache(&path, entry) {
                    eprintln!("Save country mix: {error}");
                }
            }
            let _ = tx.send(CountryUpdate::Network(result));
        }));
    });
    CountryRequest {
        updates,
        _active: active,
    }
}

#[cfg(test)]
mod country_cache_tests {
    use super::*;

    #[test]
    fn legacy_chart_removes_reissues_before_comparing_ranks() {
        let song = |id: &str, title: &str| Track { id: id.into(), title: title.into(),
            artists: "Kolibri, Zlata Ko".into(), duration_ms: 180_000., ..Default::default() };
        let mut old = CountryEntry { at: 100, movement: vec![], tracks: vec![
            song("1", "Червоний мак"), song("2", "Червоний мак"), song("3", "Other")] };
        old.deduplicate();
        let tracks = vec![song("3", "Other"), song("2", "Червоний мак"), song("4", "New")];
        let updated = CountryEntry { at: 200, movement: old.changes(&tracks), tracks };
        let saved: CountryEntry = serde_json::from_slice(&serde_json::to_vec(&updated).unwrap()).unwrap();
        assert_eq!(saved.movement, [1, -1, 2]);
        assert_eq!(saved.changes(&saved.tracks), [0, 0, 0]);
    }

    #[test]
    fn country_hits_do_not_slide_the_network_expiry() {
        let entry = CountryEntry {
            at: 100,
            movement: vec![],
            tracks: (0..oryva_platform::catalog::COUNTRY_TRACKS)
                .map(|id| Track {
                    id: id.to_string(),
                    ..Default::default()
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&entry).unwrap();
        let saved: CountryEntry = serde_json::from_slice(&bytes).unwrap();
        assert!(valid_country_tracks(&saved.tracks));
        assert!(saved.fresh(100));
        assert!(saved.fresh(99 + COUNTRY_CACHE_TTL));
        assert!(!saved.fresh(100 + COUNTRY_CACHE_TTL));
        assert!(!saved.fresh(99));
        assert_eq!(saved.at, 100);
    }

    #[test]
    fn country_cache_rejects_partial_duplicate_and_unplayable_tracks() {
        let tracks = || {
            (0..oryva_platform::catalog::COUNTRY_TRACKS)
                .map(|index| Track {
                    id: index.to_string(),
                    ..Track::default()
                })
                .collect::<Vec<_>>()
        };
        assert!(valid_country_tracks(&tracks()));
        assert!(!valid_country_tracks(
            &tracks()[..oryva_platform::catalog::COUNTRY_TRACKS - 1]
        ));

        let mut duplicate = tracks();
        let first_id = duplicate[0].id.clone();
        duplicate[1].id = first_id;
        assert!(!valid_country_tracks(&duplicate));

        let mut unavailable = tracks();
        unavailable[0].catalog_unavailable = Some(true);
        assert!(!valid_country_tracks(&unavailable));
    }
}

#[derive(Default)]
pub struct Collections {
    pub(super) previous_pin_order: Option<Vec<Pin>>,
    portraits: Vec<(SharedString, SharedString, Receiver<Portrait>)>,
    pub(super) releases: PlayerReleases,
    portrait_slots: std::collections::VecDeque<(SharedString, SharedString, i32, Option<ArtistStat>)>,
    last_artist: Option<(std::time::Instant, String, Collection)>,
    recent_playlists: std::collections::VecDeque<(std::time::Instant, String, Collection)>,
    last_country_mix: Option<(String, CountryEntry)>,
    discography: Option<ArtistCatalog>,
    pending_catalogs: Vec<ArtistCatalog>,
    artist_sources: Option<(u64, Receiver<Vec<(String, Vec<Track>)>>)>,
    release_tracks: Option<Receiver<Vec<Track>>>,
    releases_started: bool,
    cache_job: Option<CacheJob>,
    tab_queries: [SharedString; 4],
    cached_count: Option<i32>,
    cached_scan: Option<Receiver<Option<HashSet<String>>>>,
    cache_removals: Vec<Receiver<(String, bool)>>,
    cached_ids: HashSet<String>,
    cached_revision: Option<(usize, std::time::Instant)>,
    indexed_rows: usize,
    current: Option<CollectionRow>,
    previous: Vec<CollectionRow>,
    origin: i32,
    indices: Vec<usize>,
    order: Vec<usize>,
    dates: Vec<Option<i64>>,
    pending: Option<Receiver<Result<Collection, String>>>,
    country: Option<CountryRequest>,
    youtube_request: Option<Arc<()>>,
    pending_profile: Option<Receiver<Result<crate::profile::Loaded, String>>>,
}

impl Collections {
    pub(super) fn cancel_youtube(&mut self, ui: &MainWindow) {
        self.recent_playlists.clear();
        if self.youtube_request.take().is_some() {
            self.pending = None;
            ui.global::<App>().set_detail_status("Not signed in".into());
        }
    }

    pub(super) fn retain_track_indices(&self, keep: &mut HashSet<usize>) {
        keep.extend(self.indices.iter().copied());
    }

    fn remember_playlist(&mut self, id: &str, page: &Collection) {
        if id.is_empty() || id.starts_with("share:") || page.tracks.is_empty()
            || page.tracks.len() > 5000 || page.tracks.iter().any(|t| t.id.starts_with("local:"))
        {
            return;
        }
        self.recent_playlists.retain(|(_, key, _)| key != id);
        self.recent_playlists.push_front((std::time::Instant::now(), id.into(), page.clone()));
        self.recent_playlists.truncate(3);
    }

    fn recent_playlist(&self, id: &str) -> Option<Collection> {
        self.recent_playlists.iter().find(|(at, key, _)| key == id && at.elapsed().as_secs() < 180)
            .map(|(_, _, page)| page.clone())
    }

    pub(super) fn ordered_indices<'a>(
        &'a self,
        include: impl Fn(usize) -> bool + 'a,
    ) -> impl Iterator<Item = usize> + 'a {
        self.order.iter().copied().filter(move |&pos| include(pos)).map(|pos| self.indices[pos])
    }
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct ArtistInfo {
    #[serde(skip)]
    linked_element: String,
    #[serde(skip)]
    pending_catalogs: Vec<ArtistCatalog>,
    #[serde(default)]
    discography: Option<ArtistCatalog>,
    verified: bool,
    releases: [Vec<ArtistRelease>; 2],
    #[serde(default)]
    confirmed_releases: Vec<ArtistRelease>,
    fallback: String,
    warning: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Collection {
    artist: ArtistInfo,
    playlist_id: Option<String>,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub cover_url: String,
    pub tracks: Vec<Track>,
    pub related: Vec<SearchResult>,
}

#[test]
fn recent_playlist_keeps_order_expires_and_excludes_share_links() {
    let mut pages = Collections::default();
    let page = Collection {
        artist: ArtistInfo::default(), playlist_id: None, title: "Test".into(),
        subtitle: String::new(), cover_url: String::new(), description: String::new(),
        related: vec![], tracks: ["a", "b", "a"].map(|id| Track { id: id.into(), ..Default::default() }).into(),
    };
    pages.remember_playlist("p", &page);
    pages.remember_playlist("share:token", &page);
    assert!(pages.recent_playlist("share:token").is_none());
    assert_eq!(pages.recent_playlist("p").unwrap().tracks, page.tracks);
    pages.recent_playlists[0].0 -= std::time::Duration::from_secs(180);
    assert!(pages.recent_playlist("p").is_none());
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

fn kind(value: i32) -> DetailKind {
    match value {
        ALBUM => DetailKind::Album,
        ARTIST => DetailKind::Artist,
        _ => DetailKind::Playlist,
    }
}

pub(super) fn row(kind: i32, id: &str, title: &str, subtitle: &str, cover_url: &str) -> CollectionRow {
    CollectionRow {
        kind, id: id.into(), title: title.into(), subtitle: subtitle.into(),
        cover_url: cover_url.into(), ..Default::default()
    }
}

pub fn from_pin(pin: &Pin) -> CollectionRow {
    let (kind, label) = match pin.kind {
        PinKind::Album => (ALBUM, "Album"),
        PinKind::Artist => (ARTIST, "Artist"),
        PinKind::Playlist => (PLAYLIST, "Playlist"),
        PinKind::User => (USER, "Profile"),
    };
    if kind == PLAYLIST && let Some(code) = pin.id.strip_prefix("country-mix-") {
        return row(COUNTRY, code, &pin.title, "Country Mix", "");
    }
    row(kind, &pin.id, &pin.title, label, pin.image_url.as_deref().unwrap_or_default())
}

pub fn to_pin(row: &CollectionRow) -> Option<Pin> {
    if row.id.is_empty() { return None; }
    let (kind, id, href) = match row.kind {
        ALBUM => (PinKind::Album, row.id.to_string(), "/collection?type=album&id="),
        ARTIST => (PinKind::Artist, row.id.to_string(), "/artist?id="),
        USER => (PinKind::User, row.id.to_string(), "/user?id="),
        PLAYLIST => (PinKind::Playlist, row.id.to_string(), "/collection?type=playlist&id="),
        OWNED => (PinKind::Playlist, row.id.to_string(), "/library/playlist?id="),
        COUNTRY => (PinKind::Playlist, format!("country-mix-{}", row.id), "/collection?type=playlist&id="),
        _ => return None,
    };
    let encoded = oryva_platform::catalog::encode_id(&id);
    Some(Pin {
        kind, title: row.title.to_string(),
        image_url: (!row.cover_url.is_empty() && (kind != PinKind::User || row.cover_url.len() <= 2048))
            .then(|| row.cover_url.to_string()),
        href: format!("{href}{encoded}"), id,
    })
}

pub fn is_pinned(state: &State, target: &CollectionRow) -> bool {
    let Some(pin) = to_pin(target) else { return false };
    state.pins.iter().any(|entry| entry.kind == pin.kind && entry.id == pin.id)
}

pub fn publish_pins(ui: &MainWindow, state: &mut State, mut pins: Vec<Pin>) {
    pins.retain(|p| p.kind != PinKind::User);
    pins.extend(state.desktop.player.preferences.profile_pins.iter().filter(|p| p.kind == PinKind::User).cloned());
    state.pins = pins;
    refresh_pin_art(ui, state);
    let app = ui.global::<App>();
    app.set_detail_pinned(state.collections.current.as_ref().is_some_and(|entry| is_pinned(state, entry)));
    ui.set_playlist_pinned(is_pinned(state, &ui.get_playlist_pin()));
    library_rows(ui, state);
}

pub(super) fn refresh_pin_art(ui: &MainWindow, state: &mut State) {
    let rows: Vec<SidebarPin> = state.pins.clone().iter().map(|pin| {
        let tile = from_pin(pin);
        let owned = (pin.kind == PinKind::Playlist && pin.href.starts_with("/library/playlist"))
            .then(|| state.playlists.iter().enumerate().find(|(_, p)| p.id == pin.id))
            .flatten().map(|(i, p)| owned_playlist(state, p, i));
        let mut slot = state.register_cover(&tile.cover_url);
        let mut fallback_slot = 0;
        if let Some(row) = &owned {
            fallback_slot = row.fallback_slot.max(0);
            if fallback_slot == 0 { fallback_slot = row.artwork.row_data(0).unwrap_or(slot); }
            if row.cover_slot > 0 || !row.provider.is_empty() { slot = row.cover_slot; }
            else if let Some(first) = row.artwork.row_data(0) { slot = first; }
        }
        SidebarPin {
            fallback_slot,
            provider: owned.as_ref().map(|r| r.provider.clone()).unwrap_or_default(),
            title: owned.map(|r| r.title).unwrap_or_else(|| pin.title.clone().into()),
            cover: slint::Image::default(),
            cover_slot: slot,
            round: matches!(pin.kind, PinKind::Artist | PinKind::User),
            id: tile.id,
            kind: if pin.href.starts_with("/library/playlist") { OWNED } else { tile.kind },
        }
    }).collect();
    ui.set_sidebar_pins(ModelRc::new(VecModel::from(rows)));
}

pub fn source_label(description: &str) -> &'static str {
    match oryva_platform::account::playlist_source(description) {
        Some("spotify") => "Spotify",
        Some("yandex") => "Яндекс Музыка",
        Some("element") => "Element",
        _ => "",
    }
}

pub fn owned_playlist(state: &State, playlist: &oryva_core::catalog::UserPlaylist, index: usize) -> CollectionRow {
    let cover = playlist_cover(playlist.description.as_deref().unwrap_or_default()).unwrap_or_default();
    let mut tile = row(OWNED, &playlist.id, &playlist.title, if playlist.is_public { "Public playlist" } else { "Your playlist" }, cover);
    tile.position = index as i32;
    if let Some(source @ ("spotify" | "yandex" | "element")) =
        oryva_platform::account::playlist_source(playlist.description.as_deref().unwrap_or_default()) {
        tile.provider = source.into();
    }
    tile.cover_slot = state.cover_id(cover).map_or(0, |id| (id + 1) as i32);
    if let Some(preview) = state.playlist_previews.get(&playlist.id) {
        tile.artwork = model(preview.slots.clone());
        tile.has_count = preview.count.is_some();
        tile.count = preview.count.unwrap_or_default() as i32;
    }
    if let Some(art) = state.electron_art.get(&playlist.id)
        && art.updated == playlist.updated_at {
        if tile.provider.is_empty() && art.spotify { tile.provider = "spotify".into(); }
        if art.custom > 0 {
            tile.fallback_slot = tile.cover_slot;
            tile.cover_slot = art.custom;
        }
        if !tile.has_count && let Some(count) = art.count {
            tile.has_count = true;
            tile.count = count;
        }
        if tile.artwork.row_count() == 0 { tile.artwork = model(art.slots.clone()); }
    }
    tile
}

fn is_saved(state: &State, target: &CollectionRow) -> bool {
    match target.kind {
        PLAYLIST => &state.saved_playlists, ALBUM => &state.saved_albums,
        ARTIST => &state.saved_artists, _ => return false,
    }.iter().any(|entry| entry.id == target.id)
}

pub fn update_saved_status(ui: &MainWindow, state: &State) {
    ui.global::<App>().set_detail_saved(state.collections.current.as_ref().is_some_and(|target| is_saved(state, target)));
}

fn toggle_pin(ui: &MainWindow, state: &mut State, target: CollectionRow) {
    let app = ui.global::<App>();
    if app.get_pin_busy() { return; }
    let Some(pin) = to_pin(&target) else { return };
    let mut pins = state.pins.clone();
    if let Some(index) = pins.iter().position(|entry| entry.kind == pin.kind && entry.id == pin.id) {
        pins.remove(index);
    } else {
        pins.push(pin);
    }
    save_pin_order(ui, state, pins, target.kind == USER);
}

fn save_pin_order(ui: &MainWindow, state: &mut State, mut pins: Vec<Pin>, profiles: bool) {
    let app = ui.global::<App>();
    if profiles {
        state.desktop.player.preferences.profile_pins = pins.iter()
            .filter(|p| p.kind == PinKind::User).cloned().collect();
        app.set_pin_status("".into());
        publish_pins(ui, state, pins);
        return;
    }
    pins.retain(|p| p.kind != PinKind::User);
    let Some(commands) = state.account_commands.clone() else {
        publish_pins(ui, state, pins);
        return;
    };
    app.set_pin_busy(true);
    app.set_pin_status("Saving…".into());
    if commands.send(crate::account::Command::SavePins(pins)).is_err() {
        app.set_pin_busy(false);
        app.set_pin_status("The account service could not start. Reopen Oryva and try again.".into());
    }
}

pub fn profile_rows(state: &mut State, profiles: Vec<oryva_platform::catalog::PublicProfile>) -> Vec<CollectionRow> {
    profiles.into_iter().map(|profile| {
        let username = &profile.social.username;
        let title = profile.display_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(username);
        let avatar = profile.avatar_url.as_deref().unwrap_or_default();
        let mut target = row(USER, &format!("{}:{username}", profile.backend), title,
            &format!("@{username} · Profile"), avatar);
        target.cover_slot = state.register_cover(avatar);
        target
    }).collect()
}

pub fn search_rows(state: &mut State, results: Vec<SearchResult>) -> Vec<CollectionRow> {
    results.into_iter().filter_map(|item| {
        let (mut row, cover) = match item {
            SearchResult::Album(album) => (
                row(ALBUM, &album.id, &album.title, &credits(&album.artists), ""),
                album.cover,
            ),
            SearchResult::Artist(artist) => {
                (row(ARTIST, oryva_platform::catalog::canonical_artist_id(&artist.id), &artist.name, "Artist", ""), artist.cover)
            }
            SearchResult::Playlist(playlist) => (
                row(PLAYLIST, &playlist.id, &playlist.title, playlist.author.as_deref().unwrap_or("Public playlist"), ""),
                playlist.cover,
            ),
            SearchResult::Track { .. } => return None,
        };
        if let Some(cover) = cover {
            if let Some(fallback) = cover.fallback_url.filter(|s| !s.is_empty()) {
                let url = state.catalog.as_ref().map_or_else(|| fallback.clone(), |catalog| catalog.profile_media_url(&fallback));
                row.fallback_slot = state.register_cover(&url);
            }
            let url = state.catalog.as_ref().map_or_else(|| cover.url.clone(), |catalog| catalog.profile_media_url(&cover.url));
            row.cover_slot = state.register_cover(&url);
            row.cover_url = url.into();
        }
        Some(row)
    }).collect()
}

pub(super) fn merge_artist_rows(rows: &mut Vec<CollectionRow>, prefix: usize) {
    use oryva_platform::catalog::artist_name_matches;
    let provider = |id: &str| {
        if id.starts_with("el_artist:") { 1 }
        else if id.starts_with("sc_user_") { 2 }
        else if id.starts_with("au_user_") { 3 }
        else { 0 }
    };
    let mut remove = HashSet::new();
    for i in 0..rows.len() {
        if rows[i].kind != ARTIST || remove.contains(&i) { continue; }
        let matches = rows.iter().enumerate().filter(|(_, r)| r.kind == ARTIST
            && artist_name_matches(&rows[i].title, &r.title)).map(|(j,_)| j).collect::<Vec<_>>();
        if matches.len() < 2 { continue; }
        let mut sources = HashSet::new();
        if matches.iter().any(|&j| !sources.insert(provider(&rows[j].id))) { continue; }
        let keep = *matches.iter().min_by_key(|&&j| (j >= prefix, provider(&rows[j].id))).unwrap();
        for j in matches {
            if j == keep || j < prefix { continue; }
            let other = rows[j].clone();
            let primary = &mut rows[keep];
            if other.id.starts_with("el_artist:") { primary.element_artist_id = other.id; }
            else if !other.element_artist_id.is_empty() { primary.element_artist_id = other.element_artist_id; }
            if primary.cover_url.is_empty() {
                primary.cover_url = other.cover_url;
                primary.cover_slot = other.cover_slot;
            }
            remove.insert(j);
        }
    }
    let mut pos = 0;
    rows.retain(|_| { pos += 1; !remove.contains(&(pos - 1)) });
}

#[test]
fn merged_artist_keeps_both_ids_and_respects_namesakes() {
    let element = row(ARTIST, "el_artist:7", "ЛСП", "Artist", "element:10");
    let primary = row(ARTIST, "UCabc", "LSP", "Artist", "");
    for mut rows in [vec![element.clone(),primary.clone()],vec![primary.clone(),element.clone()]] {
        merge_artist_rows(&mut rows, 0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "UCabc");
        assert_eq!(rows[0].element_artist_id, "el_artist:7");
        assert_eq!(rows[0].cover_url, "element:10");
    }
    let mut rows = vec![primary, element, row(ARTIST,"UCother","LSP","Artist","")];
    merge_artist_rows(&mut rows, 0);
    assert_eq!(rows.len(), 3);
}

fn credits(artists: &[oryva_core::catalog::ArtistCredit]) -> String {
    artists.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>().join(", ")
}

pub fn from_details(catalog: &Catalog, details: Details) -> Collection {
    let mut local = Vec::new();
    let mut artist = ArtistInfo::default();
    let (title, subtitle, description, cover, tracks, related) = match details {
        Details::Album(mut details) => {
            let album = details.album;
            for item in &mut details.tracks {
                if item.track.album.is_none() {
                    item.track.album = Some(oryva_core::catalog::AlbumCredit {
                        id: album.id.clone(), title: album.title.clone(),
                    });
                }
            }
            let mut subtitle = credits(&album.artists);
            if let Some(date) = details.release_date.or_else(|| album.year.map(|year| year.to_string())) {
                if !subtitle.is_empty() { subtitle.push_str(" · "); }
                subtitle.push_str(&date);
            }
            let related = album.artists.into_iter().map(|artist| SearchResult::Artist(oryva_core::catalog::Artist {
                id: artist.id, name: artist.name, cover: None,
            })).collect();
            (album.title, subtitle, String::new(), album.cover, details.tracks, related)
        }
        Details::Artist(details) => {
            let subtitle = details.monthly_listeners.unwrap_or_default();
            artist.verified = details.verified;
            artist.releases = [details.albums, details.singles];
            artist.fallback = details.artist.cover.as_ref().and_then(|c| c.fallback_url.as_ref())
                .or(details.genius_image_url.as_ref()).map(|url| catalog.media_url(url)).unwrap_or_default();
            (details.artist.name, subtitle, details.bio.unwrap_or_default(), details.artist.cover, details.tracks, Vec::new())
        }
        Details::Playlist(details) => {
            let description = details.description.unwrap_or_default();
            local = playlist_local_tracks(&description);
            (details.playlist.title, details.playlist.author.unwrap_or_default(),
                playlist_description(&description), details.playlist.cover, details.tracks, Vec::new())
        }
    };
    Collection {
        artist, playlist_id: None, title, subtitle, description, related,
        cover_url: cover.map_or_else(String::new, |cover| catalog.media_url(&cover.url)),
        tracks: tracks.into_iter().filter(|item| item.track.catalog_unavailable != Some(true))
            .map(|item| catalog.oryva_track(item.track)).chain(local).collect(),
    }
}

fn release_rows(state: &mut State, mut releases: Vec<ArtistRelease>, seen: &mut HashSet<String>, language: usize, singles: bool) -> Vec<CollectionRow> {
    releases.sort_by_cached_key(|r| std::cmp::Reverse((
        r.year.map(|year| year as u16).or_else(|| r.release_date.as_ref()?.get(..4)?.parse().ok()),
        r.release_date.clone(),
    )));
    releases.into_iter().filter(|r| !r.id.is_empty() && seen.insert(r.id.clone())).map(|r| {
        let play_single = singles && crate::new_releases::single_candidate(&r);
        let year = r.year.map(|y| y.to_string()).or_else(|| r.release_date?.get(..4).map(str::to_owned));
        let kind = match r.release_type.as_deref() {
            Some("ep") => Some("EP".to_owned()),
            Some("single") => Some(crate::locale::lookup(language, "Single").to_owned()),
            _ => None,
        };
        let count = r.total_tracks.or(r.track_count).filter(|n| *n > 1. && !r.id.starts_with("apple-release:"))
            .map(|n| crate::locale::media_count(language, n as i32, true).to_string());
        let subtitle = [kind, year, count].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        let mut tile = row(ALBUM, &r.id, &r.title, &subtitle, "");
        tile.play_single = play_single;
        tile.explicit = r.explicit.unwrap_or(false);
        if let Some(cover) = r.cover {
            let url = state.catalog.as_ref().map_or_else(|| cover.url.clone(), |c| c.media_url(&cover.url));
            tile.cover_slot = state.register_cover(&url);
            tile.cover_url = url.into();
            if let Some(url) = cover.fallback_url {
                let url = state.catalog.as_ref().map_or_else(|| url.clone(), |c| c.media_url(&url));
                tile.fallback_slot = state.register_cover(&url);
            }
        }
        tile
    }).collect()
}

fn playlist_local_tracks(description: &str) -> Vec<Track> {
    let root = crate::local_media::root();
    oryva_platform::account::read_local_entries(description).unwrap_or_default().iter().map(|entry| {
        let mut track = oryva_platform::local_media::resolve_entry(root.as_deref(), entry);
        track.liked_at = None;
        track
    }).collect()
}

fn all_library_rows(state: &State) -> Vec<CollectionRow> {
    let mut rows = vec![row(0, "likes", "Liked Songs", "", ""), row(LOCAL, "local", "My tracks", "On this device", "")];
    #[cfg(all(target_os = "android", feature = "android-fixture"))]
    for (kind, label) in [(PLAYLIST, "Playlist"), (ALBUM, "Album"), (ARTIST, "Artist")] {
        for n in 1..=6 {
            let id = format!("fixture-{kind}-{n}");
            rows.push(row(kind, &id, &format!("Fixture {label} {n}"), label, ""));
        }
    }
    if state.desktop.audio_cache.is_some() && state.desktop.player.preferences.show_cached_collection {
        let mut cached = row(CACHED, "cached", "Cached songs", "", "");
        if let Some(count) = state.collections.cached_count {
            cached.has_count = true;
            cached.count = count;
        }
        rows.push(cached);
    }
    let mut seen = HashSet::new();
    for (index, playlist) in state.playlists.iter().enumerate() {
        rows.push(owned_playlist(state, playlist, index));
        seen.insert((PLAYLIST, playlist.id.clone()));
    }
    for tile in &state.saved_playlists {
        if seen.insert((PLAYLIST, tile.id.to_string())) { rows.push(tile.clone()); }
    }
    if state.desktop.player.preferences.youtube_library {
        for tile in &state.youtube_playlists {
            if seen.insert((PLAYLIST, tile.id.to_string())) { rows.push(tile.clone()); }
        }
    }
    for tile in state.saved_albums.iter().chain(&state.saved_artists) {
        if seen.insert((tile.kind, tile.id.to_string())) { rows.push(tile.clone()); }
    }
    rows.sort_by_cached_key(|row| {
        let timestamp = if row.kind == OWNED {
            state.playlists.get(row.position.max(0) as usize).map(|playlist| {
                let created = oryva_platform::account::collection_date_ms(&playlist.created_at);
                if created == 0 { oryva_platform::account::collection_date_ms(&playlist.updated_at) } else { created }
            }).unwrap_or_default()
        } else {
            state.saved_collection_dates.get(&(row.kind, row.id.to_string())).copied().unwrap_or_default()
        };
        let order = match row.kind {
            0 => 0, LOCAL => 1, CACHED => 2,
            PLAYLIST if state.youtube_playlists.iter().any(|tile| tile.id == row.id) => 3,
            OWNED => {
                let title = row.title.to_lowercase();
                match row.provider.as_str() {
                    "yandex" => 4,
                    "spotify" if state.electron_art.get(row.id.as_str()).is_some_and(|art| {
                        art.spotify_likes && art.updated == state.playlists[row.position as usize].updated_at
                    }) || ["liked songs", "likes songs"].iter().any(|name| {
                        title.match_indices(name).any(|(i, part)| {
                            let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
                            !title[..i].ends_with(word) && !title[i + part.len()..].starts_with(word)
                        })
                    }) => 5,
                    "element" => 6,
                    _ => 7,
                }
            }
            _ => 7,
        };
        (order, std::cmp::Reverse(timestamp))
    });
    rows
}

pub fn search_library_rows(state: &State, query: &crate::track_search::Query, limit: usize) -> Vec<CollectionRow> {
    // The global popup prioritizes owned playlists, independently of the Library grid's sort.
    let mut seen = HashSet::new();
    let owned = state.playlists.iter().enumerate().filter(|(_, playlist)| query.matches_label(&playlist.title))
        .map(|(index, playlist)| owned_playlist(state, playlist, index));
    let saved = state.saved_playlists.iter().chain(&state.saved_albums).chain(&state.saved_artists)
        .filter(|row| query.matches_label(&format!("{} {}", row.title, row.subtitle))).cloned();
    owned.chain(saved).filter(|row| {
        seen.insert((if row.kind == OWNED { PLAYLIST } else { row.kind }, row.id.clone()))
    }).take(limit).collect()
}

fn scan_cached_count(state: &mut State) {
    // Count unique playable tracks, not cache files (one track can have
    // several qualities). The receiver is dropped on account changes.
    if state.collections.cached_scan.is_none()
        && let Some(cache) = state.desktop.audio_cache.clone()
    {
        state.collections.cached_revision = Some((cache.revision(), std::time::Instant::now()));
        let (send, receive) = mpsc::sync_channel(1);
        state.collections.cached_scan = Some(receive);
        std::thread::spawn(move || {
            let _ = cache.reuse_previous_profile();
            let _ = send.send(cache.tracks().ok().map(|tracks| tracks.into_iter().map(|t| t.id).collect()));
        });
    }
}

pub fn enter_library(ui: &MainWindow, state: &mut State) {
    scan_cached_count(state);
    state.collections.tab_queries = Default::default();
    ui.global::<App>().set_library_query("".into());
    crate::settings::restore_library(ui, state);
}

pub fn library_rows(ui: &MainWindow, state: &State) {
    let app = ui.global::<App>();
    let tab = app.get_library_tab();
    let query = app.get_library_query().trim().to_lowercase();
    let mut rows = all_library_rows(state);
    let locale = ui.global::<crate::Language>().get_selected() as usize;
    for row in &mut rows {
        if row.kind == PLAYLIST && matches!(row.id.as_str(), "LM" | "VLLM") {
            row.title = format!("{} · YouTube Music", crate::locale::lookup(locale, "Liked Songs")).into();
        } else if row.kind == OWNED && let Some(title) = crate::locale::imported_title(locale, &row.provider, &row.title) {
            row.title = title.into();
        }
    }
    let prefs = &state.desktop.player.preferences;
    rows.retain(|row| {
        if row.kind == OWNED {
            match row.provider.as_str() {
                "element" if prefs.hide_element_imports => return false,
                "yandex" if prefs.hide_yandex_imports => return false,
                "spotify" if prefs.hide_spotify_imports => return false,
                _ => {}
            }
        }
        (row.kind != 0 || prefs.show_liked_collection)
            && (row.kind != LOCAL || prefs.show_local_collection)
            && (tab == 0 || tab == row.kind || tab == PLAYLIST && matches!(row.kind, 0 | OWNED | COUNTRY | LOCAL | CACHED))
            && (query.is_empty() || !matches!(row.kind, 0 | LOCAL | CACHED) && {
                let source = if row.kind == OWNED {
                    source_label(state.playlists[row.position as usize].description.as_deref().unwrap_or_default())
                } else { "" };
                format!("{} {} {source}", row.title, row.subtitle).to_lowercase().contains(&query)
            })
    });
    for row in &mut rows {
        row.pinned = is_pinned(state, row);
    }
    app.set_library_rows(model(rows));
}

fn artist_match(track: &Track, target: &CollectionRow) -> bool {
    let id = target.id.as_str();
    let matches = |credit: Option<&str>, name: &str| {
        match credit.filter(|s| !s.is_empty() && *s != "unknown") {
            Some(key) if !id.is_empty() && id != "unknown" => oryva_platform::catalog::canonical_artist_id(key) == oryva_platform::catalog::canonical_artist_id(id)
                || key == target.element_artist_id.as_str(),
            _ => !target.title.is_empty() && name.trim().to_lowercase() == target.title.trim().to_lowercase(),
        }
    };
    if let Some(credits) = track.artist_list.as_ref().filter(|list| !list.is_empty()) {
        return credits.iter().enumerate().any(|(i, a)| {
            let primary = if i == 0 { track.artist_id.as_deref() } else { None };
            matches(a.id.as_deref().filter(|s| !s.is_empty() && *s != "unknown").or(primary), &a.name)
        });
    }
    track.artists.split(',').enumerate().any(|(i, name)| {
        matches(if i == 0 { track.artist_id.as_deref() } else { None }, name)
    })
}

#[test]
fn saved_artist_matches_guest_credits_but_not_namesakes() {
    use oryva_core::client_track::ArtistCredit;
    let target = row(ARTIST, "guest", "Fixture", "", "");
    let mut track = Track { artists: "Host, Fixture".into(), artist_id: Some("host".into()), ..Default::default() };
    assert!(artist_match(&track, &target));
    track.artist_list = Some(vec![
        ArtistCredit { id: None, name: "Host".into() },
        ArtistCredit { id: Some("other".into()), name: "Fixture".into() },
    ]);
    assert!(!artist_match(&track, &target));
    track.artist_list.as_mut().unwrap()[1].id = Some("guest".into());
    assert!(artist_match(&track, &target));
}

pub(super) fn refresh_artist_saved(ui: &MainWindow, state: &State) {
    let app = ui.global::<App>();
    let target = app.get_detail();
    if target.kind != ARTIST { return; }
    let rows = state.liked_rows().filter(|&i| state.track(i).is_some_and(|t| artist_match(t, &target)
        && state.collections.discography.as_ref().is_none_or(|d| !d.mixed || d.rank(t).is_some())))
        .map(|i| state.track_row(i)).collect::<Vec<_>>();
    if app.get_selection_scope() == 12 && !app.get_artist_saved().iter().map(|r| r.index).eq(rows.iter().map(|r| r.index)) {
        app.invoke_end_selection();
    }
    app.set_artist_saved(model(rows));
}

fn fixture_indices(state: &State, target: &CollectionRow) -> Vec<usize> {
    #[cfg(all(target_os = "android", feature = "android-fixture"))]
    if let Some(n) = target.id.strip_prefix(&format!("fixture-{}-", target.kind))
        .and_then(|s| s.parse::<usize>().ok()).filter(|n| (1..=6).contains(n))
    {
        return state.liked_rows().skip((n - 1) * 12).take(12).collect();
    }
    state.liked_rows().filter(|&index| {
        state.track(index).is_some_and(|track| match target.kind {
            ALBUM => track.album.as_ref().is_some_and(|album| album.id == target.id.as_str()),
            ARTIST => artist_match(track, target),
            _ => false,
        })
    }).collect()
}

pub(crate) fn open_home_release(ui: &MainWindow, state: &mut State, target: CollectionRow) {
    let app = ui.global::<App>();
    state.collections.origin = 0;
    state.collections.previous.clear();
    app.set_return_home_offset(app.get_scroll_offset());
    load(ui, state, target);
}

pub(crate) fn open_artist_release(ui: &MainWindow, state: &mut State, target: CollectionRow) {
    if ui.get_mobile() && let Some(parent) = state.collections.current.clone() {
        state.collections.previous.push(parent);
    }
    load(ui, state, target);
}

fn inherit_artist_portrait(target: &mut CollectionRow, mut rows: impl Iterator<Item = CollectionRow>) {
    if target.cover_slot > 0 || target.id.is_empty() { return; }
    if let Some(row) = rows.find(|row| row.id == target.id && row.cover_slot > 0) {
        target.cover_slot = row.cover_slot;
        target.cover_url = row.cover_url;
    }
}

#[test]
fn mobile_artist_portrait_retains_menu_choice_and_matches_only_by_id() {
    let portrait = |id: &str, slot| CollectionRow {
        kind: ARTIST, id: id.into(), title: "Artist".into(), cover_slot: slot, ..Default::default()
    };
    let mut target = portrait("a", 0);
    inherit_artist_portrait(&mut target, [portrait("b", 1), portrait("a", 2)].into_iter());
    assert_eq!(target.cover_slot, 2);
    inherit_artist_portrait(&mut target, [portrait("a", 3)].into_iter());
    assert_eq!(target.cover_slot, 2);
    let mut anonymous = portrait("", 0);
    inherit_artist_portrait(&mut anonymous, [portrait("", 4)].into_iter());
    assert_eq!(anonymous.cover_slot, 0);
}

fn load(ui: &MainWindow, state: &mut State, mut target: CollectionRow) {
    let app = ui.global::<App>();
    if target.kind == ARTIST {
        if ui.get_mobile() {
            inherit_artist_portrait(&mut target, app.get_now_credits().iter().chain(state.saved_artists.iter().cloned()));
        }
        target.id = oryva_platform::catalog::canonical_artist_id(&target.id).into();
    }
    // Verify secondary IDs against recordings before using them for saved tracks or sharing.
    let candidate = if target.kind == ARTIST {
        std::mem::take(&mut target.element_artist_id)
    } else { SharedString::default() };
    let collections = &mut state.collections;
    collections.pending = None;
    collections.artist_sources = None;
    collections.release_tracks = None;
    collections.releases_started = false;
    collections.discography = None;
    collections.pending_catalogs.clear();
    collections.country = None;
    collections.youtube_request = None;
    collections.pending_profile = None;
    app.set_public_profile(Default::default());
    collections.indices.clear();
    collections.order.clear();
    collections.dates.clear();
    app.invoke_end_selection();
    app.set_detail_query("".into());
    app.set_detail_sort(0);
    app.set_detail_matches(ModelRc::default());
    app.set_detail_marks(ModelRc::default());
    collections.current = Some(target.clone());
    app.set_detail(target.clone());
    app.set_country_updated(Default::default());
    app.set_country_movement(ModelRc::default());
    app.set_detail_country(if target.kind == COUNTRY {
        crate::home::country_name(&target.id).unwrap_or(&target.id)
    } else { "" }.into());
    app.set_detail_duration(0);
    app.set_detail_context("".into());
    update_saved_status(ui, state);
    app.set_detail_pinned(is_pinned(state, &target));
    app.set_detail_description("".into());
    app.set_artist_sources(Default::default());
    app.set_detail_tracks(ModelRc::default());
    app.set_detail_related(ModelRc::default());
    app.set_artist_singles(ModelRc::default());
    app.set_artist_single_tracks(ModelRc::default());
    app.set_artist_saved(ModelRc::default());
    app.set_artist_downloaded(ModelRc::default());
    app.set_artist_plays(ModelRc::default());
    app.set_artist_verified(false);
    app.set_artist_banner(0);
    app.set_artist_photo(0);
    app.set_artist_loading(target.kind == ARTIST);
    app.set_collection_loading(matches!(target.kind, COUNTRY | ALBUM));
    app.set_detail_status("Loading…".into());
    app.set_detail_ready(false);
    app.invoke_nav(9);
    if target.kind == ARTIST {
        if let Some(catalog) = state.catalog.as_ref() && !target.title.trim().is_empty() {
            let epoch = catalog.element.epoch();
            let (send, recv) = mpsc::sync_channel(1);
            state.collections.artist_sources = Some((epoch, recv));
            let mut jobs = Vec::new();
            for source in ["el_artist:", "sc_user_", "au_user_"] {
                if target.id.starts_with(source) || (source == "el_artist:" && !catalog.element.connected()) { continue; }
                let mut element_id = if source == "el_artist:" { candidate.to_string() } else { String::new() };
                let catalog = catalog.clone();
                let artist = target.title.to_string();
                if let Ok(job) = std::thread::Builder::new().name("artist-supplement".into()).spawn(move || {
                    use oryva_platform::catalog::artist_name_matches;
                    let result = match source {
                        "el_artist:" => {
                            if element_id.is_empty() && let Ok(rows) = catalog.element.search_artists(&artist, catalog.element.revision()) {
                                let mut ids = rows.into_iter().filter_map(|r| match r {
                                    SearchResult::Artist(a) if artist_name_matches(&artist, &a.name) => Some(a.id),
                                    _ => None,
                                });
                                if let Some(id) = ids.next() {
                                    if ids.next().is_some() { return None; }
                                    element_id = id;
                                }
                            }
                            catalog.element.artist_tracks(&artist, &element_id, epoch)
                        }
                        "sc_user_" => catalog.search_soundcloud(&artist),
                        _ => catalog.search_audius(&artist),
                    };
                    result.ok().map(|rows| (element_id, rows))
                }) { jobs.push(job); }
            }
            // Keep the main page available while sources load. Merge once in
            // provider order so network timing cannot change the playback queue.
            std::thread::spawn(move || {
                let _ = send.send(jobs.into_iter().filter_map(|job| job.join().ok().flatten()).collect());
            });
        }
        refresh_artist_saved(ui, state);
        let banner = artist_banner_slot(state, &target, ui.get_mobile());
        app.set_artist_banner(banner);
        if let Some((at, id, page)) = &state.collections.last_artist
            && target.artist_origin_id.is_empty() && target.apple_artist_link.is_empty()
            && at.elapsed().as_secs() < 180 && id == target.id.as_str() && page.title == target.title.as_str()
            && !id.is_empty() && !id.starts_with("el_artist:") {
            let page = page.clone();
            finish(ui, state, Ok(page));
            return;
        }
    }
    if target.kind == CACHED {
        let cache = state.desktop.audio_cache.clone();
        let title = crate::locale::lookup(ui.global::<crate::Language>().get_selected() as usize, "Cached songs").to_owned();
        let (sender, receiver) = mpsc::sync_channel(1);
        state.collections.pending = Some(receiver);
        std::thread::spawn(move || {
            let result = cache.map_or_else(|| Ok(Vec::new()), |cache| cache.tracks())
                .map(|tracks| Collection {
                    playlist_id: None, title, subtitle: String::new(), description: String::new(),
                    cover_url: String::new(), tracks, related: Vec::new(), artist: ArtistInfo::default(),
                }).map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        return;
    }
    if target.kind == COUNTRY {
        if let Some((id, entry)) = &state.collections.last_country_mix
            && id == target.id.as_str() && now_secs().checked_sub(entry.at).is_some_and(|age| age < 180)
        {
            let entry = entry.clone();
            show_country(ui, state, target, entry, "");
            return;
        }
        if state.catalog.is_none()
            && target.id == "RU"
            && app.get_trends_russia().row_count() >= oryva_platform::catalog::COUNTRY_TRACKS
        {
            local_detail(
                ui,
                state,
                &target,
                "This collection is unavailable offline.",
            );
            return;
        }
        state.collections.country = Some(country_request(
            target.id.to_string(),
            crate::home::country_name(&target.id).unwrap_or(&target.title).to_string(),
            state.catalog.clone(),
        ));
        return;
    }
    if target.kind == PLAYLIST && let Some(page) = state.collections.recent_playlist(&target.id) {
        finish(ui, state, Ok(page));
        return;
    }
    if target.kind == USER {
        state.collections.pending_profile = Some(crate::profile::load(state, &target.id));
        return;
    }
    let Some(catalog) = state.catalog.clone() else {
        local_detail(ui, state, &target, "This collection is unavailable offline.");
        return;
    };
    state.collections.pending = Some(request_collection(state, &target, catalog, None));
}

fn banner_slot(state: &mut State, url: &str) -> i32 {
    if url.is_empty() { 0 } else { state.register_cover(&format!("profile-banner:{url}")) }
}

fn artist_banner_slot(state: &mut State, target: &CollectionRow, mobile: bool) -> i32 {
    // Cached player credits can carry only the portrait slot. Resolve its
    // original URL for a full-width decode of the same image.
    if mobile && target.cover_slot > 0 {
        let index = target.cover_slot as usize - 1;
        if let Some(url) = index.checked_sub(state.library.covers.len())
            .and_then(|i| state.remote_covers.get(i)).cloned()
            && !url.starts_with("local-cover:") && !url.starts_with("profile-banner:") {
            return banner_slot(state, &url);
        }
        return target.cover_slot;
    }
    banner_slot(state, &target.cover_url)
}

fn same_artist_page(source: &Collection, primary: &Collection) -> bool {
    primary.artist.verified && oryva_platform::catalog::artist_name_matches(&source.title, &primary.title)
        && source.tracks.iter().any(|a| a.duration_ms > 0. && primary.tracks.iter().any(|b| b.duration_ms > 0. &&
            oryva_platform::catalog::same_artist_recording(a, b)))
}

#[test]
fn provider_artist_requires_verified_page_and_shared_recording() {
    let mut primary = Collection {
        artist: ArtistInfo { verified: true, ..Default::default() }, playlist_id: None,
        title: "Егор Крид".into(), subtitle: String::new(), cover_url: String::new(),
        description: String::new(), related: vec![], tracks: vec![Track {
            id: "original".into(), artists: "Егор Крид".into(), title: "Malo 2.0".into(),
            duration_ms: 207000., ..Default::default()
        }],
    };
    let mut provider = primary.clone();
    provider.title = "ЕГОР КРИД".into();
    provider.tracks[0].artists = provider.title.clone();
    provider.tracks[0].id = "el:1".into();
    assert!(same_artist_page(&provider, &primary));
    primary.artist.verified = false;
    assert!(!same_artist_page(&provider, &primary));
    primary.artist.verified = true;
    provider.tracks[0].title.push_str(" (Live)");
    assert!(!same_artist_page(&provider, &primary));
}

fn request_collection(state: &mut State, target: &CollectionRow, catalog: Catalog, cache_guard: Option<&Arc<()>>)
    -> Receiver<Result<Collection, String>>
{
    let (sender, receiver) = mpsc::sync_channel(1);
    let target_kind = target.kind;
    let target_id = target.id.to_string();
    let apple = ArtistCatalog::apple_link(&target.apple_artist_link);
    let origin = (target_kind == ARTIST && !target.artist_origin_id.is_empty())
        .then(|| state.index_of(&target.artist_origin_id).and_then(|i| state.track(i)).cloned()).flatten();
    let element_epoch = catalog.element.epoch();
    let title = target.title.to_string();
    let subtitle = target.subtitle.to_string();
    let cover_url = target.cover_url.to_string();
    let account = state.account_commands.clone();
    let youtube = state.desktop.youtube.clone().filter(|_| target_kind == PLAYLIST &&
        state.youtube_playlists.iter().any(|tile| tile.id == target.id));
    let youtube = youtube.map(|access| {
        let guard = cache_guard.unwrap_or_else(|| state.collections.youtube_request.insert(Arc::new(())));
        (access, Arc::downgrade(guard))
    });
    let apple_album = target_kind == ALBUM && target_id.starts_with("apple-release:");
    // Keep provider sessions and revocable share links out of persistent snapshots.
    let cache = state.desktop.account_owner().filter(|_| youtube.is_none() && origin.is_none() && apple.is_none()
        && !(apple_album && catalog.element.connected())
        && matches!(target_kind, ALBUM | PLAYLIST | ARTIST)
        && !target_id.is_empty() && !target_id.starts_with("share:") && !target_id.starts_with("el_artist:"))
        .and_then(|owner| crate::desktop::profile_dir().ok().map(|dir|
            oryva_platform::artwork_cache::ArtworkCache::library(&dir, owner)));
    std::thread::spawn(move || {
        let key = if target_kind == ARTIST { format!("artist-v9:{target_id}:{title}") }
            else { format!("collection:{target_kind}:{target_id}") };
        if let Some(bytes) = cache.as_ref().and_then(|disk| disk.read(&key, std::time::Duration::from_secs(180)))
            && let Ok(collection) = serde_json::from_slice::<Collection>(&bytes)
        {
            let _ = sender.send(Ok(collection));
            return;
        }
        let references = (target_kind == ARTIST && !title.trim().is_empty()).then(|| {
            let references = if let Some(link) = apple.as_ref() {
                let (send, receive) = mpsc::sync_channel(1);
                let catalog = catalog.clone();
                let link = link.clone();
                std::thread::spawn(move || {
                    let _ = send.send(catalog.apple_artist_reference(&link).into_iter().collect());
                });
                receive
            } else { catalog.request_artist_catalogs(&title) };
            (title.clone(), references)
        });
        let mut result = if let Some((access, request)) = youtube {
            access.tracks_until(&target_id, || request.upgrade().is_none()).map_err(str::to_owned)
                .map(|tracks| Collection { playlist_id: None, title, subtitle, description: String::new(), cover_url, tracks, related: Vec::new(), artist: ArtistInfo::default() })
        } else if apple_album {
            catalog.apple_release_tracks(&target_id, true).filter(|rows| !rows.is_empty())
                .map(|tracks| Collection { title, subtitle, cover_url, tracks, playlist_id: None,
                    description: String::new(), related: Vec::new(), artist: ArtistInfo::default() })
                .ok_or_else(|| "No matching tracks found".to_owned())
        } else if target_kind == ARTIST && target_id.starts_with("el_artist:") {
            catalog.element.artist_page(&title, &target_id, element_epoch).map(|(portrait, tracks)| Collection {
                title, subtitle: String::new(),
                cover_url: if portrait.is_empty() { cover_url } else { portrait },
                artist: ArtistInfo { fallback: tracks.iter().find(|t| !t.cover_url.is_empty())
                    .map(|t| t.cover_url.clone()).unwrap_or_default(), ..Default::default() },
                tracks, playlist_id: None, description: String::new(), related: Vec::new(),
            })
        } else if target_kind == ARTIST && target_id.starts_with("sc_user_") {
            let songs = catalog.soundcloud_artist_tracks(&target_id);
            let discs = catalog.release_shelves(&target_id, &title);
            match (songs, discs) {
                (Err(error), Err(_)) => Err(error),
                (songs, discs) => {
                    let warning = songs.as_ref().err().or(discs.as_ref().err()).cloned().unwrap_or_default();
                    let (avatar, tracks) = songs.unwrap_or_default();
                    let (title, releases) = discs.unwrap_or((title, Default::default()));
                    Ok(Collection { playlist_id: None, title, subtitle: "SoundCloud".into(), description: String::new(),
                        cover_url: if avatar.is_empty() { cover_url } else { avatar }, tracks, related: Vec::new(),
                        artist: ArtistInfo { releases, warning, ..Default::default() } })
                }
            }
        } else if target_kind == ARTIST && (target_id.is_empty() || target_id == "unknown"
            || oryva_platform::catalog::artist_name_matches(&target_id, &title)) {
            let element = origin.as_ref().is_some_and(|song| song.id.starts_with("el:"))
                .then(|| catalog.element.search_artists(&title, catalog.element.revision()).ok())
                .flatten().and_then(|rows| {
                    let mut matches = rows.into_iter().filter_map(|row| match row {
                        SearchResult::Artist(a) if a.name.trim().to_lowercase() == title.trim().to_lowercase() => Some(a.id),
                        _ => None,
                    });
                    let first = matches.next()?;
                    matches.next().is_none().then_some(first)
                });
            if let Some(id) = element {
                catalog.element.artist_page(&title, &id, element_epoch).map(|(portrait, tracks)| Collection {
                    title, subtitle: String::new(), cover_url: portrait, tracks,
                    playlist_id: Some(id), description: String::new(), related: Vec::new(), artist: ArtistInfo::default(),
                })
            } else { catalog.artist_id_by_name(&title).and_then(|resolved| {
                let id = resolved.filter(|id| !id.is_empty()).ok_or_else(|| "Artist unavailable".to_owned())?;
                catalog.details(DetailKind::Artist, &id).map(|details| {
                    let mut collection = from_details(&catalog, details);
                    collection.playlist_id = Some(id);
                    collection
                })
            }) }
        } else if target_kind == ARTIST && target_id.starts_with("UC") {
            let mut page = catalog.details(DetailKind::Artist, &target_id).map(|d| from_details(&catalog, d));
            let needs_recovery = page.as_ref().is_ok_and(|p| {
                (p.tracks.is_empty() && p.artist.releases.iter().all(Vec::is_empty))
                    || (!title.is_empty() && !oryva_platform::catalog::artist_name_matches(&title, &p.title)
                        && !origin.as_ref().is_some_and(|song| p.tracks.iter().any(|t| t.id == song.id)))
            }) || page.as_ref().is_err_and(|e| !oryva_platform::catalog::is_rate_limited(e));
            if needs_recovery && !title.is_empty()
                && let Ok(Some(id)) = catalog.artist_id_by_name(&title)
                && id != target_id
                && let Ok(Details::Artist(recovered)) = catalog.details(DetailKind::Artist, &id)
                && oryva_platform::catalog::artist_name_matches(&title, &recovered.artist.name)
                && !(recovered.tracks.is_empty() && recovered.albums.is_empty() && recovered.singles.is_empty()) {
                let mut collection = from_details(&catalog, Details::Artist(recovered));
                collection.playlist_id = Some(id);
                page = Ok(collection);
            }
            if let Ok(collection) = &mut page && collection.tracks.is_empty() {
                let channel = collection.playlist_id.as_deref().unwrap_or(&target_id);
                if let Ok((tracks, _)) = catalog.search_youtube(&collection.title) {
                    collection.tracks.extend(tracks.into_iter().filter(|t| {
                        t.catalog_unavailable != Some(true) && t.only_on_device.is_none()
                            && (t.artist_id.as_deref() == Some(channel)
                                || t.artist_list.iter().flatten().any(|a| a.id.as_deref() == Some(channel)))
                    }));
                }
            }
            page
        } else if target_id.starts_with("au_user_") || target_id.starts_with("au_playlist_") {
            catalog.audius_collection(kind(target_kind), &target_id)
                .map(|(tracks, related)| Collection { playlist_id: None, title, subtitle, description: String::new(), cover_url, tracks, related, artist: ArtistInfo::default() })
        } else if target_kind == PLAYLIST && (target_id.starts_with("pl-") || target_id.starts_with("share:")
            || target_id.len() == 36 && target_id.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-')) {
            catalog.public_playlist(&target_id).map(|detail| {
                let description = detail.playlist.description.as_deref().unwrap_or_default();
                let mut tracks: Vec<Track> = detail.items.into_iter().map(|item| {
                    let mut track: Track = item.track.into();
                    track.playlist_added_at = Some(oryva_core::client_track::TrackDate::Text(item.added_at));
                    track
                }).collect();
                tracks.extend(playlist_local_tracks(description));
                let cover_url = playlist_cover(description).unwrap_or_default().to_owned();
                let subtitle = detail.playlist.owner.and_then(|owner| owner.display_name.flatten().or(owner.username.flatten()))
                    .unwrap_or_else(|| "Public playlist".into());
                Collection { playlist_id: Some(detail.playlist.id), title: detail.playlist.title, subtitle,
                    description: playlist_description(description), cover_url, tracks, related: Vec::new(), artist: ArtistInfo::default() }
            })
        } else if target_kind == PLAYLIST && let Some(tracks) = catalog.youtube_playlist_tracks(&target_id) {
            Ok(Collection { title, subtitle, cover_url, tracks, playlist_id: None,
                description: String::new(), related: Vec::new(), artist: ArtistInfo::default() })
        } else {
            let detail_kind = kind(target_kind);
            let result = if let Some(account) = account.filter(|_| target_kind == PLAYLIST) {
                let (reply, result) = mpsc::sync_channel(1);
                account.send(crate::account::Command::Catalog(detail_kind, target_id.clone(), reply))
                    .map_err(|_| "Account service stopped".to_owned())
                    .and_then(|()| result.recv().map_err(|_| "Playlist request stopped".to_owned()))
                    .and_then(|details| details)
            } else {
                catalog.details(detail_kind, &target_id)
            };
            result.map(|details| from_details(&catalog, details))
        };
        if apple_album && cache.is_none() && catalog.element.connected() && let Ok(page) = &mut result {
            let revision = catalog.element.revision();
            let started = std::time::Instant::now();
            for row in page.tracks.iter_mut().filter(|t| t.catalog_unavailable == Some(true)).take(10) {
                if started.elapsed().as_secs() >= 5 || element_epoch != catalog.element.epoch()
                    || revision != catalog.element.revision() { break; }
                let query = format!("{} {}", row.artists, row.title);
                let Ok(matches) = catalog.element.search(&query, revision) else { break };
                if let Some(track) = matches.into_iter().find(|t| album_recording(row, t)) { *row = track; }
            }
            if element_epoch != catalog.element.epoch() { return; }
        }
        if let (Some((name, references)), Ok(page)) = (references, &mut result) {
            let source = page.playlist_id.as_deref().unwrap_or(&target_id);
            if ["el_artist:", "sc_user_", "au_user_"].iter().any(|prefix| source.starts_with(prefix))
                && let Ok(Some(id)) = catalog.artist_id_by_name(&name)
                && id.starts_with("UC")
                && let Ok(details) = catalog.details(DetailKind::Artist, &id) {
                let mut primary = from_details(&catalog, details);
                if same_artist_page(page, &primary) {
                    if source.starts_with("el_artist:") { primary.artist.linked_element = source.to_owned(); }
                    primary.playlist_id = Some(id);
                    primary.tracks.append(&mut page.tracks);
                    *page = primary;
                }
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(if apple.is_some() { 12 } else { 3 });
            let mut candidates = Vec::new();
            while let Ok(rows) = references.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
                candidates.extend(rows);
            }
            let reference = if apple.is_some() { candidates.pop() }
                else if page.tracks.is_empty() && page.artist.verified && origin.is_none() {
                    page.artist.pending_catalogs = candidates;
                    None
                }
                else { ArtistCatalog::select_for_track(&name, &page.tracks, candidates, origin.as_ref())
                    .filter(|reference| {
                        // A partial external catalog must not reduce an established
                        // artist's full discography to a single matching recording.
                        !reference.mixed || !page.artist.verified || page.tracks.len() < 5
                            || page.tracks.iter().filter(|t| reference.rank(t).is_some()).take(2).count() == 2
                    }) };
            if apple.is_some() && reference.is_none() {
                let _ = sender.send(Err("Artist unavailable".into()));
                return;
            }
            if let Some(reference) = reference {
                if reference.mixed || apple.is_some() {
                    page.tracks.extend(catalog.verified_singles(&reference, &page.artist.releases[1], 16));
                }
                if reference.mixed && (apple.is_some() || name.trim().to_lowercase() == page.title.trim().to_lowercase()) {
                    page.title = name;
                    if let Some(song) = origin.filter(|song| reference.rank(song).is_some())
                        && !page.tracks.iter().any(|t| t.id == song.id) {
                        page.tracks.push(song);
                    }
                    // A shared channel's portrait can belong to the other act.
                    page.cover_url.clear();
                    page.artist.fallback = page.tracks.iter().filter(|t| !t.cover_url.is_empty())
                        .filter_map(|t| reference.rank(t).map(|rank| (rank, t.cover_url.clone())))
                        .min_by_key(|(rank, _)| *rank).map(|(_, url)| url).unwrap_or_default();
                }
                page.artist.confirmed_releases = catalog.confirmed_releases(&reference);
                page.artist.discography = Some(reference);
            }
        }
        if let (Some(disk), Ok(collection)) = (cache, &result)
            && collection.artist.linked_element.is_empty()
            && collection.artist.warning.is_empty() && !collection.tracks.is_empty()
            && !collection.tracks.iter().any(|t| t.catalog_unavailable == Some(true))
            && let Ok(bytes) = serde_json::to_vec(collection)
        {
            // Disk pruning can block behind artwork writes. Display the result first.
            let _ = sender.send(result);
            let _ = disk.store_if_changed(&key, &bytes);
            return;
        }
        let _ = sender.send(result);
    });
    receiver
}

fn local_detail(ui: &MainWindow, state: &mut State, target: &CollectionRow, error: &str) {
    let app = ui.global::<App>();
    app.set_collection_loading(false);
    let mut indices = fixture_indices(state, target);
    if target.kind == COUNTRY && target.id == "RU" {
        indices.clear();
        let mut movement = Vec::new();
        for row in app.get_trends_russia().iter() {
            let Ok(index) = usize::try_from(row.index) else { continue };
            let Some(track) = state.track(index) else { continue };
            if indices.iter().filter_map(|&i| state.track(i)).any(|old| same_country_track(old, track)) { continue; }
            indices.push(index);
            movement.push(row.movement);
            if indices.len() == oryva_platform::catalog::COUNTRY_TRACKS { break; }
        }
        if !indices.is_empty() {
            app.set_country_movement(model(movement));
            app.set_country_updated(country_date(ui, state.charts.russia_updated().unwrap_or_default()));
        }
    }
    if target.kind == ARTIST {
        app.set_artist_loading(false);
        let mut seen = HashSet::new();
        let related = indices.iter().filter_map(|&index| {
            let track = state.track(index)?;
            let album = track.album.as_ref()?;
            if !seen.insert(album.id.clone()) { return None; }
            let mut tile = row(ALBUM, &album.id, &album.title, &track.artists, &track.cover_url);
            tile.cover_slot = state.track_cover_slots.row_data(index).unwrap_or(0);
            Some(tile)
        }).collect();
        app.set_detail_related(model(related));
    }
    app.set_detail_status(if indices.is_empty() { error } else if target.kind == COUNTRY {
        "Available tracks from the saved chart"
    } else { "Tracks from your library" }.into());
    set_tracks(ui, state, indices, &[]);
}

struct CacheJob {
    offline: bool,
    _youtube: Arc<()>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    result: Receiver<(usize, usize)>,
}

impl Drop for CacheJob {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Release);
    }
}

fn cache_playlist(state: &mut State, target: &CollectionRow, offline: bool) -> Option<CacheJob> {
    if !offline && state.desktop.player.preferences.audio_cache_limit_gb == 0 { return None; }
    let owner = state.desktop.account_owner()?.to_owned();
    let catalog = state.catalog.as_ref()?.with_audio_sources(&state.desktop.player.preferences);
    let streaming = state.desktop.audio_cache.clone();
    let limit = state.desktop.player.preferences.download_limit_gb;
    let cache = if offline { state.desktop.downloads.clone()? } else { streaming.clone()? };
    let artwork = state.covers.disk.clone();
    let generation = cache.generation();
    let prefs = &state.desktop.player.preferences;
    let quality = if offline { prefs.download_quality } else { prefs.audio_quality };
    let guard = Arc::new(());
    let load: Box<dyn FnOnce() -> Option<Vec<Track>> + Send> = match target.kind {
        OWNED => {
            let (send, receive) = mpsc::sync_channel(1);
            state.account_commands.as_ref()?.send(crate::account::Command::CachePlaylist(
                owner, target.id.to_string(), send,
            )).ok()?;
            Box::new(move || receive.recv().ok())
        }
        PLAYLIST => {
            let receive = request_collection(state, target, catalog.clone(), Some(&guard));
            Box::new(move || receive.recv().ok()?.ok().map(|collection| collection.tracks))
        }
        _ => return None,
    };
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = cancel.clone();
    let (send, result) = mpsc::sync_channel(1);
    std::thread::Builder::new().name("oryva-playlist-cache".into()).spawn(move || {
        let Some(tracks) = load() else { return };
        let cancelled = || flag.load(std::sync::atomic::Ordering::Acquire) || cache.generation() != generation;
        let mut seen = HashSet::new();
        let mut saved = 0;
        let total = tracks.iter().filter(|t| t.id.starts_with("el:")).map(|t| &t.id).collect::<HashSet<_>>().len();
        for track in tracks {
            if cancelled() { return; }
            if track.id.is_empty() || track.id.starts_with("local:") || track.only_on_device.is_some()
                || track.catalog_unavailable == Some(true) || !seen.insert(track.id.clone()) { continue; }
            if offline {
                if !track.id.starts_with("el:") { continue; }
                match crate::downloads::save_offline(&cache, streaming.as_ref(), &catalog, &track, quality, limit, &flag, generation) {
                    Ok(()) => {
                        saved += 1;
                        if !cancelled() && let Some(disk) = &artwork {
                            crate::covers::save_track_art(disk, &catalog, &track.cover_url);
                        }
                    }
                    Err("Download limit reached") => break,
                    Err(_) => {}
                }
            } else if cache.contains(&track.id, quality) || catalog.download_track_audio_with_quality(&track, quality, &flag)
                .is_ok_and(|(audio, actual)| !cancelled()
                && cache.for_track(&track).put(&track.id, actual, &audio, generation).is_ok()
                && cache.contains(&track.id, actual))
            {
                saved += 1;
                if !cancelled() && let Some(disk) = &artwork {
                    crate::covers::save_track_art(disk, &catalog, &track.cover_url);
                }
            }
        }
        let _ = send.send((saved, if offline { total } else { seen.len() }));
    }).ok()?;
    Some(CacheJob { offline, _youtube: guard, cancel, result })
}

fn expand_discography(ui: &MainWindow, state: &mut State) {
    let app = ui.global::<App>();
    let target = app.get_detail();
    if target.kind != ARTIST || !target.id.starts_with("UC") || state.collections.releases_started { return; }
    let Some(catalog) = state.catalog.clone() else { return };
    let ids: Vec<_> = app.get_detail_related().iter().chain(app.get_artist_singles().iter())
        .filter(|r| ["MPRE", "MPL", "OLAK", "apple-release:"].iter().any(|prefix| r.id.starts_with(prefix)))
        .map(|r| r.id.to_string()).collect();
    if ids.is_empty() { return; }
    let (send, receive) = mpsc::sync_channel(1);
    state.collections.release_tracks = Some(receive);
    state.collections.releases_started = true;
    let name = target.title.to_string();
    let artist = target.id.to_string();
    std::thread::spawn(move || {
        for batch in ids.chunks(4) {
            let rows = std::thread::scope(|scope| {
                let jobs = batch.iter().map(|id| {
                    let catalog = &catalog;
                    let name = &name;
                    let artist = &artist;
                    scope.spawn(move || {
                        if id.starts_with("apple-release:") {
                            return catalog.apple_release_tracks(id, false).unwrap_or_default().into_iter()
                                .filter(|t| t.artist_list.iter().flatten().any(|a|
                                    oryva_platform::catalog::artist_name_matches(&a.name, name))).collect::<Vec<_>>();
                        }
                        catalog.album_with_editions(id, false).into_iter().flat_map(|(album, _)| album.tracks)
                            .filter(|t| t.track.catalog_unavailable != Some(true) && t.track.artists.iter().any(|a|
                                oryva_platform::catalog::canonical_artist_id(&a.id) == artist.as_str()
                                || oryva_platform::catalog::artist_name_matches(&a.name, name)))
                            .map(|t| catalog.oryva_track(t.track)).collect()
                    })
                }).collect::<Vec<_>>();
                jobs.into_iter().filter_map(|job| job.join().ok()).flatten().collect()
            });
            if send.send(rows).is_err() { break; }
        }
    });
}

#[derive(Default)]
pub(super) struct PlayerReleases {
    // Owned by Collections so account changes also discard dates and pending work.
    cache: std::collections::VecDeque<(String, String, bool)>,
    lookup: Option<Receiver<(String, String, bool)>>,
    pending: Option<(String, Option<String>, std::time::Instant)>,
    current: String,
}

fn release_precision(raw: &str) -> u8 {
    let (year, day) = crate::locale::player_release(0, raw);
    if !day.is_empty() { 2 } else { u8::from(!year.is_empty()) }
}

impl PlayerReleases {
    pub(super) fn select(&mut self, ui: &MainWindow, track: Option<&Track>, stored: Option<&Track>) {
        let app = ui.global::<App>();
        self.current = track.map_or_else(String::new, |t| t.id.clone());
        let cached = self.cache.iter().rev().find(|(id, _, _)| id == &self.current);
        let raw = [stored, track].into_iter().flatten().filter_map(|t| t.release_date.as_deref())
            .chain(cached.filter(|(_, _, album)| !album).map(|(_, date, _)| date.as_str()))
            .max_by_key(|s| release_precision(s)).unwrap_or_default();
        let album = [track, stored].into_iter().flatten().filter_map(|t| t.album.as_ref())
            .find(|a| !a.id.is_empty() && a.id != "local").map(|a| a.id.clone());
        let fallback = cached.filter(|(_, _, album)| *album && release_precision(raw) == 0);
        let date = fallback.map_or(raw, |(_, date, _)| date.as_str());
        let (year, day) = crate::locale::player_release(ui.global::<crate::Language>().get_selected() as usize, date);
        self.pending = (day.is_empty() && cached.is_none() && !self.current.is_empty()
            && !self.current.starts_with("local:") && (album.is_some() || self.current.trim_start_matches("yt:").len() == 11))
            .then(|| (self.current.clone(), album, std::time::Instant::now()));
        app.set_release_pending(self.pending.is_some());
        app.set_release_album(fallback.is_some());
        app.set_now_release_year(year);
        app.set_now_release_day(day);
    }

    fn poll(&mut self, ui: &MainWindow, catalog: Option<&Catalog>) {
        let app = ui.global::<App>();
        if let Some(rx) = &self.lookup {
            match rx.try_recv() {
                Ok((id, date, album)) => {
                    self.lookup = None;
                    let (year, day) = crate::locale::player_release(ui.global::<crate::Language>().get_selected() as usize, &date);
                    if id == self.current {
                        self.pending = None;
                        app.set_release_pending(false);
                        if !year.is_empty() && (app.get_now_release_year().is_empty()
                            || (!album && !day.is_empty() && app.get_now_release_day().is_empty())) {
                            app.set_release_album(album);
                            app.set_now_release_year(year);
                            app.set_now_release_day(day);
                        }
                    }
                    if !date.is_empty() {
                        if self.cache.len() >= 512 { self.cache.pop_front(); }
                        self.cache.push_back((id, date, album));
                    }
                }
                Err(TryRecvError::Disconnected) => { self.lookup = None; app.set_release_pending(false); }
                Err(TryRecvError::Empty) => return,
            }
        }
        let Some((_, _, since)) = &self.pending else { return };
        if since.elapsed().as_millis() < 450 && !app.get_player_details() { return; }
        let Some(catalog) = catalog.cloned() else { app.set_release_pending(false); return };
        let (id, album, _) = self.pending.take().unwrap();
        let (tx, rx) = mpsc::channel();
        self.lookup = Some(rx);
        std::thread::spawn(move || {
            let track_date = catalog.track_release_date(&id).ok().flatten().filter(|s| release_precision(s) > 0);
            let album_date = track_date.is_none() && album.is_some();
            let date = track_date.or_else(|| {
                let Details::Album(details) = catalog.details(DetailKind::Album, &album?).ok()? else { return None };
                details.release_date.filter(|s| release_precision(s) > 0)
                    .or_else(|| details.album.year.map(|year| year.to_string()))
            }).unwrap_or_default();
            let _ = tx.send((id, date, album_date));
        });
    }
}

#[cfg(test)]
pub(super) fn check_release_cache(ui: &MainWindow) {
    let app = ui.global::<App>();
    let mut releases = PlayerReleases::default();
    let a = Track { id: "yt:abcdefghijk".into(), ..Default::default() };
    let b = Track { id: "local:b".into(), release_date: Some("1998".into()), ..Default::default() };
    releases.select(ui, Some(&a), None);
    assert!(app.get_release_pending());
    let (tx, rx) = mpsc::channel();
    releases.lookup = Some(rx);
    releases.select(ui, Some(&b), None);
    tx.send((a.id.clone(), "2021-03-05".into(), false)).unwrap();
    releases.poll(ui, None);
    assert_eq!(app.get_now_release_year(), "1998");
    releases.select(ui, Some(&a), None);
    assert_eq!(app.get_now_release_year(), "2021");
    assert!(!app.get_now_release_day().is_empty() && !app.get_release_pending());
    releases.cache.push_back((b.id.clone(), "2022-05-01".into(), true));
    releases.select(ui, Some(&b), None);
    assert_eq!(app.get_now_release_year(), "1998");
    assert!(!app.get_release_album());
}

pub fn poll(ui: &MainWindow, state: &mut State) {
    if !ui.global::<Auth>().get_locked() {
        state.collections.releases.poll(ui, state.catalog.as_ref());
    }
    for i in (0..state.collections.portraits.len()).rev() {
        let result = state.collections.portraits[i].2.try_recv();
        if matches!(result, Err(TryRecvError::Empty)) { continue; }
        let (id, name, _) = state.collections.portraits.swap_remove(i);
        let Ok((url, stat)) = result else { continue };
        let slot = url.as_deref().map_or(0, |url| state.register_cover(url));
        let app = ui.global::<App>();
        for credits in [app.get_now_credits(), app.get_sheet_artists(), app.get_menu_credits()] {
            if let Some((pos, mut credit)) = credits.iter().enumerate().find(|(_, c)| c.id == id && c.title == name) {
                if let Some(url) = &url {
                    credit.cover_slot = slot;
                    credit.cover_url = url.as_str().into();
                }
                credit.subtitle = crate::locale::artist_stat(ui.global::<crate::Language>().get_selected() as usize, stat);
                credits.set_row_data(pos, credit);
            }
        }
        if slot == 0 { continue; }
        let slots = &mut state.collections.portrait_slots;
        if slots.len() >= 128 { slots.pop_front(); }
        slots.push_back((id, name, slot, stat));
    }
    if let Some(job) = &state.collections.cache_job {
        let result = job.result.try_recv();
        if !matches!(result, Err(TryRecvError::Empty)) {
            let offline = job.offline;
            state.collections.cache_job = None;
            let app = ui.global::<App>();
            app.set_cache_busy(false);
            let locale = ui.global::<crate::Language>().get_selected() as usize;
            let message = match result {
                Ok((saved, total)) if total > 0 =>
                    crate::locale::lookup(locale, if offline { "Downloaded {saved} of {total}" } else { "Saved {saved} of {total} tracks to cache" })
                        .replace("{saved}", &saved.to_string()).replace("{total}", &total.to_string()),
                _ => crate::locale::lookup(locale, "Could not save to cache").to_owned(),
            };
            app.set_cache_status(message.into());
            if app.get_page() == 3 { scan_cached_count(state); }
        }
    }
    let mut removed = Vec::new();
    state.collections.cache_removals.retain(|rx| match rx.try_recv() {
        Ok((id, success)) => {
            if success { removed.push(id); }
            else {
                let locale = ui.global::<crate::Language>().get_selected() as usize;
                ui.global::<App>().set_cache_status(crate::locale::lookup(locale, "Could not remove from cache").into());
            }
            false
        }
        Err(TryRecvError::Empty) => true,
        Err(TryRecvError::Disconnected) => false,
    });
    if !removed.is_empty() {
        // A scan started before the deletion must not put the badge back.
        state.collections.cached_scan = None;
        state.collections.cached_revision = None;
        state.collections.indexed_rows = 0;
        for id in &removed { state.collections.cached_ids.remove(id); }
        let app = ui.global::<App>();
        if app.get_page() == 9 && app.get_detail().kind == CACHED {
            let remaining = state.collections.indices.iter().copied()
                .filter(|&i| !state.track(i).is_some_and(|t| removed.contains(&t.id)))
                .collect::<Vec<_>>();
            app.invoke_end_selection();
            if remaining.is_empty() { app.set_detail_status("No playable tracks".into()); }
            set_tracks(ui, state, remaining, &[]);
        }
    }
    if let Some(cache) = &state.desktop.audio_cache
        && state.collections.cached_revision.is_none_or(|(rev, at)| rev != cache.revision() && at.elapsed().as_secs() >= 3)
    {
        scan_cached_count(state);
    }
    if let Some(scan) = &state.collections.cached_scan {
        match scan.try_recv() {
            Ok(ids) => {
                state.collections.cached_scan = None;
                state.collections.cached_count = ids.as_ref().map(|set| set.len() as i32);
                state.collections.cached_ids = ids.unwrap_or_default();
                state.collections.indexed_rows = 0;
                if ui.global::<App>().get_page() == 3 { library_rows(ui, state); }
            }
            Err(TryRecvError::Disconnected) => state.collections.cached_scan = None,
            Err(TryRecvError::Empty) => {}
        }
    }
    let rows = state.track_cover_slots.row_count();
    if state.collections.indexed_rows != rows {
        let mut flags = vec![false; rows];
        for id in &state.collections.cached_ids {
            if let Some(i) = state.index_of(id) && let Some(flag) = flags.get_mut(i) {
                *flag = true;
            }
        }
        ui.global::<App>().set_track_cached(model(flags));
        state.collections.indexed_rows = rows;
    }
    if let Some(request) = &state.collections.country {
        let update = match request.updates.try_recv() {
            Ok(update) => update,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                CountryUpdate::Network(Err("Country mix unavailable".into()))
            }
        };
        if !matches!(update, CountryUpdate::Cached(_, false)) {
            state.collections.country = None;
        }
        let app = ui.global::<App>();
        if app.get_page() != 9 {
            return;
        }
        let Some(target) = state
            .collections
            .current
            .clone()
            .filter(|row| row.kind == COUNTRY)
        else {
            return;
        };
        let (entry, status) = match update {
            CountryUpdate::Cached(tracks, true) => (tracks, ""),
            CountryUpdate::Cached(tracks, false) => (tracks, "Saved mix · refreshing…"),
            CountryUpdate::Network(Ok((entry, MixSource::Search))) => {
                // Search fills gaps but must never become the previous ranked chart.
                state.collections.last_country_mix = Some((target.id.to_string(), entry.clone()));
                (entry, "")
            }
            CountryUpdate::Network(Ok((tracks, MixSource::Chart))) => (tracks, ""),
            CountryUpdate::Network(_) if !state.collections.indices.is_empty() => {
                app.set_detail_status("Saved mix · update unavailable".into());
                return;
            }
            CountryUpdate::Network(Ok((tracks, MixSource::Stale))) => {
                (tracks, "Older provider chart")
            }
            CountryUpdate::Network(Err(error)) => {
                local_detail(ui, state, &target, &error);
                return;
            }
        };
        show_country(ui, state, target, entry, status);
        return;
    }
    if let Some(receiver) = &state.collections.pending_profile {
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err("Profile unavailable".into()),
            Err(TryRecvError::Empty) => return,
        };
        state.collections.pending_profile = None;
        let app = ui.global::<App>();
        if app.get_page() == 9 {
            match result {
                Ok(loaded) => {
                    app.set_public_profile(loaded.into_card(state));
                    app.set_detail_ready(true);
                    app.set_detail_status("".into());
                }
                Err(error) => app.set_detail_status(error.into()),
            }
        }
        return;
    }
    if let Some(rx) = &state.collections.release_tracks {
        let app = ui.global::<App>();
        if app.get_page() != 9 || app.get_detail().kind != ARTIST {
            state.collections.release_tracks = None;
        } else {
            match rx.try_recv() {
                Ok(mut rows) => {
                    if let Some(reference) = state.collections.discography.as_ref().filter(|r| r.mixed) {
                        rows.retain(|t| reference.rank(t).is_some());
                    }
                    append_artist_tracks(ui, state, rows);
                }
                Err(TryRecvError::Disconnected) => state.collections.release_tracks = None,
                Err(TryRecvError::Empty) => {}
            }
        }
    }
    // Merge after the base page is shown; never cache account-specific rows
    // in the artist snapshot or hold up a cached page for a cold connection.
    if state.collections.pending.is_none()
        && let Some((epoch, receiver)) = &state.collections.artist_sources {
        let epoch = *epoch;
        let sources = match receiver.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                state.collections.artist_sources = None;
                let app = ui.global::<App>();
                if app.get_page() == 9 && app.get_detail().kind == ARTIST { app.set_artist_loading(false); }
                return;
            }
            Ok(rows) => rows,
        };
        let app = ui.global::<App>();
        app.set_artist_loading(false);
        if app.get_page() != 9 || app.get_detail().kind != ARTIST
            || !state.catalog.as_ref().is_some_and(|c| c.element.epoch() == epoch) {
            state.collections.artist_sources = None;
            return;
        }
        let name = app.get_detail().title;
        if !state.collections.pending_catalogs.is_empty() {
            let tracks = sources.iter().flat_map(|(_, rows)| rows)
                .filter(|t| t.artists.split(',').next().unwrap_or("").trim() == name.as_str()
                    && t.catalog_unavailable != Some(true) && t.only_on_device.is_none())
                .cloned().collect::<Vec<_>>();
            state.collections.discography = ArtistCatalog::select(&name, &tracks,
                std::mem::take(&mut state.collections.pending_catalogs));
        }
        let mut base = state.collections.indices.iter().filter_map(|&i| state.track(i)).collect::<Vec<_>>();
        if base.is_empty() {
            base.extend(app.get_artist_saved().iter().filter_map(|row| state.track(row.index as usize))
                .filter(|t| t.only_on_device.is_none() && t.catalog_unavailable != Some(true)));
        }
        let (element_id, mut rows) = verified_artist_tracks(&name, &base, sources, state.collections.discography.as_ref());
        if !element_id.is_empty() && let Some(target) = state.collections.current.as_mut()
            && target.element_artist_id.is_empty() {
            target.element_artist_id = element_id.into();
            app.set_detail(target.clone());
            refresh_artist_saved(ui, state);
            if let Some(reference) = state.collections.discography.as_ref().filter(|r| r.mixed) {
                rows.extend(app.get_artist_saved().iter().filter_map(|row| state.track(row.index as usize))
                    .filter(|t| t.catalog_unavailable != Some(true) && t.only_on_device.is_none()
                        && reference.rank(t).is_some()).cloned());
            }
        }
        append_artist_tracks(ui, state, rows);
        return;
    }
    let Some(receiver) = &state.collections.pending else { return };
    let result = match receiver.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Disconnected) => Err("Collection request stopped".into()),
        Err(TryRecvError::Empty) => return,
    };
    state.collections.pending = None;
    state.collections.youtube_request = None;
    if let Ok(page) = &result && let Some(target) = &state.collections.current && target.kind == PLAYLIST {
        let id = target.id.clone();
        state.collections.remember_playlist(&id, page);
    }
    finish(ui, state, result);
}

fn show_country(ui: &MainWindow, state: &mut State, target: CollectionRow, entry: CountryEntry, status: &str) {
    let app = ui.global::<App>();
    app.set_country_updated(country_date(ui, entry.at));
    app.set_country_movement(model(entry.movement));
    finish(ui, state, Ok(Collection {
        artist: ArtistInfo::default(),
        playlist_id: None,
        title: target.title.to_string(),
        subtitle: target.subtitle.to_string(),
        description: String::new(),
        cover_url: target.cover_url.to_string(),
        tracks: entry.tracks,
        related: Vec::new(),
    }));
    app.set_detail_status(status.into());
}

fn append_artist_tracks(ui: &MainWindow, state: &mut State, rows: Vec<Track>) {
    if rows.is_empty() { return; }
    let app = ui.global::<App>();
    let mut indices = state.collections.indices.clone();
    let extra = unique_artist_tracks(indices.iter().filter_map(|&i| state.track(i)), rows);
    if extra.is_empty() { return; }
    let mut titles = app.get_detail_tracks().iter().map(|r| r.title).collect::<Vec<_>>();
    titles.extend(extra.iter().map(|t| SharedString::from(t.title.as_str())));
    let mut plays = app.get_artist_plays().iter().collect::<Vec<_>>();
    let language = ui.global::<crate::Language>().get_selected() as usize;
    plays.extend(extra.iter().map(|track| artist_play_label(track, language)));
    indices.extend(state.register_tracks(extra));
    if let Some(reference) = state.collections.discography.as_ref().filter(|r| r.mixed)
        && app.get_selection_scope() != 9 && plays.len() == indices.len() && titles.len() == indices.len() {
        let mut order: Vec<_> = (0..indices.len()).collect();
        order.sort_by_cached_key(|&i| state.track(indices[i]).and_then(|t| reference.rank(t)).unwrap_or(usize::MAX));
        indices = order.iter().map(|&i| indices[i]).collect();
        titles = order.iter().map(|&i| titles[i].clone()).collect();
        plays = order.iter().map(|&i| plays[i].clone()).collect();
    }
    app.set_artist_plays(model(plays));
    app.set_detail_ready(true);
    app.set_detail_status("".into());
    set_tracks(ui, state, indices, &titles);
    supplement_singles(ui, state);
}

pub(super) fn duration(state: &State, indices: &[usize]) -> i32 {
    let ms = indices.iter().filter_map(|&index| state.track(index))
        .map(|track| track.duration_ms).sum::<f64>();
    (ms / 1000.0) as i32
}

fn set_tracks(ui: &MainWindow, state: &mut State, indices: Vec<usize>, artist_titles: &[slint::SharedString]) {
    let app = ui.global::<App>();
    let target = app.get_detail();
    app.set_detail_context(match target.kind {
        ALBUM => format!("album:{}", target.id),
        ARTIST => format!("artist:{}", target.id),
        COUNTRY => format!("playlist:country-mix-{}", target.id),
        _ => format!("playlist:{}", target.id),
    }.into());
    app.set_detail_duration(duration(state, &indices));
    if target.kind == ARTIST {
        for (&index, title) in indices.iter().zip(artist_titles) {
            if let Some(track) = state.remote_tracks.get_mut(&index)
                && !title.is_empty() && title.as_str() != track.id && title.as_str() != track.title
                && !crate::prefer_cyrillic(title.as_str(), &track.title) {
                track.title = title.to_string();
            }
        }
        let search = ui.get_search_model();
        for (pos, mut row) in search.iter().enumerate() {
            if let Some(track) = state.remote_tracks.get(&(row.index as usize))
                && track.title != row.title.as_str() {
                row.title = track.title.as_str().into();
                search.set_row_data(pos, row);
            }
        }
        refresh_artist_saved(ui, state);
        if let Some(files) = &state.desktop.downloads {
            app.set_artist_downloaded(model(indices.iter().map(|&i| state.track(i).is_some_and(|t|
                crate::downloads::QUALITIES.into_iter().any(|q| files.contains(&t.id, q)))).collect()));
        }
    }
    app.set_detail_tracks(model(indices.iter().map(|&index| {
        let mut row = state.track_row(index);
        if state.track(index).is_some_and(|t| t.catalog_unavailable == Some(true)) { row.index = -1; }
        row
    }).collect()));
    state.collections.indices = indices;
    filter_detail(ui, state);
}

fn playback_track(track: &Track, index: usize, row: Option<crate::TrackRow>) -> Track {
    let mut track = track.clone();
    // A row may have been refreshed since the queue selection was built.
    if let Some(row) = row && row.index == index as i32 && !row.title.is_empty() && row.title != track.title.as_str() {
        track.title = row.title.to_string();
    }
    track
}

#[test]
fn artist_playback_keeps_visible_title_for_the_same_recording() {
    let track = Track { title: "Plach`, Detka!".into(), ..Default::default() };
    let row = crate::TrackRow { index: 7, title: "Плачь, детка!".into(), ..Default::default() };
    assert_eq!(playback_track(&track, 7, Some(row.clone())).title, "Плачь, детка!");
    assert_eq!(playback_track(&track, 8, Some(row)).title, "Plach`, Detka!");
}

fn filter_detail(ui: &MainWindow, state: &mut State) {
    let app = ui.global::<App>();
    let query = crate::track_search::Query::new(&app.get_detail_query());
    let indices = &state.collections.indices;
    let mut order: Vec<_> = (0..indices.len()).collect();
    let track = |i: usize| state.track(indices[i]);
    crate::track_search::sort(&mut order, app.get_detail_sort(), track,
        |i| state.collections.dates.get(i).copied().flatten());
    let mut matches = Vec::new();
    let mut marks = Vec::new();
    let mut first = -1;
    for &pos in &order {
        let Some(t) = track(pos).filter(|t| query.matches(t)) else { continue };
        if first < 0 && t.only_on_device.is_none() && t.catalog_unavailable != Some(true) { first = pos as i32; }
        matches.push(pos as i32);
        if query.is_active() { marks.push(query.marks(t)); }
    }
    app.set_detail_matches(model(matches));
    app.set_detail_marks(model(marks));
    app.set_detail_first_match(first);
    state.collections.order = order;
}

// Search only projects the visible rows. Playback and queue actions operate
// on the complete, ordered snapshot, including repeated track occurrences.
fn matching_positions(rows: ModelRc<crate::TrackRow>, text: SharedString) -> ModelRc<i32> {
    let query = crate::track_search::Query::new(&text);
    model(rows.iter().enumerate().filter_map(|(position, row)| {
        query.matches_row(&row).then_some(position as i32)
    }).collect())
}

#[derive(Clone, Copy)]
enum CollectionAction { Play, Shuffle, Enqueue }

fn collection_action(ui: &MainWindow, state: &mut State, action: CollectionAction) {
    let app = ui.global::<App>();
    let (rows, context) = match app.get_page() {
        6 => (app.get_mix_tracks(), app.get_mix_context()),
        9 => (app.get_detail_tracks(), app.get_detail_context()),
        _ => return,
    };
    if context.is_empty() || rows.row_count() == 0 { return; }
    let indices: Vec<_> = if app.get_page() == 9 {
        state.collections.ordered_indices(|_| true)
            .filter(|&i| state.track(i).is_some_and(|t| t.catalog_unavailable != Some(true))).collect()
    } else {
        rows.iter().filter_map(|row| usize::try_from(row.index).ok()).collect()
    };
    if indices.is_empty() { return; }
    match action {
        CollectionAction::Play if state.mirror.is_none() && state.desktop.player.queue().context() == Some(context.as_str()) => {
            state.desktop.toggle();
        }
        CollectionAction::Play => state.play_catalog(&indices, 0, &context),
        CollectionAction::Shuffle => {
            let tracks = indices.iter().filter_map(|&index| state.track(index).cloned()).collect();
            state.shuffle_selection(tracks, &context);
        }
        CollectionAction::Enqueue => state.enqueue(&indices, false),
    }
    publish_player(ui, state);
}

fn artist_play_label(track: &Track, language: usize) -> SharedString {
    track.plays.or_else(|| (track.id.starts_with("sc:") || track.id.starts_with("au:"))
        .then_some(track.play_count)).filter(|n| *n > 0.)
        .map(|n| crate::locale::artist_plays(language, n)).unwrap_or_default()
}

fn verified_artist_tracks(name: &str, base: &[&Track], sources: Vec<(String, Vec<Track>)>, reference: Option<&ArtistCatalog>) -> (String, Vec<Track>) {
    use oryva_platform::catalog::{artist_name_matches, same_artist_recording};
    let mut linked = String::new();
    let mut extra = Vec::new();
    for (element_id, rows) in sources {
        // A search response can contain several unrelated accounts with the
        // same display name. Require a shared recording for each account.
        let mut groups = std::collections::BTreeMap::<String, Vec<Track>>::new();
        for track in rows {
            let primary = track.artist_list.iter().flatten().next();
            let credit = primary.map(|a| a.name.as_str()).unwrap_or_else(|| track.artists.split(',').next().unwrap_or_default());
            if !artist_name_matches(name, credit) { continue; }
            if track.catalog_unavailable == Some(true) || track.only_on_device.is_some() { continue; }
            let Some(id) = primary.and_then(|a| a.id.as_ref())
                .filter(|id| !id.is_empty() && *id != "unknown").or(track.artist_id.as_ref())
                .filter(|id| !id.is_empty() && *id != "unknown") else {
                    if element_id.is_empty() && reference.is_some_and(|r| r.rank(&track).is_some()) {
                        extra.push(track);
                    }
                    continue;
                };
            if !element_id.is_empty() && *id != element_id { continue; }
            groups.entry(id.clone()).or_default().push(track);
        }
        for (id, mut tracks) in groups {
            let overlap = !reference.is_some_and(|r| r.mixed)
                && tracks.iter().any(|t| base.iter().any(|b| same_artist_recording(b, t)));
            if !overlap || reference.is_some_and(|r| r.mixed) {
                tracks.retain(|t| reference.is_some_and(|r| r.rank(t).is_some()));
            }
            if tracks.is_empty() { continue; }
            if id.starts_with("el_artist:") { linked = id; }
            extra.extend(tracks);
        }
    }
    extra.sort_by(|a, b| b.plays.unwrap_or(b.play_count).total_cmp(&a.plays.unwrap_or(a.play_count)));
    (linked, extra)
}

#[test]
fn artist_supplements_require_a_shared_recording_per_provider_account() {
    let song = |id: &str, artist: &str, title: &str| Track {
        id: id.into(), artist_id: Some(artist.into()), artists: "Fixture".into(),
        title: title.into(), duration_ms: 180_000., ..Default::default()
    };
    let base = song("video", "UC1", "Anchor");
    let rows = vec![
        song("el:1", "el_artist:7", "Anchor"),
        song("el:2", "el_artist:8", "Unrelated"),
        song("el:3", "el_artist:7", "Another"),
        song("el:4", "el_artist:8", "Anchor (Live)"),
    ];
    let (id, tracks) = verified_artist_tracks("Fixture", &[&base], vec![(String::new(), rows)], None);
    assert_eq!(id, "el_artist:7");
    let extra = unique_artist_tracks([&base].into_iter(), tracks);
    assert_eq!(extra.len(), 1);
    assert_eq!(extra[0].title, "Another");
}

fn unique_artist_tracks<'a>(existing: impl Iterator<Item=&'a Track>, rows: Vec<Track>) -> Vec<Track> {
    use oryva_platform::catalog::{release_key, same_artist_recording};
    let mut ids = HashSet::new();
    let mut titles = std::collections::HashMap::<String, Vec<&Track>>::new();
    let mut keep = Vec::with_capacity(rows.len());
    for (new, track) in existing.map(|t| (false,t)).chain(rows.iter().map(|t| (true,t))) {
        let peers = titles.entry(release_key(&track.title)).or_default();
        let unique = ids.insert(track.id.as_str()) && !peers.iter().any(|old| same_artist_recording(old, track));
        if unique { peers.push(track); }
        if new { keep.push(unique); }
    }
    rows.into_iter().zip(keep).filter_map(|(t, keep)| keep.then_some(t)).collect()
}

fn supplement_singles(ui: &MainWindow, state: &State) {
    use oryva_platform::catalog::release_key;
    let app = ui.global::<App>();
    let mut titles = app.get_artist_singles().iter().chain(app.get_detail_related().iter())
        .map(|r| release_key(&r.title)).collect::<HashSet<_>>();
    let tracks = state.collections.indices.iter().filter_map(|&i| {
        let t = state.track(i)?;
        if !["el:", "sc:", "au:"].iter().any(|prefix| t.id.starts_with(prefix))
            && !app.get_detail().id.starts_with("el_artist:") { return None; }
        let title = release_key(&t.title);
        if t.album.as_ref().is_some_and(|album| !album.title.is_empty() && release_key(&album.title) != title) { return None; }
        titles.insert(title).then(|| state.track_row(i))
    }).collect();
    app.set_artist_single_tracks(model(tracks));
}

fn album_recording(row: &Track, candidate: &Track) -> bool {
    candidate.catalog_unavailable != Some(true) && candidate.only_on_device.is_none()
        && !candidate.id.is_empty() && !candidate.id.starts_with("local:")
        && candidate.duration_ms > 0. && row.duration_ms > 0.
        && oryva_platform::catalog::same_artist_recording(row, candidate)
}

#[test]
fn album_recovery_requires_available_matching_audio() {
    let row = Track { id: "unavailable:1".into(), artists: "Singer".into(), title: "Song".into(),
        duration_ms: 200000., catalog_unavailable: Some(true), ..Default::default() };
    let mut track = Track { id: "el:1".into(), catalog_unavailable: None, ..row.clone() };
    assert!(album_recording(&row, &track));
    track.title.push_str(" (Live)");
    assert!(!album_recording(&row, &track));
    assert!(!album_recording(&row, &row));
}

fn finish(ui: &MainWindow, state: &mut State, result: Result<Collection, String>) {
    if ui.global::<App>().get_page() != 9 { return; }
    let Some(mut target) = state.collections.current.clone() else { return };
    let app = ui.global::<App>();
    app.set_collection_loading(false);
    match result {
        Ok(mut collection) => {
            if target.kind == ALBUM && target.id.starts_with("apple-release:") {
                let missing = collection.tracks.iter_mut().filter(|t| t.catalog_unavailable == Some(true));
                for row in missing {
                    if let Some(saved) = state.liked_rows().filter_map(|i| state.track(i))
                        .find(|t| (row.duration_ms - t.duration_ms).abs() <= 4000. && album_recording(row, t)) {
                        *row = saved.clone();
                    }
                }
            }
            if target.kind == ARTIST {
                state.collections.pending_catalogs = std::mem::take(&mut collection.artist.pending_catalogs);
                if !collection.artist.linked_element.is_empty() {
                    target.element_artist_id = collection.artist.linked_element.as_str().into();
                }
                let mut identity = target.clone();
                if let Some(id) = &collection.playlist_id { identity.id = id.as_str().into(); }
                identity.title = collection.title.as_str().into();
                collection.tracks.retain(|track| artist_match(track, &identity)
                    || (collection.artist.discography.as_ref().is_some_and(|r| r.rank(track).is_some())
                        && track.artists.split(',').any(|name| oryva_platform::catalog::artist_name_matches(&identity.title, name)))
                    || (identity.id.starts_with("UC") && track.artist_list.iter().flatten()
                        .any(|a| oryva_platform::catalog::artist_name_matches(&identity.title, &a.name))));
                if let Some(reference) = &collection.artist.discography {
                    if reference.mixed {
                        if !collection.artist.fallback.is_empty() {
                            target.cover_url = Default::default();
                            target.cover_slot = 0;
                        }
                        collection.tracks.retain(|t| reference.rank(t).is_some());
                        use oryva_platform::catalog::release_key;
                        let albums = collection.tracks.iter().filter_map(|t| t.album.as_ref())
                            .filter(|a| !a.id.is_empty()).map(|a| a.id.as_str()).collect::<HashSet<_>>();
                        let titles = collection.tracks.iter().map(|t| release_key(&t.title))
                            .chain(collection.tracks.iter().filter_map(|t| t.album.as_ref()).map(|a| release_key(&a.title)))
                            .filter(|key| !key.is_empty()).collect::<HashSet<_>>();
                        for shelf in &mut collection.artist.releases {
                            shelf.retain(|r| albums.contains(r.id.as_str()) || titles.contains(&release_key(&r.title)));
                        }
                    }
                    state.collections.discography = Some(reference.clone());
                    let missing = reference.missing(&collection.tracks);
                    let evidence = reference.clone();
                    if !missing.is_empty() && let Some(catalog) = state.catalog.clone()
                        && let Some((epoch, previous)) = state.collections.artist_sources.take() {
                        let (send, receive) = mpsc::sync_channel(1);
                        state.collections.artist_sources = Some((epoch, receive));
                        let name = collection.title.clone();
                        std::thread::spawn(move || {
                            let sources = previous.recv().unwrap_or_default();
                            if send.send(sources).is_err() { return; }
                            for title in missing {
                                if catalog.element.epoch() != epoch { return; }
                                let mut found = Vec::new();
                                let query = format!("{name} {title}");
                                let wanted = |t: &Track| evidence.rank(t).is_some()
                                    && oryva_platform::catalog::release_key(&t.title) == oryva_platform::catalog::release_key(&title);
                                if catalog.element.connected() && let Ok(rows) = catalog.element.search(&query, catalog.element.revision()) {
                                    found.extend(rows.into_iter().filter(wanted));
                                }
                                if !found.iter().any(wanted) && let Ok(rows) = catalog.recording_candidates(&query, "track", &title, &name) {
                                    found.extend(rows.into_iter().filter(wanted));
                                }
                                if send.send(vec![(String::new(), found)]).is_err() { return; }
                            }
                        });
                    }
                }
                let releases = collection.artist.releases.iter().flatten()
                    .filter(|r| !r.id.is_empty()).map(|r| r.id.as_str()).collect::<HashSet<_>>();
                collection.tracks.sort_by_cached_key(|t| {
                    let primary = t.artist_list.iter().flatten().next();
                    let name = primary.map(|a| a.name.as_str()).unwrap_or_else(|| t.artists.split(',').next().unwrap_or_default());
                    let guest = !oryva_platform::catalog::artist_name_matches(&identity.title, name);
                    let on_release = t.album.as_ref().is_some_and(|a| releases.contains(a.id.as_str()));
                    if identity.id.starts_with("UC") && !collection.artist.discography.as_ref().is_some_and(|r| r.mixed) {
                        return (0, false, false);
                    }
                    let rank = collection.artist.discography.as_ref().and_then(|r| r.rank(t)).unwrap_or(usize::MAX);
                    (rank, guest, !on_release)
                });
                collection.tracks = unique_artist_tracks(std::iter::empty(), collection.tracks);
            }
            if target.kind == ARTIST && target.artist_origin_id.is_empty() && target.apple_artist_link.is_empty()
                && collection.artist.warning.is_empty() && collection.artist.linked_element.is_empty() && !target.id.starts_with("el_artist:")
                && !collection.playlist_id.as_deref().is_some_and(|id| id.starts_with("el_artist:")) {
                let id = collection.playlist_id.clone().unwrap_or_else(|| target.id.to_string());
                if !state.collections.last_artist.as_ref().is_some_and(|(at, key, _)| key == &id && at.elapsed().as_secs() < 180) {
                    state.collections.last_artist = Some((std::time::Instant::now(), id, collection.clone()));
                }
            }
            // Merge only after caching the public page. Never put personal
            // recordings into the reusable snapshot.
            if target.kind == ARTIST && let Some(reference) = collection.artist.discography.as_ref().filter(|r| r.mixed) {
                let saved = state.liked_rows().filter_map(|i| state.track(i))
                    .filter(|t| t.catalog_unavailable != Some(true) && t.only_on_device.is_none()
                        && reference.rank(t).is_some() && artist_match(t, &target)).cloned().collect();
                let extra = unique_artist_tracks(collection.tracks.iter(), saved);
                collection.tracks.extend(extra);
                collection.tracks.sort_by_cached_key(|t| reference.rank(t).unwrap_or(usize::MAX));
            }
            for track in &mut collection.tracks { state.recover_artwork(track); }
            state.collections.dates = collection.tracks.iter()
                .map(|t| crate::track_search::timestamp(t.playlist_added_at.as_ref())).collect();
            if matches!(target.kind, PLAYLIST | CACHED) {
                target.artwork = model(crate::account::artwork_slots(state, collection.tracks.iter()));
                if collection.cover_url.is_empty() && target.artwork.row_count() > 0 {
                    target.cover_slot = 0;
                    target.cover_url = collection.tracks.iter().find(|t| !t.id.starts_with("local:") && !t.cover_url.is_empty())
                        .map_or_else(Default::default, |t| t.cover_url.as_str().into());
                }
            }
            if let Some(id) = collection.playlist_id { target.id = id.into(); }
            target.title = collection.title.into();
            if !collection.subtitle.is_empty() || target.kind == ARTIST { target.subtitle = collection.subtitle.into(); }
            let keep_portrait = ui.get_mobile() && target.kind == ARTIST && target.cover_slot > 0;
            if !collection.cover_url.is_empty() && !keep_portrait {
                target.cover_slot = state.register_cover(&collection.cover_url);
                target.cover_url = collection.cover_url.into();
            }
            if target.kind == ARTIST {
                app.set_artist_loading(state.collections.artist_sources.is_some());
                // A previously registered search result may not have public
                // play counts. Use this page's metadata, not library history.
                let language = ui.global::<crate::Language>().get_selected() as usize;
                if let Some(stat) = ArtistStat::monthly(&target.subtitle) {
                    target.subtitle = crate::locale::artist_stat(language, Some(stat));
                }
                app.set_artist_plays(model(collection.tracks.iter().map(|track| artist_play_label(track, language)).collect()));
                app.set_artist_verified(collection.artist.verified);
                if !keep_portrait && target.cover_url.is_empty() && !collection.artist.fallback.is_empty() {
                    target.cover_url = collection.artist.fallback.clone().into();
                    target.cover_slot = state.register_cover(&target.cover_url);
                }
                let banner = artist_banner_slot(state, &target, ui.get_mobile());
                app.set_artist_banner(banner);
                if (!ui.get_mobile() || banner == 0)
                    && let Some(page) = collection.artist.discography.as_ref().and_then(|d| d.apple_page.as_deref()) {
                    app.set_artist_photo(banner_slot(state, &format!("apple-artist:{page}")));
                    if ui.get_mobile() {
                        target.cover_slot = state.register_cover(&format!("apple-artist:{page}"));
                    }
                }
            }
            app.set_detail(target.clone());
            state.collections.current = Some(target.clone());
            app.set_detail_pinned(is_pinned(state, &target));
            update_saved_status(ui, state);
            if target.kind == ARTIST {
                let (bio, sources) = artist_bio(&collection.description);
                app.set_detail_description(bio.into());
                app.set_artist_sources(ModelRc::new(VecModel::from(sources)));
            } else {
                app.set_detail_description(collection.description.into());
            }
            app.set_detail_ready(true);
            app.set_detail_status(if collection.tracks.is_empty() { "No results found" }
                else if collection.tracks.iter().all(|t| t.catalog_unavailable == Some(true)) { "No playable tracks" }
                else { "" }.into());
            let artist_titles = if target.kind == ARTIST {
                collection.tracks.iter().map(|t| t.title.as_str().into()).collect::<Vec<_>>()
            } else { Vec::new() };
            let indices = state.register_tracks(collection.tracks);
            set_tracks(ui, state, indices, &artist_titles);
            let mut rows = search_rows(state, collection.related);
            if target.kind == ARTIST {
                // The initial tracks can omit entire releases from the matched Apple artist.
                ArtistCatalog::merge_releases(&mut collection.artist.releases, collection.artist.confirmed_releases);
                let [albums, singles] = collection.artist.releases;
                let mut seen = HashSet::new();
                let language = ui.global::<crate::Language>().get_selected() as usize;
                rows.extend(release_rows(state, albums, &mut seen, language, false));
                app.set_artist_singles(model(release_rows(state, singles, &mut seen, language, true)));
                if !collection.artist.warning.is_empty() { app.set_detail_status(collection.artist.warning.into()); }
            }
            app.set_detail_related(model(rows));
            if target.kind == ARTIST {
                supplement_singles(ui, state);
                if state.collections.indices.len() < 30 { expand_discography(ui, state); }
            }
        }
        Err(error) => local_detail(ui, state, &target, &error),
    }
}

// Keep attribution accessible separately from the artist introduction.
fn source_url(token: &str) -> Option<url::Url> {
    if token.trim_end_matches([')', ']', '>', ',', ';']).ends_with("...")
        || token.contains('…') { return None; }
    let token = token.trim_start_matches(['(', '[', '<']).trim_end_matches([']', '>', ',', '.', ';']);
    let token = if token.matches(')').count() > token.matches('(').count() {
        token.strip_suffix(')').unwrap_or(token)
    } else { token };
    let mut url = if token.starts_with("www.") {
        url::Url::parse(&format!("https://{token}")).ok()?
    } else if token.starts_with("http://") || token.starts_with("https://") {
        url::Url::parse(token).ok()?
    } else { return None };
    if matches!(url.host_str(), Some("www.youtube.com" | "youtube.com" | "music.youtube.com"))
        && url.path() == "/redirect" {
        let (_, target) = url.query_pairs().find(|(key, _)| key == "q")?;
        url = url::Url::parse(&target).ok()?;
    }
    (matches!(url.scheme(), "http" | "https") && url.has_host()
        && url.username().is_empty() && url.password().is_none()).then_some(url)
}

fn artist_bio(raw: &str) -> (String, Vec<crate::ArtistSource>) {
    let mut body = Vec::new();
    let mut sources = Vec::new();
    for line in raw.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let lower = line.to_lowercase();
        let credit = ["source:", "источник:", "джерело:", "извор:", "fuente:", "quelle:", "источники:"]
            .iter().any(|label| lower.starts_with(label))
            || lower.contains("creative commons") || lower.contains("creativecommons.org")
            || lower.starts_with("©") || lower.starts_with("℗");
        let mut words = Vec::new();
        for word in line.split_whitespace() {
            if let Some(url) = source_url(word) {
                let host = url.host_str().unwrap_or_default();
                let title = if credit && !words.is_empty() {
                    let label = words.join(" ");
                    words.clear();
                    format!("{label} · {host}")
                } else { word.trim_matches(['(', ')', '[', ']', '<', '>']).to_owned() };
                sources.push(crate::ArtistSource { title: title.into(), url: url.as_str().into() });
            } else {
                words.push(word);
            }
        }
        if !words.is_empty() {
            if credit {
                sources.push(crate::ArtistSource { title: words.join(" ").into(), ..Default::default() });
            } else { body.push(words.join(" ")); }
        }
    }
    (body.join("\n"), sources)
}

#[test]
fn artist_bio_separates_credit_and_links() {
    let (body, sources) = artist_bio("Артист и автор.\n\nИсточник: Wikipedia (https://ru.wikipedia.org/wiki/Test)\nCreative Commons BY-SA 3.0\nhttps://example.org");
    assert_eq!(body, "Артист и автор.");
    assert!(sources[0].title.contains("Wikipedia"));
    assert_eq!(sources[0].url, "https://ru.wikipedia.org/wiki/Test");
    assert!(sources[1].title.contains("BY-SA") && sources[1].url.is_empty());
    assert_eq!(sources[2].url, "https://example.org/");
    assert_eq!(source_url("(https://example.org/Foo_(bar)).").unwrap().path(), "/Foo_(bar)");
    assert_eq!(source_url("https://www.youtube.com/redirect?q=https%3A%2F%2Fexample.org").unwrap().as_str(), "https://example.org/");
    for bad in ["javascript:alert(1)", "file:///etc/passwd", "https://user@evil.test/", "https://youtube.com/redirect?q=file:///x", "https://example.org/cut..."] {
        assert!(source_url(bad).is_none());
    }
    assert_eq!(artist_bio("First line\nSecond line").0, "First line\nSecond line");
}

fn portrait_url_ok(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase().replace(['_', '-'], "");
    !lower.is_empty() && !["defaultavatar", "defaultartwork", "defaultprofile", "defaultuser"]
        .iter().any(|marker| lower.contains(marker))
}

pub(super) fn portrait_url(catalog: &Catalog, id: &str, name: &str) -> Option<String> {
    catalog.artist_image(id).filter(|url| portrait_url_ok(url)).or_else(|| search_portrait(catalog, id, name))
}

fn search_portrait(catalog: &Catalog, id: &str, name: &str) -> Option<String> {
    let rows = catalog.search_typed_collections(name, "artist").ok()?;
    Some(catalog.media_url(&searched_portrait(id, name, rows)?))
}

fn searched_portrait(id: &str, name: &str, rows: Vec<SearchResult>) -> Option<String> {
    let normalize = |s: &str| s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let expected = normalize(name);
    let mut matched_id = None;
    let mut by_name = None;
    let mut ambiguous = false;
    for row in rows {
        let SearchResult::Artist(artist) = row else { continue };
        let url = artist.cover.and_then(|c| Some(c.url).filter(|url| portrait_url_ok(url))
            .or_else(|| c.fallback_url.filter(|url| portrait_url_ok(url))));
        if !id.is_empty() && artist.id == id && url.is_some() { return url; }
        if expected.is_empty() || normalize(&artist.name) != expected { continue; }
        if matched_id.as_ref().is_some_and(|prev| prev != &artist.id) { ambiguous = true; }
        matched_id = Some(artist.id);
        by_name = by_name.or(url);
    }
    if ambiguous { None } else { by_name }
}

#[test]
fn player_portraits_resolve_missing_and_stale_ids_without_guessing_namesakes() {
    use oryva_core::catalog::{Artist, Cover};
    let entry = |id: &str, url: &str| SearchResult::Artist(Artist {
        id: id.into(), name: "Bad-Curt".into(),
        cover: Some(Cover { url: url.into(), width: 64., height: 64., fallback_url: None }),
    });
    for id in ["", "stale"] {
        assert_eq!(searched_portrait(id, "badCurt", vec![entry("a", "/a")]).as_deref(), Some("/a"));
        assert!(searched_portrait(id, "badCurt", vec![entry("a", "/a"), entry("b", "/b")]).is_none());
    }
    assert_eq!(searched_portrait("b", "badCurt", vec![entry("a", "/a"), entry("b", "/b")]).as_deref(), Some("/b"));
    assert!(searched_portrait("a", "badCurt", vec![entry("a", "/default_avatar.jpg")]).is_none());
    let mut fallback = entry("a", "/default_avatar.jpg");
    if let SearchResult::Artist(artist) = &mut fallback {
        artist.cover.as_mut().unwrap().fallback_url = Some("/portrait".into());
    }
    assert_eq!(searched_portrait("a", "badCurt", vec![fallback]).as_deref(), Some("/portrait"));
    assert!(searched_portrait("", "Other", vec![entry("a", "/a")]).is_none());
}

type Portrait = (Option<String>, Option<ArtistStat>);

fn cached_portrait(disk: Option<&ArtworkCache>, id: &str, name: &str, fetch: impl FnOnce() -> Portrait) -> Portrait {
    let Some(disk) = disk else { return fetch() };
    let key = format!("artist-portrait-v1:{}:{id}:{name}", id.len());
    if let Some(bytes) = disk.read(&key, std::time::Duration::from_secs(86400))
        && let Ok((Some(url), stat)) = serde_json::from_slice::<Portrait>(&bytes)
        && portrait_url_ok(&url) {
        return (Some(url), stat);
    }
    let result = fetch();
    if result.0.is_some() && let Ok(bytes) = serde_json::to_vec(&result) {
        let _ = disk.store(&key, &bytes);
    }
    result
}

#[test]
fn portrait_mapping_survives_reopen_and_stays_with_its_account() {
    let root = tempfile::tempdir().unwrap();
    let disk = |owner| ArtworkCache::new(root.path(), owner);
    let photo = (Some("https://example.org/a.jpg".to_owned()), None);
    cached_portrait(Some(&disk("a")), "uc1", "Artist", || photo.clone());
    assert_eq!(cached_portrait(Some(&disk("a")), "uc1", "Artist", || panic!("duplicate download")), photo);
    assert_eq!(cached_portrait(Some(&disk("b")), "uc1", "Artist", || (None, None)), (None, None));
}

impl Collections {
    pub(super) fn load_portraits(&mut self, catalog: Option<Catalog>, disk: Option<&ArtworkCache>, credits: &mut [CollectionRow], language: usize) {
        let Some(catalog) = catalog else { return };
        let mut missing = Vec::new();
        for credit in credits {
            if credit.title.trim().is_empty() { continue; }
            if let Some((_, _, slot, stat)) = self.portrait_slots.iter().rev()
                .find(|(id, name, ..)| id == &credit.id && name == &credit.title) {
                if credit.cover_slot == 0 { credit.cover_slot = *slot; }
                credit.subtitle = crate::locale::artist_stat(language, *stat);
            } else if (credit.cover_slot == 0 || credit.id.starts_with("UC"))
                && !self.portraits.iter().any(|(id, name, _)| id == &credit.id && name == &credit.title) {
                let (tx, rx) = mpsc::channel();
                self.portraits.push((credit.id.clone(), credit.title.clone(), rx));
                missing.push((credit.id.to_string(), credit.title.to_string(), tx));
            }
        }
        if missing.is_empty() { return; }
        let disk = disk.cloned();
        std::thread::spawn(move || {
            for (id, name, tx) in missing {
                let (url, stat) = cached_portrait(disk.as_ref(), &id, &name, || {
                    let (image, stat) = catalog.artist_preview(&id);
                    (image.filter(|url| portrait_url_ok(url)).or_else(|| search_portrait(&catalog, &id, &name)), stat)
                });
                if url.is_some() || stat.is_some() { let _ = tx.send((url, stat)); }
            }
        });
    }
}

fn artist_link(track: &Track, id: &str, name: &str) -> CollectionRow {
    let mut link = row(ARTIST, oryva_platform::catalog::canonical_artist_id(id), name, "", "");
    if !track.id.starts_with("local:") { link.artist_origin_id = track.id.as_str().into(); }
    link
}

#[test]
fn alternate_channel_uses_verified_profile_and_counts_saved_tracks() {
    let song = Track { id: "track".into(), artist_id: Some("UCUI0ixoWAsDIUVPKWtTG5Uw".into()),
        artists: "ЕГОР КРИД".into(), ..Default::default() };
    let credit = &player_credits(&song)[0];
    assert_eq!(credit.id, "UCOgp3uaMmy3uwNh78rtqHNA");
    assert!(artist_match(&song, credit));
}

pub(super) fn player_credits(track: &Track) -> Vec<CollectionRow> {
    if track.artist_list.as_ref().is_some_and(|a| a.len() == 1 && (a[0].name.contains(',') || track.artists.contains(','))) {
        let mut split = track.clone();
        split.separate_artists();
        if split.artist_list.as_ref().is_some_and(|a| a.len() > 1) { return player_credits(&split); }
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |name: &str, id: Option<&str>| {
        let id = id.filter(|id| !id.is_empty() && *id != "unknown");
        let mut push = |part: &str, first: bool| {
            let part = part.trim();
            if part.is_empty() || !seen.insert(part.to_lowercase()) { return; }
            let fallback = if rows.is_empty() { track.artist_id.as_deref().filter(|id| *id != "unknown") } else { None };
            let target = if first { id.or(fallback) } else { None };
            rows.push(artist_link(track, target.unwrap_or_default(), part));
        };
        if name.contains(',') && track.artist_list.as_ref().is_some_and(|list| list.len() > 1) {
            // A structured credit can itself be a band name. Only strip a
            // trailing guest if the provider also lists them separately.
            let group = name.rsplit_once(',').filter(|(_, guest)| track.artist_list.iter().flatten()
                .any(|artist| artist.name.trim().eq_ignore_ascii_case(guest.trim())))
                .map_or(name, |(group, _)| group);
            push(group, true);
        } else if name.contains(',') {
            for (i, part) in name.split(',').enumerate() { push(part, i == 0); }
        } else if id.is_some() {
            push(name, true);
        } else {
            let words: Vec<_> = name.split_whitespace().collect();
            let mut start = 0;
            for (i, word) in words.iter().enumerate() {
                if i > start && i + 1 < words.len()
                    && matches!(word.to_ascii_lowercase().as_str(), "×" | "x" | "feat" | "feat." | "ft" | "ft." | "featuring")
                {
                    push(&words[start..i].join(" "), start == 0);
                    start = i + 1;
                }
            }
            push(&words[start..].join(" "), start == 0);
        }
    };
    if let Some(credits) = track.artist_list.as_ref().filter(|list| !list.is_empty()) {
        for credit in credits { add(&credit.name, credit.id.as_deref()); }
    } else {
        add(&track.artists, track.artist_id.as_deref());
    }
    rows
}

pub(super) fn playback_credits(track: &Track, stored: Option<&Track>) -> Vec<CollectionRow> {
    let queued = player_credits(track);
    let Some(stored) = stored.filter(|s| s.id == track.id) else { return queued };
    let catalog = player_credits(stored);
    if catalog.len() > queued.len() { catalog } else { queued }
}

pub(super) fn card_credits(track: &Track) -> ModelRc<CollectionRow> {
    if let Some(artists) = track.artist_list.as_ref().filter(|list| !list.is_empty()) {
        if artists.len() == 1 {
            let rows = player_credits(track);
            return if rows.len() > 1 { model(rows) } else { Default::default() };
        }
        return model(player_credits(track));
    }
    if !track.artists.contains(',') && !track.artists.contains(' ') {
        return Default::default();
    }
    let rows = player_credits(track);
    if rows.len() < 2 { return Default::default(); }
    ModelRc::new(VecModel::from(rows))
}

#[test]
fn remixer_keeps_own_id_alongside_original_performers() {
    let track = Track {
        id: "fixture:remix".into(),
        artists: "Алла Пугачёва, Atomic Heart".into(),
        artist_id: Some("UC-remixer".into()),
        artist_list: Some(vec![oryva_core::client_track::ArtistCredit {
            name: "Geoffplaysguitar".into(), id: Some("UC-remixer".into()),
        }]),
        ..Default::default()
    };
    let credits = player_credits(&track);
    assert_eq!(credits.iter().map(|r| (r.title.as_str(), r.id.as_str())).collect::<Vec<_>>(),
        [("Алла Пугачёва", ""), ("Atomic Heart", ""), ("Geoffplaysguitar", "UC-remixer")]);
    assert_eq!(card_credits(&track).row_count(), 3);
    let mut queued = track.clone();
    queued.artists = "Geoffplaysguitar".into();
    assert_eq!(playback_credits(&queued, Some(&track)).len(), 3);
    assert_eq!(playback_credits(&track, Some(&queued)).len(), 3);
    queued.id = "fixture:other".into();
    assert_eq!(playback_credits(&queued, Some(&track)).len(), 1);
}

#[test]
fn card_links_preserve_individual_artist_ids_and_group_names() {
    use oryva_core::client_track::ArtistCredit;
    let mut track = Track { artists: "First, Second".into(), artist_id: Some("a".into()), ..Default::default() };
    let links = card_credits(&track);
    assert_eq!(links.row_data(0).unwrap().id, "a");
    assert_eq!(links.row_data(1).unwrap().title, "Second");
    assert!(links.row_data(1).unwrap().id.is_empty());
    track.artist_list = Some(vec![
        ArtistCredit { id: Some("a".into()), name: "First, Group".into() },
        ArtistCredit { id: Some("b".into()), name: "Second".into() },
    ]);
    let links = card_credits(&track);
    assert_eq!(links.row_count(), 2);
    assert_eq!(links.row_data(0).unwrap().title, "First, Group");
    assert_eq!(links.row_data(1).unwrap().id, "b");
    assert_eq!(player_credits(&track)[0].title, "First, Group");
}

pub fn search_artists(state: &State) -> ModelRc<CollectionRow> {
    #[cfg(all(target_os = "android", feature = "android-fixture"))]
    if state.popular.is_empty() {
        return model(all_library_rows(state).into_iter().filter(|row| row.kind == ARTIST).take(12).collect());
    }
    let mut seen = HashSet::new();
    model(state.popular.iter().filter_map(|&index| {
        let mut artist = artist_target(state, index)?;
        let key = if artist.id.is_empty() { artist.title.to_lowercase() } else { artist.id.to_string() };
        if !seen.insert(key) { return None; }
        artist.cover_slot = state.track_cover_slots.row_data(index).unwrap_or_default();
        artist.cover_url = state.track(index)?.cover_url.as_str().into();
        Some(artist)
    }).take(12).collect())
}

fn artist_target(state: &State, index: usize) -> Option<CollectionRow> {
    let track = state.track(index)?;
    let first = player_credits(track).into_iter().next()?;
    if first.title.eq_ignore_ascii_case("unknown") || first.id.is_empty() && state.catalog.is_none() { return None; }
    Some(first)
}

pub(super) fn select_sheet_artist(artists: &mut [CollectionRow], selected: &CollectionRow) {
    if let Some(i) = artists.iter().position(|a| a.id == selected.id && a.title == selected.title) {
        artists[..=i].rotate_right(1);
    }
}

pub fn install(ui: &MainWindow, state: Rc<RefCell<State>>) {
    ui.global::<App>().on_remove_cached_track({
        let state = state.clone();
        move |index| {
            let mut state = state.borrow_mut();
            let Some(cache) = state.desktop.audio_cache.clone() else { return };
            let Some(track) = usize::try_from(index).ok().and_then(|i| state.track(i)) else { return };
            if !state.collections.cached_ids.contains(&track.id) { return; }
            let id = track.id.clone();
            let (send, receive) = mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let success = cache.remove_track(&id).is_ok();
                let _ = send.send((id, success));
            });
            state.collections.cache_removals.push(receive);
        }
    });
    ui.global::<App>().on_collection_saved({
        let state = state.clone();
        move |entry| is_saved(&state.borrow(), &entry)
    });
    ui.global::<App>().on_collection_pinned({
        let state = state.clone();
        move |entry| is_pinned(&state.borrow(), &entry)
    });
    crate::profile::install(ui, &state);
    let app = ui.global::<App>();
    app.on_open_artist_source(|link| {
        if let Some(url) = source_url(&link) {
            let _ = webbrowser::open(url.as_str());
        }
    });
    app.on_radio_portraits({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let mut state = state.borrow_mut();
            let track = if index == -1 { state.desktop.player.queue().current().map(|t| t.id.as_str()) }
                else { state.track(index as usize).map(|t| t.id.as_str()) };
            if track.is_none_or(|id| id.starts_with("local:")) { return; }
            let credits = if index == -1 { app.get_now_credits() } else { app.get_menu_credits() };
            let mut artists: Vec<_> = credits.iter().collect();
            for artist in &mut artists {
                inherit_artist_portrait(artist, app.get_now_credits().iter().chain(state.saved_artists.iter().cloned()));
            }
            let catalog = state.catalog.clone();
            let disk = state.covers.disk.clone();
            state.collections.load_portraits(catalog, disk.as_ref(), &mut artists, ui.global::<crate::Language>().get_selected() as usize);
            for (i, artist) in artists.into_iter().enumerate() { credits.set_row_data(i, artist); }
        }
    });
    app.on_preview_artist({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index, selected| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let mut state = state.borrow_mut();
            let mut artists = if index == -1 {
                app.get_now_credits().iter().collect::<Vec<_>>()
            } else {
                let Some(track) = usize::try_from(index).ok().and_then(|i| state.track(i)) else { return };
                player_credits(track)
            };
            if artists.is_empty() { return; }
            select_sheet_artist(&mut artists, &selected);
            for artist in &mut artists {
                inherit_artist_portrait(artist, app.get_now_credits().iter().chain(state.saved_artists.iter().cloned()));
                artist.count = state.liked_rows().filter(|&i| state.track(i).is_some_and(|t| artist_match(t, artist))).count() as i32;
            }
            let catalog = state.catalog.clone().filter(|_| if index == -1 {
                state.desktop.player.queue().current().is_none_or(|t| !t.id.starts_with("local:"))
            } else { state.track(index as usize).is_some_and(|t| !t.id.starts_with("local:")) });
            let disk = state.covers.disk.clone();
            state.collections.load_portraits(catalog, disk.as_ref(), &mut artists, ui.global::<crate::Language>().get_selected() as usize);
            app.set_sheet_artists(model(artists));
        }
    });
    app.on_collection_matches(matching_positions);
    app.on_expand_discography({
        let weak = ui.as_weak();
        let state = state.clone();
        move || if let Some(ui) = weak.upgrade() { expand_discography(&ui, &mut state.borrow_mut()); }
    });
    let action_handler = |action| {
        let weak = ui.as_weak();
        let state = state.clone();
        move || if let Some(ui) = weak.upgrade() {
            collection_action(&ui, &mut state.borrow_mut(), action);
        }
    };
    app.on_collection_play_all(action_handler(CollectionAction::Play));
    app.on_collection_shuffle(action_handler(CollectionAction::Shuffle));
    app.on_collection_enqueue(action_handler(CollectionAction::Enqueue));
    app.on_filter_detail({
        let weak = ui.as_weak();
        let state = state.clone();
        move || if let Some(ui) = weak.upgrade() { filter_detail(&ui, &mut state.borrow_mut()); }
    });
    app.on_open_track_album({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let target = {
                let state = state.borrow();
                let Some(t) = state.track(index as usize).filter(|t| !t.id.starts_with("local:")) else { return };
                let Some(album) = t.album.as_ref().filter(|a| !a.id.is_empty()) else { return };
                row(ALBUM, &album.id, &album.title, &t.artists, &t.cover_url)
            };
            ui.global::<App>().invoke_open_collection(target);
        }
    });
    app.on_open_chart_artist({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else { return };
            let mut state = state.borrow_mut();
            let app = ui.global::<App>();
            let page = app.get_page();
            if page != 0 && page != 5 { return; }
            let Some(target) = artist_target(&state, index) else { return };
            if ui.get_mobile() {
                drop(state);
                app.invoke_preview_artist(index as i32, target);
                return;
            }
            if page == 5 {
                state.collections.origin = page;
                state.collections.previous.clear();
                load(&ui, &mut state, target);
                app.set_history_source_page(9);
            } else {
                open_home_release(&ui, &mut state, target);
            }
        }
    });
    app.on_open_player_artist({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else { return };
            let target = { artist_target(&state.borrow(), index) };
            let Some(target) = target else { return };
            let app = ui.global::<App>();
            app.invoke_artist_link(index as i32, target);
        }
    });
    app.on_playlist_provider(|input| {
        oryva_platform::integrations::playlist::parse(&input)
            .map(|p| p.name).unwrap_or_default().into()
    });
    app.on_open_public_playlist({
        let weak = ui.as_weak();
        move |input| {
            let Some(ui) = weak.upgrade() else { return };
            if oryva_platform::integrations::playlist::parse(&input).is_some() {
                ui.global::<crate::Settings>().invoke_import_tracks(false, input);
                return;
            }
            let Some(id) = oryva_platform::catalog::public_playlist_target(&input) else {
                ui.global::<Auth>().set_message(if input.trim().is_empty() {
                    "Paste a link first"
                } else {
                    "Unrecognized or unsupported link"
                }.into());
                return;
            };
            ui.global::<App>().set_creating_playlist(false);
            ui.global::<App>().invoke_open_collection(row(PLAYLIST, &id, "Public playlist", "", ""));
        }
    });
    ui.on_open_pin({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let target = {
                let state = state.borrow();
                let Some(pin) = state.pins.get(index as usize) else { return };
                let mut target = from_pin(pin);
                if target.kind == PLAYLIST {
                    if let Some((position, playlist)) = state.playlists.iter().enumerate().find(|(_, playlist)| playlist.id == pin.id) {
                        target = owned_playlist(&state, playlist, position);
                    }
                }
                target
            };
            ui.global::<App>().invoke_open_collection(target);
        }
    });
    ui.on_move_pin({
        let weak = ui.as_weak();
        let state = state.clone();
        move |from, to| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_busy() || auth.get_locked() || ui.global::<App>().get_pin_busy() { return; }
            let mut state = state.borrow_mut();
            let mut pins = state.pins.clone();
            let (from, to) = (from as usize, to as usize);
            if from == to || from >= pins.len() || to >= pins.len() { return; }
            // Profile pins are a local suffix, never part of the server payload.
            let profiles = pins[from].kind == PinKind::User;
            if profiles != (pins[to].kind == PinKind::User) { return; }
            let pin = pins.remove(from);
            pins.insert(to, pin);
            // Keep navigation and the visible order in sync while the write is in flight.
            if !profiles && state.account_commands.is_some() {
                let previous = std::mem::replace(&mut state.pins, pins.clone());
                state.collections.previous_pin_order = Some(previous);
                refresh_pin_art(&ui, &mut state);
            }
            save_pin_order(&ui, &mut state, pins, profiles);
            if !ui.global::<App>().get_pin_busy()
                && let Some(previous) = state.collections.previous_pin_order.take() {
                publish_pins(&ui, &mut state, previous);
            }
        }
    });
    ui.on_unpin({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<Auth>().get_busy() || ui.global::<Auth>().get_locked() { return; }
            let mut state = state.borrow_mut();
            let Some(pin) = state.pins.get(index as usize) else { return };
            let target = from_pin(pin);
            toggle_pin(&ui, &mut state, target);
        }
    });
    app.on_play_artist_single({
        let state = state.clone();
        let weak = ui.as_weak();
        move |target| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            if app.get_page() == 9 && app.get_detail().kind == ARTIST && target.play_single && state.borrow().catalog.is_some() {
                app.set_single_opening(target.id.clone());
                crate::new_releases::start_open(&mut state.borrow_mut(), target, Some(app.get_detail().id));
            }
        }
    });
    app.on_open_collection({
        let weak = ui.as_weak();
        let state = state.clone();
        move |target| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            if ui.global::<crate::Shell>().get_search_open() && matches!(target.kind, PLAYLIST | ALBUM | ARTIST | OWNED) {
                let mut state = state.borrow_mut();
                state.desktop.player.preferences.record_search_item(oryva_core::player_state::SearchHistoryItem::Collection {
                    kind: target.kind, id: target.id.to_string(), title: target.title.to_string(),
                    subtitle: target.subtitle.to_string(), cover_url: target.cover_url.to_string(),
                });
                crate::publish_search_history(&ui, &mut state);
                ui.global::<crate::Shell>().set_search_open(false);
            }
            if target.kind == USER {
                // User lookups remember the query only, as in the original.
                if ui.global::<crate::Shell>().get_search_open() {
                    let mut state = state.borrow_mut();
                    state.desktop.player.preferences.record_search_query(app.get_search_text().as_str());
                    crate::publish_search_history(&ui, &mut state);
                }
                ui.global::<crate::Shell>().set_search_open(false);
            }
            match target.kind {
                0 => app.invoke_nav(1),
                LOCAL => app.invoke_nav(10),
                OWNED => {
                    let position = state.borrow().playlists.iter().position(|p| p.id == target.id.as_str());
                    if let Some(position) = position { ui.invoke_open_playlist(position as i32); }
                }
                _ => {
                    let mut state = state.borrow_mut();
                    if app.get_page() == 9 {
                        if let Some(parent) = state.collections.current.clone() {
                            if target.kind == ARTIST && parent.kind == ARTIST && parent.id == target.id
                                && parent.apple_artist_link == target.apple_artist_link && parent.artist_origin_id == target.artist_origin_id
                                && (!target.id.is_empty() || target.title == parent.title) {
                                if !app.get_artist_loading() && (!app.get_detail_ready() || !app.get_detail_status().is_empty()) {
                                    state.collections.last_artist = None;
                                    load(&ui, &mut state, target);
                                }
                                return;
                            }
                            if ui.global::<crate::Shell>().get_mobile() {
                                state.collections.previous.push(parent);
                            }
                        }
                    } else {
                        state.collections.origin = app.get_page();
                        state.collections.previous.clear();
                        if app.get_page() == 0 { app.set_return_home_offset(app.get_scroll_offset()); }
                    }
                    load(&ui, &mut state, target);
                }
            }
        }
    });
    app.on_detail_back({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            if app.get_can_back() && !ui.global::<crate::Shell>().get_mobile() {
                app.invoke_navigate_history(false);
                return;
            }
            let mut state = state.borrow_mut();
            if let Some(target) = state.collections.previous.pop() {
                load(&ui, &mut state, target);
            } else {
                state.collections.pending = None;
                state.collections.artist_sources = None;
                state.collections.release_tracks = None;
                state.collections.country = None;
                state.collections.youtube_request = None;
                state.collections.pending_profile = None;
                ui.global::<App>().invoke_nav(state.collections.origin);
            }
        }
    });
    app.on_play_collection({
        let weak = ui.as_weak();
        let state = state.clone();
        move |position| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(target) = &state.collections.current else { return };
            let mut start = None;
            let rows = ui.global::<App>().get_detail_tracks();
            let mut tracks = Vec::new();
            for &pos in &state.collections.order {
                let index = state.collections.indices[pos];
                let Some(track) = state.track(index).filter(|t| t.only_on_device.is_none() && t.catalog_unavailable != Some(true)) else { continue };
                let row = if target.kind == ARTIST { rows.row_data(pos) } else { None };
                if pos == position as usize { start = Some(tracks.len()); }
                tracks.push(playback_track(track, index, row));
            }
            if tracks.is_empty() { return; }
            let context = match target.kind {
                ALBUM => format!("album:{}", target.id),
                ARTIST => format!("artist:{}", target.id),
                COUNTRY => format!("playlist:country-mix-{}", target.id),
                _ => format!("playlist:{}", target.id),
            };
            match position {
                -1 => state.play_selection(tracks, 0, &context),
                -2 => state.shuffle_selection(tracks, &context),
                -3 => state.enqueue_selection(tracks, false),
                _ => if let Some(start) = start { state.play_selection(tracks, start, &context); } else { return },
            }
            publish_player(&ui, &mut state);
        }
    });
    app.on_library_position({
        let state = state.clone();
        move |key| state.borrow().desktop.player.preferences.library_scroll
            .get(key as usize).copied().unwrap_or_default() as f32
    });
    app.on_remember_library_position({
        let state = state.clone();
        move |key, offset| {
            if let Some(position) = state.borrow_mut().desktop.player.preferences.library_scroll.get_mut(key as usize) {
                *position = offset.round() as u32;
            }
        }
    });
    app.on_select_library_tab({
        let weak = ui.as_weak();
        let state = state.clone();
        move |tab| if let Some(ui) = weak.upgrade() {
            let app = ui.global::<App>();
            let mut state = state.borrow_mut();
            let queries = &mut state.collections.tab_queries;
            if let Some(previous) = queries.get_mut(app.get_library_tab() as usize) {
                *previous = app.get_library_query();
            }
            let Some(query) = queries.get(tab as usize) else { return };
            app.set_library_tab(tab);
            app.set_library_query(query.clone());
            library_rows(&ui, &state);
        }
    });
    app.on_filter_library({
        let weak = ui.as_weak();
        let state = state.clone();
        move || if let Some(ui) = weak.upgrade() { library_rows(&ui, &state.borrow()); }
    });
    app.on_pin_collection({
        let weak = ui.as_weak();
        let state = state.clone();
        move |target| {
            let Some(ui) = weak.upgrade() else { return };
            toggle_pin(&ui, &mut state.borrow_mut(), target);
        }
    });
    app.on_download_element_playlist({
        let weak = ui.as_weak();
        let state = state.clone();
        move |target| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            if target.provider != "element" || target.kind != OWNED || ui.global::<Auth>().get_locked()
                || state.collections.cache_job.is_some() { return; }
            state.collections.cache_job = cache_playlist(&mut state, &target, true);
            ui.global::<App>().set_cache_busy(state.collections.cache_job.is_some());
        }
    });
    app.on_cache_playlist({
        let weak = ui.as_weak();
        let state = state.clone();
        move |target| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let mut state = state.borrow_mut();
            if ui.global::<Auth>().get_locked() || state.collections.cache_job.is_some() { return; }
            state.collections.cache_job = cache_playlist(&mut state, &target, false);
            app.set_cache_busy(state.collections.cache_job.is_some());
            app.set_cache_status(if app.get_cache_busy() { "".into() } else {
                crate::locale::lookup(ui.global::<crate::Language>().get_selected() as usize, "Could not save to cache").into()
            });
        }
    });
    app.on_save_detail_playlist({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let Some(target) = state.borrow().collections.current.clone()
                .filter(|target| matches!(target.kind, PLAYLIST | ALBUM | ARTIST)) else { return };
            if !app.get_detail_saved() && !app.get_detail_ready() { return; }
            app.invoke_update_library(target, !app.get_detail_saved());
        }
    });
    app.on_update_library({
        let weak = ui.as_weak();
        let state = state.clone();
        move |target, saved| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let state = state.borrow();
            let Some(commands) = &state.account_commands else { return };
            if ui.global::<Auth>().get_locked() || target.id.is_empty() { return; }
            let cover = (!target.cover_url.is_empty()).then(|| oryva_core::catalog::Cover {
                url: target.cover_url.to_string(), width: 0.0, height: 0.0, fallback_url: None,
            });
            let id = target.id.to_string();
            let title = target.title.to_string();
            let command = match target.kind {
                OWNED if !saved && state.playlists.iter().any(|p| p.id == id) => {
                    let Some(owner) = state.desktop.account_owner() else { return };
                    crate::account::Command::DeletePlaylist(owner.into(), id)
                }
                PLAYLIST => crate::account::Command::SavePlaylist(oryva_core::catalog::Playlist {
                    id, title, author: (!target.subtitle.is_empty()).then(|| target.subtitle.to_string()), cover,
                }, saved),
                ALBUM => {
                    let artists = app.get_detail_related().iter().filter(|row| saved && row.kind == ARTIST)
                        .map(|row| oryva_core::catalog::ArtistCredit { id: row.id.to_string(), name: row.title.to_string() }).collect();
                    crate::account::Command::SaveCollection(SearchResult::Album(oryva_core::catalog::Album {
                        id, title, artists, year: None, cover,
                    }), saved)
                }
                ARTIST => crate::account::Command::SaveCollection(SearchResult::Artist(oryva_core::catalog::Artist {
                    id, name: title, cover,
                }), saved),
                _ => return,
            };
            crate::account::begin(&ui.global::<Auth>(), commands, command, "Updating Library…");
        }
    });
    app.on_liked_action({
        let weak = ui.as_weak();
        let state = state.clone();
        move |action| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let indices = state.playable_likes.clone();
            if indices.is_empty() { return; }
            match action {
                1 => {
                    let tracks = indices.iter().filter_map(|&index| state.track(index).cloned()).collect();
                    state.shuffle_selection(tracks, "likes");
                }
                2 => state.enqueue(&indices, false),
                3 => {
                    // Enter on a search selects the first playable visible result
                    // while retaining every playable track in the ordered context.
                    if ui.global::<App>().get_liked_query().trim().is_empty() { return; }
                    let Some(start) = state.visible_likes.iter()
                        .find_map(|index| indices.iter().position(|row| row == index)) else { return };
                    state.play_catalog(&indices, start, "likes");
                }
                _ => state.play_catalog(&indices, 0, "likes"),
            }
            publish_player(&ui, &mut state);
        }
    });
    app.on_enqueue_track({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index, play_next| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else { return };
            let mut state = state.borrow_mut();
            state.enqueue(&[index], play_next);
            publish_player(&ui, &mut state);
        }
    });
}

