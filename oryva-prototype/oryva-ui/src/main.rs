//! Oryva native prototype: Slint shell + Rust state, library, covers, My Vibe
//! renderer and streaming audio.
//!
//! Profiling hooks (all optional, via environment):
//!   ORYVA_UI_SCENARIO=idle|home-offscreen|library|scroll|cycles|nav-cycles|fullscreen|playback|resize|hide
//!   ORYVA_UI_DURATION_MS=...     stop and print final metrics after this time
//!   ORYVA_UI_ASSETS=...         asset directory (defaults to ./assets next to the binary)
//!   ORYVA_UI_EMPTY=1            show only an empty window
//!   ORYVA_UI_PROFILE=1          print frame statistics and cache metrics
//!   ORYVA_UI_SCROLL_SECONDS=10  seconds for one full grid pass in cycles/scroll

slint::include_modules!();

mod account;
mod announcements;
#[cfg(target_os = "android")]
mod android_media;
#[cfg(target_os = "android")]
mod android_tags;
mod audio_lifecycle;
mod collections;
mod backdrop;
mod covers;
mod desktop;
#[cfg(windows)]
mod window_region;
mod discord;
#[cfg(target_os = "linux")]
mod mpris;
mod connect;
mod downloads;
mod imports;
mod comments;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
mod provider_window;
mod profile_media;
mod effects;
mod lyrics;
#[cfg(all(test, not(target_os = "android")))]
mod touch_scroll;
mod home;
mod history;
mod home_snapshot;
mod trends;
mod track_search;
mod local_media;
mod new_releases;
mod navigation;
mod library;
mod playback_history;
mod profile;
mod remote;
mod vibe;
mod vibe_language;
mod vibe_language_filter;
mod vibe_session;
mod vibe_taste;
mod vibe_blur;
mod visible_smoke;
mod settings;
#[cfg(any(target_os = "linux", windows))]
mod tray;
mod startup;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
mod provider_accounts;
mod locale;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
mod overlay;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
mod global_shortcuts;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use covers::{CoverCache, CoverKey, CoverSource};
use desktop::Desktop;
use oryva_core::client_track::Track;
use oryva_core::{playback_queue::PlaybackAction, player_state::{Status, SearchHistoryItem}};
use oryva_platform::catalog::Catalog;
use library::Library;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use vibe::VibeRenderer;

const CARD_MIN: f32 = 160.0;
const CARD_GAP: f32 = 16.0;
const GRID_ROW: f32 = 238.0;
fn cover_budget() -> usize {
    std::env::var("ORYVA_UI_COVER_BUDGET_MB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        // Three 1024² player covers alone take 12 MiB. Keep room for the
        // visible grid behind the sheet and the previous queue position.
        .unwrap_or(if cfg!(target_os = "android") { 32 } else { 16 })
        .saturating_mul(1024 * 1024)
}

/// Synthetic pinned playlists for fixture-only UI testing.
fn sidebar_pins(assets: &std::path::Path) -> Vec<SidebarPin> {
    let directory = assets.join("sidebar-pins");
    [
        ("Fixture playlist 1", "pin1.png"),
        ("Fixture playlist 2", "pin2.png"),
        ("Fixture playlist 3", "pin3.png"),
    ]
    .iter()
    .filter_map(|(title, file)| {
        let cover = match slint::Image::load_from_path(&directory.join(file)) {
            Ok(cover) => cover,
            Err(error) => {
                eprintln!("sidebar pin {file}: {error}");
                return None;
            }
        };
        Some(SidebarPin {
            provider: Default::default(),
            title: (*title).into(),
            cover,
            cover_slot: 0,
            round: false,
            ..Default::default()
        })
    })
    .collect()
}

/// Liked Songs thumbs: the first three liked tracks that have artwork.
fn liked_thumbs(state: &State) -> Vec<TrackRow> {
    state.liked_rows()
        .filter(|&index| state.track_cover_slots.row_data(index).is_some_and(|slot| slot > 0))
        .take(3)
        .map(|index| state.track_row(index))
        .collect()
}

fn sync_history_shortcut(ui: &MainWindow, state: &mut State) {
    // Electron uses the last 20 tracks for artists and the first three with
    // real artwork for thumbnails. A change to any of them invalidates the
    // shortcut, even when the most recent track is unchanged.
    let mut signature = [(-1, 0); 20];
    for (position, &index) in state.history_recent.iter().take(20).enumerate() {
        let slot = usize::try_from(index).ok().and_then(|i| state.track_cover_slots.row_data(i)).unwrap_or(0);
        signature[position] = (index, slot);
    }
    if state.shown_history_signature == Some(signature) { return; }
    state.shown_history_signature = Some(signature);
    let mut artists: Vec<String> = Vec::new();
    let mut thumbs = Vec::new();
    for (position, &index) in state.history_recent.iter().take(20).enumerate() {
        let Ok(index) = usize::try_from(index) else { continue };
        let row = state.track_row(index);
        let first = row.artists.split(',').next().unwrap_or_default().trim();
        if artists.len() < 3 && !first.is_empty() && !artists.iter().any(|name| name.eq_ignore_ascii_case(first)) {
            artists.push(first.to_string());
        }
        if thumbs.len() < 3 && signature[position].1 > 0 { thumbs.push(row); }
        if thumbs.len() == 3 && artists.len() == 3 { break; }
    }
    ui.set_history_thumbs(ModelRc::new(VecModel::from(thumbs)));
    ui.set_history_artists(artists.join(", ").into());
}

struct Options {
    scenario: String,
    duration: Option<Duration>,
    profile: bool,
    empty: bool,
    assets: PathBuf,
    scroll_seconds: f32,
}

impl Options {
    fn from_env() -> Self {
        let duration = std::env::var("ORYVA_UI_DURATION_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_millis);
        Self {
            scenario: std::env::var("ORYVA_UI_SCENARIO").unwrap_or_else(|_| "idle".into()),
            duration,
            profile: std::env::var("ORYVA_UI_PROFILE").is_ok_and(|value| value != "0"),
            empty: std::env::var("ORYVA_UI_EMPTY").is_ok_and(|value| value != "0"),
            assets: assets_dir(),
            scroll_seconds: std::env::var("ORYVA_UI_SCROLL_SECONDS")
                .ok()
                .and_then(|value| value.parse::<f32>().ok())
                .unwrap_or(8.0)
                .max(1.0),
        }
    }
}

fn assets_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("ORYVA_UI_ASSETS") {
        return PathBuf::from(dir);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let candidate = parent.join("assets");
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets")
}

struct VibeLaunch {
    session: u64,
    context: Option<String>,
    peer: Option<(String, String)>,
    profile: vibe_session::Profile,
    restart: bool,
    result: std::sync::mpsc::Receiver<Vec<Track>>,
}

#[derive(Clone, Copy)]
enum SleepTimer {
    Deadline(Instant),
    Track(u64),
}

struct State {
    sleep_timer: Option<SleepTimer>,
    startup: Option<Rc<Timer>>,
    session_restore_error: bool,
    desktop: Desktop,
    library: Library,
    covers: CoverCache,
    vibe: vibe::VibeView,
    vibe_launch: Option<VibeLaunch>,
    charts: trends::Controller,
    releases: new_releases::Controller,
    followers: profile::FollowerWatch,
    columns: usize,
    max_scroll: f32,
    window_width: f32,
    window_height: f32,
    content_width: f32,
    grid_model: Rc<VecModel<GridRow>>,
    list_model: Rc<VecModel<TrackRow>>,
    queue_model: Rc<VecModel<QueueRow>>,
    history_model: Rc<VecModel<TrackRow>>,
    history_plays: Vec<history::Play>,
    history_mix_identities: HashMap<String, (String, i32)>,
    history_recent: Vec<i32>,
    history_last_fetch: Option<Instant>,
    history_cursor: Option<String>,
    mixes: Vec<home::MixCard>,
    has_server_mixes: bool,
    shown_index: Option<usize>,
    credits_dirty: bool,
    mirror: Option<connect::Mirror>,
    remote_notice_until: Option<Instant>,
    element_notice_until: Option<Instant>,
    effects_view: effects::ViewCache,
    lyrics_view: lyrics::View,
    backdrop: Option<backdrop::Renderer>,
    shown_queue_session: Option<u64>,
    fetches: Option<remote::Fetches>,
    remote_tracks: HashMap<usize, Track>,
    remote_indices: HashMap<String, usize>,
    remote_covers: Vec<Arc<str>>,
    remote_cover_ids: HashMap<Arc<str>, usize>,
    track_cover_slots: Rc<VecModel<i32>>,
    cover_epochs: Rc<VecModel<i32>>,
    popular: Vec<usize>,
    trending: Vec<usize>,
    search_results: Vec<usize>,
    shown_history_signature: Option<[(i32, i32); 20]>,
    home_pending: usize,
    home_errors: Vec<String>,
    catalog: Option<Catalog>,
    liked_indices: Option<Vec<usize>>,
    offline_likes: Option<Vec<usize>>,
    liked_ids: HashSet<String>,
    catalog_likes: Vec<std::sync::Arc<Track>>,
    local_likes: Vec<Track>,
    playlists: Vec<oryva_core::catalog::UserPlaylist>,
    saved_playlists: Vec<CollectionRow>,
    youtube_playlists: Vec<CollectionRow>,
    saved_albums: Vec<CollectionRow>,
    saved_artists: Vec<CollectionRow>,
    saved_collection_dates: HashMap<(i32, String), i64>,
    pins: Vec<oryva_core::account::Pin>,
    account_commands: Option<std::sync::mpsc::Sender<account::Command>>,
    playlist_items: Vec<account::OwnedPlaylistItem>,
    recent_playlists: std::collections::VecDeque<account::RecentPlaylist>,
    playlist_previews: HashMap<String, account::PlaylistPreview>,
    electron_art: HashMap<String, account::LocalArtwork>,
    preview_pending: Option<String>,
    playlist_id: String,
    playlist_revision: f64,
    playlist_context: String,
    collections: collections::Collections,
    visible_likes: Vec<usize>,
    playable_likes: Vec<usize>,
    #[cfg(target_os = "android")]
    tags: android_tags::Lookup,
    local_media: local_media::View,
    privacy_save: account::PrivacySave,
}

fn missing_artwork(id: &str, known: Option<&Track>) -> Option<String> {
    if let Some(track) = known.filter(|track| !track.cover_url.is_empty()) {
        return Some(track.cover_url.clone());
    }
    oryva_platform::catalog::youtube_video_id(id)
        .map(|video| format!("https://i.ytimg.com/vi/{video}/hqdefault.jpg"))
}

// Connect intentionally discards peer URLs. Resolve artwork using only a
// validated provider ID, without writing a synthetic URL into saved tracks.
fn queue_artwork(id: &str) -> Option<String> {
    if oryva_platform::element::track_link(id).is_some() {
        return Some(format!("element:song/{id}"));
    }
    if let Some(n) = oryva_platform::catalog::soundcloud_track_id(id) {
        return Some(format!("soundcloud-art:{n}"));
    }
    missing_artwork(id, None)
}

#[test]
fn queue_covers_use_canonical_provider_ids() {
    assert_eq!(queue_artwork("abcdefghijk").as_deref(), Some("https://i.ytimg.com/vi/abcdefghijk/hqdefault.jpg"));
    assert_eq!(queue_artwork("el:42").as_deref(), Some("element:song/el:42"));
    assert_eq!(queue_artwork("sc:17").as_deref(), Some("soundcloud-art:17"));
    assert_eq!(queue_artwork("soundcloud:tracks:17"), queue_artwork("sc:17"));
    for bad in ["local:123", "el:00", "sc:1/2", "https://example.invalid", "sc:0"] {
        assert!(queue_artwork(bad).is_none());
    }
}

#[test]
fn missing_chart_art_prefers_known_cover_and_only_builds_youtube_thumbnails_for_video_ids() {
    let track = Track { cover_url: "https://example.invalid/album.jpg".into(), ..Default::default() };
    assert_eq!(missing_artwork("abcdefghijk", Some(&track)), Some(track.cover_url));
    assert_eq!(missing_artwork("abcdefghijk", None).as_deref(),
        Some("https://i.ytimg.com/vi/abcdefghijk/hqdefault.jpg"));
    assert_eq!(missing_artwork("sc:1234567890", None), None);
    assert_eq!(missing_artwork("12345678901", None), None);
}

impl State {
    fn update_sleep_timer(&mut self, ui: &MainWindow, now: Instant) {
        let Some(timer) = self.sleep_timer else { return };
        let app = ui.global::<App>();
        let active = matches!(self.desktop.player.status, Status::Playing | Status::Loading);
        if self.mirror.is_none() {
            match timer {
                SleepTimer::Deadline(end) if now < end => {
                    let seconds = (end - now).as_secs_f64().ceil() as u64;
                    let text = format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60);
                    if app.get_sleep_remaining().as_str() != text { app.set_sleep_remaining(text.into()); }
                    return;
                }
                SleepTimer::Deadline(_) if active => {
                    self.desktop.toggle();
                    publish_player(ui, self);
                }
                SleepTimer::Track(id) if active && id == self.desktop.player.queue().session() => {
                    app.set_sleep_remaining("End of track".into());
                    return;
                }
                _ => {}
            }
        }
        self.sleep_timer = None;
        app.set_sleep_remaining("".into());
    }

    fn cover_image(&mut self, key: CoverKey) -> slint::Image {
        if let Some(files) = self.library.covers.get(key.cover) {
            self.covers.get_or_request(key, || CoverSource::File(files.path(key.size).to_path_buf()))
        } else if let Some(url) = self.remote_covers.get(key.cover - self.library.covers.len()) {
            if let Some(id) = url.strip_prefix("local-cover:") {
                let Some(root) = local_media::root() else { return slint::Image::default() };
                self.covers.get_or_request(key, || CoverSource::Local(root, id.to_owned()))
            } else if let Some(url) = url.strip_prefix("profile-avatar:") {
                self.covers.get_or_request(key, || CoverSource::Avatar(url.into()))
            } else if let Some(url) = url.strip_prefix("profile-banner:") {
                // Preserve the full width of a panorama before the viewport crops it.
                let key = CoverKey { size: if url.starts_with("apple-artist:") { 1600 } else { 1920 }, ..key };
                self.covers.get_or_request(key, || CoverSource::Banner(url.into()))
            } else {
                self.covers.get_or_request(key, || CoverSource::Remote(url.clone()))
            }
        } else {
            slint::Image::default()
        }
    }

    fn update_backdrop(&mut self, ui: &MainWindow, active: bool) {
        let app = ui.global::<App>();
        let slot = if app.get_upcoming_cover() > 0 { app.get_upcoming_cover() } else {
            self.shown_index.and_then(|index| self.track_cover_slots.row_data(index)).unwrap_or(0)
        };
        if !active || slot <= 0 || ui.global::<Auth>().get_locked() {
            self.backdrop = None;
            app.set_backdrop_frame(slint::Image::default());
            return;
        }
        if ui.window().is_minimized() || !ui.window().is_visible() { return; }
        let cover = slot as usize - 1;
        let pixels = if self.backdrop.as_ref().and_then(|b| b.cover) == Some(cover) {
            None
        } else {
            let key = CoverKey { cover, size: backdrop::SIZE as u16, corner_radius: 0, blurred: false };
            if self.covers.pixels(key).is_none() {
                self.cover_image(key);
                return;
            }
            self.covers.pixels(key)
        };
        if self.backdrop.is_none() { self.backdrop = backdrop::Renderer::start(); }
        let progress = if app.get_reduced_motion() { 1. } else { app.get_crossfade_progress() };
        if let Some(frame) = self.backdrop.as_mut().and_then(|b| b.tick(cover, pixels, app.get_visual_quality(), progress)) {
            app.set_backdrop_frame(frame);
        }
    }

    fn save_playback_preferences(&mut self, ui: &MainWindow) {
        let expanded = ui.global::<Shell>().get_expanded();
        if let Err(error) = self.desktop.queue_session(expanded) {
            eprintln!("Save playback preferences: {error}");
        }
    }

    fn liked_rows(&self) -> impl Iterator<Item = usize> + '_ {
        let likes = self.liked_indices.as_ref().or(self.offline_likes.as_ref());
        likes.into_iter().flatten().copied()
            .chain(0..if likes.is_none() { self.library.len() } else { 0 })
    }

    fn track(&self, index: usize) -> Option<&Track> {
        if index >= self.library.len() {
            self.remote_tracks.get(&index)
        } else {
            self.desktop.library.visible().get(index).map(AsRef::as_ref)
        }
    }

    fn clear_account(&mut self, ui: &MainWindow) {
        self.sleep_timer = None;
        ui.global::<App>().set_sleep_remaining("".into());
        ui.global::<App>().invoke_clear_navigation();
        #[cfg(target_os = "android")]
        {
            self.tags = Default::default();
            android_media::clear();
            ui.global::<App>().set_liked_tag(0);
            ui.global::<App>().set_tag_counts(ModelRc::default());
        }
        self.mirror = None;
        self.remote_notice_until = None;
        connect::clear(&ui.global::<Settings>());
        let settings = ui.global::<Settings>();
        settings.set_hidden_artists(ModelRc::default());
        settings.set_hidden_tracks(ModelRc::default());
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
        self.desktop.providers.set_owner(ui, None, None);
        self.session_restore_error = false;
        ui.global::<App>().set_home_share_open(false);
        ui.global::<App>().set_share_element_url("".into());
        ui.global::<App>().set_share_element_id("".into());
        ui.global::<App>().set_share_element_cover("".into());
        ui.global::<App>().set_share_element_title("".into());
        ui.global::<App>().set_share_element_artists("".into());
        ui.global::<App>().set_home_download_open(false);
        ui.global::<App>().set_download_title("".into());
        ui.global::<App>().set_download_artist("".into());
        self.lyrics_view.reset(ui);
        self.update_backdrop(ui, false);
        self.local_media.invalidate();
        ui.global::<App>().set_local_tracks(ModelRc::default());
        ui.global::<App>().set_local_count(0);
        ui.global::<App>().set_local_count_ready(false);
        ui.global::<App>().set_local_dragging(false);
        ui.global::<App>().set_local_query("".into());
        ui.global::<App>().set_local_search_open(false);
        ui.global::<App>().set_local_added(0);
        ui.global::<App>().set_local_duplicates(0);
        ui.global::<App>().set_local_busy(false);
        ui.global::<App>().set_local_status("".into());
        if let Some(pending) = self.vibe_launch.take() { pending.profile.cancel(); }
        self.vibe.reset();
        ui.global::<App>().set_vibe_image(slint::Image::default());
        ui.global::<App>().set_vibe_soft_image(slint::Image::default());
        self.charts = trends::Controller::default();
        self.releases = new_releases::Controller::default();
        self.followers = Default::default();
        ui.set_announcement_visible(false);
        ui.set_announcement_title(Default::default());
        ui.set_announcement_text(Default::default());
        ui.global::<App>().set_vibe_loading(false);
        ui.global::<App>().set_vibe_artist("".into());
        ui.global::<App>().set_vibe_settings_open(false);
        ui.global::<App>().set_vibe_message("".into());
        ui.global::<App>().set_vibe_character(0);
        ui.global::<App>().set_vibe_mood(0);
        ui.global::<App>().set_vibe_language(0);
        ui.global::<App>().set_search_text("".into());
        ui.global::<App>().set_search_filter(0);
        ui.global::<App>().set_search_active_filter(0);
        ui.global::<App>().set_effects_open(false);
        ui.global::<App>().set_speed_open(false);
        ui.global::<App>().set_devices_open(false);
        ui.global::<App>().set_volume_open(false);
        let settings = ui.global::<Settings>();
        settings.set_element_busy(false);
        settings.set_element_connected(false);
        settings.set_element_avatar(Default::default());
        settings.set_element_verify(false);
        settings.set_element_error("".into());
        if let Err(error) = self.desktop.detach_account_player(ui.global::<Shell>().get_expanded()) {
            eprintln!("Save account playback state: {error}");
        }
        self.liked_indices = Some(Vec::new());
        self.liked_ids.clear();
        self.catalog_likes.clear();
        self.local_likes.clear();
        self.visible_likes.clear();
        self.playable_likes.clear();
        self.collections = collections::Collections::default();
        self.playlists.clear();
        self.saved_playlists.clear();
        self.youtube_playlists.clear();
        ui.global::<Comments>().set_active(false);
        ui.global::<FollowList>().invoke_close();
        ui.global::<Comments>().set_rows(Default::default());
        ui.global::<Comments>().set_draft("".into());
        self.desktop.youtube = None;
        ui.global::<Settings>().set_youtube_connected(false);
        ui.global::<Settings>().set_provider_message("".into());
        ui.global::<Settings>().set_import_message("".into());
        self.saved_albums.clear();
        self.saved_artists.clear();
        self.saved_collection_dates.clear();
        self.pins.clear();
        self.playlist_items.clear();
        self.playlist_previews.clear();
        self.recent_playlists.clear();
        self.electron_art.clear();
        self.preview_pending = None;
        self.playlist_id.clear();
        self.playlist_revision = 0.0;
        self.playlist_context.clear();
        self.mixes.clear();
        self.has_server_mixes = false;
        self.remote_tracks.clear();
        self.remote_indices.clear();
        ui.global::<App>().invoke_clear_bio_cache();
        self.remote_covers.clear();
        self.remote_cover_ids.clear();
        self.popular.clear();
        self.trending.clear();
        self.search_results.clear();
        ui.global::<App>().set_search_prefix(SearchPrefix::default());
        self.history_model.set_vec(Vec::new());
        self.history_plays.clear();
        self.history_mix_identities.clear();
        self.history_recent.clear();
        self.history_last_fetch = None;
        self.history_cursor = None;
        ui.global::<App>().set_history_more(false);
        ui.global::<App>().set_history_loading(false);
        ui.global::<App>().set_history_error("".into());
        ui.global::<App>().set_history_days(ModelRc::default());
        ui.global::<App>().set_history_source_page(-1);
        ui.global::<App>().set_history_return_page(0);
        self.list_model.set_vec(Vec::new());
        self.grid_model.set_vec(Vec::new());
        self.track_cover_slots.set_vec(Vec::new());
        ui.global::<App>().set_track_cached(Default::default());
        self.cover_epochs.set_vec(vec![0]);
        let weak = ui.as_weak();
        self.covers = CoverCache::new(cover_budget(), false, self.catalog.clone(), move || {
            let _ = weak.upgrade_in_event_loop(|ui| ui.global::<App>().invoke_covers_ready());
        });
        self.shown_index = None;
        self.shown_queue_session = None;
        self.shown_history_signature = None;
        self.home_errors.clear();
        self.fetches = None;
        self.home_pending = 0;
        let app = ui.global::<App>();
        app.set_page(0);
        app.set_track_count(0);
        app.set_visible_liked_count(0);
        app.set_playable_liked_count(0);
        app.set_liked_query("".into());
        app.set_liked_sort(0);
        app.set_library_tab(0);
        app.set_library_list(false);
        app.set_library_query("".into());
        app.set_library_rows(ModelRc::default());
        app.set_library_context_open(false);
        app.set_library_context_entry(Default::default());
        app.set_cache_busy(false);
        app.set_cache_status("".into());
        settings::publish(ui, &self.desktop.player.preferences);
        app.set_search_collections(ModelRc::default());
        app.set_account_profile(Default::default());
        app.set_favorite_results(ModelRc::default());
        app.set_favorite_open(false);
        app.set_favorite_status("".into());
        app.set_public_profile(Default::default());
        app.set_release_status("".into());
        app.set_release_loading(false);
        app.set_release_opening(-1);
        app.set_single_opening(Default::default());
        app.set_release_saving(-1);
        app.set_release_open_error("".into());
        app.set_weekly_loading(false);
        app.set_all_time_loading(false);
        app.set_trends_loading(false);
        app.set_trends_worldwide(false);
        app.set_trends_expanded(false);
        app.set_trend_opening(-1);
        app.set_country_group_selection(0);
        app.set_country_row_offset(0.0);
        app.set_release_targets(ModelRc::default());
        app.set_release_model(ModelRc::default());
        app.set_weekly_chart(ModelRc::default());
        app.set_all_time_chart(ModelRc::default());
        app.set_trends_status("".into());
        app.set_trends_russia(ModelRc::default());
        app.set_trends_world(ModelRc::default());
        app.set_scroll_offset(0.0);
        app.set_return_home_offset(0.0);
        app.set_vibe_language_picker_open(false);
        app.set_now_index(-1);
        app.set_outgoing_cover(0);
        app.set_upcoming_cover(0);
        app.set_crossfade_progress(1.);
        app.set_now_title("".into());
        app.set_now_release_year(Default::default());
        app.set_now_release_day(Default::default());
        app.set_now_artists("".into());
        app.set_now_credits(Default::default());
        app.set_menu_credits(Default::default());
        app.set_sheet_artists(Default::default());
        app.set_library_offset(0.0);
        app.set_now_liked(false);
        app.set_now_origin(TrackOrigin::Unmarked);
        app.set_likes_ready(false);
        app.set_likes_error("".into());
        app.set_playlist_picker_track(-1);
        app.invoke_end_selection();
        app.set_active_mix(-1);
        app.set_pin_busy(false);
        app.set_pin_status("".into());
        app.set_detail_pinned(false);
        app.set_detail(CollectionRow::default());
        app.set_detail_tracks(ModelRc::default());
        app.set_artist_saved(ModelRc::default());
        app.set_artist_downloaded(ModelRc::default());
        app.set_detail_related(ModelRc::default());
        app.set_detail_status("".into());
        app.set_detail_description("".into());
        app.set_detail_ready(false);
        app.set_detail_saved(false);
        app.set_mix_model(ModelRc::default());
        app.set_mix_tracks(ModelRc::default());
        app.set_mix_context("".into());
        app.set_mix_title("".into());
        app.set_mix_duration(0);
        app.set_detail_duration(0);
        app.set_detail_context("".into());
        app.set_detail_country("".into());
        app.set_playing_context("".into());
        app.set_source_kind("".into());
        app.set_source_title("".into());
        app.set_popular_model(ModelRc::default());
        app.set_search_artists(ModelRc::default());
        app.set_trending_model(ModelRc::default());
        app.set_home_status("Loading catalog…".into());
        ui.set_search_model(ModelRc::default());
        ui.set_sidebar_pins(ModelRc::default());
        ui.set_liked_thumbs(ModelRc::default());
        ui.set_playlists(ModelRc::default());
        account::clear_playlist_tracks(ui);
        ui.set_playlist_title("".into());
        ui.set_playlist_source("".into());
        ui.set_playlist_identity("".into());
        ui.set_playlist_description("".into());
        ui.set_playlist_cover_slot(0);
        ui.global::<App>().set_creating_playlist(false);
        ui.invoke_reset_playlist_draft();
        ui.set_playlist_share_link("".into());
        ui.set_playlist_editable(false);
        ui.invoke_reset_account_view();
        let shell = ui.global::<Shell>();
        shell.set_queue_open(false);
        shell.set_expanded(false);
        shell.set_search_open(false);
        shell.set_settings_open(false);
    }

    fn track_row(&self, index: usize) -> TrackRow {
        let liked = self.track(index).is_some_and(|track| self.liked_ids.contains(&track.id));
        match self.library.tracks.get(index) {
            Some(track) => TrackRow {
                credits: self.track(index).map(collections::card_credits).unwrap_or_default(),
                origin: track_origin(&track.id),
                liked,
                explicit: self.track(index).is_some_and(|t| t.explicit == Some(true)),
                index: index as i32,
                title: track.title.clone(),
                artists: track.artists.clone(),
                album: self.track(index).and_then(|t| t.album.as_ref()).map_or("", |a| a.title.as_str()).into(),
                duration: track.duration.clone(),
                only_on_device: SharedString::default(),
            },
            None if self.remote_tracks.contains_key(&index) => {
                let track = &self.remote_tracks[&index];
                TrackRow {
                    credits: collections::card_credits(track),
                    origin: track_origin(&track.id),
                    liked,
                    explicit: track.explicit.unwrap_or(false),
                    index: index as i32,
                    title: track.title.as_str().into(),
                    artists: track.artists.as_str().into(),
                    album: track.album.as_ref().map_or("", |album| album.title.as_str()).into(),
                    duration: time_text(track.duration_ms).into(),
                    only_on_device: track.only_on_device.as_deref().unwrap_or_default().into(),
                }
            }
            None => TrackRow {
                credits: Default::default(),
                origin: TrackOrigin::Unmarked,
                liked: false,
                explicit: false,
                index: -1,
                title: SharedString::default(),
                artists: SharedString::default(),
                album: SharedString::default(),
                duration: SharedString::default(),
                only_on_device: SharedString::default(),
            },
        }
    }

    fn recover_artwork(&self, track: &mut Track) {
        if !track.cover_url.is_empty() || track.id.starts_with("local:") { return; }
        if let Some(url) = missing_artwork(&track.id, self.index_of(&track.id).and_then(|i| self.track(i))) {
            track.cover_url = url;
        }
    }

    fn fill_queue_artwork(&mut self, index: usize) {
        if self.track_cover_slots.row_data(index) != Some(0) { return; }
        let Some(url) = self.track(index).and_then(|track| queue_artwork(&track.id)) else { return };
        let slot = self.register_cover(&url);
        self.track_cover_slots.set_row_data(index, slot);
    }

    fn register_tracks(&mut self, tracks: Vec<Track>) -> Vec<usize> {
        tracks.into_iter().map(|mut track| {
            track.separate_artists();
            if let Some(&index) = self.remote_indices.get(&track.id) {
                let old = &self.remote_tracks[&index];
                if self.shown_index == Some(index) && (track.artist_list != old.artist_list || track.artists != old.artists) {
                    self.credits_dirty = true;
                }
                if track.id.starts_with("local:") {
                    if track.liked_at.is_none() { track.liked_at = old.liked_at.clone(); }
                    if old.cover_url != track.cover_url {
                        let slot = self.register_cover(&track.cover_url);
                        self.track_cover_slots.set_row_data(index, slot);
                    }
                    self.remote_tracks.insert(index, track);
                } else if track.liked_at.is_some() {
                    if track.music_video_type.is_none() { track.music_video_type.clone_from(&old.music_video_type); }
                    if old.artist_list.as_ref().map_or(0, Vec::len) > track.artist_list.as_ref().map_or(0, Vec::len) {
                        track.artist_list.clone_from(&old.artist_list);
                        track.artist_id.clone_from(&old.artist_id);
                        track.artists.clone_from(&old.artists);
                    }
                    if track.album.is_none() { track.album.clone_from(&old.album); }
                    if track.release_date.is_none() { track.release_date.clone_from(&old.release_date); }
                    if track.cover_url.is_empty() { track.cover_url.clone_from(&old.cover_url); }
                    if prefer_title(&track, &old.title) { track.title.clone_from(&old.title); }
                    if track.artists.is_empty() { track.artists.clone_from(&old.artists); }
                    if track.duration_ms <= 0.0 { track.duration_ms = old.duration_ms; }
                    if old.cover_url != track.cover_url {
                        let slot = self.register_cover(&track.cover_url);
                        self.track_cover_slots.set_row_data(index, slot);
                    }
                    self.remote_tracks.insert(index, track);
                } else {
                    // Search cards can register a song before its duration is
                    // available. Enrich that identity without replacing likes.
                    let needs_cover = old.cover_url.is_empty() && !track.cover_url.is_empty();
                    let old = self.remote_tracks.get_mut(&index).expect("registered track");
                    if prefer_title(old, &track.title) { old.title = track.title; }
                    if old.music_video_type.is_none() { old.music_video_type = track.music_video_type; }
                    if track.artist_list.as_ref().is_some_and(|new| !new.is_empty()
                        && old.artist_list.as_ref().is_none_or(|prev| prev.len() < new.len()
                            || prev.len() == new.len() && prev.iter().filter(|a| a.id.is_some()).count()
                                < new.iter().filter(|a| a.id.is_some()).count())) {
                        old.artist_list = track.artist_list;
                        if track.artist_id.is_some() { old.artist_id = track.artist_id; }
                        if !track.artists.is_empty() { old.artists = track.artists; }
                    }
                    if old.album.is_none() { old.album = track.album; }
                    if old.release_date.is_none() { old.release_date = track.release_date; }
                    if old.duration_ms <= 0. && track.duration_ms > 0. {
                        old.duration_ms = track.duration_ms;
                    }
                    if needs_cover {
                        old.cover_url.clone_from(&track.cover_url);
                        let slot = self.register_cover(&track.cover_url);
                        self.track_cover_slots.set_row_data(index, slot);
                    }
                }
                return index;
            }
            // Never recycle a row identity within an account session.
            let index = self.track_cover_slots.row_count().max(self.library.len());
            let slot = self.register_cover(&track.cover_url);
            self.remote_indices.insert(track.id.clone(), index);
            self.remote_tracks.insert(index, track);
            while self.track_cover_slots.row_count() < index { self.track_cover_slots.push(0); }
            self.track_cover_slots.push(slot);
            index
        }).collect()
    }

    /// Reclaim orphaned catalog metadata, not visible or retained tracks.
    /// Stable row IDs are never reassigned, including delayed click callbacks.
    fn reclaim_catalog_tracks(&mut self, ui: &MainWindow) {
        const HIGH_WATER: usize = 4096;
        if self.remote_tracks.len() <= HIGH_WATER { return; }
        let app = ui.global::<App>();
        let mut keep = HashSet::new();
        keep.extend(app.get_search_history().iter().filter(|row| row.kind == 1)
            .map(|row| row.track.index as usize));
        for list in [&self.popular, &self.trending, &self.search_results,
                     &self.visible_likes, &self.playable_likes, &self.local_media.indices] {
            keep.extend(list.iter().copied());
        }
        keep.extend(self.playlist_items.iter().map(|item| item.track_index));
        keep.extend(self.liked_rows());
        keep.extend(self.offline_likes.iter().flatten().copied());
        keep.extend(self.list_model.iter().filter_map(|row| usize::try_from(row.index).ok()));
        keep.extend(self.queue_model.iter().filter_map(|row| usize::try_from(row.index).ok()));
        keep.extend(self.history_recent.iter().filter_map(|&i| usize::try_from(i).ok()));
        keep.extend(self.history_plays.iter().map(history::Play::track_index));
        keep.extend(self.mixes.iter().flat_map(|mix| mix.track_indices.iter().copied()));
        self.collections.retain_track_indices(&mut keep);
        self.charts.retain_track_indices(&mut keep);
        keep.extend(self.desktop.player.queue().entries().iter()
            .filter_map(|track| self.index_of(&track.id)));
        if let Some(track) = self.desktop.player.queue().current() {
            keep.extend(self.index_of(&track.id));
        }
        keep.extend(self.shown_index);
        for i in [app.get_now_index(), app.get_playlist_picker_track()] {
            keep.extend(usize::try_from(i).ok());
        }
        for model in [ui.get_search_model(), ui.get_history_model(), ui.get_playlist_tracks(),
            ui.get_liked_thumbs(), ui.get_history_thumbs(), app.get_mix_tracks(),
            app.get_popular_model(), app.get_trending_model(), app.get_local_tracks(),
            app.get_detail_tracks(), app.get_account_profile().tracks, app.get_public_profile().tracks] {
            keep.extend(model.iter().filter_map(|row| usize::try_from(row.index).ok()));
        }
        for model in [app.get_trends_russia(), app.get_trends_world()] {
            keep.extend(model.iter().filter_map(|row| usize::try_from(row.index).ok()));
        }
        for model in [app.get_weekly_chart(), app.get_all_time_chart(), app.get_release_model()] {
            keep.extend(model.iter().filter_map(|row| usize::try_from(row.index).ok()));
        }
        // Keep the most recent 1024 registered tracks to avoid churn while
        // users browse back and forth. Track models keep all live IDs.
        let recent = self.track_cover_slots.row_count().saturating_sub(1024);
        for index in reclaim_orphan_tracks(&mut self.remote_tracks, &mut self.remote_indices, &keep, recent) {
            self.track_cover_slots.set_row_data(index, 0);
        }
    }

    fn register_avatar(&mut self, url: &str) -> i32 {
        if url.is_empty() || url.starts_with("data:") { return self.register_cover(url); }
        self.register_cover(&format!("profile-avatar:{url}"))
    }

    fn register_cover(&mut self, url: &str) -> i32 {
        if url.is_empty() { return 0; }
        if let Some(id) = self.cover_id(url) { return (id + 1) as i32; }
        let id = self.library.covers.len() + self.remote_covers.len();
        let url = Arc::<str>::from(url);
        self.remote_cover_ids.insert(url.clone(), id);
        self.remote_covers.push(url);
        self.cover_epochs.push(0);
        (id + 1) as i32
    }

    fn cover_id(&self, url: &str) -> Option<usize> {
        self.library.cover_ids_by_url.get(url).or_else(|| self.remote_cover_ids.get(url)).copied()
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.remote_indices.get(id).copied().or_else(|| self.desktop.index_of(id))
    }

    fn play_catalog(&mut self, indices: &[usize], start: usize, context: &str) {
        let tracks = indices.iter().filter_map(|&index| self.track(index).cloned()).collect();
        self.play_selection(tracks, start, context);
    }

    fn play_selection(&mut self, tracks: Vec<Track>, start: usize, context: &str) {
        if let Some(remote) = &mut self.mirror {
            if !remote.load(&tracks, start) { self.remote_unavailable(); }
            return;
        }
        self.desktop.play_tracks(tracks, start, context);
    }

    fn shuffle_selection(&mut self, mut tracks: Vec<Track>, context: &str) {
        if self.mirror.is_some() {
            fastrand::shuffle(&mut tracks);
            self.play_selection(tracks, 0, context);
        } else {
            self.desktop.shuffle_tracks(tracks, context);
        }
    }

    fn remote_unavailable(&mut self) {
        self.remote_notice_until = Some(Instant::now() + Duration::from_secs(3));
    }

    fn enqueue(&mut self, indices: &[usize], play_next: bool) {
        let tracks = indices.iter().filter_map(|&index| self.track(index).cloned()).collect();
        self.enqueue_selection(tracks, play_next);
    }

    fn enqueue_selection(&mut self, tracks: Vec<Track>, play_next: bool) {
        if let Some(remote) = &mut self.mirror {
            if !remote.enqueue(&tracks, play_next) { self.remote_unavailable(); }
            return;
        }
        self.desktop.enqueue_tracks(tracks, play_next);
        self.shown_queue_session = None;
    }

    fn vibe_likes(&self) -> Vec<Track> {
        if self.catalog.is_some() && self.liked_indices.is_none() { return Vec::new(); }
        self.liked_rows().filter_map(|index| self.track(index))
            .filter(|track| vibe_taste::is_signal(track)).take(300).cloned().collect()
    }

    fn sync_vibe_likes(&self) {
        if self.catalog.is_some() && self.liked_indices.is_none() { return; }
        if !self.desktop.has_vibe_profile() && self.vibe_launch.is_none() { return; }
        let tracks = self.vibe_likes();
        let offline;
        let ids = if self.liked_indices.is_some() {
            &self.liked_ids
        } else {
            offline = self.liked_rows().filter_map(|index| self.track(index).map(|track| track.id.clone())).collect();
            &offline
        };
        if let Some(pending) = &self.vibe_launch {
            pending.profile.update_likes(ids, tracks.clone());
        }
        self.desktop.sync_vibe_likes(ids, tracks);
    }

    fn vibe_profile(&self, character: vibe_taste::Character, mood: vibe_taste::Mood, language: vibe_language::Language) -> vibe_session::Profile {
        let liked = self.vibe_likes();
        // The Home shortcut contains at most 20 distinct cards. Taste needs
        // the original events in descending order, including repeated plays.
        let history = if self.history_plays.is_empty() {
            self.history_recent.iter().filter_map(|&index| self.track(index as usize).cloned()).collect()
        } else {
            self.history_plays.iter().filter_map(|play| self.track(play.track_index()))
                .filter(|track| vibe_taste::is_signal(track)).take(200).cloned().collect()
        };
        let popular = self.popular.iter().chain(&self.trending).take(40).filter_map(|&index| self.track(index).cloned()).collect();
        let account = self.desktop.account_owner().map(str::to_owned).zip(self.account_commands.clone());
        let profile = vibe_session::Profile::new(liked, history, popular, character, mood, language)
            .with_account(self.desktop.vibe_memory.clone(), account);
        if self.liked_indices.is_some() {
            profile.update_likes(&self.liked_ids, self.vibe_likes());
        }
        profile.set_exclusions(vibe_session::Exclusions::from_preferences(&self.desktop.player.preferences));
        profile
    }

    fn vibe_peer(&self) -> Option<(String, String)> {
        self.mirror.as_ref().map(|peer| (peer.id().to_owned(), peer.queue[0].id.clone()))
    }

    fn start_account_vibe(&mut self, ui: &MainWindow, artist: Option<String>) {
        let app = ui.global::<App>();
        if self.vibe_launch.is_some() { return; }
        let Some(catalog) = self.catalog.clone() else {
            app.set_vibe_message("My Vibe needs a catalog connection.".into());
            return;
        };
        let character = vibe_taste::Character::from_index(self.desktop.player.preferences.vibe_character);
        let mood = vibe_taste::Mood::from_index(self.desktop.player.preferences.vibe_mood);
        let language = vibe_language::Language::from_key(&self.desktop.player.preferences.vibe_language);
        let mut profile = self.vibe_profile(character, mood, language);
        profile.artist = artist;
        let worker = profile.clone();
        let peer = self.vibe_peer();
        let exclude = peer.as_ref().map(|(_, id)| id.clone())
            .or_else(|| self.desktop.player.queue().current().map(|track| track.id.clone()))
            .into_iter().collect();
        let session = self.desktop.player.queue().session();
        let context = self.desktop.player.queue().context().map(str::to_owned);
        let (sender, result) = std::sync::mpsc::sync_channel(1);
        match std::thread::Builder::new().name("oryva-vibe-start".into()).spawn(move || {
            let _ = sender.send(worker.initial_batch(&catalog, &exclude));
        }) {
            Ok(_) => {
                self.vibe_launch = Some(VibeLaunch { session, context, peer, profile, restart: false, result });
                app.set_vibe_loading(true);
                app.set_vibe_message("".into());
            }
            Err(_) => app.set_vibe_message("Could not start My Vibe. Try again.".into()),
        }
    }

    // The original applies changes immediately while My Vibe is active.
    // Keep at most one network worker, superseding an in-flight batch with
    // the latest settings when it returns.
    fn can_edit_vibe(&self) -> bool {
        self.liked_indices.is_some() || cfg!(all(target_os = "android", feature = "android-fixture"))
    }

    fn apply_vibe_settings(&mut self, ui: &MainWindow) {
        let app = ui.global::<App>();
        self.save_playback_preferences(ui);
        if let Some(pending) = &mut self.vibe_launch {
            pending.profile.cancel();
            pending.restart = true;
            app.set_vibe_loading(true);
            app.set_vibe_message("".into());
        } else if vibe_taste::Character::from_context(self.desktop.player.queue().context()).is_some() {
            self.start_account_vibe(ui, self.desktop.vibe_artist().map(str::to_owned));
        } else {
            app.set_vibe_message("".into());
        }
        publish_player(ui, self);
    }

    fn poll_vibe(&mut self, ui: &MainWindow) {
        use std::sync::mpsc::TryRecvError;
        let Some(pending) = self.vibe_launch.as_ref() else { return };
        if pending.session != self.desktop.player.queue().session()
            || pending.context.as_deref() != self.desktop.player.queue().context()
            || pending.peer != self.vibe_peer() || !pending.profile.belongs_to(&self.desktop.vibe_memory) {
            pending.profile.cancel();
            self.vibe_launch = None;
            ui.global::<App>().set_vibe_loading(false);
            ui.global::<App>().set_vibe_message("".into());
            return;
        }
        let result = match pending.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Disconnected) => None,
            Err(TryRecvError::Empty) => return,
        };
        let Some(pending) = self.vibe_launch.take() else { return };
        let app = ui.global::<App>();
        app.set_vibe_loading(false);
        if pending.restart {
            self.start_account_vibe(ui, pending.profile.artist);
            return;
        }
        let profile = pending.profile;
        if profile.character != vibe_taste::Character::from_index(self.desktop.player.preferences.vibe_character)
            || profile.mood != vibe_taste::Mood::from_index(self.desktop.player.preferences.vibe_mood)
            || profile.language != vibe_language::Language::from_key(&self.desktop.player.preferences.vibe_language) {
            app.set_vibe_message("".into());
            return;
        }
        let result = result.map(|mut tracks| {
            let exclusions = vibe_session::Exclusions::from_preferences(&self.desktop.player.preferences);
            tracks.retain(|track| vibe_taste::is_vibe_track(track) && exclusions.allows(track));
            profile.set_exclusions(exclusions);
            (profile, tracks)
        });
        if result.as_ref().is_none_or(|(profile, tracks)| tracks.is_empty() && profile.unavailable()) {
            app.set_vibe_message("Recommendation sources unavailable. Try again later.".into());
            return;
        }
        let Some((profile, tracks)) = result.filter(|(_, tracks)| !tracks.is_empty()) else {
            app.set_vibe_message("No matching recommendations yet. Choose another setting or try again.".into());
            return;
        };
        self.register_tracks(tracks.clone());
        if self.mirror.is_some() {
            self.play_selection(tracks, 0, "my-vibe");
        } else {
            self.desktop.play_vibe(profile, tracks);
            self.sync_vibe_likes();
        }
        app.set_vibe_message("".into());
        publish_player(ui, self);
    }

}

/// Keep row identities stable; remove both lookup directions atomically.
fn reclaim_orphan_tracks(
    tracks: &mut HashMap<usize, Track>,
    indices: &mut HashMap<String, usize>,
    keep: &HashSet<usize>,
    recent_start: usize,
) -> Vec<usize> {
    let mut released = Vec::new();
    tracks.retain(|&index, track| {
        let retain = index >= recent_start || keep.contains(&index);
        if !retain {
            indices.remove(&track.id);
            released.push(index);
        }
        retain
    });
    released
}

fn track_origin(id: &str) -> TrackOrigin {
    let id = id.trim();
    if id.starts_with("local:") {
        TrackOrigin::Local
    } else if id.starts_with("el:") {
        TrackOrigin::Element
    } else if id.starts_with("au:") {
        TrackOrigin::Audius
    } else if id.starts_with("sc:") || id.starts_with("sc_") || id.starts_with("soundcloud:")
        || (!id.is_empty() && id.bytes().all(|c| c.is_ascii_digit())) {
        TrackOrigin::SoundCloud
    } else {
        TrackOrigin::Unmarked
    }
}

#[test]
fn track_origins_leave_youtube_and_unknown_sources_unmarked() {
    for id in ["", "yt:abcdefghijk", "youtube:abcdefghijk", "abcdefghijk", "unknown:1"] {
        assert_eq!(track_origin(id), TrackOrigin::Unmarked);
    }
    for id in ["sc:12", "soundcloud:tracks:12", "1234", "sc_12"] {
        assert_eq!(track_origin(id), TrackOrigin::SoundCloud);
    }
    assert_eq!(track_origin("local:abc"), TrackOrigin::Local);
    assert_eq!(track_origin("au:abc"), TrackOrigin::Audius);
    assert_eq!(track_origin("el:123"), TrackOrigin::Element);
}

fn prefer_cyrillic(current: &str, candidate: &str) -> bool {
    let cyrillic = |s: &str| s.chars().any(|c| matches!(c, '\u{0400}'..='\u{04ff}'));
    !cyrillic(current) && cyrillic(candidate)
}

fn prefer_title(track: &Track, candidate: &str) -> bool {
    !candidate.is_empty() && candidate != track.id
        && (track.title.is_empty() || track.title == track.id
            || prefer_cyrillic(&track.title, candidate))
}

#[test]
fn localized_recording_title_survives_either_arrival_order() {
    let mut track = Track { id: "song".into(), title: "Rozovoye vino".into(), ..Default::default() };
    assert!(prefer_title(&track, "Розовое вино"));
    assert!(!prefer_title(&track, "Other"));
    track.title = "Розовое вино".into();
    assert!(!prefer_title(&track, "Rozovoye vino"));
    assert!(!prefer_title(&track, "song"));
}

/// A transport cursor change should not reset a large virtualized queue.
fn publish_queue_rows(model: &VecModel<QueueRow>, rows: Vec<QueueRow>) {
    if model.row_count() == rows.len() {
        let changed: Vec<_> = model.iter().zip(&rows).enumerate()
            .filter_map(|(i, (old, new))| (old != *new).then_some(i))
            .take(3).collect();
        if changed.len() <= 2 {
            for i in changed { model.set_row_data(i, rows[i].clone()); }
            return;
        }
    }
    model.set_vec(rows);
}

#[cfg(test)]
mod catalog_reclaim_tests {
    use super::*;

    #[test]
    fn reclamation_preserves_live_and_recent_tracks_and_removes_lookup() {
        let mut tracks = (0..5000).map(|i| (i, Track {
            id: format!("track-{i}"), ..Track::default()
        })).collect::<HashMap<_, _>>();
        let mut indices = tracks.iter().map(|(&i, t)| (t.id.clone(), i)).collect();
        let released = reclaim_orphan_tracks(&mut tracks, &mut indices, &HashSet::from([5, 2020]), 3976);
        assert_eq!(released.len(), 3974);
        assert_eq!(tracks.len(), 1026);
        assert_eq!(indices.len(), tracks.len());
        assert_eq!(indices.get("track-5"), Some(&5));
        assert_eq!(indices.get("track-4999"), Some(&4999));
        assert!(!indices.contains_key("track-6"));
        assert!(released.contains(&6));
    }

    #[test]
    fn queue_cursor_update_preserves_row_order_and_content() {
        let rows = (0..1850).map(|index| QueueRow {
            origin: TrackOrigin::Unmarked,
            index, title: format!("track-{index}").into(),
            artists: "artist".into(), current: index == 0,
        }).collect::<Vec<_>>();
        let model = VecModel::from(rows.clone());
        let mut changed = rows;
        changed[0].current = false;
        changed[1].current = true;
        publish_queue_rows(&model, changed.clone());
        assert!(model.iter().eq(changed));
    }
}

fn build_grid_rows(state: &State, columns: usize) -> Vec<GridRow> {
    state.visible_likes.chunks(columns)
        .map(|chunk| GridRow {
            tracks: ModelRc::new(VecModel::from(
                chunk.iter().map(|&index| state.track_row(index)).collect::<Vec<_>>(),
            )),
        })
        .collect()
}

fn rebuild_grid(ui: &MainWindow, state: &mut State) {
    let scale = ui.window().scale_factor();
    let width = ui.window().size().width as f32 / scale;
    let height = ui.window().size().height as f32 / scale;
    let content = ui.get_liked_grid_width();
    let columns = (((content + CARD_GAP) / (CARD_MIN + CARD_GAP)).floor() as usize)
        .max(if ui.get_mobile() { 2 } else { 1 });
    let card_width = (content + CARD_GAP) / columns as f32 - CARD_GAP;
    state.window_width = width;
    state.window_height = height;
    state.content_width = ui.get_content_width();
    let row_count = state.visible_likes.len().div_ceil(columns);
    state.max_scroll = (row_count as f32 * GRID_ROW - ui.get_liked_grid_height()).max(0.0);
    if columns != state.columns {
        let app = ui.global::<App>();
        let previous_columns = state.columns;
        let previous_offset = -app.get_scroll_offset();
        state.grid_model.set_vec(build_grid_rows(state, columns));
        state.columns = columns;
        if previous_columns > 0 && app.get_view_mode() == 0 {
            let first = (previous_offset / GRID_ROW).floor() as usize * previous_columns;
            let offset = (first / columns) as f32 * GRID_ROW + previous_offset.rem_euclid(GRID_ROW);
            app.set_scroll_offset(-offset.min(state.max_scroll));
        }
    }
    ui.set_card_width(card_width);
}

fn liked_projection(
    ordered: &[usize],
    matches_query: impl Fn(usize) -> bool,
    is_playable: impl Fn(usize) -> bool,
) -> (Vec<usize>, Vec<usize>) {
    let visible = ordered.iter().copied().filter(|&index| matches_query(index)).collect();
    let playable = ordered.iter().copied().filter(|&index| is_playable(index)).collect();
    (visible, playable)
}

#[cfg(test)]
mod liked_projection_tests {
    use super::liked_projection;

    #[test]
    fn text_search_does_not_change_ordered_playback_context() {
        let ordered = [3, 1, 0, 2];
        let (visible, playable) = liked_projection(&ordered, |index| index == 0 || index == 1, |index| index != 1);
        assert_eq!(visible, [1, 0]);
        assert_eq!(playable, [3, 0, 2]);
        assert_eq!(visible.iter().find_map(|index| playable.iter().position(|row| row == index)), Some(1));
        let (empty, unchanged) = liked_projection(&ordered, |_| false, |index| index != 1);
        assert!(empty.is_empty());
        assert_eq!(unchanged, playable);
    }
}

fn refresh_likes(ui: &MainWindow, state: &mut State) {
    collections::refresh_artist_saved(ui, state);
    let app = ui.global::<App>();
    let query = track_search::Query::new(&app.get_liked_query());
    // Desktop search projects the sorted list without filtering playback.
    let mut indices: Vec<_> = state.liked_rows().filter(|&index| state.track(index).is_some()).collect();
    #[cfg(target_os = "android")]
    android_tags::filter(ui, state, &mut indices);
    track_search::sort(&mut indices, app.get_liked_sort(), |i| state.track(i),
        |i| track_search::timestamp(state.track(i)?.liked_at.as_ref()));
    let (visible, playable) = liked_projection(
        &indices,
        |index| state.track(index).is_some_and(|track| query.matches(track)),
        |index| state.track(index).is_some_and(|track| track.only_on_device.is_none()),
    );
    let rows = visible.iter().map(|&index| state.track_row(index)).collect::<Vec<_>>();
    let language = ui.global::<Language>().get_selected();
    app.set_liked_dates(ModelRc::new(VecModel::from(visible.iter().map(|&i|
        track_search::date_label(state.track(i).and_then(|t| t.liked_at.as_ref()), language)
    ).collect::<Vec<_>>())));
    app.set_liked_marks(if query.is_active() {
        ModelRc::new(VecModel::from(visible.iter().filter_map(|&i| state.track(i))
            .map(|track| query.marks(track)).collect::<Vec<_>>()))
    } else { ModelRc::default() });
    let rows_changed = state.list_model.row_count() != rows.len()
        || !state.list_model.iter().eq(rows.iter().cloned());
    if rows_changed { state.list_model.set_vec(rows); }
    app.set_visible_liked_count(visible.len() as i32);
    app.set_playable_liked_count(playable.len() as i32);
    let duration = state.liked_rows().filter_map(|index| state.track(index))
        .map(|track| track.duration_ms).sum::<f64>() as u64 / 1000;
    app.set_likes_duration(duration.min(i32::MAX as u64) as i32);
    let grid_changed = rows_changed || state.visible_likes != visible;
    state.visible_likes = visible;
    state.playable_likes = playable;
    if grid_changed { state.columns = 0; }
    rebuild_grid(ui, state);
}

// ---------------------------------------------------------------------------
// Frame statistics (from the rendering notifier)
// ---------------------------------------------------------------------------

struct FrameStats {
    started: Instant,
    last_frame: Option<Instant>,
    intervals_ms: Vec<f64>,
    window_start: usize,
    first_frame_printed: bool,
    navigation: Option<(i32, Instant, Option<Instant>, Vec<f64>)>,
}

impl FrameStats {
    fn new(started: Instant) -> Self {
        Self {
            started,
            last_frame: None,
            intervals_ms: Vec::new(),
            window_start: 0,
            first_frame_printed: false,
            navigation: None,
        }
    }

    fn record(&mut self) {
        let now = Instant::now();
        if let Some((page, started, previous, intervals)) = &mut self.navigation {
            if previous.is_none() {
                println!("NAV_FIRST_FRAME page={page} ms={:.2}", now.duration_since(*started).as_secs_f64() * 1000.0);
                *previous = Some(now);
            } else if now.duration_since(*started) <= Duration::from_millis(300) {
                if let Some(last) = previous.replace(now) {
                    intervals.push(now.duration_since(last).as_secs_f64() * 1000.0);
                }
            }
        }
        if !self.first_frame_printed {
            self.first_frame_printed = true;
            println!("FIRST_FRAME_MS={:.3}", now.duration_since(self.started).as_secs_f64() * 1000.0);
        }
        if let Some(last) = self.last_frame {
            let interval = now.duration_since(last).as_secs_f64() * 1000.0;
            if interval > 200.0 {
                println!("SLOW_FRAME ms={interval:.1} at={:.2}", now.duration_since(self.started).as_secs_f64());
            }
            if self.intervals_ms.len() < 120_000 {
                self.intervals_ms.push(interval);
            }
        }
        self.last_frame = Some(now);
    }

    fn finish_navigation(&mut self) {
        if let Some((page, _, _, mut intervals)) = self.navigation.take() {
            intervals.sort_by(f64::total_cmp);
            if let Some(max) = intervals.last() {
                let p95 = intervals[((intervals.len() - 1) as f64 * 0.95).round() as usize];
                println!("NAV_ANIMATION page={page} intervals={} p95_ms={p95:.2} max_ms={max:.2}", intervals.len());
            }
        }
    }

    fn start_navigation(&mut self, page: i32) {
        self.finish_navigation();
        self.navigation = Some((page, Instant::now(), None, Vec::new()));
    }

    fn begin_window(&mut self) {
        self.window_start = self.intervals_ms.len();
        self.last_frame = None;
    }

    fn print_window(&mut self, label: &str) {
        let window = &self.intervals_ms[self.window_start..];
        self.window_start = self.intervals_ms.len();
        if window.is_empty() {
            return;
        }
        let mut sorted = window.to_vec();
        sorted.sort_by(f64::total_cmp);
        let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
        let percentile = |p: f64| sorted[((sorted.len() - 1) as f64 * p).round() as usize];
        println!(
            "FRAME_STATS label={label} n={} mean={mean:.2} p50={:.2} p95={:.2} p99={:.2} max={:.2} over_budget={} missed_60hz_est={}",
            sorted.len(),
            percentile(0.50),
            percentile(0.95),
            percentile(0.99),
            sorted.last().copied().unwrap_or(0.0),
            sorted.iter().filter(|&&ms| ms > 1000.0 / 60.0).count(),
            sorted.iter().map(|ms| ((ms * 0.06).round() as u64).saturating_sub(1)).sum::<u64>()
        );
    }
}

fn attach_frame_stats<C: ComponentHandle>(ui: &C, stats: Rc<RefCell<FrameStats>>) {
    let result = ui.window().set_rendering_notifier(move |state, _api| {
        if matches!(state, slint::RenderingState::AfterRendering) {
            stats.borrow_mut().record();
        }
    });
    if let Err(error) = result {
        eprintln!("rendering notifier unavailable: {error:?}");
    }
}

// ---------------------------------------------------------------------------
// In-process memory metrics
// ---------------------------------------------------------------------------

fn smaps_rollup() -> (u64, u64, u64) {
    let Ok(text) = std::fs::read_to_string("/proc/self/smaps_rollup") else { return (0, 0, 0) };
    let mut pss = 0;
    let mut rss = 0;
    let mut swap = 0;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("Pss:") => pss = parts.next().and_then(|value| value.parse().ok()).unwrap_or(0),
            Some("Rss:") => rss = parts.next().and_then(|value| value.parse().ok()).unwrap_or(0),
            Some("SwapPss:") => swap = parts.next().and_then(|value| value.parse().ok()).unwrap_or(0),
            _ => {}
        }
    }
    (pss, rss, swap)
}

fn threads() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("Threads:"))
                .and_then(|line| line.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn print_metrics(label: &str, state: &State) {
    if label == "exit" { state.covers.print_metrics(); }
    let (pss, rss, swap) = smaps_rollup();
    let (position_ms, playing) = match state.desktop.audio.as_ref() {
        Some(audio) => (audio.position().as_millis() as u64, audio.is_playing()),
        None => (0, false),
    };
    println!(
        "METRICS label={label} pss_kb={pss} rss_kb={rss} swap_kb={swap} cover_bytes={} cover_entries={} cover_peak_bytes={} unique_decoded_covers={} threads={} position_ms={position_ms} playing={playing}",
        state.covers.used_bytes(),
        state.covers.len(),
        state.covers.peak_used_bytes(),
        state.covers.decoded_cover_count(),
        threads()
    );
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

/// A real-device smoke check for developers, using the same output path as the
/// UI. Requires an audio file of at least five seconds and an output device.
fn audio_smoke(path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    use oryva_platform::streaming::StreamingPlayer;
    let mut audio = StreamingPlayer::new()?;
    audio.set_volume(0.25);
    audio.play_file(path)?;
    if audio.duration() < Duration::from_secs(5) {
        return Err("Audio smoke needs a file of at least five seconds with known duration".into());
    }
    let wait = |audio: &StreamingPlayer, from: u64| -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if audio.failed() || audio.finished() { return Err("Audio output stopped unexpectedly".into()); }
            if audio.submitted_ms().saturating_sub(from) >= 500 { return Ok(()); }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err("Audio output made no progress".into())
    };
    wait(&audio, 0)?;
    audio.pause();
    std::thread::sleep(Duration::from_millis(250));
    let paused = audio.submitted_ms();
    std::thread::sleep(Duration::from_millis(250));
    if audio.failed() || audio.submitted_ms().saturating_sub(paused) > 250 {
        return Err("Audio did not pause".into());
    }
    audio.seek(0.5)?;
    let before = audio.submitted_ms();
    audio.play();
    wait(&audio, before)?;
    println!("AUDIO_SMOKE_OK submitted_ms={} position_ms={}", audio.submitted_ms(), audio.position().as_millis());
    Ok(())
}

#[cfg(target_os = "android")]
static ANDROID_DATA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

#[cfg(any(test, target_os = "android"))]
fn mobile_scale(size: slint::PhysicalSize, density: f32) -> f32 {
    let w = size.width as f32;
    let h = size.height as f32;
    if w == 0. || h == 0. { return density; }
    // Keep portrait phones on one layout grid. Wider tablet windows retain
    // their space, and the IME is an inset, not a change in display size.
    if w >= 600. * density && h < w * 1.75 { return density; }
    (w / 390.).min(h / 600.).max(w / 600.)
}

#[test]
fn phone_layout_is_independent_of_pixel_density() {
    for (w, h, density) in [(480, 854, 0.75), (720, 1280, 2.5), (918, 2000, 2.55),
        (1080, 2400, 2.), (1440, 3200, 4.)] {
        let scale = mobile_scale(slint::PhysicalSize::new(w, h), density);
        assert!((w as f32 / scale - 390.).abs() < 0.01);
    }
    assert_eq!(mobile_scale(slint::PhysicalSize::new(1600, 2400), 2.), 2.);
    assert_eq!(mobile_scale(slint::PhysicalSize::new(480, 600), 2.), 1.);
}

#[cfg(target_os = "android")]
thread_local! {
    static MOBILE_WINDOW: std::cell::RefCell<slint::Weak<MainWindow>> = Default::default();
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    let Some(data) = app.internal_data_path() else {
        eprintln!("Oryva: missing private application directory");
        return;
    };
    // Rust's Android temp_dir fallback (/data/local/tmp) is not writable
    // by sandboxed apps. Range identities, HLS segments and downloads all
    // use tempfile. Clean abandoned files once, never on activity recreation.
    if ANDROID_DATA.set(data).is_ok() {
        let scratch = ANDROID_DATA.get().unwrap().join("audio-tmp");
        if scratch.exists() {
            let _ = std::fs::remove_dir_all(&scratch);
        }
        if std::fs::create_dir_all(&scratch).is_err()
            || tempfile::env::override_temp_dir(&scratch).is_err()
        {
            eprintln!("Oryva: cannot initialize private audio storage");
            return;
        }
    }
    use slint::android::android_activity::{MainEvent, PollEvent};
    let display = app.clone();
    if let Err(error) = slint::android::init_with_event_listener(app.clone(), move |event| {
        if !matches!(event, PollEvent::Main(MainEvent::InitWindow { .. }
            | MainEvent::ConfigChanged { .. } | MainEvent::WindowResized { .. })) { return; }
        let Some(ui) = MOBILE_WINDOW.with_borrow(|weak| weak.upgrade()) else { return };
        let window = ui.window();
        let density = display.config().density().unwrap_or(160) as f32 / 160.;
        let scale_factor = mobile_scale(window.size(), density);
        if scale_factor > 0. && (window.scale_factor() - scale_factor).abs() > 0.001 {
            window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor });
            // Re-sync the native surface geometry AND system bar insets at this scale.
            if let Err(error) = window.show() { eprintln!("Oryva: Android resize: {error}"); }
            window.request_redraw();
        }
    }) {
        eprintln!("Oryva: Android initialization failed: {error}");
        return;
    }
    if let Err(error) = run_ui(Some(app)) {
        eprintln!("Oryva: startup failed: {error}");
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    run_ui(#[cfg(target_os = "android")] None)
}

fn connection_issue(ui: &MainWindow, issue: NetworkIssue) {
    if !ui.get_network_muted() && (ui.get_network_issue() == NetworkIssue::Idle
        || matches!(issue, NetworkIssue::Login | NetworkIssue::Session)) {
        ui.set_network_issue(issue);
    }
}

fn connection_restored(ui: &MainWindow, issue: NetworkIssue) {
    if ui.get_network_issue() == issue {
        ui.set_network_issue(NetworkIssue::Idle);
        ui.set_network_muted(false);
    }
}

fn catalog_unreachable(error: &str) -> bool {
    matches!(error.rsplit(": ").next(), Some("network request failed" | "request timed out"))
}

#[test]
fn vpn_hint_only_for_catalog_transport_errors() {
    assert!(catalog_unreachable("Oryva charts: network request failed"));
    assert!(catalog_unreachable("Audius: request timed out"));
    assert!(!catalog_unreachable("Oryva charts: HTTP 500"));
    assert!(!catalog_unreachable("Not signed in"));
}

fn run_ui(
    #[cfg(target_os = "android")] activity: Option<slint::android::AndroidApp>,
) -> Result<(), Box<dyn std::error::Error>> {
    settings::connect_device();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    if matches!(args.as_slice(), [flag] if flag == "--provider-window") {
        return provider_window::run().map_err(|_| "Provider window unavailable".into());
    }
    if matches!(args.as_slice(), [flag] if flag == "--version" || flag == "-V") {
        println!("Oryva {} (Native {}; {})", option_env!("ORYVA_REVISION").unwrap_or("unknown"), env!("CARGO_PKG_VERSION"),
            std::env::current_exe()?.display());
        return Ok(());
    }
    if let [flag, path] = args.as_slice() {
        if flag == "--audio-smoke" { return audio_smoke(std::path::Path::new(path)); }
    }
    if let [flag, path, time, bass, pulse] = args.as_slice() {
        if flag == "--vibe-frame" {
            let parse = |arg: &std::ffi::OsStr| -> Result<f32, Box<dyn std::error::Error>> {
                let value: f32 = arg.to_str().ok_or("invalid frame parameter")?.parse()?;
                if !value.is_finite() {
                    return Err("frame parameters must be finite".into());
                }
                Ok(value)
            };
            return VibeRenderer::new().save_comparison_frame(
                std::path::Path::new(path), parse(time)?, parse(bass)?, parse(pulse)?,
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Slint needs a platform before setting the Wayland app_id / X11 WM_CLASS.
        let mut backend = slint::BackendSelector::new();
        // xdg_toplevel has no absolute positioning. Both Slint windows share
        // one event loop, so use XWayland when available. Keep the Wayland
        // session environment intact for portal shortcuts and child processes.
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            && std::env::var_os("ORYVA_NATIVE_WAYLAND").is_none()
        {
            use slint::winit_030::winit::{event_loop::EventLoop, platform::x11::EventLoopBuilderExtX11};
            let mut builder = EventLoop::with_user_event();
            builder.with_x11();
            backend = backend.with_winit_event_loop_builder(builder);
        }
        backend.select()?;
        slint::set_xdg_app_id("oryva-native")?;
    }
    let options = Options::from_env();
    let started = Instant::now();
    let stats = Rc::new(RefCell::new(FrameStats::new(started)));

    if options.empty {
        let ui = EmptyWindow::new()?;
        if options.profile {
            attach_frame_stats(&ui, stats.clone());
        }
        if options.profile {
            let stats = stats.clone();
            let timer = Timer::default();
            timer.start(TimerMode::Repeated, Duration::from_secs(5), move || {
                stats.borrow_mut().print_window("empty-5s");
            });
            if let Some(duration) = options.duration {
                let timer = Timer::default();
                timer.start(TimerMode::SingleShot, duration, || {
                    let (pss, rss, swap) = smaps_rollup();
                    println!("FINAL_METRICS pss_kb={pss} rss_kb={rss} swap_kb={swap} threads={}", threads());
                    slint::quit_event_loop().ok();
                });
                // Keep the single-shot timer alive alongside the first one.
                std::mem::forget(timer);
            }
            std::mem::forget(timer);
        }
        ui.run()?;
        print_window_final(&stats, "empty-final");
        return Ok(());
    }

    let ui = MainWindow::new()?;
    ui.set_native_window_clip(cfg!(windows));
    ui.set_mobile(cfg!(target_os = "android"));
    #[cfg(target_os = "android")]
    MOBILE_WINDOW.replace(ui.as_weak());
    #[cfg(target_os = "android")]
    let _controls = activity.as_ref().and_then(|app| android_media::install(app, &ui));
    #[cfg(target_os = "android")]
    if let Some(activity) = activity {
        profile_media::PICKER_ACTIVITY.set(Some(activity.clone()));
        ui.on_background_task(move || {
            // AndroidApp owns both references for this Activity's lifetime.
            // Background the task instead of destroying the account worker.
            let Ok(vm) = (unsafe { jni::JavaVM::from_raw(activity.vm_as_ptr().cast()) }) else { return };
            let Ok(mut env) = vm.attach_current_thread() else { return };
            let object = unsafe { jni::objects::JObject::from_raw(activity.activity_as_ptr().cast()) };
            if env.call_method(&object, "moveTaskToBack", "(Z)Z", &[jni::objects::JValue::Bool(1)]).is_err() {
                let _ = env.exception_clear();
                eprintln!("Oryva: could not background Android task");
            }
        });
    }
    locale::install(&ui);
    ui.global::<App>().set_backdrop_grain(backdrop::grain());
    if let Some((width, height)) = std::env::var("ORYVA_UI_WINDOW_SIZE").ok()
        .and_then(|value| {
            let (width, height) = value.split_once('x')?;
            Some((width.parse::<u32>().ok()?, height.parse::<u32>().ok()?))
        })
    {
        ui.window().set_size(slint::PhysicalSize::new(width, height));
    }
    if options.profile {
        attach_frame_stats(&ui, stats.clone());
    }

    #[cfg(all(target_os = "android", feature = "android-fixture"))]
    let audio_fixture = {
        let directory = desktop::profile_dir()?;
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("fixture.wav");
        std::fs::write(&path, include_bytes!("../assets/data/oryva-fixture.wav"))?;
        Some(path)
    };
    #[cfg(not(all(target_os = "android", feature = "android-fixture")))]
    let audio_fixture = std::env::var_os("ORYVA_UI_AUDIO_FILE").map(PathBuf::from)
        .or_else(|| matches!(options.scenario.as_str(), "playback" | "vibe-playback" | "background-playback" | "visible-smoke" | "likes-smoke" | "audio-transport-smoke")
            .then(|| options.assets.join("data/oryva-fixture.wav")));
    let parity = std::env::var("ORYVA_UI_PARITY").as_deref() == Ok("1");
    let explicit_home_snapshot = std::env::var_os("ORYVA_UI_HOME_SNAPSHOT").map(PathBuf::from);
    let remote_enabled = !cfg!(all(target_os = "android", feature = "android-fixture"))
        && !parity && (!options.profile || matches!(options.scenario.as_str(), "login" | "account-smoke" | "account-profile" | "home-account-smoke" | "settings-account-smoke"))
        && matches!(options.scenario.as_str(), "idle" | "catalog-smoke" | "login" | "account-smoke" | "account-profile" | "home-account-smoke" | "settings-account-smoke")
        && explicit_home_snapshot.is_none()
        && std::env::var("ORYVA_UI_OFFLINE").as_deref() != Ok("1");
    let account_enabled = cfg!(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))
        && remote_enabled && options.scenario != "catalog-smoke";
    let settings_smoke = options.scenario == "settings-smoke";
    if settings_smoke && std::env::var_os("ORYVA_SLINT_DATA_DIR").is_none() {
        return Err("settings-smoke requires an isolated data directory".into());
    }
    let remember_session = !parity && !options.profile && (options.scenario == "idle" || settings_smoke)
        && options.duration.is_none() && std::env::var_os("ORYVA_UI_SCREENSHOT").is_none();
    let catalog = if remote_enabled { Some(Catalog::new()?) } else { None };
    let desktop = Desktop::open(&options.assets, audio_fixture, remember_session && !account_enabled, catalog.clone(), !account_enabled)?;
    let mut library = match desktop.library.snapshot() {
        Some(snapshot) => Library::load(&options.assets, snapshot)?,
        None => Library::empty(),
    };
    let explicit_fixture = explicit_home_snapshot.is_some();
    let snapshot_dir = explicit_home_snapshot
        .or_else(|| (!parity && !remote_enabled && options.scenario == "idle" && !options.profile)
            .then(|| options.assets.join("home-fixture")));
    let seed_fixture_history = explicit_fixture && snapshot_dir.as_ref().is_some_and(|path| path.join("catalog.json").is_file());
    if let Some(directory) = snapshot_dir.filter(|path| path.join("catalog.json").is_file()) {
        let snapshot = home_snapshot::HomeSnapshot::load(&directory, &mut library)?;
        let app = ui.global::<App>();
        app.set_trends_russia(snapshot.russia);
        app.set_trends_world(snapshot.world);
        app.set_release_model(snapshot.releases);
        app.set_weekly_chart(snapshot.weekly);
        app.set_all_time_chart(snapshot.all_time);
    }
    let mixes = if remote_enabled { Vec::new() } else { home::build_mix_cards(&library, desktop.library.visible()) };
    let weak = ui.as_weak();
    let covers = CoverCache::new(cover_budget(), options.profile, catalog.clone(), move || {
        let _ = weak.upgrade_in_event_loop(|ui| ui.global::<App>().invoke_covers_ready());
    });
    if options.profile {
        println!(
            "FIXTURE tracks={} unique_cover_urls={} available_covers={} manifest={} cover_budget_bytes={}",
            library.len(), library.unique_cover_urls, library.covers.len(), library.has_manifest,
            cover_budget(),
        );
    }
    let grid_model = Rc::new(VecModel::<GridRow>::default());
    let list_model = Rc::new(VecModel::<TrackRow>::default());
    let queue_model = Rc::new(VecModel::<QueueRow>::default());
    let history_model = Rc::new(VecModel::<TrackRow>::default());
    // Slot 0 has no artwork. Tracks sharing an original URL share one slot.
    let cover_epochs = Rc::new(VecModel::from(vec![0; library.covers.len() + 1]));
    let cover_slots: Vec<i32> = library.tracks.iter()
        .map(|track| track.cover_id.map_or(0, |id| id as i32 + 1))
        .collect();
    let track_cover_slots = Rc::new(VecModel::from(cover_slots));
    ui.global::<App>().set_track_cover_slots(ModelRc::new(track_cover_slots.clone()));
    ui.global::<App>().set_cover_epochs(ModelRc::new(cover_epochs.clone()));

    let liked_ids = if account_enabled { HashSet::new() } else {
        desktop.library.visible().iter().map(|track| track.id.clone()).collect()
    };
    let state = Rc::new(RefCell::new(State {
        sleep_timer: None,
        startup: None,
        session_restore_error: false,
        desktop,
        library,
        covers,
        vibe: vibe::VibeView::new(ui.as_weak()),
        vibe_launch: None,
        charts: trends::Controller::default(),
        releases: new_releases::Controller::default(),
        followers: Default::default(),
        columns: 0,
        max_scroll: 0.0,
        window_width: 1180.0,
        window_height: 760.0,
        content_width: 0.0,
        grid_model: grid_model.clone(),
        list_model: list_model.clone(),
        queue_model: queue_model.clone(),
        history_model: history_model.clone(),
        history_plays: Vec::new(),
        history_mix_identities: HashMap::new(),
        history_recent: Vec::new(),
        history_last_fetch: None,
        history_cursor: None,
        mixes,
        has_server_mixes: false,
        shown_index: None,
        credits_dirty: false,
        mirror: None,
        remote_notice_until: None,
        element_notice_until: None,
        effects_view: effects::ViewCache::default(),
        lyrics_view: lyrics::View::default(),
        backdrop: None,
        shown_queue_session: None,
        fetches: if account_enabled { None } else { catalog.clone().map(remote::Fetches::new) },
        remote_tracks: HashMap::new(),
        remote_indices: HashMap::new(),
        remote_covers: Vec::new(),
        remote_cover_ids: HashMap::new(),
        track_cover_slots,
        cover_epochs: cover_epochs.clone(),
        popular: Vec::new(),
        trending: Vec::new(),
        search_results: Vec::new(),
        shown_history_signature: None,
        home_pending: if remote_enabled && !account_enabled { remote::HOME_FEED_COUNT } else { 0 },
        home_errors: Vec::new(),
        catalog,
        liked_indices: account_enabled.then(Vec::new),
        offline_likes: None,
        liked_ids,
        catalog_likes: Vec::new(),
        local_likes: Vec::new(),
        playlists: Vec::new(),
        saved_playlists: Vec::new(),
        youtube_playlists: Vec::new(),
        saved_albums: Vec::new(),
        saved_artists: Vec::new(),
        saved_collection_dates: HashMap::new(),
        pins: Vec::new(),
        account_commands: None,
        playlist_items: Vec::new(),
        recent_playlists: Default::default(),
        playlist_previews: HashMap::new(),
        electron_art: HashMap::new(),
        preview_pending: None,
        playlist_id: String::new(),
        playlist_revision: 0.0,
        playlist_context: String::new(),
        collections: collections::Collections::default(),
        visible_likes: Vec::new(),
        playable_likes: Vec::new(),
        #[cfg(target_os = "android")]
        tags: Default::default(),
        local_media: local_media::View::default(),
        privacy_save: account::PrivacySave::default(),
    }));

    ui.set_grid_model(ModelRc::new(grid_model));
    ui.set_list_model(ModelRc::new(list_model));
    ui.set_queue_model(ModelRc::new(queue_model));
    ui.set_history_model(ModelRc::new(history_model));
    {
        let state = state.borrow();
        home::publish_mixes(&ui.global::<App>(), &state.mixes);
    }
    {
        let mut state = state.borrow_mut();
        let restored = state.desktop.player.queue().entries().iter()
            .filter(|track| state.desktop.index_of(&track.id).is_none())
            .map(|track| track.as_ref().clone()).collect();
        state.register_tracks(restored);
        if seed_fixture_history {
            let rows: Vec<_> = (0..state.library.len()).rev()
                .filter(|&i| state.track_cover_slots.row_data(i).is_some_and(|slot| slot > 0))
                .take(6).map(|i| state.track_row(i)).collect();
            state.history_model.set_vec(rows);
            state.history_recent = history::recent_from_flat(&state.history_model);
            state.shown_history_signature = None;
            history::publish_fixture(&ui, &state);
        }
        refresh_likes(&ui, &mut state);
        collections::library_rows(&ui, &state);
        let app = ui.global::<App>();
        app.set_catalog_enabled(remote_enabled);
        if remote_enabled && !account_enabled {
            app.set_home_status("Loading catalog…".into());
            app.set_home_loading(true);
            app.set_weekly_loading(true);
            app.set_all_time_loading(true);
        }
        app.set_track_count(state.library.len() as i32);
        app.set_likes_ready(!account_enabled);
        app.set_view_mode(state.desktop.liked_view);
        ui.set_liked_thumbs(ModelRc::new(VecModel::from(liked_thumbs(&state))));
        if !account_enabled {
            ui.set_sidebar_pins(ModelRc::new(VecModel::from(sidebar_pins(&options.assets))));
        }
        ui.global::<Shell>().set_expanded(state.desktop.sidebar_expanded);
        publish_player(&ui, &mut state);
    }

    if options.profile {
        ui.window().on_close_requested(|| {
            println!("WINDOW_CLOSE_REQUESTED");
            slint::CloseRequestResponse::HideWindow
        });
    }
    install_callbacks(&ui, state.clone(), cover_epochs);
    collections::install(&ui, state.clone());
    new_releases::install(&ui, state.clone());
    local_media::install(&ui, state.clone());
    effects::install(&ui, state.clone());
    settings::install(&ui, state.clone());
    ui.on_retry_network({
        let weak = ui.as_weak();
        let state = state.clone();
        move |issue| {
            let Some(ui) = weak.upgrade() else { return };
            match issue {
                NetworkIssue::Home => {
                    let mut state = state.borrow_mut();
                    let Some(fetches) = state.fetches.as_mut() else { return };
                    fetches.retry_home();
                    state.home_errors.clear();
                    state.home_pending = remote::HOME_FEED_COUNT;
                    let app = ui.global::<App>();
                    app.set_home_status("".into());
                    app.set_home_loading(true);
                    app.set_weekly_loading(true);
                    app.set_all_time_loading(true);
                }
                NetworkIssue::Search => ui.global::<Shell>().invoke_search(ui.global::<App>().get_search_text(), true),
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                NetworkIssue::Updates => settings::update(&ui, true),
                _ => {}
            }
        }
    });
    {
        let state = state.borrow();
        settings::publish(&ui, &state.desktop.player.preferences);
        settings::restore_library(&ui, &state);
    }
    lyrics::install(&ui, state.clone());
    install_window_callbacks(&ui, &state);
    if parity {
        prepare_parity(&ui, &state);
    }
    let mut timers = install_timers(&ui, state.clone(), &options, stats.clone(),
        account_enabled && options.scenario == "idle");
    if options.scenario == "idle" && !parity {
        startup::install(&ui, &state);
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
        if account_enabled {
            settings::update(&ui, true);
        }
    }
    timers.push(settings::install_storage(&ui, state.clone()));
    timers.push(discord::install(&ui, state.clone()));
    #[cfg(target_os = "linux")]
    if options.scenario == "idle" || options.scenario == "audio-transport-smoke" {
        timers.push(mpris::install(&ui, state.clone()));
    }
    timers.push(connect::install(&ui, state.clone(), account_enabled && options.scenario == "idle"));
    timers.push(downloads::install(&ui, state.clone()));
    timers.push(imports::install(&ui, state.clone()));
    comments::install(&ui, state.clone());
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        timers.push(overlay::install(&ui, state.clone()));
        timers.extend(global_shortcuts::install(&ui, state.clone()));
    }
    if account_enabled {
        timers.push(account::install(
            &ui, state.clone(), (options.scenario == "account-profile").then_some(started),
        ));
    } else {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.global::<App>().on_toggle_like(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else { return };
            let mut state = state.borrow_mut();
            let Some(id) = state.track(index).map(|track| track.id.clone()) else { return };
            let mut likes = state.offline_likes.take().unwrap_or_else(|| (0..state.library.len()).collect());
            if let Some(position) = likes.iter().position(|&liked| liked == index) {
                likes.remove(position);
                state.liked_ids.remove(&id);
            } else {
                likes.insert(0, index);
                state.liked_ids.insert(id);
                if ui.global::<App>().get_now_index() == index as i32 { state.vibe.trigger_like(); }
            }
            let app = ui.global::<App>();
            app.set_track_count(likes.len() as i32);
            app.set_now_liked(likes.iter().any(|&liked| liked as i32 == app.get_now_index()));
            state.offline_likes = Some(likes);
            local_media::refresh_rows(&ui, &state);
            history::refresh_likes(&ui, &state);
            account::refresh_track_hearts(&ui, &state);
            state.sync_vibe_likes();
            refresh_likes(&ui, &mut state);
            collections::library_rows(&ui, &state);
            ui.set_liked_thumbs(ModelRc::new(VecModel::from(liked_thumbs(&state))));
        });
    }
    // Start the dedicated library smoke directly on its target page instead
    // of racing the first Home frame with the profiling timer.
    if options.scenario == "library" {
        ui.global::<App>().invoke_nav(1);
    }
    if matches!(options.scenario.as_str(), "library-shot" | "playlist-create-shot") && !remote_enabled {
        let app = ui.global::<App>();
        app.invoke_nav(3);
        if options.scenario == "playlist-create-shot" {
            ui.global::<Auth>().set_enabled(true);
            app.invoke_nav(7);
        }
    }
    if options.scenario == "window-state-smoke" {
        ui.global::<App>().invoke_nav(1);
        timers.push(visible_smoke::start_window_state(&ui));
    }
    if options.scenario == "history-screenshot" && seed_fixture_history {
        ui.global::<App>().invoke_nav(5);
    }
    if matches!(options.scenario.as_str(), "profile-screenshot" | "public-profile-screenshot" | "followers-screenshot") {
        visible_smoke::seed_profile(&ui, &state.borrow(), options.scenario != "public-profile-screenshot");
        if options.scenario == "followers-screenshot" {
            visible_smoke::seed_followers(&ui, &state.borrow());
        }
    }
    if !account_enabled && matches!(options.scenario.as_str(),
        "crop-avatar-screenshot" | "crop-banner-screenshot" | "crop-cover-screenshot") {
        let auth = ui.global::<Auth>();
        auth.set_locked(false);
        auth.set_crop_banner(options.scenario == "crop-banner-screenshot");
        auth.set_crop_cover(options.scenario == "crop-cover-screenshot");
        let gradient = image::RgbImage::from_fn(900, 600, |x, y| {
            image::Rgb([(x * 255 / 900) as u8, (y * 255 / 600) as u8, 145])
        });
        auth.set_crop(profile_media::display(&image::DynamicImage::ImageRgb8(gradient)));
    }
    if let Some(page) = match options.scenario.as_str() {
        "settings-screenshot" => Some(SettingsPage::Playback),
        "settings-audio-screenshot" => Some(SettingsPage::Audio),
        "settings-appearance-screenshot" => Some(SettingsPage::Appearance),
        "settings-shortcuts-screenshot" => Some(SettingsPage::Shortcuts),
        "settings-overlay-screenshot" => Some(SettingsPage::Overlay),
        "settings-youtube-screenshot" => Some(SettingsPage::Youtube),
        "settings-spotify-screenshot" => Some(SettingsPage::Spotify),
        "settings-yandex-screenshot" => Some(SettingsPage::Yandex),
        "settings-connect-screenshot" | "settings-peers-screenshot" => Some(SettingsPage::Connect),
        "settings-discord-screenshot" => Some(SettingsPage::Discord),
        "settings-account-screenshot" | "settings-password-screenshot" | "settings-email-screenshot"
        | "settings-email-light-screenshot" if !account_enabled => {
            let auth = ui.global::<Auth>();
            auth.set_enabled(true);
            auth.set_name("Listener".into());
            auth.set_username("listener".into());
            auth.set_email("listener@example.invalid".into());
            auth.set_joined("2026-10-12".into());
            auth.set_can_reset(true);
            auth.set_sessions(slint::ModelRc::new(slint::VecModel::from(vec![SessionRow {
                id: "fixture".into(),
                title: "Linux · Oryva Native".into(),
                platform: "Linux".into(),
                current: true,
                online: true,
                time: "2026-11-24".into(),
                ..Default::default()
            }])));
            if options.scenario != "settings-account-screenshot" {
                let email = options.scenario.starts_with("settings-email");
                let light = options.scenario == "settings-email-light-screenshot";
                if email {
                    auth.set_can_change_email(true);
                } else {
                    auth.set_password_challenge("fixture".into());
                }
                let weak = ui.as_weak();
                Timer::single_shot(Duration::from_millis(1000), move || {
                    if let Some(ui) = weak.upgrade() {
                        if email {
                            ui.global::<Theme>().set_preset(if light { 8 } else { 4 });
                            ui.global::<Settings>().set_account_dialog(AccountDialog::Email);
                        } else {
                            ui.global::<Settings>().set_account_dialog(AccountDialog::Password);
                        }
                    }
                });
            }
            Some(SettingsPage::Account)
        }
        "settings-profile-screenshot" => Some(SettingsPage::Profile),
        "settings-storage-screenshot" => Some(SettingsPage::Storage),
        "settings-about-screenshot" => Some(SettingsPage::About),
        _ => None,
    } {
        // Opening Settings suspends the hero. Let the fixture paint behind
        // the glass first, as it does when navigating from Home.
        let weak = ui.as_weak();
        let open = move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<App>().invoke_nav(4);
                ui.global::<Settings>().invoke_select_page(page);
            }
        };
        if parity && options.scenario != "settings-peers-screenshot" {
            Timer::single_shot(Duration::from_millis(500), open);
        } else {
            open();
        }
        if options.scenario == "settings-peers-screenshot" && !account_enabled {
            let settings = ui.global::<Settings>();
            settings.set_connect_channel("abcdef".into());
            settings.set_device_name("PC (Fedora Linux)".into());
            settings.set_connect_linked(true);
            settings.set_peer_phones(ModelRc::new(VecModel::from(vec![true])));
            settings.set_peers(ModelRc::new(VecModel::from(vec!["Phone (A17)".into()])));
            settings.set_playing_peer(0);
        }
    }
    if options.scenario == "home-smoke" {
        timers.push(visible_smoke::start_home(&ui));
    }
    if matches!(options.scenario.as_str(), "playlist-search-smoke" | "playlist-search-screenshot") {
        if let Some(timer) = visible_smoke::start_playlist(&ui, state.clone(), options.scenario == "playlist-search-smoke") {
            timers.push(timer);
        }
    }
    if options.scenario == "home-native-pointer-smoke" {
        if !cfg!(target_os = "linux") || !seed_fixture_history {
            return Err("home-native-pointer-smoke requires the Linux synthetic Home fixture".into());
        }
        #[cfg(target_os = "linux")]
        timers.push(visible_smoke::start_home_native_pointer(&ui));
    }
    if settings_smoke {
        timers.push(visible_smoke::start_settings(&ui, state.clone(), options.assets.clone()));
    }
    if options.scenario == "home-lower-smoke" && seed_fixture_history {
        timers.push(visible_smoke::start_home_lower(&ui));
    }
    if options.scenario == "local-smoke" {
        timers.push(visible_smoke::start_local(&ui, state.clone())?);
    }
    if matches!(options.scenario.as_str(), "local-empty-screenshot" | "local-imported-screenshot" | "local-lyrics-screenshot") {
        timers.push(visible_smoke::start_local_screenshot(&ui, state.clone(),
            options.scenario == "local-lyrics-screenshot", options.scenario != "local-empty-screenshot")?);
    }
    if options.scenario == "visible-smoke" {
        timers.push(visible_smoke::start(&ui));
    }
    if options.scenario == "audio-transport-smoke" {
        if std::env::var_os("ORYVA_SLINT_DATA_DIR").is_none() {
            return Err("audio-transport-smoke requires an isolated data directory".into());
        }
        timers.push(visible_smoke::start_audio_transport(&ui, state.clone()));
    }
    if options.scenario == "likes-smoke" {
        timers.push(visible_smoke::start_likes(&ui, state.clone()));
    }
    if options.scenario == "catalog-smoke" {
        timers.push(visible_smoke::start_catalog(&ui));
    }
    if options.scenario == "global-search-smoke" {
        if !seed_fixture_history {
            return Err("global-search-smoke requires a synthetic Home fixture".into());
        }
        timers.push(visible_smoke::start_global_search(&ui));
    }
    if matches!(options.scenario.as_str(), "global-search-results-screenshot" | "global-search-empty-screenshot") {
        if !seed_fixture_history {
            return Err("global search screenshots require a synthetic Home fixture".into());
        }
        visible_smoke::seed_global_search_screenshot(&ui, options.scenario == "global-search-results-screenshot");
    }
    if matches!(options.scenario.as_str(), "home-account-smoke" | "settings-account-smoke") {
        if !account_enabled { return Err("Account smoke requires the online account service".into()); }
        timers.push(visible_smoke::start_home_account(&ui, options.scenario == "settings-account-smoke")?);
    }
    if options.scenario == "account-smoke" && account_enabled {
        timers.push(visible_smoke::start_account(&ui));
    }

    #[cfg(any(target_os = "linux", windows))]
    let tray_session = !options.profile && !parity && options.scenario == "idle" && options.duration.is_none();
    #[cfg(not(any(target_os = "linux", windows)))]
    let tray_session = false;
    #[cfg(any(target_os = "linux", windows))]
    if tray_session {
        timers.push(tray::install(&ui));
    }
    if tray_session || options.scenario == "hide" || (options.scenario == "playback" && options.duration.is_some()) {
        // Timed profiles own their lifetime even if their last window hides.
        ui.show()?;
        slint::run_event_loop_until_quit()?;
    } else {
        ui.run()?;
    }
    drop(timers);
    {
        let mut state = state.borrow_mut();
        state.desktop.checkpoint_history(true, true, false);
        state.desktop.flush_history();
        if let Err(error) = state.desktop.save_session(ui.global::<Shell>().get_expanded()) {
            eprintln!("save native session: {error}");
        }
        #[cfg(target_os = "android")]
        if let Some(commands) = state.account_commands.take() {
            let _ = commands.send(account::Command::ActivityDestroyed);
        }
        print_metrics("exit", &state);
    }
    print_window_final(&stats, "final");
    Ok(())
}

fn print_window_final(stats: &Rc<RefCell<FrameStats>>, label: &str) {
    stats.borrow_mut().print_window(label);
}

fn playback_message(error: &str) -> &'static str {
    if error.contains("LOGIN_REQUIRED") {
        "Sign in to keep YouTube playback working"
    } else if error.contains("429") || error.contains("rate limited") {
        "Rate limited. Try again later."
    } else if error.contains("Element unavailable") {
        "Element is currently unavailable"
    } else {
        "Cannot play this track. Try again."
    }
}

fn prefetch_queue_neighbors(state: &mut State, cursor: i32, mobile: bool) {
    if cursor < 0 { return; }
    for position in [cursor + 1, cursor - 1] {
        let Some(row) = usize::try_from(position).ok().and_then(|i| state.queue_model.row_data(i)) else { continue };
        let Some(slot) = usize::try_from(row.index).ok().and_then(|i| state.track_cover_slots.row_data(i)) else { continue };
        if slot <= 0 { continue; }
        let (size, corner_radius) = if mobile { (384, 0) } else { (512, 19) };
        let key = CoverKey { cover: slot as usize - 1, size, corner_radius, blurred: false };
        if state.covers.cached_preview(key).is_none() {
            let _ = state.cover_image(key);
        }
    }
}

// Resolve the queue's origin while its collection is still available. Keep
// the label when the user browses away; never display opaque context IDs.
fn player_source(ui: &MainWindow, state: &State, context: &str, track: Option<&Track>)
    -> (&'static str, SharedString)
{
    let app = ui.global::<App>();
    let album = || track.and_then(|t| t.album.as_ref()).map(|a| a.title.as_str()).unwrap_or("");
    let detail = || if app.get_detail_context().as_str() == context { app.get_detail().title } else { SharedString::default() };
    if let Some(id) = context.strip_prefix("playlist:") {
        if let Some(mix) = state.mixes.iter().find(|m| m.id == id) {
            return ("Mix", mix.title.clone());
        }
        let title = state.playlists.iter().find(|p| p.id == id).map(|p| p.title.as_str().into())
            .or_else(|| state.saved_playlists.iter().chain(&state.youtube_playlists)
                .find(|p| p.id.as_str() == id).map(|p| p.title.clone()))
            .unwrap_or_else(|| if state.playlist_context == context { ui.get_playlist_title() } else { detail() });
        return ("Playlist", title);
    }
    if context.starts_with("album:") {
        let title = detail();
        return ("Album", if title.is_empty() { album().into() } else { title });
    }
    if context.starts_with("artist:") {
        let title = detail();
        return ("Artist", if title.is_empty() { track.map_or("", |t| t.artists.as_str()).into() } else { title });
    }
    let label = match context {
        "connect" if !album().is_empty() => return ("Album", album().into()),
        "connect" => "Oryva Connect",
        "likes" => "Liked Songs",
        "local" => "My tracks",
        "library" => "Library",
        "recent" => "Recently played",
        "history" => "History",
        "profile:bio" => "Profile",
        "search" => "Search",
        "home:weekly" => "Listening right now",
        "home:all-time" => "Most listened of all time",
        "my-vibe" => "My Vibe",
        s if s.starts_with("radio:vibe:") => "My Vibe",
        s if s.starts_with("radio:") => "Radio",
        s if s.starts_with("trends:") => "Trending",
        _ if !album().is_empty() => return ("Album", album().into()),
        _ => "Queue",
    };
    (label, SharedString::default())
}

fn publish_audio_format(app: &App, audio: Option<&oryva_platform::streaming::StreamingPlayer>) {
    let codec = audio.map_or("", |a| a.codec.as_str());
    if app.get_audio_codec().as_str() != codec { app.set_audio_codec(codec.into()); }
    let (average, current_bps) = audio.map_or((0,0), |a| a.measured_bps());
    app.set_audio_kbps((current_bps.saturating_add(500) / 1000) as i32);
    app.set_average_kbps((average.saturating_add(500) / 1000) as i32);
    app.set_declared_kbps(audio.map_or(0, |a| a.metadata().declared_kbps as i32));
    let (hz, bits) = audio.map_or((0,0), |a| a.backend_format());
    app.set_backend_hz(hz as i32);
    app.set_backend_bits(bits as i32);
}

fn publish_player(ui: &MainWindow, state: &mut State) {
    if state.mirror.is_some() && matches!(state.desktop.player.status, Status::Playing | Status::Loading) {
        state.mirror = None;
        state.effects_view = Default::default();
        ui.global::<Settings>().set_playing_peer(-1);
    }
    // Refill tracks are new catalog entries, not necessarily in the library.
    if state.mirror.is_none() && (state.shown_queue_session != Some(state.desktop.player.queue().session())
        || state.queue_model.row_count() != state.desktop.player.queue().entries().len()) {
        let missing: Vec<_> = state.desktop.player.queue().entries().iter()
            .filter(|track| state.index_of(&track.id).and_then(|i| state.track(i))
                .is_none_or(|old| old.music_video_type.is_none() && track.music_video_type.is_some()
                    || old.cover_url.is_empty() && !track.cover_url.is_empty()))
            .map(|track| (**track).clone()).collect();
        if !missing.is_empty() { state.register_tracks(missing); }
        let missing_slots: Vec<_> = state.desktop.player.queue().entries().iter()
            .filter_map(|t| state.index_of(&t.id))
            .filter(|&i| state.track_cover_slots.row_data(i) == Some(0)).collect();
        for index in missing_slots { state.fill_queue_artwork(index); }
    }
    #[cfg(target_os = "android")]
    android_media::publish(ui, state);
    let app = ui.global::<App>();
    let player = &state.desktop.player;
    let queue = player.queue();
    let remote = state.mirror.as_ref();
    app.set_mirroring(remote.is_some());
    let current = remote.map(|r| &r.queue[0]).or_else(|| queue.current());
    let context = if remote.is_some() { "connect" } else { queue.context().unwrap_or_default() };
    let index = current.and_then(|track| state.index_of(&track.id));
    let artwork_changed = index != state.shown_index;
    let opening_player = player.fullscreen && !app.get_fullscreen_player();
    if app.get_playing_context().as_str() != context || app.get_source_kind().is_empty()
        || (artwork_changed && (context.is_empty() || context == "connect" || app.get_source_title().is_empty())) {
        let (kind, title) = player_source(ui, state, context, current);
        app.set_source_kind(kind.into());
        app.set_source_title(title);
    }
    ui.global::<Comments>().set_supported(state.desktop.account_owner().is_some()
        && current.is_some_and(|track| oryva_platform::account::comments::supported(&track.id)));
    let upcoming = state.desktop.upcoming_artwork()
        .filter(|_| remote.is_none() && !app.get_reduced_motion())
        .and_then(|(id, progress)| {
            let slot = state.track_cover_slots.row_data(state.index_of(id)?)?;
            (slot > 0).then_some((slot, progress))
        });
    app.set_upcoming_cover(upcoming.map_or(0, |(slot, _)| slot));
    let fade = upcoming.map(|(_, progress)| progress).or_else(|| state.desktop.crossfade_progress())
        .filter(|_| remote.is_none() && index.is_some());
    if upcoming.is_some() {
        app.set_outgoing_cover(index.and_then(|i| state.track_cover_slots.row_data(i)).unwrap_or(0));
    } else if artwork_changed {
        let slot = state.shown_index.filter(|_| index.is_some() && !app.get_reduced_motion())
            .and_then(|i| state.track_cover_slots.row_data(i));
        app.set_outgoing_cover(slot.unwrap_or(0));
    }
    app.set_crossfade_progress(fade.unwrap_or(1.));
    let title = current.map_or("", |track| {
        index.and_then(|i| state.remote_tracks.get(&i))
            .filter(|stored| remote.is_none() && !stored.title.is_empty() && stored.title != stored.id
                && !prefer_title(stored, &track.title))
            .unwrap_or(track).title.as_str()
    });
    if app.get_now_title() != title { app.set_now_title(title.into()); }
    if artwork_changed {
        state.shown_index = index;
        app.set_now_index(index.map_or(-1, |index| index as i32));
        let stored = index.and_then(|i| state.track(i)).cloned();
        state.collections.releases.select(ui, current, stored.as_ref());
    }
    if artwork_changed || state.credits_dirty {
        state.credits_dirty = false;
        let stored = index.filter(|_| remote.is_none()).and_then(|i| state.track(i));
        let mut credits = current.map(|t| collections::playback_credits(t, stored)).unwrap_or_default();
        app.set_now_artists(credits.iter().map(|c| c.title.as_str()).collect::<Vec<_>>().join(", ").into());
        for credit in &mut credits {
            if !credit.id.is_empty() && let Some(artist) = state.saved_artists.iter().cloned()
                .chain(app.get_search_collections().iter()).find(|row| row.kind == collections::ARTIST && row.id == credit.id && row.cover_slot > 0) {
                credit.cover_slot = artist.cover_slot;
            }
        }
        let catalog = state.catalog.clone().filter(|_| current.is_some_and(|t| !t.id.starts_with("local:")));
        let n = credits.len().min(3);
        state.collections.load_portraits(catalog, state.covers.disk.as_ref(), &mut credits[..n], ui.global::<Language>().get_selected() as usize);
        app.set_now_credits(ModelRc::new(VecModel::from(credits)));
    }
    if artwork_changed {
        app.set_now_explicit(current.is_some_and(|track| track.explicit == Some(true)));
        app.set_now_origin(current.map_or(TrackOrigin::Unmarked, |track| track_origin(&track.id)));
        app.set_now_liked(current.is_some_and(|track| if state.liked_indices.is_some() {
            state.liked_ids.contains(&track.id)
        } else {
            index.is_some_and(|index| state.liked_rows().any(|liked| liked == index))
        }));
        if index.is_none() {
            ui.global::<Shell>().set_queue_open(false);
            app.set_devices_open(false);
            app.set_volume_open(false);
        }
        app.set_progress_tint(slint::Color::from_argb_u8(31, 255, 255, 255));
        app.set_light_progress_tint(slint::Color::from_argb_u8(15, 0, 0, 0));
    }
    if player.status == Status::Playing && state.liked_indices.is_none() {
        if let Some(index) = index {
            if state.history_model.row_data(0).is_none_or(|first| first.index != index as i32) {
                let mut history: Vec<_> = state.history_model.iter()
                    .filter(|row| row.index != index as i32).take(99).collect();
                history.insert(0, state.track_row(index));
                state.history_model.set_vec(history);
                state.history_recent = history::recent_from_flat(&state.history_model);
                state.shown_history_signature = None;
            }
        }
    }
    if let Some(remote) = remote {
        let queue_changed = state.shown_queue_session.take().is_some() || remote.dirty.replace(false);
        if queue_changed {
            app.set_queue_context_position(-1);
            publish_queue_rows(&state.queue_model, remote.queue.iter().enumerate().map(|(i, track)| QueueRow {
                origin: track_origin(&track.id),
                index: state.index_of(&track.id).map_or(-1, |index| index as i32),
                title: track.title.as_str().into(), artists: track.artists.as_str().into(), current: i == 0,
            }).collect());
        }
        app.set_queue_position(0);
        app.set_playing_context("connect".into());
        app.set_fullscreen_player(player.fullscreen);
        app.set_vibe_playing(false);
        app.set_vibe_artist("".into());
        app.set_player_error(if state.remote_notice_until.is_some_and(|until| until > Instant::now()) {
            "Unavailable on remote devices"
        } else { "" }.into());
        app.set_player_loading_audio(false);
        app.set_player_load_progress(0);
        app.set_youtube_retry_session("".into());
        remote.publish(&app);
        if opening_player || (queue_changed && (ui.get_mobile() || player.fullscreen)) {
            prefetch_queue_neighbors(state, 0, ui.get_mobile());
        }
        if artwork_changed { update_player_colors(ui, state, None); }
        return;
    }
    state.remote_notice_until = None;
    let queue_changed = Some(queue.session()) != state.shown_queue_session || app.get_shuffle() != queue.is_shuffled()
        || state.queue_model.row_count() != queue.entries().len() || app.get_queue_position() != queue.cursor();
    if queue_changed {
        state.shown_queue_session = Some(queue.session());
        app.set_queue_context_position(-1);
        let rows: Vec<_> = queue.entries().iter().enumerate().map(|(position, track)| QueueRow {
            origin: track_origin(&track.id),
            index: state.index_of(&track.id).map_or(-1, |index| index as i32),
            title: track.title.as_str().into(),
            artists: track.artists.as_str().into(),
            current: position as i32 == queue.cursor(),
        }).collect();
        publish_queue_rows(&state.queue_model, rows);
    }
    app.set_queue_position(queue.cursor());
    let seeking = player.status == Status::Playing && state.desktop.audio.as_ref().is_some_and(|audio| audio.is_seeking());
    app.set_playing(player.status == Status::Playing && !seeking);
    if app.get_playing_context().as_str() != queue.context().unwrap_or_default() {
        app.set_playing_context(queue.context().unwrap_or_default().into());
    }
    let character = vibe_taste::Character::from_index(player.preferences.vibe_character);
    let mood = vibe_taste::Mood::from_index(player.preferences.vibe_mood);
    app.set_vibe_character(character.index());
    let language = vibe_language::Language::from_key(&player.preferences.vibe_language);
    app.set_vibe_mood(mood.index());
    app.set_vibe_language(language.index());
    app.set_vibe_language_label(match language.key() {
        "instrumental" => "No vocals",
        "hi" => "India",
        "id" => "Indonesia",
        _ => language.label(),
    }.into());
    app.set_vibe_artist(state.desktop.vibe_artist().unwrap_or_default().into());
    app.set_vibe_playing(matches!(player.status, Status::Playing | Status::Loading)
        && vibe_taste::Character::from_context(queue.context()) == Some(character)
        && vibe_taste::Mood::from_context(queue.context()) == mood
        && vibe_language::Language::from_context(queue.context()) == language);
    let duration_ms = player.timeline_duration_ms();
    app.set_progress(if duration_ms > 0.0 {
        (player.position_ms / duration_ms).clamp(0.0, 1.0) as f32
    } else { 0.0 });
    app.set_elapsed(time_text(player.position_ms).into());
    app.set_duration_text(time_text(duration_ms).into());
    app.set_duration_seconds((duration_ms / 1000.0) as f32);
    app.set_volume(player.preferences.volume as f32);
    app.set_double_click_queues(player.preferences.track_double_click_behavior == "queue");
    app.set_shuffle(queue.is_shuffled());
    app.set_repeat(state.desktop.repeat_index());
    app.set_player_loading(player.status == Status::Loading || seeking);
    app.set_player_loading_audio(player.status == Status::Loading);
    publish_audio_format(&app, state.desktop.audio.as_ref());
    app.set_player_load_progress(if player.status == Status::Loading {
        i32::from(state.desktop.audio_notice_percent())
    } else { 0 });
    app.set_youtube_retry_session(if player.status == Status::Error
        && player.preferences.youtube_prompt
        && state.desktop.account_owner().is_some()
        && player.error.as_deref().is_some_and(|e| e.contains("LOGIN_REQUIRED"))
        && queue.current().is_some_and(|t| oryva_platform::catalog::youtube_video_id(&t.id).is_some()) {
        queue.session().to_string().into()
    } else { "".into() });
    app.set_player_error(if state.element_notice_until.is_some_and(|until| until > Instant::now()) {
        "Element is currently unavailable"
    } else if seeking {
        "Seeking audio…"
    } else if player.status == Status::Loading {
        ""
    } else {
        player.error.as_deref().filter(|s| !s.is_empty()).map(playback_message).unwrap_or("")
    }.into());
    app.set_visual_quality(i32::from(player.preferences.fullscreen_visual_quality.min(3)));
    app.set_fullscreen_player(player.fullscreen && current.is_some());
    if opening_player || ((queue_changed || artwork_changed) && (ui.get_mobile() || player.fullscreen)) {
        prefetch_queue_neighbors(state, app.get_queue_position(), ui.get_mobile());
    }
    if artwork_changed {
        update_player_colors(ui, state, None);
    }
    sync_history_shortcut(ui, state);
    effects::publish(ui, &state.desktop.player.preferences, &mut state.effects_view);
    publish_search_history(ui, state);
}

// Keep the library prefix distinct from catalog results: even the same ID
// starts a different queue when selected from a provider-only tab.
fn refresh_search_library(ui: &MainWindow, state: &mut State, reset: bool) {
    let app = ui.global::<App>();
    let text = app.get_search_text();
    let filter = remote::SearchFilter::from_index(app.get_search_active_filter(), text.trim());
    if !reset && (!filter.local() || text.trim().chars().count() < 2) { return; }
    let previous = app.get_search_prefix();
    let mut tracks = Vec::new();
    let mut collections = Vec::new();
    let mut prefix = SearchPrefix::default();
    let mut seen = HashSet::new();
    if filter.local() && text.trim().chars().count() >= 2 {
        let query = track_search::Query::new(&text);
        let limit = if filter == remote::SearchFilter::All { 5 } else { 40 };
        collections = collections::search_library_rows(state, &query, limit);
        prefix.collections = collections.len() as i32;
        let available = limit - collections.len();
        let mut matches = |index: &usize| state.track(*index).is_some_and(|track|
            !track.title.is_empty() && query.matches(track) && seen.insert(track.id.clone()));
        tracks.extend(state.liked_rows().filter(&mut matches).take(available));
        prefix.likes = tracks.len() as i32;
        tracks.extend(state.local_media.indices.iter().copied().filter(matches).take(available - tracks.len()));
        prefix.tracks = tracks.len() as i32;
    }
    if !reset {
        tracks.extend(state.search_results.iter().copied().skip(previous.tracks as usize)
            .filter(|&index| state.track(index).is_some_and(|track| seen.insert(track.id.clone()))));
        collections.extend(app.get_search_collections().iter().skip(previous.collections as usize));
        if (!tracks.is_empty() || !collections.is_empty()) && !ui.get_search_status().starts_with("Searching ") {
            ui.set_search_status("".into());
        } else if filter == remote::SearchFilter::Library {
            ui.set_search_status("No results".into());
        }
    }
    state.search_results = tracks;
    app.set_search_prefix(prefix);
    app.set_search_collections(ModelRc::new(VecModel::from(collections)));
    let rows = state.search_results.iter().map(|&index| state.track_row(index)).collect::<Vec<_>>();
    ui.set_search_model(ModelRc::new(VecModel::from(rows)));
}

// Each provider publishes independently. Rebuild the same order after every
// batch without disturbing the library prefix or each service's own ranking.
fn mixed_song_order(indices: &[usize], origin: impl Fn(usize) -> TrackOrigin) -> Vec<usize> {
    let mut groups = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for &i in indices {
        let group = match origin(i) {
            TrackOrigin::SoundCloud => 1,
            TrackOrigin::Audius => 2,
            TrackOrigin::Element => 3,
            _ => 0,
        };
        groups[group].push(i);
    }
    let mut sources = groups.map(Vec::into_iter);
    let mut ordered = Vec::with_capacity(indices.len());
    while ordered.len() < indices.len() {
        ordered.extend(sources[0].by_ref().take(2));
        for source in &mut sources[1..] { ordered.extend(source.next()); }
    }
    ordered
}

#[test]
fn mixed_search_order_is_independent_of_network_timing() {
    let origin = |i| match i {
        0..=2 => TrackOrigin::Unmarked,
        3..=4 => TrackOrigin::SoundCloud,
        5 => TrackOrigin::Audius,
        _ => TrackOrigin::Element,
    };
    for input in [[5,3,4,6,0,1,2], [0,1,2,6,3,4,5], [6,3,4,0,1,2,5]] {
        let order = mixed_song_order(&input, origin);
        assert_eq!(order, [0,1,3,5,6,2,4]);
        assert_eq!(mixed_song_order(&order, origin), order);
    }
    assert_eq!(mixed_song_order(&[5,3,4], origin), [3,5,4]);
}

const SEARCH_SOURCES: [(TrackOrigin, &str); 5] = [
    (TrackOrigin::Unmarked, "YouTube Music"),
    (TrackOrigin::SoundCloud, "SoundCloud"),
    (TrackOrigin::Audius, "Audius"),
    (TrackOrigin::Element, "Element"),
    (TrackOrigin::Local, "Local files"),
];

fn search_display_rows(
    tracks: ModelRc<TrackRow>,
    collections: ModelRc<CollectionRow>,
    filter: i32,
    language: i32,
    prefix: SearchPrefix,
    query: SharedString,
    mobile: bool,
) -> ModelRc<SearchDisplayRow> {
    use collections::{ALBUM, ARTIST, COUNTRY, LOCAL, OWNED, PLAYLIST, USER};
    let track_rows = || tracks.iter().map(|track| SearchDisplayRow {
        kind: SearchDisplayKind::Track, track, ..Default::default()
    });
    let collection_row = |collection| SearchDisplayRow {
        kind: SearchDisplayKind::Collection, collection, ..Default::default()
    };
    let mut rows = Vec::new();
    if matches!(filter, 0 | 2 | 4 | 10) {
        let mut group = |title: &str, entries: Vec<SearchDisplayRow>| {
            if entries.is_empty() { return; }
            if !mobile || filter == 0 {
                let title = locale::lookup(language as usize, title).to_uppercase();
                rows.push(SearchDisplayRow { kind: SearchDisplayKind::Section, title: title.into(), ..Default::default() });
            }
            rows.extend(entries);
        };
        let (local_collections, local_tracks) = if filter == 0 {
            (prefix.collections as usize, prefix.tracks as usize)
        } else { (0, 0) };
        group("In your library", collections.iter().take(local_collections).map(collection_row)
            .chain(track_rows().take(local_tracks)).collect());
        let remaining = || collections.iter().skip(local_collections);
        group("People", remaining().filter(|row| row.kind == USER).map(collection_row).collect());
        let query = query.trim().to_lowercase();
        let mut artists: Vec<_> = remaining().filter(|row| row.kind == ARTIST).collect();
        if matches!(filter, 0 | 10) && !query.is_empty() && artists.iter().any(|row| row.title.to_lowercase() == query) {
            let music_match = artists.iter().any(|row| row.id.starts_with("UC") && row.title.to_lowercase() == query);
            artists.sort_by_cached_key(|row| (music_match && !row.id.starts_with("UC"), row.title.to_lowercase() != query));
            group("Artists", artists.drain(..).map(collection_row).collect());
        }
        if filter == 0 {
            for (origin, title) in SEARCH_SOURCES {
                group(title, tracks.iter().skip(local_tracks).filter(|t| t.origin == origin)
                    .map(|track| SearchDisplayRow { kind: SearchDisplayKind::Track, track, ..Default::default() }).collect());
            }
        } else if filter != 2 { group("Songs", track_rows().skip(local_tracks).collect()); }
        let playlists = || remaining().filter(|row| matches!(row.kind, PLAYLIST | OWNED | COUNTRY)).map(collection_row).collect();
        if filter == 2 { group("Playlists", playlists()); }
        group("Artists", artists.into_iter().map(collection_row).collect());
        group("Albums", remaining().filter(|row| row.kind == ALBUM).map(collection_row).collect());
        if filter != 2 { group("Playlists", playlists()); }
        if filter == 2 { group("Songs", track_rows().collect()); }
        group("In your library", remaining().filter(|row| matches!(row.kind, 0 | LOCAL)).map(collection_row).collect());
    } else {
        rows.extend(collections.iter().map(collection_row));
        rows.extend(track_rows());
    }
    ModelRc::new(VecModel::from(rows))
}

#[test]
fn all_search_keeps_source_sections_on_both_layouts() {
    let tracks = [TrackOrigin::Element, TrackOrigin::Unmarked, TrackOrigin::SoundCloud,
        TrackOrigin::Audius, TrackOrigin::Element].into_iter().enumerate()
        .map(|(index, origin)| TrackRow { index: index as i32, origin, ..Default::default() }).collect::<Vec<_>>();
    for mobile in [true, false] {
        let rows = search_display_rows(ModelRc::new(VecModel::from(tracks.clone())), Default::default(),
            0, 0, SearchPrefix { tracks: 1, ..Default::default() }, "test".into(), mobile);
        assert_eq!(rows.row_count(), 10);
        for i in 0..5 {
            assert_eq!(rows.row_data(i*2).unwrap().kind, SearchDisplayKind::Section);
            assert_eq!(rows.row_data(i*2+1).unwrap().track.index, i as i32);
        }
        assert_eq!(rows.row_data(8).unwrap().title.as_str(), "ELEMENT");
    }
}

fn publish_search_history(ui: &MainWindow, state: &mut State) {
    let app = ui.global::<App>();
    state.desktop.player.preferences.migrate_search_history();
    let history = &state.desktop.player.preferences.search_items;
    let shown = app.get_search_history();
    if shown.row_count() == history.len() && shown.iter().zip(history).all(|(row,item)| {
        row.key.as_str() == item.key().as_str() && match item {
            SearchHistoryItem::Query { title } | SearchHistoryItem::Collection { title, .. } => row.title.as_str() == title,
            SearchHistoryItem::Track { track } => row.title.as_str() == track.title
                && row.track.liked == state.liked_ids.contains(&track.id)
                && state.index_of(&track.id) == Some(row.track.index as usize),
        }
    }) {
        return;
    }
    let history = history.clone();
    let rows = history.into_iter().map(|item| {
        let key = item.key();
        let mut track_row = TrackRow::default();
        let (kind, title, subtitle, cover) = match item {
            SearchHistoryItem::Query { title } => (0, title, String::new(), String::new()),
            SearchHistoryItem::Track { track } => {
                let index = state.index_of(&track.id).unwrap_or_else(|| state.register_tracks(vec![track.clone()])[0]);
                track_row = state.track_row(index);
                (1, track.title, track.artists, track.cover_url)
            }
            SearchHistoryItem::Collection { kind, title, subtitle, cover_url, .. } =>
                (if kind == collections::ARTIST { 3 } else { 2 }, title, subtitle, cover_url),
        };
        SearchHistoryRow { key: key.into(), kind, title: title.into(), subtitle: subtitle.into(),
            track: track_row, cover_slot: state.register_cover(&cover) }
    }).collect::<Vec<_>>();
    app.set_search_history_height(rows.iter().map(|row| if row.kind == 0 { 46.0 } else { 70.0 }).sum());
    app.set_search_history(ModelRc::new(VecModel::from(rows)));
}

fn cover_key(cover: usize, scale: f32, logical_size: f32, logical_radius: f32) -> CoverKey {
    let target = (logical_size * scale).ceil().clamp(32.0, 1024.0) as u32;
    let size = (target.div_ceil(64) * 64) as u16;
    let corner_radius = (logical_radius / logical_size * f32::from(size))
        .round().clamp(0.0, f32::from(size) / 2.0) as u16;
    CoverKey { cover, size, corner_radius, blurred: false }
}

fn update_player_colors(ui: &MainWindow, state: &mut State, ready: Option<CoverKey>) {
    let app = ui.global::<App>();
    let pixels = state.shown_index
        .and_then(|index| state.track_cover_slots.row_data(index))
        .filter(|slot| *slot > 0)
        .map(|slot| slot as usize - 1)
        .map(|id| cover_key(id, ui.window().scale_factor(), 38.0, 8.0))
        .filter(|key| ready.is_none_or(|ready| ready == *key))
        .and_then(|key| state.covers.pixels(key));
    if let Some(pixels) = pixels {
        state.vibe.palette_from_cover(pixels.as_bytes(), pixels.width(), pixels.height());
        // Sample a bounded two-dimensional grid instead of scanning large
        // fullscreen cover textures on the UI thread.
        let width = pixels.width() as usize;
        let height = pixels.height() as usize;
        let step_x = (width / 32).max(1);
        let step_y = (height / 32).max(1);
        let (dark, light) = progress_tints(pixels.as_slice().chunks_exact(width.max(1))
            .step_by(step_y).flat_map(|row| row.iter().step_by(step_x))
            .filter(|pixel| pixel.a >= 128)
            .map(|pixel| [pixel.r, pixel.g, pixel.b]));
        app.set_progress_tint(dark);
        app.set_light_progress_tint(light);
    }
}

fn time_text(ms: f64) -> String {
    let seconds = (ms / 1000.0) as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

// MiniPlayer.tsx: weighted hue from sufficiently
// saturated pixels, with an achromatic fallback.
fn progress_tints(pixels: impl Iterator<Item = [u8; 3]>) -> (slint::Color, slint::Color) {
    let mut total = [0.0; 3];
    let mut weighted = [0.0; 3];
    let mut count = 0.0_f32;
    let mut weights = 0.0;
    for pixel in pixels {
        let rgb = pixel.map(|channel| f32::from(channel) / 255.0);
        let (_, saturation, lightness) = hsl(rgb);
        let weight = if (0.08..0.95).contains(&lightness) && saturation > 0.1 {
            (saturation * (1.0 - (lightness - 0.5).abs() * 1.5)).powi(2).max(0.01)
        } else { 0.0 };
        for channel in 0..3 {
            total[channel] += rgb[channel];
            weighted[channel] += rgb[channel] * weight;
        }
        count += 1.0;
        weights += weight;
    }
    let (hue, saturation, lightness) = hsl(if weights > 0.5 {
        weighted.map(|channel| channel / weights)
    } else { total.map(|channel| channel / count.max(1.0_f32)) });
    if saturation < 0.12 {
        return (slint::Color::from_argb_u8(if lightness < 0.5 { 36 } else { 23 }, 255, 255, 255),
            slint::Color::from_argb_u8(11, 0, 0, 0));
    }
    let alpha = if lightness < 0.25 { 56 } else if lightness < 0.5 { 46 } else { 31 };
    let lightness = if lightness < 0.45 { 0.70 } else { lightness.clamp(0.65, 0.82) };
    let dark = hsl_color(hue * 60., saturation.max(0.70), lightness);
    let light = hsl_color(hue * 60., saturation.max(0.80), 0.50);
    (slint::Color::from_argb_u8(alpha, dark.red(), dark.green(), dark.blue()),
        slint::Color::from_argb_u8(23, light.red(), light.green(), light.blue()))
}

fn hsl([r, g, b]: [f32; 3]) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let lightness = (max + min) / 2.0;
    if delta == 0.0 { return (0.0, 0.0, lightness); }
    let hue = if max == r { ((g - b) / delta).rem_euclid(6.0) }
        else if max == g { (b - r) / delta + 2.0 } else { (r - g) / delta + 4.0 };
    (hue, delta / (1.0 - (2.0 * lightness - 1.0).abs()), lightness)
}

fn hsl_color(hue: f32, saturation: f32, lightness: f32) -> slint::Color {
    let h = hue.rem_euclid(360.0) / 60.0;
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let x = chroma * (1.0 - (h.rem_euclid(2.0) - 1.0).abs());
    let [r, g, b] = match h as u8 {
        0 => [chroma, x, 0.0], 1 => [x, chroma, 0.0], 2 => [0.0, chroma, x],
        3 => [0.0, x, chroma], 4 => [x, 0.0, chroma], _ => [chroma, 0.0, x],
    };
    let m = lightness - chroma / 2.0;
    let [r, g, b] = [r, g, b].map(|channel| (((channel + m) * 255.0).round().clamp(0.0, 255.0)) as u8);
    slint::Color::from_rgb_u8(r, g, b)
}

/// One tile of a Daily Mix cover mosaic (`MixCover.tsx`).
fn mix_tile_color(mix_index: i32, tile: i32) -> slint::Color {
    const HUES: [f32; 10] = [0.0, 20.0, 40.0, 65.0, 115.0, 160.0, 195.0, 220.0, 250.0, 280.0];
    let index = mix_index.max(1);
    let hue = HUES[(index as usize - 1) % HUES.len()];
    let x = (tile % 5) as f32;
    let y = (tile / 5) as f32;
    let lightness = 28.0 + x * 12.0 + ((y + index as f32) * 1.8 + x * 0.6).sin() * 12.0;
    hsl_color(hue + y * 8.0, 0.84, lightness.clamp(16.0, 94.0) / 100.0)
}

fn prepare_parity(ui: &MainWindow, state: &Rc<RefCell<State>>) {
    let shell = ui.global::<Shell>();
    shell.set_expanded(std::env::var("ORYVA_PARITY_EXPANDED").as_deref() == Ok("1"));
    let app = ui.global::<App>();
    app.set_page(match std::env::var("ORYVA_PARITY_PAGE").as_deref() {
        Ok("library") => 3,
        Ok("liked") => 1,
        _ => 0,
    });
    if std::env::var("ORYVA_PARITY_PLAYER").as_deref() == Ok("1") {
        let mut state = state.borrow_mut();
        state.desktop.select(0, false, false);
        state.desktop.seek(0.25);
        publish_player(ui, &mut state);
    }
    if std::env::var("ORYVA_PARITY_SEARCH").as_deref() == Ok("1") {
        shell.invoke_open_search();
    }
    if let Some(position) = std::env::var("ORYVA_PARITY_HOME_SCROLL")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|position| *position > 0.0)
    {
        let weak = ui.as_weak();
        Timer::single_shot(Duration::from_millis(300), move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<App>().set_scroll_offset(-position);
            }
        });
    }
    if let Some(clicks) = std::env::var("ORYVA_PARITY_HOME_CLICKS").ok()
        .and_then(|value| serde_json::from_str::<Vec<ParityClick>>(&value).ok())
    {
        for (index, click) in clicks.into_iter().enumerate() {
            let weak = ui.as_weak();
            Timer::single_shot(Duration::from_millis(650 + index as u64 * 500), move || {
                if let Some(ui) = weak.upgrade() {
                    use slint::platform::{PointerEventButton, WindowEvent};
                    let position = slint::LogicalPosition::new(click.x, click.y);
                    let button = PointerEventButton::Left;
                    ui.window().dispatch_event(WindowEvent::PointerMoved { position });
                    ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
                    ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
                    ui.window().dispatch_event(WindowEvent::PointerExited);
                }
            });
        }
    }
}

#[derive(serde::Deserialize)]
struct ParityClick {
    x: f32,
    y: f32,
}

fn install_window_callbacks(ui: &MainWindow, _state: &Rc<RefCell<State>>) {
    let shell = ui.global::<Shell>();
    let weak = ui.as_weak();
    shell.on_window_action(move |action| {
        let Some(ui) = weak.upgrade() else { return };
        match action {
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
            0 => {
                let settings = ui.global::<Settings>();
                let hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();
                overlay::minimize(&ui, hyprland);
                // Hyprland ignores xdg_toplevel.set_minimized. Only hide
                // when a visible mini player can bring the main window back.
                if hyprland && settings.get_overlay_open() {
                    let _ = ui.hide();
                } else {
                    use slint::winit_030::WinitWindowAccessor;
                    // Wayland may never acknowledge the previous restore to
                    // Slint. Send every click to the native window.
                    ui.window().with_winit_window(|window| window.set_minimized(true));
                }
            }
            1 => {
                // On macOS, both Slint and Winit's is_maximized() may
                // temporarily change NSWindow's style mask. For our frameless
                // window, use the state owned by Oryva's maximize control.
                #[cfg(target_os = "macos")]
                let maximized = !ui.global::<Shell>().get_maximized();
                #[cfg(not(target_os = "macos"))]
                let maximized = !ui.window().is_maximized();
                ui.window().set_maximized(maximized);
                #[cfg(target_os = "macos")]
                {
                    let shell = ui.global::<Shell>();
                    shell.set_maximized(maximized);
                    shell.set_edge_to_edge(maximized);
                }
            },
            2 => {
                let settings = ui.global::<Settings>();
                if settings.invoke_close_main_window() { return; }
                if settings.get_overlay_open() { settings.invoke_show_overlay(); }
                let _ = ui.hide();
            }
            _ => {}
        }
    });

    #[cfg(not(target_os = "android"))]
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
        // Do not query zoom state inside macOS window events. Sampling the
        // stalled library smoke showed WindowDelegate::is_zoomed repeatedly
        // calling NSWindow::setStyleMask, which generates more window events
        // and starves both rendering and the event-loop timers. Keep macOS
        // maximize state in Shell (updated by the custom button/double-click).
        {
            let weak = ui.as_weak();
            let state = _state.clone();
            let paste_modifier = std::cell::Cell::new(false);
            #[cfg(windows)]
            let region = window_region::Region::default();
            ui.window().on_winit_window_event(move |_window, event| {
                use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
                match event {
                    WindowEvent::ModifiersChanged(mods) => {
                        let m = mods.state();
                        let primary = if cfg!(target_os = "macos") { m.super_key() } else { m.control_key() };
                        paste_modifier.set(primary && !m.alt_key() && !m.shift_key());
                    }
                    WindowEvent::Focused(false) => paste_modifier.set(false),
                    // Slint's built-in paste shortcut matches the Latin letter.
                    // Forward the equivalent key, leaving selection, limits and
                    // read-only handling to the currently focused text editor.
                    WindowEvent::KeyboardInput { event: key, .. }
                        if paste_modifier.get() && key.physical_key == PhysicalKey::Code(KeyCode::KeyV)
                            && !key.logical_key.to_text().is_some_and(|s| s.eq_ignore_ascii_case("v")) =>
                    {
                        use slint::platform::WindowEvent as Input;
                        let text = "v".into();
                        _window.dispatch_event(if key.state.is_pressed() {
                            Input::KeyPressed { text }
                        } else {
                            Input::KeyReleased { text }
                        });
                        return EventResult::PreventDefault;
                    }
                    _ => {}
                }
                if let Some(ui) = weak.upgrade() {
                    if let WindowEvent::Focused(focused) = event {
                        ui.global::<App>().set_window_focused(*focused);
                    }
                    if matches!(event, WindowEvent::Focused(true)) && ui.window().is_visible() {
                        overlay::restore(&ui);
                    }
                    if matches!(event, WindowEvent::Focused(false) | WindowEvent::CursorLeft { .. }) {
                        ui.global::<App>().set_volume_open(false);
                    }
                    if matches!(event, WindowEvent::HoveredFile(_) | WindowEvent::HoveredFileCancelled | WindowEvent::DroppedFile(_))
                        && let Ok(mut state) = state.try_borrow_mut()
                        && local_media::drop_event(&ui, &mut state, event) {
                        return EventResult::PreventDefault;
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let maximized = _window.with_winit_window(|native| native.is_maximized()).unwrap_or_default();
                        let shell = ui.global::<Shell>();
                        if shell.get_maximized() != maximized {
                            shell.set_maximized(maximized);
                        }
                        if shell.get_edge_to_edge() != maximized {
                            shell.set_edge_to_edge(maximized);
                        }
                        #[cfg(windows)]
                        if matches!(event, WindowEvent::Focused(true) | WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
                            | WindowEvent::RedrawRequested) {
                            _window.with_winit_window(|native| region.sync(native, maximized));
                        }
                    }
                }
                EventResult::Propagate
            });
        }
        let weak = ui.as_weak();
        ui.on_drag_window(move |double| {
            if let Some(ui) = weak.upgrade() {
                if double {
                    ui.global::<Shell>().invoke_window_action(1);
                } else {
                    ui.window().with_winit_window(|window| { let _ = window.drag_window(); });
                }
            }
        });
    }
}

fn install_callbacks(ui: &MainWindow, state: Rc<RefCell<State>>, cover_epochs: Rc<VecModel<i32>>) {
    ui.global::<App>().on_sleep_timer({
        let weak = ui.as_weak();
        let state = state.clone();
        move |minutes| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let now = Instant::now();
            state.sleep_timer = match minutes {
                -1 => Some(SleepTimer::Track(state.desktop.player.queue().session())),
                1..=1439 => Some(SleepTimer::Deadline(now + Duration::from_secs(minutes as u64 * 60))),
                _ => None,
            };
            ui.global::<App>().set_sleep_remaining("".into());
            state.update_sleep_timer(&ui, now);
        }
    });
    ui.global::<App>().on_release_palette(vibe::release_palette);
    ui.global::<App>().on_cover_pending({
        let state = state.clone();
        move |slot, _, _| slot > 0 && state.try_borrow().is_ok_and(|s| s.covers.awaiting_cover(slot as usize - 1))
    });
    state.borrow_mut().desktop.listen_for_audio(ui.as_weak());
    ui.on_audio_ready({
        let state = Rc::downgrade(&state);
        move || {
            if let Some(state) = state.upgrade() && let Ok(mut state) = state.try_borrow_mut() {
                state.desktop.accept_ready_audio();
            }
        }
    });
    ui.global::<App>().on_backdrop_tick({
        let weak = ui.as_weak();
        let state = state.clone();
        move |active| if let Some(ui) = weak.upgrade() {
            state.borrow_mut().update_backdrop(&ui, active);
        }
    });
    let stream_session = Rc::new(std::cell::Cell::new(0));
    ui.global::<App>().on_inspect_stream({
        let weak = ui.as_weak();
        let state = state.clone();
        let session = stream_session.clone();
        move || if let Some(ui) = weak.upgrade() {
            let state = state.borrow();
            let desktop = &state.desktop;
            if let Some(remote) = &state.mirror {
                let mut rows = locale::stream_rows(ui.global::<Language>().get_selected() as usize,
                    &remote.format, std::iter::empty());
                rows.remove(0);
                ui.global::<App>().set_stream_choices(ModelRc::new(VecModel::from(rows)));
                return;
            }
            let Some(audio) = &desktop.audio else { return };
            session.set(desktop.player.queue().session());
            let app = ui.global::<App>();
            let language = ui.global::<Language>().get_selected() as usize;
            let mut choices = locale::stream_rows(language,
                &audio.stream_format(), desktop.stream_choices());
            if let Some(current) = choices.iter_mut().skip(1).find(|row| row.index == -1) {
                current.detail = format!("{} · {}", locale::lookup(language, desktop.audio_source_name()), current.detail).into();
            }
            app.set_stream_choices(ModelRc::new(VecModel::from(choices)));
        }
    });
    ui.global::<App>().on_switch_stream({
        let state = state.clone();
        move |index| if index >= 0 {
            let mut state = state.borrow_mut();
            if state.mirror.is_none() {
                let choice = state.desktop.stream_choices().position(|f| f.id == index as u32);
                if let Some(choice) = choice { state.desktop.switch_stream(stream_session.get(), choice); }
            }
        }
    });
    ui.global::<App>().on_choose_quality({
        let weak = ui.as_weak();
        let state = state.clone();
        move |quality| if let Some(ui) = weak.upgrade() {
            if !(0..=3).contains(&quality) { return; }
            let mut state = state.borrow_mut();
            state.desktop.player.preferences.fullscreen_visual_quality = quality as u8;
            ui.global::<App>().set_visual_quality(quality);
            state.save_playback_preferences(&ui);
        }
    });
    account::install_playlist_page(ui, state.clone());
    let weak = ui.as_weak();
    ui.on_search_display_rows(search_display_rows);
    // Match the visual weight of the reference's search labels on Windows.
    if cfg!(target_os = "windows") {
        let app = ui.global::<App>();
        app.set_search_title_weight(500);
        app.set_search_artist_weight(425);
        app.set_search_empty_weight(550);
        // Calibrate the input's Windows rasterization against Oryva's Electron frontend.
        app.set_search_query_weight(600);
    }
    ui.global::<App>().on_mix_tile_color(mix_tile_color);
    ui.global::<App>().on_country_group(home::country_group);
    ui.global::<App>().on_home_heading(home::heading);
    ui.global::<App>().on_pick_trend_region({
        let weak = weak.clone();
        let state = state.clone();
        move |world| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            ui.global::<App>().set_trends_worldwide(world);
            state.desktop.player.preferences.trends_worldwide = world;
            state.save_playback_preferences(&ui);
        }
    });
    ui.global::<App>().on_open_vibe_channel(|| {
        let _ = webbrowser::open("https://t.me/justchannelor");
    });
    ui.global::<App>().on_country_tile(home::country_tile);
    ui.global::<App>().on_play_trend({
        let weak = weak.clone();
        let state = state.clone();
        move |world, position| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            if trends::play(&ui, &mut state, world, position) { return; }
            let app = ui.global::<App>();
            let model = if world { app.get_trends_world() } else { app.get_trends_russia() };
            if !model.row_data(position as usize).is_some_and(|row| row.index >= 0) {
                return;
            }
            let queue: Vec<_> = model.iter().skip(position as usize)
                .filter_map(|row| usize::try_from(row.index).ok()).collect();
            state.play_catalog(&queue, 0, if world { "trends:world" } else { "trends:russia" });
            publish_player(&ui, &mut state);
        }
    });
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_open_mix(move |number| {
            let Some(ui) = weak.upgrade() else { return };
            let (rows, title, context, duration) = {
                let state = state.borrow();
                let Some(mix) = state.mixes.iter().find(|mix| mix.index == number) else { return };
                (mix.track_indices.iter().map(|&index| state.track_row(index)).collect::<Vec<_>>(),
                    mix.title.clone(), format!("playlist:{}", mix.id),
                    collections::duration(&state, &mix.track_indices))
            };
            let app = ui.global::<App>();
            app.set_mix_tracks(ModelRc::new(VecModel::from(rows)));
            app.set_mix_title(title);
            app.set_mix_duration(duration);
            app.set_mix_context(context.into());
            app.set_active_mix(number);
            if app.get_page() == 0 { app.set_return_home_offset(app.get_scroll_offset()); }
            app.invoke_nav(6);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_play_mix(move |number, position| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let app = ui.global::<App>();
            // While viewing a mix use its displayed snapshot, even if a like
            // has just caused the account's daily mixes to be reclustered.
            if app.get_page() == 6 && app.get_active_mix() == number {
                let indices: Vec<_> = app.get_mix_tracks().iter().map(|row| row.index as usize).collect();
                state.play_catalog(&indices, position as usize, &app.get_mix_context());
            } else {
                let Some(mix) = state.mixes.iter().find(|mix| mix.index == number) else { return };
                let indices = mix.track_indices.clone();
                let context = format!("playlist:{}", mix.id);
                state.play_catalog(&indices, position as usize, &context);
            }
            publish_player(&ui, &mut state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_enqueue_mix(move |number| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(mix) = state.mixes.iter().find(|mix| mix.index == number) else { return };
            let tracks: Vec<_> = mix.track_indices.iter().rev()
                .filter_map(|&index| state.track(index).cloned()).collect();
            let _ = state.desktop.player.edit_queue(0.0, |queue| {
                for track in tracks {
                    queue.add_to_queue(track);
                }
                PlaybackAction::Unchanged
            });
            state.shown_queue_session = None;
            publish_player(&ui, &mut state);
        });
    }
    ui.global::<App>().on_filter_likes({
        let weak = weak.clone();
        let state = state.clone();
        move || if let Some(ui) = weak.upgrade() {
            ui.global::<App>().set_scroll_offset(0.0);
            let mut state = state.borrow_mut();
            refresh_likes(&ui, &mut state);
        }
    });
    ui.global::<Shell>().on_open_search({
        let weak = weak.clone();
        let state = state.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_mobile() && let Ok(state) = state.try_borrow() {
                    ui.global::<App>().set_search_artists(collections::search_artists(&state));
                }
                let shell = ui.global::<Shell>();
                shell.set_settings_open(false);
                shell.set_search_open(true);
            }
        }
    });
    ui.global::<App>().on_has_query(|text| !text.trim().is_empty());
    ui.global::<App>().on_utf16_length(|text| text.encode_utf16().count() as i32);
    ui.global::<App>().on_limit_text(|text, limit| {
        let mut available = limit.max(0) as usize;
        text.chars().take_while(|ch| {
            if ch.len_utf16() > available { return false; }
            available -= ch.len_utf16();
            true
        }).collect::<String>().into()
    });
    ui.global::<App>().on_record_search_query({
        let weak = weak.clone(); let state = state.clone();
        move |query| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            state.desktop.player.preferences.record_search_query(query.as_str());
            publish_search_history(&ui, &mut state);
        }
    });
    ui.global::<App>().on_select_search_filter({
        let weak = weak.clone();
        move |filter| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            app.set_search_filter(filter);
            let mut query = app.get_search_text();
            if filter != remote::SearchFilter::Users.index()
                && let Some(text) = query.as_str().trim_start().strip_prefix('@')
            {
                query = text.into();
                app.set_search_text(query.clone());
            }
            ui.global::<Shell>().invoke_search(query, false);
        }
    });
    ui.global::<App>().on_remove_search_query({
        let weak = weak.clone(); let state = state.clone();
        move |query| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            state.desktop.player.preferences.remove_search_query(query.as_str());
            publish_search_history(&ui, &mut state);
        }
    });
    ui.global::<App>().on_clear_search_history({
        let weak = weak.clone(); let state = state.clone();
        move || if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            state.desktop.player.preferences.clear_search_history();
            publish_search_history(&ui, &mut state);
        }
    });
    ui.global::<App>().on_remove_search_item({
        let weak = weak.clone(); let state = state.clone();
        move |key| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            state.desktop.player.preferences.remove_search_item(key.as_str());
            publish_search_history(&ui, &mut state);
        }
    });
    ui.global::<App>().on_open_search_item({
        let weak = weak.clone(); let state = state.clone();
        move |key| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let shell = ui.global::<Shell>();
            let mut state = state.borrow_mut();
            let Some(item) = state.desktop.player.preferences.search_items.iter().find(|item| item.key().as_str() == key.as_str()).cloned() else { return };
            state.desktop.player.preferences.record_search_item(item.clone());
            publish_search_history(&ui, &mut state);
            match item {
                SearchHistoryItem::Query { title } => {
                    drop(state);
                    app.set_search_text(title.as_str().into());
                    shell.invoke_search(title.into(), false);
                }
                SearchHistoryItem::Track { track } => {
                    let context = format!("radio:{}", track.id);
                    let index = state.index_of(&track.id).unwrap_or_else(|| state.register_tracks(vec![track])[0]);
                    state.play_catalog(&[index], 0, &context);
                    publish_player(&ui, &mut state);
                }
                SearchHistoryItem::Collection { kind, id, title, subtitle, cover_url } => {
                    let position = state.playlists.iter().position(|item| item.id == id).map_or(-1, |i| i as i32);
                    let kind = if kind == collections::OWNED && position < 0 { collections::PLAYLIST } else { kind };
                    let target = CollectionRow { kind, id: id.into(), title: title.into(), subtitle: subtitle.into(),
                        cover_slot: state.register_cover(&cover_url), cover_url: cover_url.into(), position, ..Default::default() };
                    drop(state);
                    shell.set_search_open(false);
                    app.invoke_open_collection(target);
                }
            }
        }
    });
    ui.global::<Shell>().on_search({
        let weak = weak.clone();
        let state = state.clone();
        move |query, immediate| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let app = ui.global::<App>();
            if app.get_search_text() != query { app.set_search_text(query.clone()); }
            let query = query.trim();
            let filter = remote::SearchFilter::from_index(app.get_search_filter(), query);
            app.set_search_active_filter(filter.index());
            let exact = filter == remote::SearchFilter::Users;
            let normalized = query.to_lowercase();
            let ready = match filter {
                remote::SearchFilter::Users => !query.strip_prefix('@').unwrap_or(query).is_empty(),
                remote::SearchFilter::All => !query.is_empty(),
                _ => normalized.chars().count() >= 2,
            };
            refresh_search_library(&ui, &mut state, true);
            let no_local_results = state.search_results.is_empty() && app.get_search_collections().row_count() == 0;
            let backend = if state.desktop.account_owner().is_some_and(|owner| owner.starts_with("hyprr:")) { "hyprr" } else { "liner" };
            let online = state.fetches.is_some();
            if let Some(fetches) = state.fetches.as_mut() {
                fetches.query(if ready { query } else { "" }, backend, filter, immediate);
            }
            let status = match (ready, online, filter) {
                (false, _, _) => "",
                (true, _, remote::SearchFilter::Library) if no_local_results => "No results",
                (true, _, remote::SearchFilter::Library) => "",
                (true, true, _) if exact || normalized.chars().count() == 1 => "Searching people…",
                (true, true, _) => "Searching catalog…",
                (true, false, _) if exact => "People search needs an Internet connection",
                (true, false, _) if no_local_results => "Catalog search needs an Internet connection",
                (true, false, _) => "",
            };
            ui.set_search_status(status.into());
        }
    });

    {
        let weak = weak.clone();
        let state = state.clone();
        let navigation = navigation::install(ui, state.clone());
        ui.global::<App>().on_nav(move |page| {
            if let Some(ui) = weak.upgrade() {
                let app = ui.global::<App>();
                let shell = ui.global::<Shell>();
                if app.get_page() == 10 && !matches!(page, 2 | 7 | 10) {
                    app.set_local_added(0);
                    app.set_local_duplicates(0);
                    app.set_local_dragging(false);
                    app.set_local_search_open(false);
                    if !app.get_local_query().is_empty() {
                        app.set_local_query("".into());
                        if let Ok(state) = state.try_borrow() { local_media::refresh_rows(&ui, &state); }
                    }
                }
                if page != 0 && page != 2 && page != 4 {
                    app.set_vibe_settings_open(false);
                    app.set_vibe_language_picker_open(false);
                }
                match page {
                    7 => {
                        let auth = ui.global::<Auth>();
                        if !auth.get_locked() {
                            if !auth.get_busy() { auth.set_message("".into()); }
                            app.set_creating_playlist(true);
                        }
                    }
                    2 if shell.get_search_open() => shell.set_search_open(false),
                    2 => shell.invoke_open_search(),
                    4 => {
                        shell.set_search_open(false);
                        app.set_vibe_settings_open(false);
                        app.set_vibe_language_picker_open(false);
                        ui.global::<Settings>().invoke_search("".into());
                        shell.set_settings_open(!shell.get_settings_open());
                    }
                    _ => {
                        if !shell.get_mobile() && !ui.global::<Auth>().get_locked() {
                            navigation.borrow_mut().visit(&ui, page);
                        }
                        shell.set_search_open(false);
                        shell.set_settings_open(false);
                        if let Ok(mut state) = state.try_borrow_mut() {
                            state.desktop.player.fullscreen = false;
                            if page == 3 && app.get_page() != page {
                                collections::enter_library(&ui, &mut state);
                            }
                            if (page == 0 || page == 5) && app.get_page() != page
                                && !ui.global::<Auth>().get_locked() && !app.get_history_loading()
                                && !ui.global::<Auth>().get_busy()
                                && state.history_last_fetch.is_none_or(|last| last.elapsed() >= Duration::from_secs(60)) {
                                if let Some(commands) = &state.account_commands
                                    && commands.send(account::Command::RefreshHistory).is_ok() {
                                    state.history_last_fetch = Some(Instant::now());
                                    app.set_history_loading(true);
                                    app.set_history_error("".into());
                                }
                            }
                        }
                        app.set_fullscreen_player(false);
                        let previous = app.get_page();
                        if previous != page {
                            app.invoke_end_selection();
                            if page == 5 && previous != app.get_history_source_page() {
                                app.set_history_return_page(previous);
                            }
                            if previous == app.get_history_source_page() {
                                app.set_history_source_page(-1);
                            }
                            if previous == 0 { app.set_return_home_offset(app.get_scroll_offset()); }
                            let offset = if page == 0 { app.get_return_home_offset() } else { 0.0 };
                            if page == 1 {
                                if let Ok(mut state) = state.try_borrow_mut() {
                                    if !app.get_liked_query().is_empty() || app.get_liked_tag() != 0 {
                                        app.set_liked_tag(0);
                                        app.set_liked_query("".into());
                                        refresh_likes(&ui, &mut state);
                                    } else {
                                        rebuild_grid(&ui, &mut state);
                                    }
                                }
                            }
                            app.set_page(page);
                            app.set_scroll_offset(offset);
                        }
                    }
                }
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_set_view(move |mode| {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                state.desktop.liked_view = mode;
                let app = ui.global::<App>();
                let first = if app.get_view_mode() == 0 {
                    (-app.get_scroll_offset() / GRID_ROW).floor() as usize * state.columns
                } else { (-app.get_scroll_offset() / 64.0) as usize };
                app.set_view_mode(mode);
                app.set_scroll_offset(if mode == 0 {
                    -((first / state.columns.max(1)) as f32 * GRID_ROW)
                } else { -(first as f32 * 64.0) });
                state.save_playback_preferences(&ui);
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_set_double_click_queues(move |queue| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let behavior = if queue { "queue" } else { "play" };
            if state.desktop.player.preferences.track_double_click_behavior == behavior { return; }
            state.desktop.player.preferences.track_double_click_behavior = behavior.into();
            ui.global::<App>().set_double_click_queues(queue);
            state.save_playback_preferences(&ui);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_download_chart_track(move |index, action| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            if app.get_home_download_busy() { return; }
            let state = state.borrow();
            let Some(track) = usize::try_from(index).ok().and_then(|i| state.track(i)).cloned() else { return };
            let Some(catalog) = state.catalog.as_ref() else { return };
            let catalog = catalog.with_audio_sources(&state.desktop.player.preferences);
            if track.catalog_unavailable == Some(true) || track.id.starts_with("local:") { return; }
            if action == 0 {
                app.set_download_element(track.id.starts_with("el:"));
                app.set_download_index(index);
                app.set_download_title(track.title.into());
                app.set_download_artist(track.artists.into());
                app.set_home_download_status("".into());
                app.set_home_download_open(true);
                return;
            }
            let cache = state.desktop.audio_cache.clone().filter(|_| state.desktop.player.preferences.audio_cache_limit_gb > 0);
            let prefs = &state.desktop.player.preferences;
            let quality = if action == 1 { prefs.audio_quality } else { prefs.download_quality };
            let generation = cache.as_ref().map(|c| c.generation());
            if action == 4 && track.id.starts_with("el:") {
                let artwork = state.covers.disk.clone();
                let Some(files) = state.desktop.downloads.clone() else { return };
                let generation = files.generation();
                let limit = state.desktop.player.preferences.download_limit_gb;
                let weak = ui.as_weak();
                app.set_home_download_busy(true);
                app.set_home_download_status("Loading…".into());
                std::thread::spawn(move || {
                    let result = downloads::save_offline(&files, cache.as_ref(), &catalog, &track, quality,
                        limit, &Default::default(), generation);
                    if result.is_ok() && let Some(disk) = artwork {
                        covers::save_track_art(&disk, &catalog, &track.cover_url);
                    }
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        let app = ui.global::<App>();
                        app.set_home_download_busy(false);
                        app.set_home_download_status(result.err().unwrap_or("Download saved.").into());
                    });
                });
                return;
            }
            #[cfg(not(target_os = "android"))]
            let artwork = state.covers.disk.clone();
            drop(state);
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
            {
                app.set_home_download_open(true);
                app.set_home_download_busy(true);
                app.set_home_download_status("Loading…".into());
                let weak = ui.as_weak();
                let result = std::thread::Builder::new().name("oryva-user-download".into()).spawn(move || {
                    let flag = std::sync::atomic::AtomicBool::new(false);
                    if action == 1 {
                        let saved = cache.zip(generation).is_some_and(|(cache, generation)| {
                            cache.contains(&track.id, quality) ||
                                catalog.download_track_audio_with_quality(&track, quality, &flag).is_ok_and(|(audio, actual)| {
                                    cache.for_track(&track).put(&track.id, actual, &audio, generation).is_ok()
                                        && cache.contains(&track.id, actual)
                                })
                        });
                        if saved && let Some(disk) = artwork {
                            covers::save_track_art(&disk, &catalog, &track.cover_url);
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                let app = ui.global::<App>();
                                app.set_home_download_busy(false);
                                if saved { app.set_home_download_open(false); }
                                else { app.set_home_download_status("Unable to cache track".into()); }
                            }
                        });
                        return;
                    }
                    let result = catalog.download_track_audio_with_quality(&track, quality, &flag).and_then(|(file, _)| {
                        if action != 2 || file.path().extension().is_some_and(|ext| ext == "mp3") {
                            return Ok((file, None));
                        }
                        downloads::encode_mp3(file.path()).map(|mp3| (file, Some(mp3)))
                    });
                    let _ = slint::invoke_from_event_loop(move || {
                        let fallback = weak.clone();
                        if slint::spawn_local(async move {
                        let Some(ui) = weak.upgrade() else { return };
                        let app = ui.global::<App>();
                        if !app.get_home_download_open() { app.set_home_download_busy(false); return; }
                        let status = match result {
                            Ok((file, mp3)) => {
                                let source_path = mp3.as_ref().map_or(file.path(), |f| f.path());
                                let extension = source_path.extension().and_then(|value| value.to_str()).unwrap_or("audio");
                                let stem: String = format!("{} - {}", track.artists, track.title).chars()
                                    .map(|c| if c.is_control() || "<>:\\\"/|?*".contains(c) { '_' } else { c })
                                    .take(100).collect();
                                let path = rfd::AsyncFileDialog::new()
                                    .add_filter(extension, &[extension])
                                    .set_file_name(format!("{stem}.{extension}")).save_file().await;
                                if !app.get_home_download_open() { app.set_home_download_busy(false); return; }
                                if let Some(path) = path {
                                    let path = path.path().to_owned();
                                    let path = if path.extension().is_none() { path.with_extension(extension) } else { path };
                                    if !path.extension().and_then(|value| value.to_str()).is_some_and(|value| value.eq_ignore_ascii_case(extension)) {
                                        "Choose the original audio format for this file.".into()
                                    } else {
                                        let weak = ui.as_weak();
                                        let worker = std::thread::Builder::new().name("oryva-export".into()).spawn(move || {
                                            let source = mp3.as_ref().map_or(file.path(), |f| f.path());
                                            let message = match downloads::export(source, &path) {
                                                Ok(()) => "Download saved.",
                                                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists =>
                                                    "Unable to create the file. Choose a new filename.",
                                                Err(_) => "Unable to write the download.",
                                            };
                                            let _ = weak.upgrade_in_event_loop(move |ui| {
                                                let app = ui.global::<App>();
                                                app.set_home_download_busy(false);
                                                if app.get_home_download_open() { app.set_home_download_status(message.into()); }
                                            });
                                        });
                                        if worker.is_ok() { return; }
                                        "Unable to start the download.".into()
                                    }
                                } else { "Download cancelled.".into() }
                            }
                            Err(error) => error,
                        };
                        app.set_home_download_busy(false);
                        app.set_home_download_status(status.into());
                        }).is_err() && let Some(ui) = fallback.upgrade() {
                            let app = ui.global::<App>();
                            app.set_home_download_busy(false);
                            app.set_home_download_status("Unable to start the download.".into());
                        }
                    });
                });
                if result.is_err() {
                    app.set_home_download_busy(false);
                    app.set_home_download_status("Unable to start the download.".into());
                }
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_prepare_chart_menu(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let state = state.borrow();
            let track = usize::try_from(index).ok().and_then(|i| state.track(i));
            if !ui.get_mobile() {
                app.set_menu_credits(if index == app.get_now_index() && app.get_now_credits().row_count() > 0 {
                    app.get_now_credits()
                } else {
                    ModelRc::new(VecModel::from(track.map(collections::player_credits).unwrap_or_default()))
                });
            }
            let Some(track) = track else { return };
            let exclusions = vibe_session::Exclusions::from_preferences(&state.desktop.player.preferences);
            app.set_chart_track_hidden(exclusions.track_hidden(track));
            app.set_chart_artist_hidden(exclusions.artist_hidden(track));
            app.set_chart_has_artist(!vibe_session::primary(track).is_empty());
            app.set_chart_has_album(!track.id.starts_with("local:") && track.album.as_ref().is_some_and(|a| !a.id.is_empty()));
            app.set_chart_track_liked(state.liked_ids.contains(&track.id));
            app.set_chart_can_share(!["local:", "daily-mix", "mix-", "yt-account:"].iter().any(|prefix| track.id.starts_with(*prefix)));
            app.set_chart_can_download(state.catalog.is_some() && track.catalog_unavailable != Some(true) && !track.id.starts_with("local:"));
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_toggle_chart_recommendation(move |index, artist| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let Some(track) = usize::try_from(index).ok().and_then(|i| state.track(i)).cloned() else { return };
            state.desktop.toggle_recommendation(&track, artist);
            if let Some(pending) = &state.vibe_launch {
                pending.profile.set_exclusions(vibe_session::Exclusions::from_preferences(&state.desktop.player.preferences));
            }
            state.save_playback_preferences(&ui);
            publish_player(&ui, &mut state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_play_chart(move |index, weekly| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let (cards, context) = if weekly {
                (app.get_weekly_chart(), "home:weekly")
            } else {
                (app.get_all_time_chart(), "home:all-time")
            };
            let mut state = state.borrow_mut();
            let indices: Vec<_> = cards.iter().filter_map(|card| usize::try_from(card.index).ok())
                .filter(|&i| state.track(i).is_some_and(|t| t.only_on_device.is_none())).collect();
            let Some(start) = indices.iter().position(|&i| i as i32 == index) else { return };
            state.play_catalog(&indices, start, context);
            publish_player(&ui, &mut state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_start_station(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else { return };
            let mut state = state.borrow_mut();
            let Some(track) = state.track(index) else { return };
            let context = format!("radio:{}", track.id);
            state.play_catalog(&[index], 0, &context);
            publish_player(&ui, &mut state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_load_more_history(move || {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            if app.get_history_loading() { return; }
            let state = state.borrow();
            if let Some(sender) = &state.account_commands {
                if sender.send(account::Command::HistoryMore(state.history_cursor.clone())).is_ok() {
                    app.set_history_loading(true);
                    app.set_history_error("".into());
                }
            }
        });
        let weak = ui.as_weak();
        ui.global::<App>().on_toggle_history_group(move |day, group| {
            if let Some(ui) = weak.upgrade() { history::toggle_group(&ui, day, group); }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_open_history_source(move |day, group| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let (Ok(d), Ok(g)) = (usize::try_from(day), usize::try_from(group)) else { return };
            let Some(row) = app.get_history_days().row_data(d).and_then(|d| d.groups.row_data(g)) else { return };
            let context = row.context.as_str();
            if context == "likes" {
                app.invoke_nav(1);
            } else if let Some(id) = context.strip_prefix("playlist:") {
                let (owned, mix) = {
                    let state = state.borrow();
                    (state.playlists.iter().position(|p| p.id == id), state.mixes.iter().find(|m| m.id == id).map(|m| m.index))
                };
                if let Some(position) = owned {
                    ui.invoke_open_playlist(position as i32);
                } else if let Some(index) = mix {
                    app.invoke_open_mix(index);
                } else if let Some(code) = history::country_code(id) {
                    app.invoke_open_collection(CollectionRow { kind: collections::COUNTRY, id: code.into(), title: row.title, ..Default::default() });
                } else {
                    app.invoke_open_collection(CollectionRow { kind: collections::PLAYLIST, id: id.into(), title: row.title, ..Default::default() });
                }
            } else if let Some(id) = context.strip_prefix("album:") {
                app.invoke_open_collection(CollectionRow { kind: collections::ALBUM, id: id.into(), title: row.title, ..Default::default() });
            } else {
                app.invoke_play_history(day, group, 0);
            }
            if app.get_page() != 5 { app.set_history_source_page(app.get_page()); }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_play_history(move |day, group, position| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let (Ok(day), Ok(group), Ok(position)) = (usize::try_from(day), usize::try_from(group), usize::try_from(position)) else { return };
            let Some(group) = app.get_history_days().row_data(day).and_then(|d| d.groups.row_data(group)) else { return };
            let mut state = state.borrow_mut();
            let mut start = None;
            let mut indices = Vec::new();
            for (row_position, row) in group.tracks.iter().enumerate() {
                let Ok(index) = usize::try_from(row.index) else { continue };
                if state.track(index).is_none_or(|track| track.only_on_device.is_some()) { continue; }
                if row_position == position { start = Some(indices.len()); }
                indices.push(index);
            }
            let Some(start) = start else { return };
            state.play_catalog(&indices, start, "recent");
            publish_player(&ui, &mut state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_play_index(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else { return };
            let mut state = state.borrow_mut();
            let shell = ui.global::<Shell>();
            if state.track(index).is_some_and(|track| track.only_on_device.is_some()) { return; }
            if shell.get_search_open() {
                let Some(track) = state.track(index).cloned() else { return };
                let context = format!("radio:{}", track.id);
                state.desktop.player.preferences.record_search_item(SearchHistoryItem::Track { track });
                let prefix = ui.global::<App>().get_search_prefix();
                let source = state.search_results.iter().take(prefix.tracks as usize).position(|row| *row == index);
                let (indices, context) = match source {
                    Some(position) if position < prefix.likes as usize => (state.liked_rows().collect::<Vec<_>>(), "likes"),
                    Some(_) => (state.local_media.indices.clone(), "local"),
                    None => (vec![index], context.as_str()),
                };
                if let Some(start) = indices.iter().position(|row| *row == index) {
                    state.play_catalog(&indices, start, context);
                }
                publish_player(&ui, &mut state);
                return;
            }
            let app = ui.global::<App>();
            if app.get_page() == 9 && app.get_detail().kind == collections::ARTIST && app.get_artist_saved().iter().any(|r| r.index == index as i32) {
                let indices: Vec<_> = app.get_artist_saved().iter().filter(|r| r.only_on_device.is_empty())
                    .map(|r| r.index as usize).collect();
                if let Some(start) = indices.iter().position(|&i| i == index) {
                    state.play_catalog(&indices, start, &format!("artist:{}", app.get_detail().id));
                }
            } else if ui.global::<App>().get_page() == 1 && !shell.get_search_open()
                && let Some(start) = state.playable_likes.iter().position(|row| *row == index)
            {
                let indices = state.playable_likes.clone();
                state.play_catalog(&indices, start, "likes");
            } else if ui.global::<App>().get_page() == 10 && let Some(start) = state.local_media.indices.iter().position(|row| *row == index) {
                let indices = state.local_media.indices.clone();
                state.play_catalog(&indices, start, "local");
            } else if index < state.library.len() && state.mirror.is_some() {
                let indices = (index..(index + 8).min(state.library.len())).collect::<Vec<_>>();
                state.play_catalog(&indices, 0, "library");
            } else if index < state.library.len() {
                state.desktop.select(index, false, true);
            } else {
                let (indices, context): (&[usize], &str) = if state.popular.contains(&index) {
                    (&state.popular, "oryva-popular")
                } else if state.trending.contains(&index) {
                    (&state.trending, "audius-trending")
                } else {
                    (std::slice::from_ref(&index), "catalog-history")
                };
                let start = indices.iter().position(|row| *row == index).unwrap_or_default();
                let indices = indices.to_vec();
                state.play_catalog(&indices, start, context);
            }
            shell.set_search_open(false);
            publish_player(&ui, &mut state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_play_pause(move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if let Some(remote) = &mut state.mirror { remote.toggle(); } else { state.desktop.toggle(); }
                publish_player(&ui, &mut state);
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_next_track(move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if let Some(remote) = &mut state.mirror { remote.skip(true); } else { state.desktop.skip(true, false); }
                publish_player(&ui, &mut state);
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_prev_track(move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if let Some(remote) = &mut state.mirror { remote.skip(false); } else { state.desktop.skip(false, false); }
                publish_player(&ui, &mut state);
            }
        });
    }
    {
        let state = state.clone();
        ui.global::<App>().on_cycle_vibe_render({
            let state = state.clone();
            move || {
                let mut state = state.borrow_mut();
                let before = state.vibe.mode();
                let next = state.vibe.cycle();
                println!("VIBE_RENDER_MODE {} -> {}", before.label(), next.label());
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_open_fullscreen(move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if state.mirror.is_some() || state.desktop.player.queue().current().is_some() {
                    state.desktop.player.fullscreen = true;
                    publish_player(&ui, &mut state);
                }
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_close_fullscreen(move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                state.desktop.player.fullscreen = false;
                publish_player(&ui, &mut state);
            }
        });
    }
    {
        let state = state.clone();
        let weak = weak.clone();
        ui.global::<App>().on_seek(move |fraction| {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if let Some(remote) = &mut state.mirror { remote.seek(fraction); } else { state.desktop.seek(fraction); }
                publish_player(&ui, &mut state);
            }
        });
    }
    {
        let state = state.clone();
        let weak = weak.clone();
        ui.global::<App>().on_set_volume(move |volume| {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if let Some(remote) = &mut state.mirror { remote.volume(volume); } else { state.desktop.set_volume(volume); }
                publish_player(&ui, &mut state);
            }
        });
    }
    {
        let state = state.clone();
        let weak = weak.clone();
        ui.global::<App>().on_toggle_mute(move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if let Some(remote) = &mut state.mirror { remote.mute(); } else { state.desktop.toggle_mute(); }
                publish_player(&ui, &mut state);
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_toggle_vibe(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let character = vibe_taste::Character::from_index(state.desktop.player.preferences.vibe_character);
            let mood = vibe_taste::Mood::from_index(state.desktop.player.preferences.vibe_mood);
            let language = vibe_language::Language::from_key(&state.desktop.player.preferences.vibe_language);
            if state.vibe_launch.is_some() { return; }
            if state.mirror.is_none() && vibe_taste::Character::from_context(state.desktop.player.queue().context()) == Some(character)
                && vibe_taste::Mood::from_context(state.desktop.player.queue().context()) == mood
                && vibe_language::Language::from_context(state.desktop.player.queue().context()) == language
                && matches!(state.desktop.player.status, Status::Playing | Status::Loading | Status::Paused)
            {
                state.desktop.toggle();
            } else if state.catalog.is_some() || state.liked_indices.is_some() {
                state.start_account_vibe(&ui, None);
            } else {
                let mut indices: Vec<_> = state.liked_rows().collect();
                fastrand::shuffle(&mut indices);
                indices.truncate(50);
                state.play_catalog(&indices, 0, "my-vibe");
            }
            publish_player(&ui, &mut state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_artist_vibe(move |artist| {
            if let Some(ui) = weak.upgrade() {
                state.borrow_mut().start_account_vibe(&ui, Some(artist.to_string()));
            }
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_start_vibe(move || {
            if let Some(ui) = weak.upgrade() {
                let mut state = state.borrow_mut();
                if state.catalog.is_some() || state.liked_indices.is_some() {
                    state.start_account_vibe(&ui, None);
                    publish_player(&ui, &mut state);
                } else if !state.library.tracks.is_empty() {
                    let len = state.library.len();
                    if state.mirror.is_some() {
                        state.play_catalog(&[fastrand::usize(..len)], 0, "my-vibe");
                    } else {
                        state.desktop.select(fastrand::usize(..len), true, true);
                    }
                    publish_player(&ui, &mut state);
                }
            }
        });
    }
    ui.global::<App>().on_set_vibe_character({
        let weak = weak.clone();
        let state = state.clone();
        move |index| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if !state.can_edit_vibe() { return; }
            let character = vibe_taste::Character::from_index(index);
            if state.desktop.player.preferences.vibe_character != character.index() {
                state.desktop.player.preferences.vibe_character = character.index();
                state.apply_vibe_settings(&ui);
            }
        }
    });
    ui.global::<App>().on_set_vibe_mood({
        let weak = weak.clone();
        let state = state.clone();
        move |index| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if !state.can_edit_vibe() { return; }
            let mood = vibe_taste::Mood::from_index(index);
            if state.desktop.player.preferences.vibe_mood != mood.index() {
                state.desktop.player.preferences.vibe_mood = mood.index();
                state.apply_vibe_settings(&ui);
            }
        }
    });
    ui.global::<App>().on_set_vibe_language({
        let weak = weak.clone();
        let state = state.clone();
        move |index| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if !state.can_edit_vibe() { return; }
            let language = vibe_language::Language::from_index(index);
            if state.desktop.player.preferences.vibe_language != language.key() {
                state.desktop.player.preferences.vibe_language = language.key().into();
                state.apply_vibe_settings(&ui);
            }
        }
    });
    ui.global::<App>().on_reset_vibe_settings({
        let weak = weak.clone();
        let state = state.clone();
        move || if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if !state.can_edit_vibe() { return; }
            state.desktop.player.preferences.vibe_character = 0;
            state.desktop.player.preferences.vibe_mood = 0;
            state.desktop.player.preferences.vibe_language = vibe_language::Language::from_index(0).key().into();
            state.apply_vibe_settings(&ui);
        }
    });
    ui.global::<App>().on_toggle_shuffle({
        let weak = weak.clone();
        let state = state.clone();
        move || if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if let Some(remote) = &mut state.mirror {
                if !remote.mode(true) { state.remote_unavailable(); }
            } else { state.desktop.toggle_shuffle(); }
            publish_player(&ui, &mut state);
        }
    });
    ui.global::<App>().on_cycle_repeat({
        let weak = weak.clone();
        let state = state.clone();
        move || if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if let Some(remote) = &mut state.mirror {
                if !remote.mode(false) { state.remote_unavailable(); }
            } else { state.desktop.cycle_repeat(); }
            publish_player(&ui, &mut state);
        }
    });
    ui.global::<App>().on_play_queue_row({
        let state = state.clone();
        let weak = weak.clone();
        move |position| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if let Some(remote) = &mut state.mirror { remote.select(position); } else { state.desktop.play_queue_position(position); }
            publish_player(&ui, &mut state);
        }
    });
    ui.global::<App>().on_remove_queue_row({
        let state = state.clone();
        let weak = weak.clone();
        move |position| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if let Some(remote) = &mut state.mirror {
                remote.remove(position);
            } else {
                state.desktop.remove_queue_position(position);
                state.shown_queue_session = None;
            }
            publish_player(&ui, &mut state);
        }
    });
    ui.global::<App>().on_reorder_queue({
        let state = state.clone();
        let weak = weak.clone();
        move |from, to| if let Some(ui) = weak.upgrade() {
            let mut state = state.borrow_mut();
            if let Some(remote) = &mut state.mirror {
                remote.reorder(from, to);
                publish_player(&ui, &mut state);
                return;
            }
            let mut reordered = false;
            let _ = state.desktop.player.edit_queue(0.0, |queue| {
                reordered = queue.reorder(from, to);
                PlaybackAction::Unchanged
            });
            if reordered {
                state.shown_queue_session = None;
                publish_player(&ui, &mut state);
            }
        }
    });
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.global::<App>().on_cover_for(move |slot, logical_size, logical_radius, blurred, _epoch, _retry_epoch| {
            if slot <= 0 || logical_size <= 0.0 {
                return slint::Image::default();
            }
            let mut state = state.borrow_mut();
            let state = &mut *state;
            let cover_id = slot as usize - 1;
            let scale = weak.upgrade().map(|ui| ui.window().scale_factor()).unwrap_or(1.0);
            let key = if blurred {
                CoverKey { cover: cover_id, size: 128, corner_radius: 0, blurred: true }
            } else {
                cover_key(cover_id, scale, logical_size, logical_radius)
            };
            state.cover_image(key)
        });
    }
    ui.global::<App>().on_covers_ready(move || {
        let response = state.borrow_mut().covers.poll();
        if let Some((key, retry)) = response {
            let slot = key.cover + 1;
            if let Some(epoch) = cover_epochs.row_data(slot) {
                cover_epochs.set_row_data(slot, epoch.wrapping_add(1));
            }
            if let Some(ui) = weak.upgrade() {
                update_player_colors(&ui, &mut state.borrow_mut(), Some(key));
                let app = ui.global::<App>();
                if retry {
                    app.set_cover_retry_epoch(app.get_cover_retry_epoch().wrapping_add(1));
                }
            }
        }
    });
}

fn poll_catalog(ui: &MainWindow, state: &mut State) {
    collections::poll(ui, state);
    state.poll_vibe(ui);
    trends::poll(ui, state);
    new_releases::poll(ui, state);
    state.followers.poll(ui, state.desktop.account_owner(), state.account_commands.as_ref());
    let app = ui.global::<App>();
    if app.get_likes_ready() && let Some((character, mood, language)) = state.desktop.needs_vibe_profile() {
        let profile = state.vibe_profile(character, mood, language);
        state.desktop.restore_vibe_profile(profile);
        state.sync_vibe_likes();
    }
    if state.fetches.is_none() {
        app.set_home_loading(false);
        app.set_weekly_loading(false);
        app.set_all_time_loading(false);
    }
    while let Some(update) = state.fetches.as_ref().and_then(remote::Fetches::next_feed) {
        let (feed, result) = match update {
            remote::HomeUpdate::Chart(feed, result) => (feed, result),
            remote::HomeUpdate::Artwork(artwork) => {
                for (id, url) in artwork {
                    let Some(&index) = state.remote_indices.get(&id) else { continue };
                    if let Some(track) = state.remote_tracks.get_mut(&index) && track.cover_url.is_empty() {
                        track.cover_url.clone_from(&url);
                        let slot = state.register_cover(&url);
                        state.track_cover_slots.set_row_data(index, slot);
                    }
                }
                continue;
            }
        };
        state.home_pending = state.home_pending.saturating_sub(1);
        match feed {
            remote::Feed::Popular => app.set_weekly_loading(false),
            remote::Feed::AllTime => app.set_all_time_loading(false),
            remote::Feed::Trending => {},
        }
        match result {
            Ok(entries) => {
                let mut indices = Vec::with_capacity(entries.len());
                let mut shelf = Vec::with_capacity(entries.len());
                for mut entry in entries {
                    state.recover_artwork(&mut entry.track);
                    let row = ShelfRow {
                        credits: collections::card_credits(&entry.track),
                        origin: track_origin(&entry.track.id),
                        title: entry.track.title.as_str().into(),
                        subtitle: entry.track.artists.as_str().into(),
                        play_count: (entry.track.play_count as u64).to_string().into(),
                        metadata: home_snapshot::play_duration_suffix(entry.played_duration_ms).into(),
                        cover_slot: state.register_cover(&entry.track.cover_url),
                        explicit: entry.track.explicit.unwrap_or(false),
                        index: -1,
                    };
                    let index = state.register_tracks(vec![entry.track])[0];
                    indices.push(index);
                    shelf.push(ShelfRow { index: index as i32, ..row });
                }
                let rows = indices.iter().map(|&index| state.track_row(index)).collect::<Vec<_>>();
                let model = ModelRc::new(VecModel::from(rows));
                match feed {
                    remote::Feed::Popular => {
                        state.popular = indices;
                        app.set_popular_model(model);
                        if ui.get_mobile() && ui.global::<Shell>().get_search_open() {
                            app.set_search_artists(collections::search_artists(&state));
                        }
                        app.set_weekly_chart(ModelRc::new(VecModel::from(shelf)));
                    }
                    remote::Feed::AllTime => {
                        app.set_all_time_chart(ModelRc::new(VecModel::from(shelf)));
                    }
                    remote::Feed::Trending => {
                        state.trending = indices;
                        app.set_trending_model(model);
                    }
                }
            }
            Err(error) => {
                eprintln!("Home catalog: {error}");
                state.home_errors.push(error);
            }
        }
        if state.home_pending == 0 {
            if state.home_errors.iter().any(|e| catalog_unreachable(e)) {
                connection_issue(ui, NetworkIssue::Home);
            } else if state.home_errors.is_empty() {
                connection_restored(ui, NetworkIssue::Home);
            }
            app.set_home_loading(false);
            let status = if !state.home_errors.is_empty() {
                state.home_errors.join(" · ")
            } else if state.popular.is_empty() && state.trending.is_empty() && app.get_all_time_chart().row_count() == 0 {
                "No tracks available".into()
            } else {
                String::new()
            };
            app.set_home_status(status.into());
        }
        publish_player(ui, state);
    }

    if let Some(result) = state.fetches.as_mut().and_then(remote::Fetches::poll_search) {
        let mut rows = app.get_search_collections().iter().collect::<Vec<_>>();
        rows.extend(collections::profile_rows(state, result.people));
        let mut found = collections::search_rows(state, result.collections);
        if let Some((link, track)) = result.apple_artist && let Some(artist) = found.first_mut() {
            artist.apple_artist_link = link.into();
            artist.artist_origin_id = track.id.as_str().into();
            artist.cover_url = track.cover_url.as_str().into();
            artist.cover_slot = state.register_cover(&track.cover_url);
            state.register_tracks(vec![track]);
        }
        rows.extend(found);
        let mut ids = HashSet::new();
        rows.retain(|row| ids.insert((if row.kind == collections::OWNED { collections::PLAYLIST } else { row.kind }, row.id.to_string())));
        collections::merge_artist_rows(&mut rows, app.get_search_prefix().collections as usize);
        let has_collections = !rows.is_empty();
        app.set_search_collections(ModelRc::new(VecModel::from(rows)));
        let mut ids: HashSet<_> = state.search_results.iter().filter_map(|&index| state.track(index).map(|track| track.id.clone())).collect();
        for track in result.tracks {
            let fresh = ids.insert(track.id.clone());
            let index = match state.index_of(&track.id) {
                Some(i) if !state.remote_tracks.contains_key(&i) => i,
                _ => state.register_tracks(vec![track])[0],
            };
            if fresh {
                state.search_results.push(index);
            }
        }
        let filter = remote::SearchFilter::from_index(app.get_search_active_filter(), &app.get_search_text());
        if matches!(filter, remote::SearchFilter::All | remote::SearchFilter::Songs) {
            let prefix = (app.get_search_prefix().tracks as usize).min(state.search_results.len());
            let origin = |i| state.track(i).map_or(TrackOrigin::Unmarked, |t| track_origin(&t.id));
            let ordered = if filter == remote::SearchFilter::All {
                let mut ordered = state.search_results[prefix..].to_vec();
                ordered.sort_by_cached_key(|&i| SEARCH_SOURCES.iter().position(|&(src, _)| src == origin(i)));
                ordered
            } else {
                mixed_song_order(&state.search_results[prefix..], origin)
            };
            state.search_results[prefix..].copy_from_slice(&ordered);
        }
        let rows = state.search_results.iter().map(|&index| state.track_row(index)).collect::<Vec<_>>();
        let has_results = !rows.is_empty() || has_collections;
        if result.complete {
            if result.error.as_deref().is_some_and(catalog_unreachable) {
                connection_issue(ui, NetworkIssue::Search);
            } else if result.error.is_none() {
                connection_restored(ui, NetworkIssue::Search);
            }
        }
        if result.complete && has_results {
            ui.set_search_status("".into());
        } else if result.complete {
            ui.set_search_status(result.error.unwrap_or_else(|| "No results".into()).into());
        }
        ui.set_search_model(ModelRc::new(VecModel::from(rows)));
        publish_player(ui, state);
    }
}

fn install_timers(
    ui: &MainWindow,
    state: Rc<RefCell<State>>,
    options: &Options,
    stats: Rc<RefCell<FrameStats>>,
    online_desktop: bool,
) -> Vec<Timer> {
    let mut timers = Vec::new();
    let weak = ui.as_weak();

    // My Vibe: one background raster job, never wait on the UI thread.
    {
        let weak = weak.clone();
        let weak_state = Rc::downgrade(&state);
        ui.global::<App>().on_vibe_tick(move |visible| {
            let (Some(ui), Some(state)) = (weak.upgrade(), weak_state.upgrade()) else { return };
            let app = ui.global::<App>();
            let mut state = state.borrow_mut();
            let visible = visible && ui.window().is_visible() && !ui.window().is_minimized();
            state.vibe.set_visible(visible);
            if !visible { return; }
            let (width, height) = (ui.get_vibe_render_width(), ui.get_vibe_height() + 70.0);
            let vibe_active = vibe_taste::Character::from_context(state.desktop.player.queue().context()).is_some();
            let playing = app.get_playing() && vibe_active;
            let levels = state.desktop.audio.as_ref().filter(|_| playing).map(|audio| audio.vibe_levels());
            let density = if ui.get_mobile() { ui.window().scale_factor().clamp(1., 2.5) } else { 1. };
            if let Some(frame) = state.vibe.frame((width, height, ui.get_vibe_bleed(), density),
                    playing, app.get_playing() || app.get_player_loading(), levels, vibe_taste::Mood::from_index(app.get_vibe_mood())) {
                if let Some(soft) = frame.soft { app.set_vibe_soft_image(soft); }
                let [x, y, w, h] = frame.bounds;
                app.set_vibe_silk_x(x);
                app.set_vibe_silk_y(y);
                app.set_vibe_silk_width(w);
                app.set_vibe_silk_height(h);
                app.set_vibe_image(frame.silk);
                app.set_vibe_phase(frame.phase);
            }
        });
    }

    // UI state: playback position, window resize, periodic metrics.
    {
        let weak = weak.clone();
        let state = state.clone();
        let profile = options.profile;
        let advance = options.scenario != "playback";
        let timer = Timer::default();
        let mut last_metrics = Instant::now();
        let mut last_save = Instant::now();
        let mut last_reclaim = Instant::now();
        let mut last_history_flush = Instant::now();
        let mut announcements = online_desktop.then(|| announcements::poller(ui));
        timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
            let Some(ui) = weak.upgrade() else { return };
            #[cfg(target_os = "android")]
            android_media::shortcut(&ui);
            if let Some(poll) = &mut announcements { poll(); }
            ui.set_window_visible(ui.window().is_visible() && !ui.window().is_minimized());
            let scale = ui.window().scale_factor();
            let width = ui.window().size().width as f32 / scale;
            let height = ui.window().size().height as f32 / scale;
            let mut state = state.borrow_mut();
            poll_catalog(&ui, &mut state);
            if state.covers.expire_failures(Instant::now()) {
                let app = ui.global::<App>();
                app.set_cover_retry_epoch(app.get_cover_retry_epoch().wrapping_add(1));
            }
            state.update_sleep_timer(&ui, Instant::now());
            // A cancelled load can still be releasing the network worker.
            if state.desktop.needs_tick() {
                let stop_at_end = matches!(state.sleep_timer, Some(SleepTimer::Track(_)));
                state.desktop.tick(advance && !stop_at_end);
                let local = state.mirror.is_none();
                if state.desktop.take_failed_load() && local {
                    if state.desktop.skip_unavailable_element() {
                        state.element_notice_until = Some(Instant::now() + Duration::from_secs(4));
                    } else {
                        ui.invoke_track_not_loaded();
                    }
                }
                publish_player(&ui, &mut state);
            } else {
                #[cfg(target_os = "android")]
                android_media::publish(&ui, &mut state);
            }
            if state.remote_notice_until.is_some_and(|until| until <= Instant::now()) {
                state.remote_notice_until = None;
                if state.mirror.is_some() { ui.global::<App>().set_player_error("".into()); }
            }
            if let Some(remote) = &state.mirror { remote.publish(&ui.global::<App>()); }
            lyrics::publish(&ui, &mut state);
            local_media::tick(&ui, &mut state);
            #[cfg(target_os = "android")]
            android_tags::tick(&ui, &mut state);
            account::request_preview(&ui, &mut state);
            if last_history_flush.elapsed() >= Duration::from_secs(60) {
                last_history_flush = Instant::now();
                if let Some(commands) = &state.account_commands {
                    let _ = commands.send(account::Command::FlushPlayback);
                }
            }
            if last_reclaim.elapsed() >= Duration::from_secs(30) {
                last_reclaim = Instant::now();
                state.reclaim_catalog_tracks(&ui);
            }
            if last_save.elapsed() >= Duration::from_secs(10) {
                last_save = Instant::now();
                let expanded = ui.global::<Shell>().get_expanded();
                // Save only when the serialized content actually changed.
                if let Err(error) = state.desktop.queue_session(expanded) {
                    eprintln!("Save playback checkpoint: {error}");
                }
            }
            if ui.global::<App>().get_page() == 1 &&
                ((width - state.window_width).abs() > 1.0 || (height - state.window_height).abs() > 1.0
                || (ui.get_content_width() - state.content_width).abs() > 1.0) {
                rebuild_grid(&ui, &mut state);
            }
            if profile && last_metrics.elapsed() >= Duration::from_secs(5) {
                last_metrics = Instant::now();
                print_metrics("tick", &state);
            }
        });
        timers.push(timer);
    }

    // Screenshot hook: capture the rendered window to a PNG and exit.
    if let Ok(path) = std::env::var("ORYVA_UI_SCREENSHOT") {
        let weak = weak.clone();
        let delay = std::env::var("ORYVA_UI_SCREENSHOT_DELAY_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(2000);
        let timer = Timer::default();
        timer.start(TimerMode::SingleShot, Duration::from_millis(delay), move || {
            if let Some(ui) = weak.upgrade() {
                match ui.window().take_snapshot() {
                    Ok(buffer) => {
                        let image = image::RgbaImage::from_raw(
                            buffer.width(),
                            buffer.height(),
                            buffer.as_slice().iter().flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a]).collect(),
                        );
                        if let Some(image) = image {
                            if let Err(error) = image.save(&path) {
                                eprintln!("screenshot failed: {error}");
                            } else {
                                println!("SCREENSHOT {path} {}x{}", buffer.width(), buffer.height());
                                let app = ui.global::<App>();
                                let shell = ui.global::<Shell>();
                                let scale = ui.window().scale_factor();
                                let inset = ui.get_inset();
                                let sidebar = ui.get_sidebar_width();
                                let width = buffer.width() as f32 / scale;
                                let height = buffer.height() as f32 / scale;
                                let world = app.get_trends_worldwide();
                                let trends = if world { app.get_trends_world() } else { app.get_trends_russia() };
                                let country = ["Europe", "Asia", "Americas", "Africa", "Oceania"]
                                    .get(app.get_country_group_selection() as usize);
                                println!("GEOMETRY {}", serde_json::json!({
                                    "viewport": [width, height], "scale": scale,
                                    "sidebar": [inset, inset, sidebar, height - 2.0 * inset],
                                    "main": [ui.get_content_left(), ui.get_content_top(), ui.get_content_width(), ui.get_content_height()],
                                     "windowControls": ui.get_window_controls_bounds().iter().collect::<Vec<_>>(),
                                    "player": (app.get_now_index() >= 0).then(|| [ui.get_content_left(), ui.get_player_top(), ui.get_content_width(), 64.0]),
                                    "trackCount": app.get_track_count(),
                                    "mixCount": app.get_mix_model().row_count(),
                                    "homeScroll": (app.get_page() == 0).then(|| -app.get_scroll_offset()),
                                    "worldSelected": world,
                                    "trendRows": if app.get_trends_expanded() { trends.row_count() } else { trends.row_count().min(10) },
                                    "releases": app.get_release_model().iter().map(|row| row.title.to_string()).collect::<Vec<_>>(),
                                    "countryGroup": country,
                                    "countryScroll": -app.get_country_row_offset(),
                                    "dailyScroll": -app.get_daily_row_offset(),
                                    "activeMix": (app.get_page() == 6).then(|| app.get_active_mix()),
                                     "fullscreen": app.get_fullscreen_player(),
                                     "fullscreenCover": app.get_fullscreen_player().then(|| ui.get_fullscreen_cover_bounds().iter().collect::<Vec<_>>()),
                                     "queueOpen": shell.get_queue_open() && !app.get_fullscreen_player(),
                                     "queuePosition": app.get_queue_position(),
                                    "vibeExpanded": ui.get_vibe_height() > 400.0,
                                    "vibeHeight": ui.get_vibe_height(),
                                }));
                            }
                        }
                    }
                    Err(error) => eprintln!("snapshot unavailable: {error}"),
                }
                slint::quit_event_loop().ok();
            }
        });
        timers.push(timer);
    }

    // Scenario automation.
    {
        let weak = weak.clone();
        let state = state.clone();
        let stats = stats.clone();
        let scenario = options.scenario.clone();
        let duration = options.duration;
        let scroll_seconds = options.scroll_seconds;
        let profile = options.profile;
        let timer = Timer::default();
        let start = Instant::now();
        let mut phase = 0u8;
        let mut phase_time = 0.0f32;
        let mut cycle = 0u32;
        let mut offset = 0.0f32;
        let mut last_tick = Instant::now();
        let mut hidden = false;
        let mut toggle = false;
        let mut playback_started = None;
        let interval = if matches!(scenario.as_str(), "scroll" | "cycles" | "resize" | "resize-sweep" | "hide" | "settings-profile") { 16 } else { 250 };
        timer.start(TimerMode::Repeated, Duration::from_millis(interval), move || {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f32().min(0.2);
            last_tick = now;
            phase_time += dt;
            let max_scroll = state.borrow().max_scroll.max(1.0);
            match scenario.as_str() {
                "home-offscreen" => {
                    if phase == 0 {
                        app.set_page(0);
                        app.set_scroll_offset(-520.0);
                        phase = 1;
                    }
                }
                "library" => {
                    if phase == 0 {
                        app.set_page(1);
                        phase = 1;
                    }
                }
                "mini-cover" | "mini-volume" | "mini-speed" | "mini-eq" | "mini-devices"
                | "mini-pause-icon" | "fullscreen-pause-icon" | "mini-queue"
                | "fullscreen" | "fullscreen-blur" | "fullscreen-quality" | "fullscreen-hover" | "fullscreen-seek" => {
                    if phase == 0 {
                        app.set_page(1);
                        let mut state = state.borrow_mut();
                        state.desktop.select(0, false, false);
                        state.desktop.player.fullscreen = scenario.starts_with("fullscreen");
                        // Render both settled transport states in offline screenshot runs
                        // without starting a stream or requiring a physical audio device.
                        if scenario.ends_with("-pause-icon") && std::env::var("ORYVA_UI_OFFLINE").as_deref() == Ok("1") {
                            state.desktop.player.status = Status::Playing;
                        }
                        if scenario == "fullscreen-blur" {
                            state.desktop.player.preferences.fullscreen_visual_quality = 3;
                        }
                        publish_player(&ui, &mut state);
                        if scenario == "mini-queue" {
                            ui.global::<Shell>().set_queue_open(true);
                        }
                        phase = 1;
                    } else if phase == 1 && start.elapsed() >= Duration::from_millis(850) {
                        visible_smoke::player_pointer(&ui, &scenario);
                        phase = 2;
                    }
                }
                "vibe-playback" | "background-playback" if phase == 0 => {
                    let mut state = state.borrow_mut();
                    state.play_catalog(&[0], 0, "my-vibe");
                    publish_player(&ui, &mut state);
                    if scenario == "background-playback" {
                        app.set_window_focused(false);
                    }
                    phase = 1;
                }
                "playback" => {
                    if phase == 0 {
                        if duration.is_some() {
                            app.set_scroll_offset(-520.0);
                        }
                        app.invoke_play_index(0);
                        playback_started = Some(Instant::now());
                        println!("PLAYBACK_STARTED");
                        phase = 1;
                    }
                    // Restart only when the track really reached its end; a
                    // paused or hidden-window player must not be restarted.
                    let finished = {
                        let state = state.borrow();
                        state.desktop.audio.is_none() && state.desktop.player.status == Status::Paused
                    };
                    if finished && duration.is_none() {
                        println!("PLAYBACK_RESTART position_ms={}", state.borrow().desktop.player.position_ms);
                        app.invoke_play_index(0);
                    }
                }
                "scroll" => {
                    if phase == 0 {
                        app.set_page(1);
                        phase = 1;
                    }
                    let speed = max_scroll / scroll_seconds;
                    offset = (offset + speed * dt).min(max_scroll);
                    app.set_scroll_offset(-offset);
                }
                "cycles" => {
                    // 0 dwell top, 1 down, 2 dwell bottom, 3 up, 4 dwell top after
                    if phase == 0 && phase_time > 1.0 {
                        phase = 1;
                        phase_time = 0.0;
                        if cycle == 0 {
                            app.set_page(1);
                            print_metrics("cycle-before", &state.borrow());
                        }
                    } else if phase == 1 {
                        let speed = max_scroll / scroll_seconds;
                        offset += speed * dt;
                        if offset >= max_scroll {
                            offset = max_scroll;
                            phase = 2;
                            phase_time = 0.0;
                        }
                        app.set_scroll_offset(-offset);
                    } else if phase == 2 && phase_time > 0.5 {
                        phase = 3;
                        phase_time = 0.0;
                    } else if phase == 3 {
                        let speed = max_scroll / scroll_seconds;
                        offset -= speed * dt;
                        if offset <= 0.0 {
                            offset = 0.0;
                            phase = 4;
                            phase_time = 0.0;
                        }
                        app.set_scroll_offset(-offset);
                    } else if phase == 4 {
                        if phase_time > 1.5 {
                            cycle += 1;
                            print_metrics(&format!("cycle-{cycle}-end"), &state.borrow());
                            if cycle >= 10 {
                                phase = 5;
                            } else {
                                phase = 0;
                                phase_time = 0.0;
                            }
                        }
                    }
                }
                "settings-profile" => {
                    let settings = ui.global::<Settings>();
                    let shell = ui.global::<Shell>();
                    let window = ui.window();
                    let scale = window.scale_factor();
                    let size = window.size();
                    let width = size.width as f32 / scale;
                    let height = size.height as f32 / scale;
                    let left = (width - 900.0_f32.min(width - 32.0)) / 2.0;
                    let top = (height - 700.0_f32.min(height * 0.92)) / 2.0;
                    match phase {
                        0 if phase_time >= 0.5 => {
                            settings.set_profile_scroll(true);
                            app.invoke_nav(4);
                            settings.invoke_select_page(SettingsPage::Audio);
                            assert!(shell.get_settings_open());
                            println!("SETTINGS_PROFILE mode={}", if settings.get_legacy_effects() { "legacy" } else { "fast" });
                            phase = 1;
                            phase_time = 0.0;
                        }
                        1 if phase_time >= 0.6 => {
                            stats.borrow_mut().begin_window();
                            phase = 2;
                            phase_time = 0.0;
                        }
                        2 | 3 => {
                            // Wheel events traverse the real ScrollViews instead
                            // of assigning offsets, so scroll hit testing is exercised.
                            let nav = phase == 2;
                            let x = if nav { left + 110.0 } else { width - left - 42.0 };
                            let delta_y = if (phase_time * 2.0) as u32 % 2 == 0 { -18.0 } else { 18.0 };
                            window.dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                                position: slint::LogicalPosition::new(x, top + 330.0),
                                delta_x: 0.0, delta_y,
                            });
                            let value = if nav { settings.get_profile_nav_offset() } else { settings.get_profile_body_offset() };
                            offset = offset.max(value.abs());
                            if phase_time >= 2.5 {
                                let label = if nav { "settings-nav-scroll" } else { "settings-body-scroll" };
                                stats.borrow_mut().print_window(label);
                                println!("SETTINGS_SCROLL label={label} max_offset={offset:.2}");
                                assert!(offset > 1.0, "{label} did not scroll");
                                stats.borrow_mut().begin_window();
                                offset = 0.0;
                                phase += 1;
                                phase_time = 0.0;
                            }
                        }
                        4 if phase_time >= 0.3 => {
                            let page = [SettingsPage::Playback, SettingsPage::Appearance, SettingsPage::Shortcuts, SettingsPage::Audio][cycle as usize % 4];
                            let started = Instant::now();
                            settings.invoke_select_page(page);
                            println!("SETTINGS_PAGE cycle={cycle} dispatch_us={}", started.elapsed().as_micros());
                            cycle += 1;
                            phase_time = 0.0;
                            if cycle >= 8 {
                                stats.borrow_mut().print_window("settings-page-animations");
                                println!("SETTINGS_PROFILE_OK nav=true body=true pages={cycle}");
                                phase = 5;
                            }
                        }
                        _ => {}
                    }
                }
                "nav-cycles" => {
                    // Exercise the real navigation callback, not just page bindings.
                    if phase_time >= 1.0 {
                        phase_time = 0.0;
                        let page = [1, 3, 5, 0][cycle as usize % 4];
                        if profile { stats.borrow_mut().start_navigation(page); }
                        let started = Instant::now();
                        app.invoke_nav(page);
                        println!("NAV_SWITCH page={page} dispatch_us={}", started.elapsed().as_micros());
                        cycle += 1;
                    }
                }
                "resize-sweep" => {
                    // Continuous drag within both desktop clients' supported
                    // range. Keep Home mounted; `resize` also changes pages.
                    let t = (1.0 - (phase_time * std::f32::consts::FRAC_PI_2).cos()) / 2.0;
                    ui.window().set_size(slint::LogicalSize::new(1100.0 + 820.0 * t, 705.0 + 495.0 * t));
                }
                "resize" => {
                    if phase_time > 2.0 {
                        phase_time = 0.0;
                        toggle = !toggle;
                        let (width, height) = if toggle { (900u32, 600u32) } else { (1180, 760) };
                        ui.window().set_size(slint::PhysicalSize::new(width, height));
                        if toggle {
                            app.set_page(1);
                        } else {
                            app.set_page(0);
                        }
                    }
                }
                "hide" => {
                    if phase_time > 3.0 {
                        phase_time = 0.0;
                        hidden = !hidden;
                        if hidden {
                            ui.window().hide().ok();
                        } else {
                            ui.window().show().ok();
                        }
                    }
                }
                _ => {}
            }
            if let Some(duration) = duration {
                let scenario_started = playback_started.unwrap_or(start);
                if scenario_started.elapsed() >= duration {
                    println!("SCENARIO_DEADLINE scenario={scenario} elapsed_ms={}", scenario_started.elapsed().as_millis());
                    print_metrics("final", &state.borrow());
                    if profile {
                        let mut stats = stats.borrow_mut();
                        stats.finish_navigation();
                        stats.print_window("scenario-final");
                    }
                    slint::quit_event_loop().ok();
                }
            }
        });
        timers.push(timer);
    }

    timers
}
