//! Transport and timeline state. Audio effects are returned to the caller.

use serde::{Deserialize, Serialize};

use crate::playback_queue::{PlaybackAction, PlaybackQueue, RefillRequest, SavedQueue};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Idle,
    Loading,
    Playing,
    Paused,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackMode {
    Hls,
    Mp3,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultPlaybackContext {
    #[default]
    Resume,
    Empty,
}

#[derive(Debug)]
#[must_use]
pub enum PlayerEffect {
    None,
    Load { session: u64, position_ms: f64 },
    Seek(f64),
    Refill(RefillRequest),
    Pause,
    CancelLoad,
    Resume,
    Stop,
}

/// Search history stores durable entity identity and display metadata, not
/// transient UI row indices. Legacy query-only snapshots are still accepted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SearchHistoryItem {
    Query { title: String },
    Track { track: crate::client_track::Track },
    Collection { kind: i32, id: String, title: String, subtitle: String, cover_url: String },
}

impl SearchHistoryItem {
    pub fn key(&self) -> String {
        match self {
            Self::Query { title } => format!("query:{}", title.trim().to_lowercase()),
            Self::Track { track } => format!("track:{}", track.id),
            Self::Collection { kind, id, .. } => format!("collection:{kind}:{id}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DiscordPreferences {
    pub enabled: bool,
    pub format: u8,
    pub timeline: bool,
    pub artwork: bool,
    pub artist_badge: bool,
    pub paused: bool,
    pub listen_button: bool,
    pub download_button: bool,
}

impl Default for DiscordPreferences {
    fn default() -> Self {
        Self {
            // Upgrading an existing native profile must not start broadcasting.
            enabled: false,
            format: 0,
            timeline: true,
            artwork: true,
            artist_badge: true,
            paused: true,
            listen_button: true,
            download_button: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogoutDownloads {
    Ask,
    Delete,
    #[default]
    Keep,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HiddenSong {
    pub title: String,
    pub artists: String,
    pub primary: crate::client_track::ArtistCredit,
    pub cover: String,
    pub album: Option<crate::catalog::AlbumCredit>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default = "legacy_preferences", rename_all = "camelCase")]
pub struct Preferences {
    pub logout_downloads: LogoutDownloads,
    pub logout_youtube: bool,
    pub discord: DiscordPreferences,
    pub youtube_account_playback: bool,
    pub youtube_prompt: bool,
    pub youtube_library: bool,
    pub yandex_also_like: bool,
    pub device_name: String,
    pub connect_account: bool,
    pub sync_theme: bool,
    pub sync_language: bool,
    pub interface_language: String,
    pub language_version: u64,
    pub sync_quality: bool,
    pub sync_mix: bool,
    pub sync_crossfade: bool,
    pub sync_effects: bool,
    pub theme_preference_version: u64,
    pub theme_version: u64,
    pub download_likes: bool,
    pub download_limit_gb: u8,
    pub volume: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_unmuted_volume: Option<f32>,
    pub volume_shortcut_step: u8,
    pub volume_shortcut_repeats: bool,
    pub main_shortcuts: std::collections::BTreeMap<String, ShortcutBinding>,
    pub overlay_shortcuts: std::collections::BTreeMap<String, ShortcutBinding>,
    pub global_shortcuts: std::collections::BTreeMap<String, ShortcutBinding>,
    pub global_shortcuts_enabled: bool,
    pub pause_on_device_change: bool,
    pub crossfade_seconds: u8,
    pub normalize_volume: bool,
    pub normalization_level: u8,
    pub mono_audio: bool,
    pub channel_balance: i8,
    pub audio_output_id: String,
    pub audio_quality: AudioQuality,
    pub audio_alternatives: bool,
    pub audio_audius: bool,
    pub audio_soundcloud: bool,
    pub audio_element: bool,
    pub audio_server_first: bool,
    pub download_quality: AudioQuality,
    /// Fullscreen artwork: all effects, balanced, lite, or static blur.
    pub fullscreen_visual_quality: u8,
    /// Native settings: 0 disables caching, u8::MAX explicitly removes the size limit.
    pub audio_cache_limit_gb: u8,
    pub autoplay_similar: bool,
    pub playback_rate: f64,
    pub pitch_semitones: f64,
    pub is_pitch_linked: bool,
    pub keep_speed_across_tracks: bool,
    pub is_reverb_enabled: bool,
    pub reverb_level: f64,
    pub is_eq_enabled: bool,
    pub eq_gains: Vec<f32>,
    // Preserve user presets from the Electron snapshot, including IDs/names.
    pub eq_custom_presets: Vec<serde_json::Value>,
    pub search_history: Vec<String>,
    pub search_items: Vec<SearchHistoryItem>,
    /// The sidebar service only accepts playlists, albums and artists.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profile_pins: Vec<crate::account::Pin>,
    pub tags_enabled: bool,
    pub track_tags: std::collections::HashMap<String, Vec<crate::track_tags::TrackTag>>,
    pub vibe_character: i32,
    pub vibe_mood: i32,
    pub vibe_language: String,
    pub trends_worldwide: bool,
    pub track_double_click_behavior: String,
    pub default_playback_context: DefaultPlaybackContext,
    pub theme_preset: String,
    pub custom_color: String,
    pub custom_tint: u8,
    pub overlay: OverlayPreferences,
    pub close_to_tray: bool,
    pub show_liked_collection: bool,
    pub show_cached_collection: bool,
    pub show_local_collection: bool,
    pub hide_yandex_imports: bool,
    #[serde(default)]
    pub hide_element_imports: bool,
    pub hide_spotify_imports: bool,
    pub remember_library_category: bool,
    pub remember_library_layout: bool,
    #[serde(default)]
    pub classic_mobile_cover: bool,
    pub library_category: i32,
    pub library_list_layout: bool,
    /// Logical pixels, four categories in grid order followed by list order.
    pub library_scroll: [u32; 8],
    pub less_recommendation_tracks: std::collections::HashSet<String>,
    pub less_recommendation_artists: std::collections::HashSet<String>,
    #[serde(default)]
    pub hidden_track_labels: std::collections::HashMap<String, String>,
    pub hidden_songs: std::collections::HashMap<String, HiddenSong>,
    pub hidden_credits: std::collections::HashMap<String, crate::client_track::ArtistCredit>,
    pub hidden_recommendation_tracks: std::collections::HashSet<String>,
    pub hidden_recommendation_artists: std::collections::HashSet<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            volume: 1.0,
            last_unmuted_volume: None,
            volume_shortcut_step: 5,
            volume_shortcut_repeats: true,
            main_shortcuts: Default::default(),
            overlay_shortcuts: Default::default(),
            global_shortcuts: Default::default(),
            global_shortcuts_enabled: false,
            pause_on_device_change: true,
            crossfade_seconds: 0,
            normalize_volume: false,
            normalization_level: 1,
            mono_audio: false,
            channel_balance: 0,
            audio_output_id: String::new(),
            audio_quality: AudioQuality::High,
            audio_alternatives: true,
            audio_audius: true,
            audio_soundcloud: true,
            audio_element: true,
            audio_server_first: false,
            download_quality: AudioQuality::High,
            fullscreen_visual_quality: 0,
            audio_cache_limit_gb: 1,
            autoplay_similar: true,
            playback_rate: 1.0,
            pitch_semitones: 0.0,
            is_pitch_linked: false,
            keep_speed_across_tracks: true,
            is_reverb_enabled: false,
            reverb_level: 0.35,
            is_eq_enabled: false,
            eq_gains: vec![0.0; 10],
            eq_custom_presets: Vec::new(),
            search_history: Vec::new(),
            search_items: Vec::new(),
            profile_pins: Vec::new(),
            tags_enabled: false,
            track_tags: std::collections::HashMap::new(),
            vibe_character: 0,
            vibe_mood: 0,
            vibe_language: "-".into(),
            trends_worldwide: false,
            track_double_click_behavior: "play".into(),
            default_playback_context: DefaultPlaybackContext::Resume,
            theme_preset: "amoled".into(),
            custom_color: "#9288ad".into(),
            custom_tint: 40,
            overlay: OverlayPreferences::default(),
            show_liked_collection: true,
            close_to_tray: true,
            show_cached_collection: true,
            show_local_collection: true,
            hide_yandex_imports: false,
            hide_element_imports: false,
            hide_spotify_imports: false,
            discord: DiscordPreferences::default(),
            youtube_account_playback: true,
            youtube_prompt: true,
            youtube_library: true,
            yandex_also_like: false,
            device_name: String::new(),
            connect_account: false,
            sync_theme: false,
            sync_language: false,
            interface_language: String::new(),
            language_version: 0,
            sync_quality: true,
            sync_mix: true,
            sync_crossfade: true,
            sync_effects: true,
            theme_preference_version: 0,
            theme_version: 0,
            download_likes: false,
            logout_downloads: LogoutDownloads::Keep,
            logout_youtube: false,
            download_limit_gb: 5,
            remember_library_category: false,
            remember_library_layout: false,
            classic_mobile_cover: false,
            library_category: 0,
            library_list_layout: false,
            library_scroll: [0; 8],
            less_recommendation_tracks: Default::default(),
            less_recommendation_artists: Default::default(),
            hidden_track_labels: Default::default(),
            hidden_songs: Default::default(),
            hidden_credits: Default::default(),
            hidden_recommendation_tracks: Default::default(),
            hidden_recommendation_artists: Default::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutBinding {
    pub key: String,
    pub modifiers: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioQuality {
    Low,
    Standard,
    #[serde(rename = "320", alias = "320kbps")]
    Kbps320,
    Lossless,
    #[default]
    #[serde(other)]
    High,
}

impl AudioQuality {
    pub const CACHED: [Self; 4] = [Self::Kbps320, Self::High, Self::Standard, Self::Low];
}

#[test]
fn connect_audio_switches_default_on_and_persist_independently() {
    let mut prefs: Preferences = serde_json::from_str("{}").unwrap();
    assert!(prefs.sync_quality && prefs.sync_mix && prefs.sync_crossfade && prefs.sync_effects);
    prefs.sync_mix = false;
    assert!(!prefs.sync_language);
    prefs.sync_language = true;
    prefs.sync_effects = false;
    let saved: Preferences = serde_json::from_value(serde_json::to_value(prefs).unwrap()).unwrap();
    assert!(saved.sync_quality && saved.sync_crossfade && !saved.sync_mix && !saved.sync_effects);
    assert!(!saved.sync_theme);
    assert!(saved.sync_language);
}

#[test]
fn audio_quality_preferences_round_trip() {
    let mut prefs: Preferences = serde_json::from_str(r#"{"audioQuality":"low"}"#).unwrap();
    assert_eq!(prefs.download_quality, AudioQuality::High);
    assert!(prefs.audio_soundcloud);
    prefs.audio_soundcloud = false;
    prefs.download_quality = AudioQuality::Standard;
    let restored: Preferences = serde_json::from_value(serde_json::to_value(prefs).unwrap()).unwrap();
    assert_eq!((restored.audio_quality, restored.download_quality), (AudioQuality::Low, AudioQuality::Standard));
    assert!(!restored.audio_soundcloud);
    for (name, expected) in [("low", AudioQuality::Low), ("standard", AudioQuality::Standard),
        ("high", AudioQuality::High), ("320", AudioQuality::Kbps320), ("lossless", AudioQuality::Lossless)] {
        let prefs: Preferences = serde_json::from_value(serde_json::json!({"audioQuality": name})).unwrap();
        assert_eq!(prefs.audio_quality, expected);
        assert_eq!(serde_json::to_value(prefs).unwrap()["audioQuality"], name);
    }
    assert_eq!(serde_json::from_str::<Preferences>("{}").unwrap().audio_quality, AudioQuality::High);
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OverlayPreferences {
    pub enabled: bool,
    pub topmost: bool,
    pub auto_show: bool,
    pub position: i32,
    pub remember_position: bool,
    pub saved_position: Option<OverlayLocation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverlayLocation {
    pub monitor: Option<String>,
    pub origin: [i32; 2],
    /// Fractions of the available travel on each axis, in millionths.
    pub offset: [u32; 2],
}

impl Default for OverlayPreferences {
    fn default() -> Self {
        Self { enabled: true, topmost: true, auto_show: false, position: 1,
            remember_position: false, saved_position: None }
    }
}

impl Preferences {
    /// Match Electron's bidirectional speed/pitch setters, including its rounding.
    pub fn set_playback_rate(&mut self, value: f64) {
        if !value.is_finite() { return; }
        self.playback_rate = ((value * 100.0).round() / 100.0).clamp(0.5, 2.0);
        if self.is_pitch_linked {
            self.pitch_semitones = (120.0 * self.playback_rate.log2()).round() / 10.0;
        }
    }

    pub fn set_pitch_semitones(&mut self, value: f64) {
        if !value.is_finite() { return; }
        self.pitch_semitones = ((value * 10.0).round() / 10.0).clamp(-12.0, 12.0);
        if self.is_pitch_linked {
            self.playback_rate = ((100.0 * 2.0_f64.powf(self.pitch_semitones / 12.0)).round() / 100.0).clamp(0.5, 2.0);
        }
    }

    pub fn set_pitch_linked(&mut self, linked: bool) {
        self.is_pitch_linked = linked;
        if linked { self.set_playback_rate(self.playback_rate); }
    }

    pub fn recommendation_artist_key(name: &str) -> String {
        name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
    }

    pub fn primary_recommendation_artist(track: &crate::client_track::Track) -> String {
        let name = track.artist_list.as_ref().and_then(|artists| artists.first()).map(|artist| artist.name.as_str())
            .unwrap_or_else(|| track.artists.split(',').next().unwrap_or(""));
        Self::recommendation_artist_key(name)
    }

    pub fn can_recommend(&self, track: &crate::client_track::Track) -> bool {
        if self.hidden_recommendation_tracks.contains(&track.id) { return false; }
        if let Some(artists) = &track.artist_list {
            return !artists.iter().any(|artist| self.hidden_recommendation_artists.contains(&Self::recommendation_artist_key(&artist.name)));
        }
        !track.artists.split(',').any(|name| self.hidden_recommendation_artists.contains(&Self::recommendation_artist_key(name)))
    }

    pub fn toggle_recommendation_track(&mut self, id: &str) {
        if !self.hidden_recommendation_tracks.remove(id) { self.hidden_recommendation_tracks.insert(id.into()); }
    }

    pub fn toggle_recommendation_artist(&mut self, key: &str) {
        if !key.is_empty() && !self.hidden_recommendation_artists.remove(key) { self.hidden_recommendation_artists.insert(key.into()); }
    }
    pub fn migrate_search_history(&mut self) {
        if self.search_items.is_empty() && !self.search_history.is_empty() {
            self.search_items = self.search_history.iter().take(30).map(|title|
                SearchHistoryItem::Query { title: title.clone() }).collect();
        }
    }

    fn project_queries(&mut self) {
        self.search_history = self.search_items.iter().filter_map(|item| match item {
            SearchHistoryItem::Query { title } => Some(title.clone()), _ => None,
        }).collect();
    }

    pub fn record_search_item(&mut self, item: SearchHistoryItem) {
        self.migrate_search_history();
        let key = item.key();
        self.search_items.retain(|entry| entry.key() != key);
        self.search_items.insert(0, item);
        self.search_items.truncate(30);
        self.project_queries();
    }

    pub fn record_search_query(&mut self, query: &str) {
        let title: String = query.trim().chars().take(200).collect();
        if title.is_empty() { return; }
        self.record_search_item(SearchHistoryItem::Query { title });
    }

    pub fn remove_search_item(&mut self, key: &str) {
        self.migrate_search_history();
        self.search_items.retain(|entry| entry.key() != key);
        self.project_queries();
    }

    pub fn remove_search_query(&mut self, query: &str) {
        self.remove_search_item(&format!("query:{}", query.trim().to_lowercase()));
    }

    pub fn clear_search_history(&mut self) {
        self.search_items.clear();
        self.search_history.clear();
    }
}

/// When the old Zustand snapshot omits pitch linking, hydration uses `true`.
fn legacy_preferences() -> Preferences {
    Preferences {
        is_pitch_linked: true,
        ..Preferences::default()
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SavedPlayer {
    #[serde(flatten)]
    pub queue: SavedQueue,
    #[serde(flatten)]
    pub preferences: Preferences,
    pub position_ms: f64,
    pub duration_ms: f64,
    pub playback_mode: Option<PlaybackMode>,
}

#[derive(Debug, Default)]
pub struct PlayerState {
    queue: PlaybackQueue,
    pub preferences: Preferences,
    pub status: Status,
    pub playback_mode: Option<PlaybackMode>,
    pub error: Option<String>,
    pub position_ms: f64,
    pub duration_ms: f64,
    pub fullscreen: bool,
}

impl PlayerState {
    pub fn restore(mut saved: SavedPlayer) -> Self {
        if saved.preferences.default_playback_context == DefaultPlaybackContext::Empty {
            saved.queue = SavedQueue {
                repeat: saved.queue.repeat,
                shuffle: saved.queue.shuffle,
                ..SavedQueue::default()
            };
            saved.playback_mode = None;
            saved.position_ms = 0.0;
            saved.duration_ms = 0.0;
        }
        let queue = PlaybackQueue::restore(saved.queue);
        let status = if queue.current().is_some() {
            Status::Paused
        } else {
            Status::Idle
        };
        Self {
            queue,
            status,
            preferences: saved.preferences,
            playback_mode: saved.playback_mode,
            position_ms: saved.position_ms,
            duration_ms: saved.duration_ms,
            ..Self::default()
        }
    }

    pub fn queue(&self) -> &PlaybackQueue {
        &self.queue
    }

    /// Apply a queue operation and its transport action together. For a `Play`
    /// action, `position_ms` is the requested starting position.
    pub fn edit_queue(
        &mut self,
        position_ms: f64,
        operation: impl FnOnce(&mut PlaybackQueue) -> PlaybackAction,
    ) -> PlayerEffect {
        let previous_session = self.queue.session();
        match operation(&mut self.queue) {
            PlaybackAction::Unchanged => PlayerEffect::None,
            PlaybackAction::Restart => self.seek(0.0),
            PlaybackAction::RefillRadio => {
                if let Some(request) = self.queue.refill_request(self.preferences.autoplay_similar)
                {
                    self.set_status(Status::Loading, None);
                    PlayerEffect::Refill(request)
                } else {
                    PlayerEffect::None
                }
            }
            PlaybackAction::Play => {
                let Some(track) = self.queue.current() else {
                    return PlayerEffect::None;
                };
                if self.queue.session() != previous_session && !self.preferences.keep_speed_across_tracks {
                    self.preferences.playback_rate = 1.0;
                    self.preferences.pitch_semitones = 0.0;
                }
                self.position_ms = position_ms;
                self.duration_ms = track.duration_ms;
                self.set_status(Status::Loading, None);
                PlayerEffect::Load {
                    session: self.queue.session(),
                    position_ms,
                }
            }
            PlaybackAction::Stop => {
                self.reset_timeline();
                PlayerEffect::Pause
            }
        }
    }

    pub fn timeline_duration_ms(&self) -> f64 {
        if self.duration_ms > 0.0 {
            self.duration_ms
        } else {
            self.queue.current().map_or(0.0, |track| track.duration_ms.max(0.0))
        }
    }

    pub fn seek(&mut self, requested_ms: f64) -> PlayerEffect {
        let duration = self.timeline_duration_ms();
        let upper = if duration == 0.0 {
            requested_ms
        } else {
            duration
        };
        self.position_ms = requested_ms.min(upper).max(0.0).round();
        PlayerEffect::Seek(self.position_ms)
    }

    pub fn pause(&mut self, observed_position_ms: Option<f64>) -> PlayerEffect {
        let loading = self.status == Status::Loading;
        if let Some(position) = observed_position_ms.filter(|number| number.is_finite()) {
            self.position_ms = position.round();
        }
        self.set_status(Status::Paused, None);
        if loading {
            PlayerEffect::CancelLoad
        } else {
            PlayerEffect::Pause
        }
    }

    pub fn resume(&mut self, has_loaded_source: bool) -> PlayerEffect {
        if self.queue.current().is_none() {
            self.set_status(Status::Idle, None);
            return PlayerEffect::None;
        }
        if !has_loaded_source {
            self.set_status(Status::Loading, None);
            PlayerEffect::Load {
                session: self.queue.session(),
                position_ms: self.position_ms,
            }
        } else {
            self.set_status(Status::Playing, None);
            PlayerEffect::Resume
        }
    }

    pub fn set_status(&mut self, status: Status, error: Option<String>) {
        self.status = status;
        self.error = error;
    }

    pub fn update_from_audio(
        &mut self,
        session: u64,
        status: Status,
        error: Option<String>,
    ) -> bool {
        if session != self.queue.session() || self.queue.current().is_none() {
            return false;
        }
        self.set_status(status, error);
        true
    }

    pub fn stop_and_clear(&mut self) -> PlayerEffect {
        self.queue.reset();
        self.playback_mode = None;
        self.reset_timeline();
        PlayerEffect::Stop
    }

    fn reset_timeline(&mut self) {
        self.set_status(Status::Idle, None);
        self.position_ms = 0.0;
        self.duration_ms = 0.0;
        self.fullscreen = false;
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use crate::client_track::Track;

    #[test]
    fn electron_double_click_preference_round_trips_and_defaults_to_play() {
        let legacy: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.track_double_click_behavior, "play");
        let prefs: Preferences = serde_json::from_str(r#"{"trackDoubleClickBehavior":"queue"}"#).unwrap();
        assert_eq!(prefs.track_double_click_behavior, "queue");
        assert_eq!(serde_json::to_value(prefs).unwrap()["trackDoubleClickBehavior"], "queue");
    }

    #[test]
    fn timeline_uses_track_until_audio_reports_duration() {
        let track = Track { id: "track".into(), duration_ms: 200_000., ..Track::default() };
        let mut player = PlayerState {
            queue: PlaybackQueue::from_selection(vec![track], 0).unwrap(),
            position_ms: 50_000.,
            ..PlayerState::default()
        };
        assert_eq!(player.position_ms / player.timeline_duration_ms(), 0.25);
        assert!(matches!(player.seek(220_000.), PlayerEffect::Seek(ms) if ms == 200_000.));
        player.duration_ms = 210_000.;
        assert_eq!(player.timeline_duration_ms(), 210_000.);
    }

    #[test]
    fn resume_without_source_enters_loading_before_async_result() {
        let track = Track { id: "track".into(), duration_ms: 120000.0, ..Track::default() };
        let mut player = PlayerState {
            queue: PlaybackQueue::from_selection(vec![track], 0).unwrap(),
            status: Status::Paused,
            position_ms: 35000.0,
            duration_ms: 120000.0,
            ..PlayerState::default()
        };
        assert!(matches!(player.resume(false), PlayerEffect::Load { position_ms, .. } if position_ms == 35000.0));
        assert_eq!(player.status, Status::Loading);
        let session = player.queue().session();
        assert!(player.update_from_audio(session, Status::Playing, None));
        assert_eq!(player.status, Status::Playing);
        assert!(matches!(player.resume(true), PlayerEffect::Resume));
    }

    #[test]
    fn track_change_resets_speed_only_when_requested() {
        let tracks = (0..3).map(|i| Track { id: format!("track-{i}"), ..Track::default() }).collect();
        let mut player = PlayerState {
            queue: PlaybackQueue::from_selection(tracks, 0).unwrap(),
            ..PlayerState::default()
        };
        player.preferences.playback_rate = 1.5;
        player.preferences.pitch_semitones = 4.0;
        let _ = player.edit_queue(0.0, |q| q.skip_next(false, false));
        assert_eq!(player.preferences.playback_rate, 1.5);
        player.preferences.keep_speed_across_tracks = false;
        let _ = player.edit_queue(0.0, |q| q.skip_next(false, false));
        assert_eq!(player.preferences.playback_rate, 1.0);
        assert_eq!(player.preferences.pitch_semitones, 0.0);
    }

    #[test]
    fn electron_speed_pitch_link_is_bidirectional_and_rounded() {
        let mut prefs = Preferences::default();
        prefs.set_playback_rate(1.25);
        prefs.set_pitch_semitones(-2.5);
        assert_eq!((prefs.playback_rate, prefs.pitch_semitones), (1.25, -2.5));
        prefs.set_pitch_linked(true);
        assert_eq!(prefs.pitch_semitones, 3.9);
        prefs.set_pitch_semitones(-6.0);
        assert_eq!(prefs.playback_rate, 0.71);
        prefs.set_playback_rate(2.0);
        assert_eq!(prefs.pitch_semitones, 12.0);
        prefs.set_pitch_linked(false);
        prefs.set_playback_rate(1.0);
        assert_eq!(prefs.pitch_semitones, 12.0);
        prefs.set_pitch_semitones(f64::NAN);
        assert_eq!(prefs.pitch_semitones, 12.0);
    }

    #[test]
    fn electron_dsp_preferences_survive_serialization() {
        let saved: SavedPlayer = serde_json::from_value(serde_json::json!({
            "volume": 0.4, "playbackRate": 1.25, "pitchSemitones": -3.0,
            "isEqEnabled": true, "eqGains": [1.0, -2.0],
            "eqCustomPresets": [{"id":"custom", "name":"Test","gains":[1.0]}],
            "isReverbEnabled": true, "reverbLevel": 0.2, "crossfadeSeconds": 15
        })).unwrap();
        let value = serde_json::to_value(&saved.preferences).unwrap();
        assert_eq!(value["isEqEnabled"], true);
        assert_eq!(value["eqCustomPresets"][0]["id"], "custom");
        assert_eq!(value["playbackRate"], 1.25);
        assert_eq!(value["reverbLevel"], 0.2);
        assert_eq!(value["crossfadeSeconds"], 15);
        let defaults = serde_json::from_str::<Preferences>("{}").unwrap();
        assert_eq!(defaults.crossfade_seconds, 0);
        assert!(!defaults.normalize_volume && !defaults.mono_audio);
        assert_eq!((defaults.normalization_level, defaults.channel_balance), (1, 0));
    }

    #[test]
    fn search_history_migrates_query_only_and_stores_selected_entities() {
        let mut prefs = Preferences { search_history: vec!["old".into()], ..Default::default() };
        let track = crate::client_track::Track { id: "track-1".into(), title: "Song".into(), ..Default::default() };
        prefs.record_search_item(SearchHistoryItem::Track { track: track.clone() });
        prefs.record_search_query("Old");
        prefs.record_search_item(SearchHistoryItem::Track { track });
        assert_eq!(prefs.search_items.len(), 2);
        assert!(matches!(prefs.search_items[0], SearchHistoryItem::Track { .. }));
        let saved = serde_json::to_string(&prefs).unwrap();
        let mut restored: Preferences = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.search_items, prefs.search_items);
        restored.remove_search_item("track:track-1");
        assert_eq!(restored.search_items.len(), 1);
        restored.clear_search_history();
        assert!(restored.search_items.is_empty() && restored.search_history.is_empty());
    }
    #[test]
    fn search_history_dedups_caps_and_roundtrips() {
        let mut prefs = Preferences::default();
        prefs.record_search_query(" First ");
        prefs.record_search_query("SECOND");
        prefs.record_search_query("first");
        assert_eq!(prefs.search_history, ["first", "SECOND"]);
        prefs.remove_search_query("SECOND");
        for i in 0..40 { prefs.record_search_query(&format!("query {i}")); }
        assert_eq!(prefs.search_history.len(), 30);
        assert_eq!(prefs.search_history[0], "query 39");
        let value = serde_json::to_value(&prefs).unwrap();
        let restored: Preferences = serde_json::from_value(value).unwrap();
        assert_eq!(restored.search_history, prefs.search_history);
    }

    #[test]
    fn empty_queue_cannot_resume_playing() {
        let mut player = PlayerState::default();
        assert!(matches!(player.resume(false), PlayerEffect::None));
        assert_eq!(player.status, Status::Idle);
    }
}

#[cfg(test)]
mod recommendation_tests {
    use super::Preferences;
    use crate::client_track::{ArtistCredit, Track};
    #[test]
    fn hidden_recommendations_roundtrip_and_match_all_artist_credits() {
        let mut prefs = Preferences::default();
        let track = Track { id: "track-1".into(), artists: "Other, Test Artist".into(), artist_list: Some(vec![ArtistCredit { id: None, name: "Other".into() }, ArtistCredit { id: None, name: "  TEST   Artist ".into() }]), ..Default::default() };
        assert!(prefs.can_recommend(&track));
        prefs.toggle_recommendation_artist("test artist");
        assert!(!prefs.can_recommend(&track));
        prefs.toggle_recommendation_artist("test artist");
        assert!(prefs.can_recommend(&track));
        prefs.toggle_recommendation_track(&track.id);
        let encoded = serde_json::to_string(&prefs).unwrap();
        let mut restored: Preferences = serde_json::from_str(&encoded).unwrap();
        assert!(!restored.can_recommend(&track));
        restored.toggle_recommendation_track(&track.id);
        assert!(restored.can_recommend(&track));
        assert!(serde_json::from_str::<Preferences>("{}").unwrap().can_recommend(&track));
    }
}
