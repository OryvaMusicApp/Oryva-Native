//! Public catalog and media transports already used by the original Oryva client.

#[path = "music_search.rs"]
mod music_search;
#[path = "artist_catalog.rs"]
mod artist_catalog;
pub use artist_catalog::ArtistCatalog;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ArtistStat {
    Plays(f64),
    MonthlyListeners(f64),
}

pub const MUR_ARTIST: &str = "UCZOPr9ufsJ_KWEdUMXyEE6g";

pub fn canonical_artist_id(id: &str) -> &str {
    match id {
        "UCUI0ixoWAsDIUVPKWtTG5Uw" => "UCOgp3uaMmy3uwNh78rtqHNA",
        "UCFoLa3BHUvHdiR-zXJfN3RQ" => "UCywwKs0TAZfYL4naYTkjJow",
        "UCFnY9HTzVloyLXz-3Ak--_Q" => "UCfmezqOwYi6svvnsXJzPoig",
        "UCj9c2ZnE4zVSjV3HfGIszgQ" => MUR_ARTIST,
        _ => id,
    }
}

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU8, Ordering}};
use std::time::{Duration, Instant};

use crate::chart_match;
use crate::audio_sources::{self, Alternatives};
use crate::remote_audio::MEDIA_IO_TIMEOUT;

use oryva_core::{catalog, client_track::Track};
use reqwest::{
    Url,
    blocking::{Client, RequestBuilder, Response},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::account::{ACCOUNT_API as ORYVA_API, LEGACY_API as ORYVA_PUBLIC_API};
const AUDIUS_API: &str = "https://api.audius.co/v1";
const INVIDIOUS: &str = "https://yt.chocolatemoo53.com";
const MAX_AUDIO_BYTES: u64 = 64 * 1024 * 1024;
const MAX_COVER_BYTES: u64 = 6 * 1024 * 1024;

// Playback loading progress is advisory: never let a late fallback step move
// the indicator backwards, and reserve 100% for audible output.
pub(crate) fn report_load_progress(progress: Option<&AtomicU8>, percent: u8) {
    if let Some(progress) = progress {
        progress.fetch_max(percent.min(99), Ordering::Relaxed);
    }
}

fn report_transfer_progress(progress: Option<&AtomicU8>, received: u64, total: Option<u64>) {
    let Some(progress) = progress else { return };
    let percent = match total {
        Some(total) if total > 0 => {
            let ratio = (received.min(total) as u128 * 100 / total as u128).min(100);
            15u8.saturating_add((ratio * 70 / 100) as u8)
        }
        _ => 15u8.saturating_add((received / (64 * 1024)).min(65) as u8),
    };
    report_load_progress(Some(progress), percent);
}

pub(crate) fn yandex_full_cover(url: &str) -> Option<String> {
    static SIZE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^https://avatars(?:\.mds)?\.yandex\.(?:net|ru)/get-music-content/[^?#]+/([0-9]+)x([0-9]+)([?#].*)?$").unwrap()
    });
    let m = SIZE.captures(url)?;
    if m[1] != m[2] || m[1].parse::<u32>().ok()? >= 600 { return None; }
    Some(format!("{}600x600{}", &url[..m.get(1)?.start()], &url[m.get(2)?.end()..]))
}

#[test]
fn upgrades_only_small_square_yandex_artwork() {
    let base = "https://avatars.mds.yandex.net/get-music-content/42/foo/";
    assert_eq!(yandex_full_cover(&format!("{base}100x100?a=1")), Some(format!("{base}600x600?a=1")));
    for suffix in ["900x900", "100x200", "100x100/other"] {
        assert!(yandex_full_cover(&format!("{base}{suffix}")).is_none());
    }
    assert!(yandex_full_cover("https://cdn.invalid/get-music-content/a/50x50").is_none());
}
pub const COUNTRY_TRACKS: usize = 25;
pub const TREND_TRACKS: usize = 30;

#[derive(Debug)]
pub struct AppleFeed {
    pub songs: Vec<AppleSong>,
    pub stale: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MixSource {
    Chart,
    Stale,
    Search,
}

fn load_apple(request: RequestBuilder, size: usize) -> Result<AppleFeed, String> {
    #[derive(Deserialize)]
    struct Response {
        feed: Feed,
        #[serde(default)]
        stale: bool,
    }
    #[derive(Deserialize)]
    struct Feed {
        results: Vec<serde_json::Value>,
    }
    let response: Response = json(request, "Apple Music charts")?;
    let mut seen = HashSet::new();
    let songs: Vec<_> = response
        .feed
        .results
        .into_iter()
        .filter_map(|row| serde_json::from_value::<AppleSong>(row).ok())
        .filter(|song| {
            !song.id.trim().is_empty()
                && !song.title.trim().is_empty()
                && seen.insert(song.id.clone())
        })
        .take(size)
        .map(|mut song| {
            if let Some((base, file)) = song.cover.rsplit_once('/')
                && let Some((size, extension)) = file.rsplit_once('.')
                && size.ends_with("bb")
                && matches!(extension, "jpg" | "png" | "webp")
            {
                song.cover = format!("{base}/300x300bb.{extension}");
            }
            song
        })
        .collect();
    if songs.is_empty() {
        Err("Apple Music chart is empty".into())
    } else {
        Ok(AppleFeed {
            songs,
            stale: response.stale,
        })
    }
}

// Electron countryMixes.ts: quick flags, OTHER_VIBE_LANGUAGES and VIBE_REGION_LANGUAGES.
fn country_queries(code: &str, name: &str) -> Vec<String> {
    let mut queries = vec![format!("popular songs {name}")];
    if let Some((_, local)) = include_str!("country_queries.tsv").lines()
        .filter_map(|line| line.split_once('\t')).find(|(id, _)| id.eq_ignore_ascii_case(code)) {
        queries.extend(local.split('\t').map(str::to_owned));
    }
    queries
}

fn merge_country_search(tracks: &mut Vec<Track>, results: Vec<(Vec<Track>, Vec<String>)>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    let mut songs = Vec::new();
    for (rows, playlists) in results {
        songs.push(rows.into_iter());
        ids.extend(playlists.into_iter().filter(|id| seen.insert(id.clone())));
    }
    while tracks.len() < COUNTRY_TRACKS && songs.iter().any(|rows| rows.len() > 0) {
        extend_country(tracks, songs.iter_mut().filter_map(Iterator::next));
    }
    ids
}

#[cfg(test)]
mod country_mix_tests {
    use super::*;

    #[test]
    fn country_mix_preserves_partial_chart_and_interleaves_languages() {
        assert_eq!(country_queries("ua", "Ukraine"), ["popular songs Ukraine", "українські пісні"]);
        assert_eq!(country_queries("IN", "India").len(), 8);
        assert_eq!(country_queries("ID", "Indonesia").len(), 4);
        let song = |id: &str| Track { id: id.into(), duration_ms: 900_000., ..Default::default() };
        let mut tracks = vec![song("chart")];
        let ids = merge_country_search(&mut tracks, vec![
            (vec![song("a"), song("chart"), song("b")], vec!["x".into()]),
            (vec![song("c"), song("d")], vec!["x".into(), "y".into()]),
        ]);
        assert_eq!(ids, ["x", "y"]);
        assert_eq!(tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["chart", "a", "c", "d", "b"]);
    }

    #[test]
    #[ignore = "live public chart and catalog metadata"]
    fn live_country_ukraine() {
        let catalog = Catalog::new().unwrap();
        let (tracks, source) = catalog.country_mix_with_source("UA", "Ukraine").unwrap();
        eprintln!("UA: {} tracks, {source:?}", tracks.len());
        assert_eq!(tracks.len(), COUNTRY_TRACKS);
        assert_eq!(tracks.iter().map(|t| &t.id).collect::<HashSet<_>>().len(), COUNTRY_TRACKS);
    }
}

pub fn same_country_track(a: &Track, b: &Track) -> bool {
    a.id == b.id || (a.duration_ms > 0. && b.duration_ms > 0.
        && (a.duration_ms - b.duration_ms).abs() <= 2_000.
        && !a.artists.trim().is_empty() && !b.artists.trim().is_empty()
        && chart_match::same_artist_recording(a, b))
}

fn extend_country(tracks: &mut Vec<Track>, candidates: impl IntoIterator<Item = Track>) {
    for track in candidates {
        if tracks.len() >= COUNTRY_TRACKS { break; }
        if !track.id.is_empty() && track.duration_ms > 0. && track.duration_ms <= 900_000.
            && track.catalog_unavailable != Some(true) && track.only_on_device.is_none()
            && !tracks.iter().any(|old| same_country_track(old, &track))
        {
            tracks.push(track);
        }
    }
}

#[test]
fn country_chart_keeps_first_cover_and_distinct_versions() {
    let song = Track { id: "1".into(), title: "Червоний мак".into(), artists: "Kolibri, Zlata Ko".into(),
        duration_ms: 180_000., cover_url: "first".into(), ..Default::default() };
    let duplicate = Track { id: "2".into(), cover_url: "other".into(), duration_ms: 182_000.,
        artists: "Kolibri & Zlata Ko".into(), ..song.clone() };
    let longer = Track { id: "3".into(), duration_ms: 182_001., ..song.clone() };
    let mut tracks = Vec::new();
    extend_country(&mut tracks, [song.clone(), duplicate, longer.clone()]);
    assert_eq!(tracks, [song, longer]);
    for version in ["Remix", "Live", "Sped Up"] {
        let variant = Track { id: version.into(), title: format!("Червоний мак ({version})"), ..tracks[0].clone() };
        extend_country(&mut tracks, [variant]);
    }
    assert_eq!(tracks.len(), 5);
    extend_country(&mut tracks, (0..30).map(|i| Track { id: format!("extra{i}"),
        title: format!("Extra {i}"), duration_ms: 100_000., ..Default::default() }));
    assert_eq!(tracks.len(), COUNTRY_TRACKS);
    assert_eq!(tracks.last().unwrap().id, "extra19");
}

/// Opt-in local diagnostics. Never emit request URLs, headers, tokens or bodies.
pub fn playback_debug(args: std::fmt::Arguments<'_>) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var("ORYVA_PLAYBACK_DEBUG").as_deref() == Ok("1")) {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let us = START.get_or_init(Instant::now).elapsed().as_micros();
        eprintln!("ORYVA_PLAYBACK {args} monotonic_us={us}");
    }
}

pub fn encode_id(id: &str) -> String {
    let mut url = Url::parse("https://example.invalid").expect("valid base URL");
    url.query_pairs_mut().append_pair("id", id);
    url.query().unwrap_or_default().trim_start_matches("id=").replace('+', "%20")
}

pub const SHARE_PREFIX: &str = "https://oryva.ink/s/";

pub fn share_token(link: &str) -> Option<&str> {
    let prefix = link.get(..SHARE_PREFIX.len())?;
    let token = &link[SHARE_PREFIX.len()..];
    (prefix.eq_ignore_ascii_case(SHARE_PREFIX) && token.len() == 22 && valid_id(token)).then_some(token)
}

pub fn public_playlist_target(input: &str) -> Option<String> {
    let input = input.trim();
    if let Ok(url) = Url::parse(input) {
        if url.scheme() != "https" || url.host_str() != Some("oryva.ink")
            || !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
            return None;
        }
        if url.path().starts_with("/s/") {
            return share_token(input.split(['?', '#']).next()?).map(|token| format!("share:{token}"));
        }
        return url.query_pairs().find(|(key, value)| key == "id" && valid_id(value))
            .map(|(_, value)| value.into_owned());
    }
    valid_id(input).then(|| input.to_owned())
}

#[derive(serde::Serialize, Deserialize)]
pub struct BioPreview {
    pub kind: String,
    pub target: String,
    pub title: String,
    pub subtitle: String,
    pub avatar: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BioShare {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    entity_id: String,
    profile: Option<PublicProfile>,
    snapshot: Option<BioSnapshot>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BioSnapshot {
    title: Option<String>,
    subtitle: Option<String>,
    cover_url: Option<String>,
    artist_avatar_url: Option<String>,
}

fn bio_preview(token: &str, share: BioShare) -> Option<BioPreview> {
    if share.id != token { return None; }
    let kind = share.kind;
    if kind == "profile" {
        let p = share.profile?;
        if !matches!(p.backend.as_str(), "liner" | "hyprr") || p.social.id.is_empty()
            || !valid_profile_query(&p.social.username, true) || p.social.is_public == Some(false)
            || p.social.privacy.as_ref().and_then(|v| v.is_public) == Some(false) { return None; }
        let username = p.social.username;
        return Some(BioPreview { kind, target: format!("{}:{username}", p.backend),
            title: p.display_name.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&username).into(),
            subtitle: format!("@{username}"), avatar: p.avatar_url });
    }
    if !matches!(kind.as_str(), "track" | "album" | "artist" | "playlist")
        || !valid_id(&share.entity_id) { return None; }
    let snapshot = share.snapshot?;
    Some(BioPreview { kind, target: share.entity_id,
        title: snapshot.title.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "Oryva".into()),
        subtitle: snapshot.subtitle.unwrap_or_default(),
        avatar: snapshot.cover_url.filter(|s| !s.is_empty()).or(snapshot.artist_avatar_url) })
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicProfile {
    #[serde(flatten)]
    pub social: oryva_core::account::Profile,
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub avatar_url: Option<String>,
    #[serde(flatten)]
    pub customization: ProfileCustomization,
    #[serde(default, rename = "authBackend")]
    pub backend: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ProfileCustomization {
    pub banner: Option<String>,
    pub artist: Option<PublicProfileArtist>,
    #[serde(default)]
    tracks: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicProfileArtist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub cover_url: String,
}

impl ProfileCustomization {
    pub fn tracks(&self) -> Vec<Track> {
        self.tracks.iter().filter_map(|item| {
            serde_json::from_value::<Track>(item.clone()).ok().or_else(||
                serde_json::from_value::<catalog::Track>(item.clone()).ok().map(Track::from))
        }).filter(|item| !item.id.is_empty() && item.catalog_unavailable != Some(true)
            && item.duration_ms.is_finite() && item.duration_ms > 0.0).collect()
    }
}

pub(crate) fn valid_profile_query(username: &str, exact: bool) -> bool {
    (1..=64).contains(&username.chars().count()) && username.chars().all(|c|
        c.is_alphanumeric() || matches!(c, '_' | '.' | '-') || (!exact && c == ' '))
}

#[derive(Clone)]
pub struct Catalog {
    pub server: crate::subsonic::Server,
    pub allow_alternatives: bool,
    pub allow_audius: bool,
    pub allow_soundcloud: bool,
    pub prefer_server: bool,
    alternatives: Alternatives,
    searches: audio_sources::Searches,
    pub element: crate::element::Element,
    client: Client,
    youtube_direct: Client,
    youtube_visitor: Arc<Mutex<YoutubeVisitor>>,
    last_audio_profile: Arc<AtomicU8>,
    playback_backoff: Arc<Mutex<PlaybackBackoff>>,
    next_search: Arc<Mutex<Option<PlaybackSearch>>>,
    account_reload: Arc<Mutex<Option<Instant>>>,
    oryva: Url,
    pub(crate) soundcloud: crate::soundcloud::SoundCloud,
}

// Only public search metadata. Audio selection still requires the primary verdict.
struct PlaybackSearch {
    id: String,
    query: String,
    stop: Arc<AtomicBool>,
    rows: std::sync::mpsc::Receiver<Result<Vec<Track>, String>>,
}

impl Drop for PlaybackSearch {
    fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); }
}

impl PlaybackSearch {
    fn finish(self, cancelled: &AtomicBool, deadline: Option<Instant>) -> Result<Vec<Track>, String> {
        while !cancelled.load(Ordering::Relaxed) {
            if deadline.is_some_and(|end| Instant::now() >= end) { return Err("Search timed out".into()); }
            match self.rows.recv_timeout(Duration::from_millis(25)) {
                Ok(result) => return result,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(_) => continue,
            }
        }
        Err("Search cancelled".into())
    }
}

// Keep only the last affected track in memory. Never retain a media URL.
// Short attempts never extend the window: periodically probe at full budget.
#[derive(Default)]
struct PlaybackBackoff {
    track: String,
    last_failure: Option<Instant>,
    shortened_until: Option<Instant>,
    network_until: Option<Instant>,
}

impl PlaybackBackoff {
    fn playback_limit(&self, id: &str, now: Instant) -> Option<Duration> {
        self.primary_budget(id, now).or_else(|| {
            let recent_failure = self.last_failure.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(90));
            let recent_window = self.network_until.is_some_and(|end| now.saturating_duration_since(end) < Duration::from_secs(60));
            (recent_failure || recent_window).then_some(Duration::from_secs(6))
        })
    }

    fn for_track(&mut self, id: &str) -> &mut Self {
        if self.track != id {
            *self = Self { track: id.to_owned(), network_until: self.network_until, ..Default::default() };
        }
        self
    }

    fn shortened(&self, now: Instant) -> bool {
        self.shortened_until.is_some_and(|end| now < end)
    }

    fn primary_budget(&self, id: &str, now: Instant) -> Option<Duration> {
        if self.track == id && self.shortened(now) {
            Some(Duration::from_secs(2))
        } else if self.network_until.is_some_and(|end| now < end) {
            Some(Duration::from_secs(3))
        } else {
            None
        }
    }

    fn observe_track(&mut self, id: &str, now: Instant, error: Option<&str>) {
        if error.is_some() && self.network_until.is_some_and(|end| now < end) { return; }
        let previous = self.last_failure;
        let changed = self.track != id;
        self.for_track(id).observe(now, error);
        // Two distinct recordings failed on both the media host and the relay.
        if changed && self.last_failure.is_some()
            && previous.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(90)) {
            self.network_until = Some(now + Duration::from_secs(60));
            self.last_failure = None;
        }
    }

    fn observe(&mut self, now: Instant, error: Option<&str>) {
        let Some(error) = error else {
            *self = Self::default();
            return;
        };
        if self.shortened(now) { return; }
        if !error.contains("Remote audio range: HTTP 403")
            || !error.contains("Oryva YouTube audio: HTTP 502") {
            self.last_failure = None;
            return;
        }
        if self.last_failure.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(90)) {
            self.shortened_until = Some(now + Duration::from_secs(60));
            self.last_failure = None;
        } else {
            self.last_failure = Some(now);
        }
    }
}

#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct AppleSong {
    pub id: String,
    #[serde(rename = "name")]
    pub title: String,
    #[serde(rename = "artistName", default)]
    pub artist: String,
    #[serde(rename = "artworkUrl100", default)]
    pub cover: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartWindow { Week, AllTime }

impl ChartWindow {
    fn parameter(self) -> &'static str {
        match self { Self::Week => "7d", Self::AllTime => "all" }
    }
}

pub struct ChartEntry {
    pub track: Track,
    pub played_duration_ms: Option<f64>,
}

#[derive(Deserialize)]
struct ChartResponse { items: Vec<RawChartEntry> }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChartEntry {
    track: catalog::Track,
    play_count: f64,
    played_duration_ms: Option<f64>,
}

pub(crate) enum AudioStream {
    Cached { cache: crate::audio_cache::AudioCache, id: String, current: crate::streaming::StreamFormat, choices: Vec<(oryva_core::player_state::AudioQuality, crate::streaming::StreamFormat)> },
    Element(crate::element::Audio),
    Ranges(crate::remote_audio::RemoteAudio, Vec<DirectAudio>),
    Hls(crate::soundcloud::HlsAudio),
}

pub struct AudioFile(pub(crate) tempfile::NamedTempFile, pub(crate) Option<AudioStream>, pub(crate) Option<String>);

// Opaque, in-memory only. A new player lookup may return the same refused
// media URL. Do not retry it as a complete download or via another profile.
#[derive(Clone, Default)]
pub struct AudioRecovery {
    refused: Option<Url>,
    position_ms: u64,
    advanced: Arc<AtomicBool>,
}

impl AudioRecovery {
    // Both workers can be downloading at once. The UI percentage is monotonic
    // and may already be capped while another source is still making progress.
    pub fn take_progress(&self) -> bool { self.advanced.swap(false, Ordering::Relaxed) }

    pub fn cached_audio(&self, cache: &crate::audio_cache::AudioCache, id: &str,
        quality: oryva_core::player_state::AudioQuality) -> Option<AudioFile> {
        let file = cache.get(id, quality)?;
        crate::streaming::validate_audio_file_at(file.path(), self.position_ms).ok()?;
        Some(file)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum AudioLoad<'a> {
    Playback,
    Prefetch,
    Download,
    Recovery(&'a AudioRecovery),
}

impl AudioLoad<'_> {
    pub(crate) fn progressive(self) -> bool { matches!(self, Self::Playback | Self::Prefetch) }
    fn interactive(self) -> bool { !matches!(self, Self::Download) }
    pub(crate) fn recovering(self) -> bool { matches!(self, Self::Recovery(_)) }
    fn excludes(self, url: &Url) -> bool {
        matches!(self, Self::Recovery(previous) if previous.refused.as_ref() == Some(url))
    }
    pub(crate) fn received_audio(self) {
        if let Self::Recovery(recovery) = self { recovery.advanced.store(true, Ordering::Relaxed); }
    }
    pub(crate) fn validate(self, path: &Path) -> Result<(), String> {
        let at = if let Self::Recovery(recovery) = self { recovery.position_ms } else { 0 };
        crate::streaming::validate_audio_file_at(path, at)
    }
}

impl AudioFile {
    pub fn cached_in(&self, files: &crate::audio_cache::AudioCache) -> bool {
        matches!(&self.1, Some(AudioStream::Cached { cache, .. }) if cache.directory() == files.directory())
    }

    pub(crate) fn alternate(mut self, id: &str) -> Self {
        self.2 = Some(id.to_owned());
        self
    }

    pub fn alternate_id(&self) -> Option<&str> { self.2.as_deref() }

    pub fn preferred_alternative(&self, quality: oryva_core::player_state::AudioQuality) -> Option<usize> {
        use oryva_core::player_state::AudioQuality;
        if quality == AudioQuality::High {
            let current = self.current_format()?.rank();
            return self.alternatives().enumerate().filter(|(_, f)| f.rank() > current)
                .max_by_key(|(_, f)| f.rank()).map(|(i, _)| i);
        }
        match &self.1 {
            Some(AudioStream::Cached { choices, .. }) => choices.iter().position(|(q, _)| *q == quality),
            Some(AudioStream::Ranges(_, choices)) => choices.iter().position(|c| c.quality == quality)?.checked_sub(1),
            _ => None,
        }
    }

    pub fn current_format(&self) -> Option<&crate::streaming::StreamFormat> {
        match &self.1 {
            Some(AudioStream::Cached { current, .. }) => Some(current),
            Some(AudioStream::Ranges(_, choices)) => choices.first().map(|c| &c.info),
            _ => None,
        }
    }

    pub fn alternatives(&self) -> impl Iterator<Item = &crate::streaming::StreamFormat> {
        let (direct, cached) = match &self.1 {
            Some(AudioStream::Ranges(_, choices)) => (choices.as_slice(), &[][..]),
            Some(AudioStream::Cached { choices, .. }) => (&[][..], choices.as_slice()),
            _ => (&[][..], &[][..]),
        };
        direct.iter().skip(1).map(|choice| &choice.info)
            .chain(cached.iter().map(|(_, info)| info))
    }

    fn with_choices(mut self, choices: Vec<DirectAudio>) -> Self {
        if let Some(AudioStream::Ranges(_, target)) = &mut self.1 { *target = choices; }
        self
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }
    pub fn is_streaming(&self) -> bool { !matches!(self.1, None | Some(AudioStream::Cached { .. })) }
    pub fn recovery(&self, position_ms: u64) -> AudioRecovery {
        let refused = match &self.1 {
            Some(AudioStream::Ranges(remote, ..)) => remote.refused_url().cloned(),
            _ => None,
        };
        AudioRecovery { refused, position_ms, ..Default::default() }
    }
    pub(crate) fn streaming(remote: crate::remote_audio::RemoteAudio, suffix: &str) -> Result<Self, String> {
        // Keep a unique path identity for repeat/reopen; this is not a cache file.
        let identity = tempfile::Builder::new().prefix("oryva-stream-").suffix(suffix)
            .tempfile().map_err(|_| "Could not create stream identity")?;
        Ok(Self(identity, Some(AudioStream::Ranges(remote, Vec::new())), None))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectivityCheck {
    pub service: &'static str,
    pub reachable: bool,
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
    pub result: &'static str,
}

impl Catalog {
    pub fn new() -> Result<Self, String> {
        let origin = std::env::var("ORYVA_CATALOG_API_URL").unwrap_or_else(|_| ORYVA_API.into());
        Self::with_origin(&origin)
    }

    fn with_origin(origin: &str) -> Result<Self, String> {
        let oryva = Url::parse(origin.trim()).map_err(|_| "Invalid Oryva catalog API URL")?;
        if oryva.host().is_none()
            || !(oryva.scheme() == "https"
                || (oryva.scheme() == "http"
                    && matches!(oryva.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
        {
            return Err("The Oryva catalog API requires HTTPS or a loopback URL".into());
        }
        let client = Self::catalog_client(Duration::from_secs(15))?;
        let youtube_direct = Self::youtube_client(MEDIA_IO_TIMEOUT)?;
        Ok(Self { client, youtube_direct, youtube_visitor: Arc::new(Mutex::new(YoutubeVisitor::default())),
            server: Default::default(), allow_alternatives: true, allow_audius: true, allow_soundcloud: true, prefer_server: false,
            alternatives: Default::default(),
            searches: Default::default(),
            last_audio_profile: Arc::new(AtomicU8::new(0)),
            playback_backoff: Default::default(),
            next_search: Default::default(),
            account_reload: Default::default(),
            oryva, element: Default::default(), soundcloud: crate::soundcloud::SoundCloud::new()? })
    }

    fn catalog_client(io_timeout: Duration) -> Result<Client, String> {
        // DNS/TLS and proxy negotiation can exceed three seconds even when
        // the catalog is healthy. Requests run on bounded background workers.
        Client::builder()
            .connect_timeout(MEDIA_IO_TIMEOUT.min(io_timeout))
            .timeout(io_timeout)
            .user_agent("Oryva/1.8 (native)")
            .build()
            .map_err(|_| "Could not initialize the catalog HTTP client".into())
    }

    fn youtube_client(io_timeout: Duration) -> Result<Client, String> {
        // Keep the anonymous player/media transport independent of the Oryva
        // API and restrict redirects to the provider's own media hosts.
        Client::builder()
            .connect_timeout(MEDIA_IO_TIMEOUT.min(io_timeout))
            .timeout(io_timeout)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() < 5
                    && ((youtube_media_url(attempt.url()) && attempt.previous().iter().all(youtube_media_url))
                        || (liner_media_url(attempt.url()) && attempt.previous().iter().all(liner_media_url))) {
                    attempt.follow()
                } else {
                    attempt.error("unexpected YouTube redirect")
                }
            }))
            .build().map_err(|_| "Could not initialize direct audio HTTP client".into())
    }

    // A request-level deadline would expire a prefetched or paused response
    // before playback resumes. Short selections need a per-I/O budget too.
    fn media_client(&self, timeout: Duration) -> Result<Client, String> {
        if timeout < MEDIA_IO_TIMEOUT { Self::youtube_client(timeout) }
        else { Ok(self.youtube_direct.clone()) }
    }

    pub fn check_connectivity(&self) -> Result<Vec<ConnectivityCheck>, String> {
        let client = Client::builder()
            // Match the media client's connection budget, including TLS.
            .connect_timeout(MEDIA_IO_TIMEOUT)
            .timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::none())
            .build().map_err(|_| "Could not initialize connectivity checks")?;
        let public = [
            ("Cover service", "https://covers.tryliner.fun/"),
            ("Share service", "https://lane-app.site/health"),
            ("YouTube Music", "https://music.youtube.com/"),
            ("YouTube player host", "https://www.youtube.com/"),
            ("SoundCloud", "https://soundcloud.com/"),
            ("SoundCloud API", "https://api-v2.soundcloud.com/"),
            ("Invidious", INVIDIOUS),
        ];
        let health = self.oryva.join("/health").expect("valid endpoint");
        let requests = std::iter::once(("Oryva API", client.get(health), true))
            .chain(public.into_iter().map(|(service, url)| (service, client.head(url), false)));
        Ok(std::thread::scope(|scope| {
            let workers = requests.map(|(service, request, require_success)| scope.spawn(move || {
                let start = Instant::now();
                let (reachable, http_status, result) = match request.send() {
                    Ok(response) => {
                        let status = response.status();
                        let ok = !require_success || status.is_success();
                        let result = if !ok { "unhealthy" }
                            else if status.is_client_error() || status.is_server_error() { "http_error" }
                            else { "responded" };
                        (ok, Some(status.as_u16()), result)
                    }
                    Err(error) if error.is_connect() && error.is_timeout() => (false, None, "connect_timeout"),
                    Err(error) if error.is_timeout() => (false, None, "timeout"),
                    Err(error) if error.is_connect() => (false, None, "connection_failed"),
                    Err(_) => (false, None, "request_failed"),
                };
                ConnectivityCheck { service, reachable, http_status, elapsed_ms: start.elapsed().as_millis() as u64, result }
            })).collect::<Vec<_>>();
            workers.into_iter().filter_map(|worker| worker.join().ok()).collect()
        }))
    }

    /// Public Apple Music chart, identical to the web client's source.
    pub fn apple_chart(&self, country: &str, size: usize) -> Result<Vec<AppleSong>, String> {
        self.apple_feed(country, size).map(|feed| feed.songs)
    }

    pub fn apple_feed(&self, country: &str, size: usize) -> Result<AppleFeed, String> {
        self.apple_feed_until(country, size, None)
    }

    fn apple_feed_until(&self, country: &str, size: usize, deadline: Option<Instant>) -> Result<AppleFeed, String> {
        if country.len() != 2
            || !country.bytes().all(|c| c.is_ascii_lowercase())
            || !matches!(size, 50 | 100)
        {
            return Err("Invalid chart market".into());
        }
        let direct = || {
            self.client.get(format!("https://rss.marketingtools.apple.com/api/v2/{country}/music/most-played/{size}/songs.json"))
        };
        let proxy = || {
            self.client
                .get(
                    self.oryva
                        .join("/v1/public/charts/apple")
                        .expect("valid endpoint"),
                )
                .query(&[("country", country), ("size", &size.to_string())])
        };
        let load = |request: RequestBuilder| {
            let timeout = deadline.map_or(Duration::from_secs(12), |end| end.saturating_duration_since(Instant::now()));
            if timeout.is_zero() { return Err("Chart lookup timed out".into()); }
            load_apple(request.timeout(timeout), size)
        };
        let primary_direct = self.oryva.as_str().trim_end_matches('/') == ORYVA_API;
        let primary = load(if primary_direct { direct() } else { proxy() });
        match primary {
            Ok(ref feed) if !feed.stale && feed.songs.len() >= TREND_TRACKS => primary,
            Err(ref error) if is_rate_limited(error) => primary,
            _ => {
                let other = load(if primary_direct { proxy() } else { direct() });
                match (&primary, &other) {
                    (Ok(first), Ok(second))
                        if (
                            first.songs.len() >= TREND_TRACKS,
                            !first.stale,
                            first.songs.len(),
                        ) >= (
                            second.songs.len() >= TREND_TRACKS,
                            !second.stale,
                            second.songs.len(),
                        ) =>
                    {
                        primary
                    }
                    (Ok(_), Err(_)) => primary,
                    _ => other,
                }
            }
        }
    }

    pub fn popular(&self) -> Result<Vec<Track>, String> {
        self.chart(ChartWindow::Week).map(|items| items.into_iter().map(|item| item.track).collect())
    }

    /// Keep weekly and lifetime charts separate, including server listen time.
    pub fn chart(&self, window: ChartWindow) -> Result<Vec<ChartEntry>, String> {
        let url = self.oryva.join("/v1/explore/popular").expect("valid endpoint");
        let request = self.client.get(url).query(&[("window", window.parameter()), ("limit", "20")]);
        let mut response: ChartResponse = json(request, "Oryva charts")?;
        response.items.retain(|entry| entry.play_count.is_finite() && entry.play_count >= 0.0);
        response.items.sort_by(|a, b| b.play_count.total_cmp(&a.play_count));
        Ok(response.items.into_iter().take(20).map(|item| {
            let mut track = self.oryva_track(item.track);
            track.play_count = item.play_count;
            ChartEntry { track, played_duration_ms: item.played_duration_ms.filter(|ms| ms.is_finite() && *ms >= 0.0) }
        }).collect())
    }

    pub fn soundcloud_chart_artwork(&self, ids: &[u64]) -> Vec<(String, String)> {
        if ids.is_empty() || ids.len() > 20 { return Vec::new(); }
        self.soundcloud.import_tracks(ids).map(|rows| crate::soundcloud::chart_artwork(ids, &rows))
            .unwrap_or_default()
    }

    /// Original Oryva server's radio endpoint. No account credentials are sent
    /// through the public catalog client.
    pub fn radio(&self, seed_id: &str, history: &[String]) -> Result<Vec<Track>, String> {
        #[derive(Deserialize)]
        struct Radio { items: Vec<catalog::Track> }
        if seed_id.is_empty() || seed_id.len() > 200 {
            return Err("Invalid radio seed".into());
        }
        let url = self.oryva.join(&format!("/v1/tracks/{}/radio", encode_id(seed_id)))
            .map_err(|_| "Invalid radio endpoint")?;
        let request = self.client.post(url).json(&serde_json::json!({
            "k": 30, "history": history,
        }));
        let response: Radio = json(request, "Oryva radio")?;
        Ok(response.items.into_iter()
            .filter(|item| item.catalog_unavailable != Some(true))
            .take(30).map(|track| self.oryva_track(track)).collect())
    }

    pub fn trending(&self) -> Result<Vec<Track>, String> {
        self.audius_tracks("trending", &[("limit", "12")], 12)
    }

    fn country_search(&self, query: &str) -> (Vec<Track>, Vec<String>) {
        std::thread::scope(|scope| {
            let lists = scope.spawn(|| self.search_catalog(query, "playlist").unwrap_or_default()
                .into_iter().filter_map(|item| match item {
                    catalog::SearchResult::Playlist(list) => Some(list.id),
                    _ => None,
                }).take(2).collect());
            let songs = self.search_catalog(query, "track").unwrap_or_default().into_iter()
                .filter_map(|item| match item {
                    catalog::SearchResult::Track { track, .. } => Some(self.oryva_track(track)),
                    _ => None,
                }).collect();
            (songs, lists.join().unwrap_or_default())
        })
    }

    fn country_playlist(&self, id: &str) -> Vec<Track> {
        if let Some(tracks) = self.youtube_playlist_tracks(id) { return tracks; }
        match self.details(catalog::DetailKind::Playlist, id) {
            Ok(catalog::Details::Playlist(list)) => list.tracks.into_iter().map(|item| self.oryva_track(item.track)).collect(),
            _ => Vec::new(),
        }
    }

    pub fn search_music(&self, query: &str, mixed: bool) -> Result<(Vec<Track>, Vec<catalog::SearchResult>), String> {
        let public = self.oryva.as_str().trim_end_matches('/') == ORYVA_API;
        if public {
            // The public page includes songs, top hits and collections in one response.
            match self.public_music_search(query, "recording") {
                Ok(items) if !items.is_empty() => {
                    let (songs, collections) = items.into_iter().partition(|item| matches!(item, catalog::SearchResult::Track { .. }));
                    let (mut songs, collections) = music_search::ordered_music(query, songs, collections);
                    // A mixed page can offer a matching single as an album but
                    // give its top song slot to a namesake recording.
                    let wanted = chart_match::release_key(query);
                    let label = |title: &str, artist: &str| {
                        [format!("{artist} {title}"), format!("{title} {artist}")]
                            .iter().any(|s| chart_match::release_key(s) == wanted)
                    };
                    if !songs.iter().any(|t| t.artists.iter().any(|a| label(&t.title, &a.name)))
                        && let Some(id) = collections.iter().find_map(|item| match item {
                            catalog::SearchResult::Album(a) if a.artists.iter().any(|credit| label(&a.title, &credit.name)) => Some(&a.id),
                            _ => None,
                        })
                        && let Some(catalog::Details::Album(album)) = self.music_album(id)
                        && let Some(song) = album.tracks.into_iter().map(|item| item.track)
                            .find(|t| t.catalog_unavailable != Some(true) && t.artists.iter().any(|a| label(&t.title, &a.name))) {
                        songs.retain(|t| t.id != song.id);
                        songs.insert(0, song);
                        songs.truncate(30);
                    }
                    // The single can contain only edits. Check one related album.
                    if !songs.iter().any(|t| t.artists.iter().any(|a| label(&t.title, &a.name)))
                        && let Some(id) = songs.iter().find_map(|t| {
                            let album = t.album.as_ref()?;
                            t.artists.iter().any(|a| {
                                let artist = chart_match::release_key(&a.name);
                                let title = wanted.strip_prefix(&format!("{artist} "))
                                    .or_else(|| wanted.strip_suffix(&format!(" {artist}")));
                                title.is_some_and(|s| !chart_match::release_key(&t.title).contains(s))
                            }).then_some(&album.id)
                        })
                        && let Some(catalog::Details::Album(album)) = self.music_album(id)
                        && let Some(song) = album.tracks.into_iter().map(|r| r.track)
                            .find(|t| t.catalog_unavailable != Some(true) && t.artists.iter().any(|a| label(&t.title, &a.name))) {
                        songs.insert(0, song);
                        songs.truncate(30);
                    }
                    for t in &mut songs {
                        if t.album.as_ref().is_some_and(|a| a.title.is_empty()) { t.album = None; }
                    }
                    if !songs.is_empty() || (mixed && !collections.is_empty()) {
                        return Ok((songs.into_iter().map(|t| self.oryva_track(t)).collect(),
                            if mixed { collections } else { Vec::new() }));
                    }
                }
                Err(e) if is_rate_limited(&e) => return Err(e),
                _ => {}
            }
        }
        let lookup = |kind: &str| if public {
            self.vibe_search(query, kind, Instant::now() + Duration::from_secs(6))
        } else { self.search_catalog(query, kind) };
        let (songs, general, artists) = std::thread::scope(|scope| {
            let songs = scope.spawn(|| lookup("track"));
            let artists = (mixed && public).then(|| scope.spawn(|| lookup("artist")));
            let general = if mixed { lookup("all") } else { Ok(Vec::new()) };
            let artists = artists.and_then(|task| task.join().ok()?.ok()).unwrap_or_default();
            (songs.join().unwrap_or_else(|_| Err("Music search stopped".into())), general, artists)
        });
        let (songs, general) = match (songs, general) {
            (Ok(songs), Ok(general)) => (songs, general),
            (Ok(songs), Err(_)) => (songs, Vec::new()),
            (Err(_), Ok(general)) if mixed => (Vec::new(), general),
            (Err(_), Err(_)) if !artists.is_empty() => (Vec::new(), Vec::new()),
            (Err(error), _) => return Err(error),
        };
        let general = music_search::merge_artists(query, general, artists);
        let (songs, collections) = music_search::ordered_music(query, songs, general);
        Ok((songs.into_iter().map(|track| self.oryva_track(track)).collect(), collections))
    }

    /// The original My Vibe pool searches Oryva's catalog (not arbitrary
    /// videos) and grows from at most two playlists per query.
    pub fn vibe_song_search(&self, query: &str) -> Vec<Track> {
        self.try_vibe_song_search(query).unwrap_or_default()
    }

    pub fn try_vibe_song_search(&self, query: &str) -> Result<Vec<Track>, String> {
        self.vibe_pool(query, false, Instant::now() + Duration::from_millis(4500))
    }

    pub fn vibe_playlist_search(&self, query: &str) -> Vec<Track> {
        self.try_vibe_playlist_search(query).unwrap_or_default()
    }

    pub fn try_vibe_playlist_search(&self, query: &str) -> Result<Vec<Track>, String> {
        self.vibe_pool(query, true, Instant::now() + Duration::from_millis(4500))
    }

    fn search_oryva(&self, query: &str, kind: &str) -> Result<Vec<catalog::SearchResult>, String> {
        self.search_oryva_with_timeout(query, kind, None)
    }

    fn search_oryva_with_timeout(&self, query: &str, kind: &str, timeout: Option<Duration>) -> Result<Vec<catalog::SearchResult>, String> {
        #[derive(Deserialize)]
        struct Results {
            items: Vec<catalog::SearchResult>,
        }
        let mut request = self.client.get(self.oryva.join("/v1/search").expect("valid endpoint"))
            .query(&[("q", query), ("type", kind)]);
        if let Some(timeout) = timeout {
            if timeout.is_zero() { return Err("Oryva search timed out".into()); }
            request = request.timeout(timeout);
        }
        let deadline = Instant::now() + timeout.unwrap_or(Duration::from_secs(15));
        Ok(metadata_json::<Results>(request, "Oryva search", &AtomicBool::new(false), deadline)?.items)
    }

    pub(crate) fn search_catalog(&self, query: &str, kind: &str) -> Result<Vec<catalog::SearchResult>, String> {
        // Custom catalog origins retain their configured /v1/search contract.
        if self.oryva.as_str().trim_end_matches('/') != ORYVA_API {
            return self.search_oryva(query, kind);
        }
        match self.public_music_search(query, kind) {
            Ok(items) if !items.is_empty() => return Ok(items),
            Err(e) if is_rate_limited(&e) => return Err(e),
            _ => {}
        }
        self.vibe_search(query, kind, Instant::now() + Duration::from_secs(6))
    }

    /// Resolve name-only artist credits without selecting an unrelated artist.
    pub fn artist_id_by_name(&self, name: &str) -> Result<Option<String>, String> {
        let expected = name.trim().to_lowercase();
        let mut exact = std::collections::BTreeSet::new();
        let mut aliases = std::collections::BTreeSet::new();
        for item in self.search_catalog(name, "artist")? {
            if let catalog::SearchResult::Artist(artist) = item {
                let id = canonical_artist_id(&artist.id).to_owned();
                if artist.name.trim().to_lowercase() == expected { exact.insert(id); }
                else if artist_name_matches(name, &artist.name) { aliases.insert(id); }
            }
        }
        let mut matches = if exact.is_empty() { aliases } else { exact };
        Ok(if matches.len() == 1 { matches.pop_first() } else { None })
    }

    /// The public website serves HTML. Resolve IDs via the share service, never a URL from a bio.
    pub fn bio_preview(&self, token: &str) -> Option<BioPreview> {
        if token.len() != 22 || !valid_id(token) { return None; }
        let response = self.client.get(format!("{}/v1/public/shares/{token}", crate::account::LEGACY_API))
            .send().ok()?.error_for_status().ok()?;
        let share = serde_json::from_reader(std::io::BufReader::new(response.take(2 * 1024 * 1024))).ok()?;
        let mut preview = bio_preview(token, share)?;
        preview.avatar = preview.avatar.map(|url| self.profile_media_url(&url));
        Some(preview)
    }

    /// Use the same public username lookup as the original Oryva SearchPage.
    /// No account token is attached; the server decides what is public.
    pub fn public_profile(&self, username: &str, backend: &str, exact: bool) -> Result<Option<PublicProfile>, String> {
        if !matches!(backend, "liner" | "hyprr") || !valid_profile_query(username, exact) { return Ok(None); }
        #[derive(Deserialize)]
        struct Share { #[serde(rename = "type")] kind: String, profile: Option<PublicProfile> }
        let mut request = self.client.get(format!("{ORYVA_PUBLIC_API}/v1/public/profile-by-username"))
            .query(&[("username", username), ("backend", backend)])
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::CACHE_CONTROL, "no-store");
        if exact { request = request.query(&[("exact", "1")]); }
        let response = request.send().map_err(|_| "Public profile unavailable".to_owned())?;
        if response.status() == reqwest::StatusCode::NOT_FOUND { return Ok(None); }
        if !response.status().is_success() { return Err(format!("Public profile: HTTP {}", response.status().as_u16())); }
        let share: Share = serde_json::from_reader(std::io::BufReader::new(response.take(2 * 1024 * 1024)))
            .map_err(|_| "Invalid public profile response".to_owned())?;
        if share.kind != "profile" { return Ok(None); }
        Ok(share.profile.filter(|profile| !profile.social.id.is_empty() && valid_profile_query(&profile.social.username, true)
            && profile.social.is_public != Some(false) && profile.social.privacy.as_ref().and_then(|p| p.is_public) != Some(false)).map(|mut profile| {
            profile.backend = backend.to_owned();
            profile.avatar_url = profile.avatar_url.map(|url| self.profile_media_url(&url));
            profile
        }))
    }

    pub fn search_soundcloud(&self, query: &str) -> Result<Vec<Track>, String> {
        self.soundcloud.search(query)
    }

    pub fn search_audius(&self, query: &str) -> Result<Vec<Track>, String> {
        self.audius_tracks("search", &[("query", query), ("limit", "8")], 8)
    }

    pub fn profile_tracks(&self, query: &str) -> Result<Vec<Track>, String> {
        if ArtistCatalog::apple_link(query).is_some() { return Ok(Vec::new()); }
        if let Some(row) = self.soundcloud.profile_link(query) {
            return Ok(crate::soundcloud::SoundCloud::profile_track(row).into_iter().collect());
        }
        std::thread::scope(|scope| {
            let sc = scope.spawn(|| self.search_soundcloud(query));
            let au = scope.spawn(|| self.search_audius(query));
            let primary = self.search_catalog(query, "track");
            let sc = sc.join().ok().and_then(Result::ok);
            let au = au.join().ok().and_then(Result::ok);
            let items = match primary {
                Err(error) if sc.is_none() && au.is_none() => return Err(error),
                result => result.unwrap_or_default(),
            };
            let mut tracks: Vec<_> = items.into_iter().filter_map(|item| match item {
                catalog::SearchResult::Track { track, .. }
                    if !music_search::is_video(track.music_video_type.as_deref(), track.cover.as_ref()) =>
                        Some(self.oryva_track(track)),
                _ => None,
            }).collect();
            let mut ids: std::collections::HashSet<_> = tracks.iter().map(|t| t.id.clone()).collect();
            tracks.extend(sc.into_iter().flatten().filter(|t| ids.insert(t.id.clone())).take(15));
            let key = |t: &Track| format!("{} {}", t.title, t.artists).to_lowercase()
                .split(|c: char| !c.is_alphanumeric()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
            let names: std::collections::HashSet<_> = tracks.iter().map(key).collect();
            tracks.extend(au.into_iter().flatten().filter(|t| !names.contains(&key(t)) && ids.insert(t.id.clone())).take(5));
            Ok(tracks)
        })
    }

    pub fn search_typed_collections(&self, query: &str, kind: &str) -> Result<Vec<catalog::SearchResult>, String> {
        if !matches!(kind, "artist" | "album" | "playlist") { return Err("Invalid search type".into()); }
        Ok(self.search_catalog(query, kind)?.into_iter().filter(|item| matches!((kind, item),
            ("artist", catalog::SearchResult::Artist(_)) | ("album", catalog::SearchResult::Album(_)) |
            ("playlist", catalog::SearchResult::Playlist(_)))).take(30).collect())
    }

    /// The original browser fallback for regular YouTube video search.
    fn youtube_videos(&self, query: &str) -> Result<Vec<Track>, String> {
        match self.public_videos(query) {
            Ok(items) if !items.is_empty() => Ok(items),
            Err(e) if is_rate_limited(&e) => Err(e),
            _ => self.youtube_videos_with_timeout(query, Some(Duration::from_secs(3))),
        }
    }

    fn youtube_videos_with_timeout(&self, query: &str, timeout: Option<Duration>) -> Result<Vec<Track>, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Video {
            #[serde(rename = "type")]
            kind: Option<String>,
            video_id: Option<String>,
            title: Option<String>,
            author: Option<String>,
            author_id: Option<String>,
            length_seconds: Option<f64>,
            view_count: Option<f64>,
        }
        let mut request = self.client.get(format!("{INVIDIOUS}/api/v1/search")).query(&[("q", query), ("type", "video")]);
        if let Some(timeout) = timeout {
            if timeout.is_zero() { return Err("YouTube video search timed out".into()); }
            request = request.timeout(timeout);
        }
        let deadline = Instant::now() + timeout.unwrap_or(Duration::from_secs(15));
        let videos: Vec<Video> = metadata_json(request, "YouTube video search", &AtomicBool::new(false), deadline)?;
        Ok(videos.into_iter().filter_map(|video| {
            if video.kind.as_deref() != Some("video") { return None; }
            let id = video.video_id.filter(|id| id.len() == 11 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'))?;
            let title = video.title.filter(|title| !title.trim().is_empty())?;
            let duration = video.length_seconds.filter(|duration| duration.is_finite() && *duration > 0.0)?;
            let author = video.author.unwrap_or_else(|| "YouTube".into());
            let name = author.trim().strip_suffix(" - Topic").unwrap_or(author.trim()).to_owned();
            let cover_url = format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg");
            Some(Track { id, title, artists: name.clone(), duration_ms: duration * 1000.0, cover_url,
                artist_id: video.author_id.clone(), artist_list: Some(vec![oryva_core::client_track::ArtistCredit { id: video.author_id, name }]),
                plays: video.view_count.filter(|v| v.is_finite() && *v >= 0.0), ..Default::default() })
        }).take(20).collect())
    }

    pub fn search_youtube(&self, query: &str) -> Result<(Vec<Track>, Vec<catalog::SearchResult>), String> {
        let (music, videos) = std::thread::scope(|scope| {
            let music = scope.spawn(|| self.search_catalog(query, "all"));
            let videos = self.youtube_videos(query);
            (music.join().unwrap_or_else(|_| Err("Music catalog search stopped".into())), videos)
        });
        if music.is_err() && videos.is_err() { return Err("YouTube search unavailable".into()); }
        let mut tracks = Vec::new();
        let mut collections = Vec::new();
        for item in music.unwrap_or_default() {
            match item {
                catalog::SearchResult::Track { track, .. } if track.catalog_unavailable != Some(true)
                    && track.id.len() == 11 && track.id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-') =>
                    tracks.push(self.oryva_track(track)),
                catalog::SearchResult::Artist(ref artist) if artist.id.starts_with("UC") => collections.push(item),
                catalog::SearchResult::Album(ref album) if album.id.starts_with("MPRE") || album.id.starts_with("OLAK") => collections.push(item),
                catalog::SearchResult::Playlist(ref playlist) if ["VL","PL","RD","OLAK"].iter().any(|prefix| playlist.id.starts_with(*prefix)) => collections.push(item),
                _ => {}
            }
        }
        tracks.extend(videos.unwrap_or_default());
        let mut ids = HashSet::new();
        tracks.retain(|track| ids.insert(track.id.clone()));
        Ok((tracks, collections))
    }

    pub fn search_people(&self, query: &str, primary: &str) -> Result<Vec<PublicProfile>, String> {
        let exact = query.starts_with('@');
        let username = query.strip_prefix('@').unwrap_or(query);
        if !valid_profile_query(username, exact) { return Ok(Vec::new()); }
        let primary = if primary == "hyprr" { "hyprr" } else { "liner" };
        let other = if primary == "liner" { "hyprr" } else { "liner" };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| self.public_profile(username, primary, exact));
            let second = self.public_profile(username, other, exact);
            (first.join().unwrap_or_else(|_| Err("Public profile lookup stopped".into())), second)
        });
        if first.is_err() && second.is_err() { return Err("User search unavailable".into()); }
        Ok([first, second].into_iter().filter_map(Result::ok).flatten().collect())
    }

    pub fn search_audius_collections(&self, query: &str) -> Vec<catalog::SearchResult> {
        use catalog::SearchResult;
        let mut results = Vec::new();
        let (artists, playlists) = std::thread::scope(|scope| {
            let artists = scope.spawn(|| self.audius::<Vec<AudiusUser>>("users/search", &[("query", query)]));
            let playlists = self.audius::<Vec<AudiusPlaylist>>("playlists/search", &[("query", query)]);
            (artists.join().unwrap_or_else(|_| Err("Artist search stopped".into())), playlists)
        });
        results.extend(artists.unwrap_or_default().into_iter().take(6).filter_map(|artist| {
            Some(SearchResult::Artist(catalog::Artist {
                id: format!("au_user_{}", artist.id?),
                name: artist.name.or(artist.handle)?,
                cover: artist.profile_picture.and_then(AudiusArtwork::cover),
            }))
        }));
        results.extend(playlists.unwrap_or_default().into_iter().take(12).map(|playlist| {
            let cover = playlist.artwork.and_then(AudiusArtwork::cover);
            let artists = playlist.user.and_then(AudiusUser::credit).into_iter().collect::<Vec<_>>();
            if playlist.is_album {
                SearchResult::Album(catalog::Album { id: format!("au_playlist_{}", playlist.id),
                    title: playlist.playlist_name, cover, artists, year: None })
            } else {
                SearchResult::Playlist(catalog::Playlist { id: format!("au_playlist_{}", playlist.id),
                    title: playlist.playlist_name, cover, author: artists.into_iter().next().map(|artist| artist.name) })
            }
        }));
        results
    }

    pub fn details(&self, kind: catalog::DetailKind, id: &str) -> Result<catalog::Details, String> {
        if kind == catalog::DetailKind::Artist && self.oryva.as_str().trim_end_matches('/') == ORYVA_API
            && id.starts_with("UC") && valid_id(id) {
            return self.music_artist(canonical_artist_id(id));
        }
        if kind == catalog::DetailKind::Album && self.oryva.as_str().trim_end_matches('/') == ORYVA_API
            && let Some(raw) = id.strip_prefix("sc_playlist_").and_then(|s| s.parse::<u64>().ok()) {
            return self.soundcloud_album(raw);
        }
        if kind == catalog::DetailKind::Album && let Some(album) = self.music_album(id) {
            return Ok(album);
        }
        let mut url = self.oryva.clone();
        url.path_segments_mut().expect("HTTP base URL").clear().extend(["v1", kind.endpoint(), id]);
        json(self.client.get(url), "Oryva collection")
    }

    pub fn public_playlist(&self, id: &str) -> Result<oryva_core::account::UserPlaylistDetails, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Share {
            #[serde(rename = "type")]
            kind: String,
            entity_id: String,
        }
        let id = if let Some(token) = id.strip_prefix("share:") {
            let url = format!("https://lane-app.site/v1/public/shares/{}", encode_id(token));
            let share: Share = json(self.client.get(url), "Shared playlist")?;
            if share.kind != "playlist" { return Err("This link does not point to a playlist.".into()); }
            share.entity_id
        } else {
            id.to_owned()
        };
        let url = format!("https://lane-app.site/v1/public/playlists/{}", encode_id(&id));
        let mut detail: oryva_core::account::UserPlaylistDetails = json(self.client.get(url), "Public playlist")?;
        for item in &mut detail.items {
            item.track.map_cover_url(|value| {
                if value.starts_with('/') && !value.starts_with("//") {
                    format!("https://lane-app.site{value}")
                } else {
                    self.media_url(value)
                }
            });
        }
        Ok(detail)
    }

    /// Resolve a chart recording using the same provider order as Electron.
    /// No video-tab search: versions with different audio are not interchangeable.
    pub fn chart_track(&self, title: &str, artist: &str) -> Result<Option<Track>, String> {
        self.chart_track_until(title, artist, Instant::now() + Duration::from_secs(18))
    }

    fn chart_track_until(&self, title: &str, artist: &str, deadline: Instant) -> Result<Option<Track>, String> {
        self.search_recording(title, artist, deadline, |_| {})
    }

    pub(crate) fn import_candidates(&self, query: &str, kind: &str, title: &str, artist: &str) -> Result<Vec<Track>, String> {
        match kind {
            "youtube" => self.youtube_videos_with_timeout(query, Some(Duration::from_secs(5))),
            "audius" => self.audius_tracks("search", &[("query", query), ("limit", "20")], 20),
            _ => self.recording_candidates(query, kind, title, artist),
        }
    }

    pub fn recording_candidates(&self, query: &str, kind: &str, title: &str, artist: &str) -> Result<Vec<Track>, String> {
        if kind == "track" && self.oryva.as_str().trim_end_matches('/') == ORYVA_API {
            match self.public_music_search(query, "recording") {
                Ok(items) => {
                    let mut tracks: Vec<_> = items.into_iter().filter_map(|item| match item {
                        catalog::SearchResult::Track { track, .. } => Some(self.oryva_track(track)),
                        _ => None,
                    }).collect();
                    // A mixed shelf may show the video or radio edit first.
                    // Check a linked release by the same artist, keeping each
                    // numbered track's own ID, version, credits and timing.
                    let release = tracks.iter().filter(|t| t.album.is_some()
                        && chart_match::related_release(title, artist, t))
                        .min_by_key(|t| !chart_match::same_recording_label(title, artist, t))
                        .and_then(|t| t.album.as_ref());
                    if !tracks.iter().any(|t| chart_match::is_playable(t) && chart_match::same_recording_label(title, artist, t))
                        && let Some(album) = release
                        && let Some(catalog::Details::Album(details)) = self.music_album(&album.id) {
                        tracks.extend(details.tracks.into_iter().map(|r| self.oryva_track(r.track))
                            .filter(|t| chart_match::same_recording_label(title, artist, t)));
                    }
                    for t in &mut tracks {
                        if t.album.as_ref().is_some_and(|a| a.title.is_empty()) { t.album = None; }
                    }
                    if !tracks.iter().any(|t| chart_match::is_playable(t) && chart_match::same_recording_label(title, artist, t))
                        && let Ok(rows) = self.vibe_search(query, "track", Instant::now() + Duration::from_secs(4)) {
                        for item in rows {
                            if let catalog::SearchResult::Track { track, .. } = item {
                                let candidate = self.oryva_track(track);
                                if chart_match::is_playable(&candidate) && chart_match::same_recording_label(title, artist, &candidate) {
                                    tracks.retain(|t| t.id != candidate.id);
                                    tracks.push(candidate);
                                }
                            }
                        }
                    }
                    if !tracks.is_empty() { return Ok(tracks); }
                }
                Err(e) if is_rate_limited(&e) => return Err(e),
                _ => {}
            }
        }
        Ok(self.search_catalog(query, kind)?.into_iter().filter_map(|item| match item {
            catalog::SearchResult::Track { track, .. } => Some(self.oryva_track(track)),
            _ => None,
        }).collect())
    }

    pub(crate) fn search_recording(&self, title: &str, artist: &str, deadline: Instant,
        mut inspect: impl FnMut(&Track)) -> Result<Option<Track>, String> {
        if title.trim().is_empty() || artist.trim().is_empty() { return Ok(None); }
        let query = format!("{} {}", artist.trim(), title.trim());
        let short = chart_match::import_query(title, artist);
        let short = if chart_match::normalize(&short) == chart_match::normalize(&query) { &query } else { &short };
        let mut successful = false;
        let mut last_error = String::new();
        let mut attempted = HashSet::new();
        let mut fallback = None;
        for (text, kind) in [(query.as_str(), "track"), (short.as_str(), "track"), (query.as_str(), "all"), (title, "track")] {
            if Instant::now() >= deadline {
                return fallback.map(Some).ok_or_else(|| "Chart lookup timed out".into());
            }
            if !attempted.insert((text, kind)) { continue; }
            match self.recording_candidates(text, kind, title, artist) {
                Ok(tracks) => {
                    successful = true;
                    if let Some(track) = chart_match::select(title, artist, tracks.into_iter().inspect(&mut inspect)) {
                        if chart_match::same_recording_label(title, artist, &track) { return Ok(Some(track)); }
                        // A credit embedded in an upload title is weaker than a catalog credit.
                        fallback.get_or_insert(track);
                    }
                }
                Err(error) => {
                    if error.contains("429") { return Err(error); }
                    last_error = error;
                }
            }
        }
        if fallback.is_some() { return Ok(fallback); }
        if Instant::now() >= deadline { return Err("Chart lookup timed out".into()); }
        match self.audius_tracks("search", &[("query", query.as_str()), ("limit", "20")], 20) {
            Ok(tracks) => {
                successful = true;
                if let Some(track) = chart_match::select(title, artist, tracks.into_iter().inspect(&mut inspect)) { return Ok(Some(track)); }
            }
            Err(error) => last_error = error,
        }
        if Instant::now() >= deadline { return Err("Chart lookup timed out".into()); }
        match self.search_soundcloud(&query) {
            Ok(tracks) => {
                successful = true;
                if let Some(track) = chart_match::select(title, artist, tracks.into_iter().filter(|t| t.duration_ms > 60_000.0).take(10).inspect(&mut inspect)) {
                    return Ok(Some(track));
                }
            }
            Err(error) => last_error = error,
        }
        if successful { Ok(None) } else { Err(last_error) }
    }

    pub fn country_mix(&self, code: &str, name: &str) -> Result<Vec<Track>, String> {
        self.country_mix_with_source(code, name)
            .map(|(tracks, _)| tracks)
    }

    pub fn country_mix_with_source(
        &self,
        code: &str,
        name: &str,
    ) -> Result<(Vec<Track>, MixSource), String> {
        if code.len() != 2 || !code.bytes().all(|byte| byte.is_ascii_alphabetic()) {
            return Err("Invalid country code".into());
        }
        let code = code.to_ascii_lowercase();
        let mut tracks = Vec::new();
        let mut source = MixSource::Chart;
        if let Ok(chart) = self.apple_feed_until(&code, 50, Some(Instant::now() + Duration::from_millis(4500))) {
            if chart.stale {
                source = MixSource::Stale;
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(9);
            for batch in chart.songs.chunks(8) {
                if tracks.len() == COUNTRY_TRACKS || std::time::Instant::now() >= deadline {
                    break;
                }
                // A slow provider must not hold up the whole mix past the match budget.
                let (tx, rx) = std::sync::mpsc::channel();
                for (rank, song) in batch.iter().enumerate() {
                    let (catalog, tx) = (self.clone(), tx.clone());
                    let (title, artist) = (song.title.clone(), song.artist.clone());
                    std::thread::spawn(move || {
                        if let Ok(Some(track)) = catalog.chart_track_until(&title, &artist, deadline) {
                            let _ = tx.send((rank, track));
                        }
                    });
                }
                drop(tx);
                let mut matches = vec![None; batch.len()];
                while let Ok((rank, mut track)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    if track.cover_url.is_empty() { track.cover_url.clone_from(&batch[rank].cover); }
                    matches[rank] = Some(track);
                }
                extend_country(&mut tracks, matches.into_iter().flatten());
            }
        }
        if tracks.len() < COUNTRY_TRACKS {
            source = MixSource::Search;
            let queries = country_queries(&code, name);
            let results = std::thread::scope(|scope| {
                let jobs: Vec<_> = queries.iter().map(|q| scope.spawn(|| self.country_search(q))).collect();
                jobs.into_iter().filter_map(|job| job.join().ok()).collect()
            });
            let playlists = merge_country_search(&mut tracks, results);
            for batch in playlists.chunks(3) {
                if tracks.len() == COUNTRY_TRACKS { break; }
                std::thread::scope(|scope| {
                    let jobs: Vec<_> = batch.iter().map(|id| scope.spawn(|| self.country_playlist(id))).collect();
                    for job in jobs {
                        extend_country(&mut tracks, job.join().unwrap_or_default());
                    }
                });
            }
        }
        if tracks.is_empty() { return Err("Country mix unavailable".into()); }
        Ok((tracks, source))
    }

    pub fn soundcloud_artist_tracks(&self, id: &str) -> Result<(String, Vec<Track>), String> {
        let user = id.strip_prefix("sc_user_").and_then(|s| s.parse().ok()).ok_or("Invalid SoundCloud artist")?;
        self.soundcloud.artist_tracks(user)
    }

    pub fn audius_collection(&self, kind: catalog::DetailKind, id: &str) -> Result<(Vec<Track>, Vec<catalog::SearchResult>), String> {
        use catalog::{DetailKind, SearchResult};
        if kind == DetailKind::Artist {
            let id = id.strip_prefix("au_user_").filter(|id| valid_id(id))
                .ok_or("Invalid Audius artist")?;
            let tracks: Vec<AudiusTrack> = self.audius(&format!("users/{id}/tracks"), &[])?;
            let albums: Vec<AudiusPlaylist> = self.audius(&format!("users/{id}/albums"), &[]).unwrap_or_default();
            let related = albums.into_iter().map(|album| SearchResult::Album(catalog::Album {
                id: format!("au_playlist_{}", album.id),
                title: album.playlist_name,
                artists: album.user.and_then(AudiusUser::credit).into_iter().collect(),
                year: None,
                cover: album.artwork.and_then(AudiusArtwork::cover),
            })).collect();
            Ok((tracks.into_iter().filter_map(AudiusTrack::into_track).collect(), related))
        } else {
            let id = id.strip_prefix("au_playlist_").filter(|id| valid_id(id))
                .ok_or("Invalid Audius collection")?;
            let tracks: Vec<AudiusTrack> = self.audius(&format!("playlists/{id}/tracks"), &[])?;
            Ok((tracks.into_iter().filter_map(AudiusTrack::into_track).collect(), Vec::new()))
        }
    }

    fn audius<T: DeserializeOwned>(&self, path: &str, params: &[(&str, &str)]) -> Result<T, String> {
        #[derive(Deserialize)]
        struct Response<T> {
            data: T,
        }
        let request = self.client.get(format!("{AUDIUS_API}/{path}"))
            .query(params).query(&[("app_name", "Oryva")]);
        Ok(json::<Response<T>>(request, "Audius catalog")?.data)
    }

    pub fn profile_media_url(&self, value: &str) -> String {
        if value.starts_with("data:image/") && value.len() <= 2 * 1024 * 1024 {
            return value.to_owned();
        }
        self.media_url(value)
    }

    pub fn media_url(&self, value: &str) -> String {
        if value.starts_with("element:") { return value.to_owned(); }
        if value.is_empty() { return String::new(); }
        self.oryva.join(value).ok()
            .filter(|url| matches!(url.scheme(), "https" | "http"))
            .map_or_else(String::new, |url| url.to_string())
    }

    pub fn oryva_track(&self, track: catalog::Track) -> Track {
        let mut track = Track::from(track);
        track.cover_url = self.media_url(&track.cover_url);
        track
    }

    fn audius_tracks(
        &self,
        kind: &str,
        params: &[(&str, &str)],
        limit: usize,
    ) -> Result<Vec<Track>, String> {
        self.audius_tracks_until(kind, params, limit, None)
    }

    fn audius_tracks_until(&self, kind: &str, params: &[(&str, &str)], limit: usize, timeout: Option<Duration>) -> Result<Vec<Track>, String> {
        #[derive(Deserialize)]
        struct Results {
            data: Vec<AudiusTrack>,
        }
        let request = self
            .client
            .get(format!("{AUDIUS_API}/tracks/{kind}"))
            .query(params)
            .query(&[("app_name", "Oryva")]);
        let request = if let Some(timeout) = timeout { request.timeout(timeout) } else { request };
        let response: Results = json(request, "Audius catalog")?;
        Ok(response
            .data
            .into_iter()
            .filter_map(AudiusTrack::into_track)
            .take(limit)
            .collect())
    }

    pub fn cover(&self, url: &str) -> Result<Vec<u8>, String> {
        if url.starts_with("element:") {return self.element.cover(url)}
        if let Some(full) = yandex_full_cover(url)
            && let Ok(bytes) = self.fetch_cover(&full)
        {
            return Ok(bytes);
        }
        self.fetch_cover(url)
    }

    /// Local playlist artwork also works without a configured catalog.
    pub fn inline_cover(url: &str) -> Result<Vec<u8>, String> {
        use base64::{Engine, engine::general_purpose};
        if let Some((kind, data)) = url.split_once(',')
            && matches!(kind, "data:image/jpeg;base64" | "data:image/png;base64" | "data:image/webp;base64")
            && data.len() <= 2 * 1024 * 1024
        {
            return general_purpose::STANDARD.decode(data)
                .or_else(|_| general_purpose::URL_SAFE_NO_PAD.decode(data))
                .map_err(|_| "Invalid playlist cover".into());
        }
        Err("Invalid playlist cover".into())
    }

    fn fetch_cover(&self, url: &str) -> Result<Vec<u8>, String> {
        if url.starts_with("data:") { return Self::inline_cover(url); }
        let url = Url::parse(url).map_err(|_| "Invalid cover URL")?;
        if !matches!(url.scheme(), "https" | "http") {
            return Err("Unsupported cover URL".into());
        }
        let response = send(self.client.get(url), "Cover")?;
        let mut bytes = Vec::new();
        response
            .take(MAX_COVER_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Could not read cover")?;
        if bytes.len() as u64 > MAX_COVER_BYTES {
            return Err("Cover exceeds the download limit".into());
        }
        Ok(bytes)
    }

    /// Download the authenticated server's presigned media without passing
    /// account credentials into the catalog or following arbitrary redirects.
    pub fn download_liner_audio(
        &self, stream: &crate::account::LinerAudioStream, duration_ms: f64, cancelled: &AtomicBool,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.download_liner_audio_with_progress(stream, duration_ms, cancelled, None)
    }

    pub fn download_liner_audio_with_progress(
        &self, stream: &crate::account::LinerAudioStream, duration_ms: f64, cancelled: &AtomicBool,
        progress: Option<&AtomicU8>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.liner_audio(stream, duration_ms, cancelled, progress, AudioLoad::Playback)
    }

    pub fn recover_liner_audio(
        &self, stream: &crate::account::LinerAudioStream, duration_ms: f64, cancelled: &AtomicBool,
        progress: &AtomicU8, recovery: &AudioRecovery,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.liner_audio(stream, duration_ms, cancelled, Some(progress), AudioLoad::Recovery(recovery))
    }

    fn liner_audio(
        &self, stream: &crate::account::LinerAudioStream, duration_ms: f64, cancelled: &AtomicBool,
        progress: Option<&AtomicU8>, mode: AudioLoad<'_>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        use oryva_core::player_state::AudioQuality;
        let url = Url::parse(&stream.url).ok().filter(liner_media_url)
            .ok_or("Oryva server returned an unsupported media URL")?;
        if mode.excludes(&url) { return Err("Oryva server returned the refused audio source".into()); }
        if stream.size == 0 || stream.size > MAX_AUDIO_BYTES {
            return Err("Oryva server returned an unsupported media size".into());
        }
        let suffix = liner_audio_suffix(&stream.mime_type, stream.codec.as_deref())
            .ok_or("Oryva server audio codec is not supported by the native decoder")?;
        report_load_progress(progress, 15);
        let complete = || mode.transfer_audio(self.youtube_direct.get(url.clone()), suffix,
            "Oryva server audio", Duration::from_secs(45), Some(stream.size),
            || cancelled.load(Ordering::Relaxed), progress);
        let file = if mode.recovering() {
            complete()?
        } else {
            match crate::remote_audio::RemoteAudio::probe_youtube(
                self.youtube_direct.clone(), url.clone(), "Oryva/1.8 (native)", Some(stream.size),
                cancelled, MEDIA_IO_TIMEOUT) {
                Ok(remote) => {
                    report_load_progress(progress, 86);
                    AudioFile::streaming(remote, suffix)?
                }
                Err(error) if error == "Remote audio source does not support verified byte ranges" => complete()?,
                Err(error) => return Err(error),
            }
        };
        let size = match &file.1 {
            Some(AudioStream::Ranges(remote, ..)) => remote.len(),
            _ => std::fs::metadata(file.path()).map_err(|_| "Could not inspect Oryva server audio")?.len(),
        };
        if size != stream.size { return Err("Oryva server audio size mismatch".into()); }
        report_load_progress(progress, 89);
        let bitrate = if duration_ms.is_finite() && duration_ms > 0.0 { size as f64 * 8_000.0 / duration_ms } else { 128_000.0 };
        let quality = if suffix == ".flac" || suffix == ".wav" || bitrate >= 192_000.0 { AudioQuality::High }
            else if bitrate <= 80_000.0 { AudioQuality::Low } else { AudioQuality::Standard };
        Ok((file, quality))
    }

    pub fn download_audio(&self, id: &str, cancelled_flag: &AtomicBool) -> Result<AudioFile, String> {
        self.download_audio_with_quality(id, oryva_core::player_state::AudioQuality::Standard, cancelled_flag)
            .map(|(audio, _)| audio)
    }

    /// Keep the requested catalog identity, but try an equivalent recording
    /// on the alternate provider if the ordinary source fails.
    pub fn download_track_audio_with_quality(
        &self, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.retrieve_track_audio(track, quality, cancelled, AudioLoad::Download, None)
    }

    /// Interactive playback may use a validated seekable remote media source;
    /// explicit download callers retain the complete-file contract.
    pub fn playable_track_audio_with_quality(
        &self, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.retrieve_track_audio(track, quality, cancelled, AudioLoad::Playback, None)
    }

    pub fn playable_track_audio_with_progress(
        &self, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: &AtomicU8,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.retrieve_track_audio(track, quality, cancelled, AudioLoad::Playback, Some(progress))
    }

    /// One foreground recovery after a denied range. Retain the recording
    /// metadata for matching, but never reopen a second prefix-only stream.
    pub fn recover_track_audio_with_progress(
        &self, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: &AtomicU8, recovery: &AudioRecovery,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.retrieve_track_audio(track, quality, cancelled, AudioLoad::Recovery(recovery), Some(progress))
    }

    /// Look-ahead is opportunistic: resolve only directly playable ranges.
    /// Full fallback/retry chains belong to foreground selections, never a
    /// pending queue entry that can make Next wait for an unrelated timeout.
    pub fn prefetch_track_audio_with_quality(
        &self, track: &Track, quality: oryva_core::player_state::AudioQuality, cancelled: &AtomicBool,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.retrieve_audio(&track.id, quality, cancelled, AudioLoad::Prefetch, None, None)
    }

    pub fn prefetch_track_audio_with_progress(
        &self, track: &Track, quality: oryva_core::player_state::AudioQuality, cancelled: &AtomicBool,
        progress: &AtomicU8,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.retrieve_audio(&track.id, quality, cancelled, AudioLoad::Prefetch, None, Some(progress))
    }

    pub fn reset_playback_search(&mut self) {
        self.alternatives.clear();
        self.alternatives = Default::default();
        self.searches = Default::default();
        self.server.reset();
        if let Ok(mut next) = self.next_search.lock() { next.take(); }
        self.next_search = Default::default();
        self.account_reload = Default::default();
        self.playback_backoff = Default::default();
    }

    pub fn with_audio_sources(&self, prefs: &oryva_core::player_state::Preferences) -> Self {
        let mut catalog = self.clone();
        catalog.allow_alternatives = prefs.audio_alternatives;
        catalog.allow_audius = prefs.audio_audius;
        catalog.allow_soundcloud = prefs.audio_soundcloud;
        catalog
    }

    pub fn clear_alternatives(&self) {
        self.searches.clear();
        self.alternatives.clear();
        if let Ok(mut next) = self.next_search.lock() { next.take(); }
    }

    pub fn source_name(id: &str) -> &'static str {
        if id.starts_with("subsonic:") { return "OpenSubsonic"; }
        if id.starts_with("local:") { return "On this device"; }
        match audio_source_id(id) {
            Some(AudioSourceId::Element(_)) => "Element",
            Some(AudioSourceId::Audius(_)) => "Audius",
            Some(AudioSourceId::SoundCloud(_)) => "SoundCloud",
            Some(AudioSourceId::YouTube(_)) => "YouTube",
            _ => "Oryva",
        }
    }

    fn adaptive_playback(&self, track: &Track) -> bool {
        self.allow_alternatives && self.oryva.as_str().trim_end_matches('/') == ORYVA_API
            && youtube_video_id(&track.id).is_some()
            && !track.title.trim().is_empty() && !track.artists.trim().is_empty()
            && track.duration_ms.is_finite() && track.duration_ms > 0.
    }

    pub fn prefetch_playback_search(&self, track: Option<&Track>) {
        let Ok(mut next) = self.next_search.try_lock() else { return };
        let Some(track) = track else { next.take(); return };
        if next.as_ref().is_some_and(|job| job.id == track.id) { return; }
        next.take();
        if self.adaptive_playback(track)
            && self.playback_backoff.try_lock().is_ok_and(|state| state.playback_limit(&track.id, Instant::now()).is_some()) {
            *next = self.start_playback_search(track);
        }
    }

    fn start_playback_search(&self, track: &Track) -> Option<PlaybackSearch> {
        if !self.allow_alternatives || !self.allow_soundcloud { return None; }
        // Cancelled HTTP requests can still be draining during rapid skips.
        use std::sync::atomic::AtomicUsize;
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        struct Permit;
        impl Drop for Permit {
            fn drop(&mut self) { ACTIVE.fetch_sub(1, Ordering::Relaxed); }
        }
        let previous = ACTIVE.fetch_add(1, Ordering::Relaxed);
        let permit = Permit;
        if previous >= 2 { return None; }
        let (send, rows) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let query = chart_match::playback_search_query(track);
        let key = query.clone();
        let client = self.soundcloud.clone();
        std::thread::Builder::new().name("oryva-match".into()).spawn(move || {
            let _permit = permit;
            let end = Instant::now() + Duration::from_secs(6);
            let _ = send.send(client.search_until(&key, &flag, Some(end)));
        }).ok()?;
        Some(PlaybackSearch { id: track.id.clone(), query, stop, rows })
    }

    fn retrieve_track_audio(
        &self, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, mode: AudioLoad<'_>, progress: Option<&AtomicU8>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        playback_debug(format_args!("stage=resolve track={:?} quality={quality:?}", track.id));
        // The UI stops a stalled recovery after 12 s. Reserve time to find an
        // independent recording if the original media host never answers.
        // These are selection deadlines; an active transfer can finish later.
        let now = Instant::now();
        let recovery_deadline = mode.recovering().then_some(now + Duration::from_secs(11));
        let adaptive = matches!(mode, AudioLoad::Playback) && self.adaptive_playback(track);
        let budget = if adaptive {
            self.playback_backoff.lock().ok().and_then(|state| state.playback_limit(&track.id, now))
        } else { None };
        let shortened = budget.is_some_and(|limit| limit <= Duration::from_secs(3));
        let search = if self.allow_alternatives && self.allow_soundcloud && adaptive && !cancelled.load(Ordering::Relaxed) {
            let queued = self.next_search.lock().ok().and_then(|mut slot| slot.take())
                .filter(|job| job.id == track.id && job.query == chart_match::playback_search_query(track));
            if queued.is_some() {
                playback_debug(format_args!("stage=alternate_search_prefetched track={:?}", track.id));
            }
            queued.or_else(|| budget.and_then(|_| self.start_playback_search(track)))
        } else { None };
        if let Some(limit) = budget {
            let stage = if shortened { "primary_backoff" } else { "primary_limit" };
            playback_debug(format_args!("stage={stage} track={:?} budget_ms={}", track.id, limit.as_millis()));
        }
        let primary_limit = budget.map(|limit| now + limit)
            .or_else(|| mode.recovering().then_some(now + Duration::from_secs(5)));
        let direct = self.retrieve_audio(&track.id, quality, cancelled, mode, primary_limit, progress);
        if adaptive && !cancelled.load(Ordering::Relaxed)
            && let Ok(mut state) = self.playback_backoff.lock() {
            state.observe_track(&track.id, Instant::now(), direct.as_ref().err().map(String::as_str));
        }
        if track.id.starts_with("el:") {return direct}
        let Err(primary_error) = direct else { return direct; };
        playback_debug(format_args!("stage=primary_failed track={:?} error={primary_error}", track.id));
        if cancelled.load(Ordering::Relaxed) || audio_sources::stop(&primary_error) {
            return Err(primary_error);
        }
        // A generic app-client miss isn't a verdict on the Music catalog.
        // Try the selected ID once, never recursively for a search candidate.
        let generic_miss = adaptive && primary_error == GENERIC_VIDEO_MISS;
        let search = if generic_miss { search.or_else(|| self.start_playback_search(track)) } else { search };
        let primary_error = if mode.interactive() && primary_error == GENERIC_VIDEO_MISS
            && let Some(id) = youtube_video_id(&track.id) {
            let deadline = recovery_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(6));
            match self.original_music_audio(id, quality, cancelled, mode, deadline, progress) {
                Ok(audio) => return Ok(audio),
                Err(error) if cancelled.load(Ordering::Relaxed) || is_rate_limited(&error)
                    || playback_restricted(&error) => return Err(error),
                Err(error) => {
                    playback_debug(format_args!("stage=original_failed track={id} error={error}"));
                    format!("{primary_error}; {error}")
                }
            }
        } else { primary_error };
        let fallback = |replacement: Option<&str>| {
            // Do not retry explicit YouTube restrictions.
            if mode.interactive() && !youtube_unavailable(&primary_error)
                && let Some(AudioSourceId::YouTube(id)) = audio_source_id(&track.id)
                && !cancelled.load(Ordering::Relaxed) {
                let id = replacement.unwrap_or(id);
                playback_debug(format_args!("stage=provider track={id} source=Invidious"));
                let timeout = Duration::from_secs(6);
                let timeout = recovery_deadline.map_or(timeout, |end| timeout.min(end.saturating_duration_since(Instant::now())));
                if timeout.is_zero() { return Err(primary_error.clone()); }
                return mode.video_relay(id, timeout, cancelled, progress)
                    .map(|audio| if replacement.is_some() { audio.alternate(id) } else { audio })
                    .map(|audio| (audio, oryva_core::player_state::AudioQuality::Standard))
                    .map_err(|error| format!("{primary_error}; {error}"));
            }
            Err(primary_error.clone())
        };
        if matches!(mode, AudioLoad::Playback) { report_load_progress(progress, 22); }
        if !self.allow_alternatives { return fallback(None); }
        if matches!(mode, AudioLoad::Playback) && !(self.prefer_server && self.server.connected())
            && let Some(previous) = self.alternatives.get(track)
            && (self.allow_soundcloud || !matches!(audio_source_id(&previous.id), Some(AudioSourceId::SoundCloud(_))))
            && (self.allow_audius || !previous.id.starts_with("au:")) {
            match self.retrieve_audio(&previous.id, quality, cancelled, mode, Some(Instant::now() + Duration::from_secs(3)), progress) {
                Ok((audio, q)) => return Ok((audio.alternate(&previous.id), q)),
                Err(error) if audio_sources::stop(&error) => return Err(error),
                Err(_) => self.alternatives.forget(&track.id),
            }
        }
        let query = chart_match::playback_search_query(track);
        let mut timed;
        let track = if mode.interactive()
            && self.oryva.as_str().trim_end_matches('/') == ORYVA_API
            && youtube_video_id(&track.id).is_some() && !track.title.trim().is_empty()
            && !track.artists.trim().is_empty() && (!track.duration_ms.is_finite() || track.duration_ms <= 0.)
        {
            let rows = match self.public_videos_with_timeout(&query, Duration::from_secs(3)) {
                Ok(rows) => rows,
                Err(error) if is_rate_limited(&error) => return Err(error),
                Err(_) => Vec::new(),
            };
            if cancelled.load(Ordering::Relaxed) { return Err(primary_error); }
            timed = track.clone();
            if let Some(duration) = original_video_duration(&track.id, &rows) { timed.duration_ms = duration; }
            &timed
        } else { track };
        if track.title.trim().is_empty() || track.artists.trim().is_empty()
            || ((!track.duration_ms.is_finite() || track.duration_ms <= 0.)
                && (mode.recovering() || track.album.is_none() || track.release_date.is_none())) {
            if mode.interactive() && youtube_unplayable(&primary_error) {
                eprintln!("Playback match skipped: title_present={} artist_present={} duration_known={}",
                    !track.title.trim().is_empty(), !track.artists.trim().is_empty(),
                    track.duration_ms.is_finite() && track.duration_ms > 0.);
            }
            return fallback(None);
        }
        // Keep a final relay window even if discovery stalls. The relay is
        // only eligible for unrestricted YouTube sources.
        let reserve_relay = youtube_video_id(&track.id).is_some() && !youtube_unavailable(&primary_error);
        let alternate_deadline = recovery_deadline.map(|end| {
            if reserve_relay { end - Duration::from_secs(2) } else { end }
        }).or_else(|| mode.interactive().then(|| Instant::now() + Duration::from_secs(12)));
        if self.prefer_server && mode.interactive() && !mode.recovering()
            && let Some(end) = alternate_deadline
            && let Some(audio) = self.server.matching_audio(track, cancelled, end)? {
            return Ok((audio, quality));
        }
        let prefer_catalog = shortened || mode.recovering() || primary_error.contains("HTTP 403")
            || primary_error.contains("HTTP 502");
        // A SoundCloud lookup already warmed discovery. Check another clear
        // upload first and give the unused time to the matched video relay.
        let source = audio_source_id(&track.id);
        let soundcloud_first = matches!(mode, AudioLoad::Playback)
            && matches!(source, Some(AudioSourceId::SoundCloud(_)));
        let find_release = soundcloud_first || (mode.interactive() && matches!(source, Some(AudioSourceId::Audius(_)))) || (mode.interactive()
            && matches!(source, Some(AudioSourceId::YouTube(_)))
            && (youtube_unplayable(&primary_error) || (reserve_relay && prefer_catalog)));
        let split_deadline = if find_release {
            let now = Instant::now();
            let divisor = if soundcloud_first { 4 } else { 2 };
            alternate_deadline.map(|end| now + end.saturating_duration_since(now) / divisor)
        } else { alternate_deadline };
        // A refusal across media profiles commonly affects other videos on
        // the same host. Try the independent index and relay first.
        let independent_first = reserve_relay && matches!(mode, AudioLoad::Playback)
            && (shortened || primary_error.contains("HTTP 403")) && self.oryva.as_str().trim_end_matches('/') == ORYVA_API;
        let release_first = find_release && prefer_catalog && !independent_first && !soundcloud_first && !generic_miss;
        if release_first && let Some(deadline) = split_deadline
            && let Some(audio) = self.matching_youtube_audio(track, &query, quality, cancelled, mode, deadline, progress, None)? {
            return Ok(audio);
        }
        let first_deadline = if release_first { alternate_deadline } else { split_deadline };
        let search_soundcloud = soundcloud_first || matches!(source, Some(AudioSourceId::YouTube(_) | AudioSourceId::Audius(_)));
        let candidates = match source {
            _ if search_soundcloud && !self.allow_soundcloud => Vec::new(),
            _ if search_soundcloud =>
                match search.map_or_else(|| self.soundcloud.search_until(&query, cancelled, first_deadline),
                    |job| job.finish(cancelled, first_deadline)) {
                Ok(tracks) => tracks,
                Err(error) if is_rate_limited(&error) || cancelled.load(Ordering::Relaxed) => return Err(error),
                Err(error) => {
                    playback_debug(format_args!("stage=alternate_search_failed track={:?} error={error}", track.id));
                    Vec::new()
                },
            }.into_iter().filter(|t| matches!(audio_source_id(&t.id), Some(AudioSourceId::SoundCloud(_)))).collect(),
            Some(AudioSourceId::SoundCloud(_)) if mode.interactive() => {
                // Use Music search for failed SoundCloud originals too. Leave
                // time for a separate SoundCloud upload below.
                if let Some(end) = alternate_deadline {
                    let now = Instant::now();
                    let until = now + end.saturating_duration_since(now) / 2;
                    if let Some(audio) = self.matching_youtube_audio(track, &query, quality, cancelled, mode, until, progress, None)? {
                        return Ok(audio);
                    }
                }
                Vec::new()
            }
            Some(AudioSourceId::SoundCloud(_)) => {
                let timeout = alternate_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(3)));
                let mut tracks = match self.search_oryva_with_timeout(&query, "track", timeout) {
                    Ok(items) => items.into_iter().filter_map(|item| match item {
                        catalog::SearchResult::Track { track, .. } if matches!(audio_source_id(&track.id), Some(AudioSourceId::YouTube(_))) => Some(self.oryva_track(track)),
                        _ => None,
                    }).collect::<Vec<_>>(),
                    Err(error) if is_rate_limited(&error) => return Err(error),
                    Err(error) => {
                        playback_debug(format_args!("stage=alternate_search_failed track={:?} provider=Oryva error={error}", track.id));
                        Vec::new()
                    }
                };
                if chart_match::playback_candidates(track, tracks.iter().cloned()).is_empty() && !cancelled.load(Ordering::Relaxed) {
                    let timeout = alternate_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(3)));
                    match self.youtube_videos_with_timeout(&query, timeout) {
                        Ok(videos) => tracks.extend(videos),
                        Err(error) if is_rate_limited(&error) => return Err(error),
                        Err(error) => playback_debug(format_args!("stage=alternate_search_failed track={:?} provider=YouTube error={error}", track.id)),
                    }
                }
                tracks
            },
            _ => return fallback(None),
        };
        let matches = chart_match::playback_candidates(track, candidates);
        if mode.interactive() && youtube_unplayable(&primary_error) {
            eprintln!("Playback match: source=SoundCloud candidates={} elapsed_ms={}", matches.len(), now.elapsed().as_millis());
        }
        playback_debug(format_args!("stage=alternate_matches track={:?} count={}", track.id, matches.len()));
        let count = matches.len();
        for (index, candidate) in matches.into_iter().enumerate() {
            if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
            let now = Instant::now();
            if first_deadline.is_some_and(|deadline| now >= deadline) { break; }
            let until = first_deadline.map(|end| now + (end - now) / (count - index) as u32);
            playback_debug(format_args!("stage=alternate_track original={:?} candidate={:?}", track.id, candidate.id));
            if matches!(mode, AudioLoad::Playback) { report_load_progress(progress, 30); }
            match self.retrieve_audio(&candidate.id, quality, cancelled, mode, until, progress) {
                Ok((audio, q)) => {
                    if mode.interactive() { self.alternatives.remember(track, &candidate); }
                    return Ok((audio.alternate(&candidate.id), q));
                }
                Err(error) if audio_sources::stop(&error) => return Err(error),
                Err(error) => playback_debug(format_args!("stage=alternate_failed original={:?} candidate={:?} error={error}", track.id, candidate.id)),
            }
        }
        let relay_failure = if independent_first {
            match fallback(None) {
                Ok(audio) => return Ok(audio),
                Err(error) if is_rate_limited(&error) || cancelled.load(Ordering::Relaxed) => return Err(error),
                Err(error) => Some(error),
            }
        } else { None };
        let mut retry_id = None;
        let retry_target = relay_failure.as_deref().filter(|error| retry_public_relay(error))
            .map(|_| &mut retry_id);
        let release_deadline = alternate_deadline.map(|end| {
            if shortened && retry_target.is_some() {
                end.min(Instant::now() + Duration::from_secs(4))
            } else { end }
        });
        if find_release && !release_first && let Some(deadline) = release_deadline
            && let Some(audio) = self.matching_youtube_audio(track, &query, quality, cancelled, mode, deadline, progress, retry_target)? {
            return Ok(audio);
        }
        // SoundCloud may contain an independently available upload of the
        // exact same recording even when its original candidate is unusable.
        // Match identity and duration; never substitute a preview or remix.
        if self.allow_soundcloud && !soundcloud_first && matches!(audio_source_id(&track.id), Some(AudioSourceId::SoundCloud(_)))
            && !cancelled.load(Ordering::Relaxed)
            && alternate_deadline.is_none_or(|deadline| Instant::now() < deadline) {
            match self.soundcloud.search_until(&query, cancelled, alternate_deadline) {
                Ok(tracks) => {
                    let matches = chart_match::playback_candidates(track, tracks);
                    playback_debug(format_args!("stage=alternate_matches track={:?} provider=SoundCloud count={}", track.id, matches.len()));
                    for candidate in matches {
                        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
                        if alternate_deadline.is_some_and(|deadline| Instant::now() >= deadline) { break; }
                        playback_debug(format_args!("stage=alternate_track original={:?} candidate={:?}", track.id, candidate.id));
                        match self.retrieve_audio(&candidate.id, quality, cancelled, mode, alternate_deadline, progress) {
                            Ok((audio, q)) => {
                                if mode.interactive() { self.alternatives.remember(track, &candidate); }
                                return Ok((audio.alternate(&candidate.id), q));
                            }
                            Err(error) if audio_sources::stop(&error) => return Err(error),
                            Err(error) => playback_debug(format_args!("stage=alternate_failed original={:?} candidate={:?} error={error}", track.id, candidate.id)),
                        }
                    }
                }
                Err(error) if is_rate_limited(&error) => return Err(error),
                Err(error) => playback_debug(format_args!("stage=alternate_search_failed track={:?} provider=SoundCloud error={error}", track.id)),
            }
        }
        if mode.interactive() && !cancelled.load(Ordering::Relaxed)
            && let Some(end) = alternate_deadline && Instant::now() < end {
            if !self.prefer_server && !mode.recovering()
                && let Some(audio) = self.server.matching_audio(track, cancelled, end)? {
                return Ok((audio, quality));
            }
            let left = end.saturating_duration_since(Instant::now());
            if self.allow_audius && self.oryva.as_str().trim_end_matches('/') == ORYVA_API
                && !matches!(source, Some(AudioSourceId::Audius(_))) && left > Duration::from_millis(900) {
                let rows = match self.audius_tracks_until("search", &[("query",&query),("limit","15")], 15,
                    Some((left / 2).min(Duration::from_secs(2)))) {
                    Ok(rows) => rows,
                    Err(error) if audio_sources::stop(&error) => return Err(error),
                    Err(_) => Vec::new(),
                };
                for candidate in chart_match::playback_candidates(track, rows).into_iter().take(2) {
                    if Instant::now() >= end || cancelled.load(Ordering::Relaxed) { break; }
                    match self.retrieve_audio(&candidate.id, quality, cancelled, mode, Some(end), progress) {
                        Ok((audio,q)) => {
                            self.alternatives.remember(track, &candidate);
                            return Ok((audio.alternate(&candidate.id),q));
                        }
                        Err(error) if audio_sources::stop(&error) => return Err(error),
                        Err(_) => (),
                    }
                }
            }
        }
        // The independent relay failed before discovery. Only retry a
        // transient header failure once, after checking matching releases.
        if let Some(error) = relay_failure {
            if !retry_public_relay(&error) || cancelled.load(Ordering::Relaxed) {
                return Err(error);
            }
            playback_debug(format_args!("stage=relay_retry source=Invidious alternate={}", retry_id.is_some()));
        }
        fallback(retry_id.as_deref())
    }

    // A different release may still be playable. Never retry the rejected
    // video under a different ID prefix, or substitute a title-only match.
    fn matching_youtube_audio(
        &self, track: &Track, query: &str, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, mode: AudioLoad<'_>, deadline: Instant, progress: Option<&AtomicU8>,
        mut retry_target: Option<&mut Option<String>>,
    ) -> Result<Option<(AudioFile, oryva_core::player_state::AudioQuality)>, String> {
        let mut tried = HashSet::new();
        // Use the same music index as the main search. Custom catalog origins
        // only implement /v1/search and must not receive Music requests.
        let queries = audio_sources::queries(track);
        for index in ["public_music", "public_video", "catalog", "music", "video", "reversed", "credits", "album"] {
            let variation = match index { "reversed" => 1, "credits" => 2, "album" => 3, _ => 0 };
            if variation > 0 && (self.oryva.as_str().trim_end_matches('/') != ORYVA_API || variation >= queries.len()) { continue; }
            let query = if variation > 0 { queries[variation].as_str() } else { query };
            if matches!(index, "music" | "public_music" | "public_video") && self.oryva.as_str().trim_end_matches('/') != ORYVA_API { continue; }
            if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
            let now = Instant::now();
            let timeout = (deadline.saturating_duration_since(now) / 2).min(Duration::from_secs(3));
            if timeout.is_zero() || tried.len() >= audio_sources::MAX_CANDIDATES { break; }
            let results = self.searches.lookup(index, query, now + timeout, cancelled, |timeout| if index == "public_video" {
                self.public_videos_with_timeout(query, timeout)
            } else if index == "video" {
                self.youtube_videos_with_timeout(query, Some(timeout))
            } else {
                let items = if index == "music" {
                    music_search::search_until(&self.client, &self.oryva, query, "track", Instant::now() + timeout)
                } else if variation > 0 {
                    self.public_music_search_with_timeout(query, "track", timeout)
                } else if index == "public_music" {
                    self.public_music_search_with_timeout(query, "track", timeout)
                } else {
                    self.search_oryva_with_timeout(query, "track", Some(timeout))
                };
                items.map(|items| {
                    items.into_iter().filter_map(|item| match item {
                        catalog::SearchResult::Track { track, .. } => Some(self.oryva_track(track)),
                        _ => None,
                    }).collect()
                })
            });
            let tracks = match results {
                Ok(tracks) => tracks,
                Err(error) if audio_sources::stop(&error) => return Err(error),
                Err(error) => {
                    playback_debug(format_args!("stage=alternate_search_failed provider={index} error={error}"));
                    continue;
                }
            };
            let releases = youtube_releases(track, tracks, &tried);
            if matches!(mode, AudioLoad::Playback) { report_load_progress(progress, 26); }
            if youtube_video_id(&track.id).is_some() && mode.interactive() {
                eprintln!("Playback match: source={index} candidates={} remaining_ms={}",
                    releases.len(), deadline.saturating_duration_since(Instant::now()).as_millis());
            }
            playback_debug(format_args!("stage=alternate_matches provider={index} count={}", releases.len()));
            let count = releases.len().min(audio_sources::attempt_budget(deadline.saturating_duration_since(Instant::now()), tried.len()));
            for (position, other) in releases.into_iter().take(count).enumerate() {
                if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
                let now = Instant::now();
                if now >= deadline { break; }
                let try_relay = tried.is_empty() && soundcloud_track_id(&track.id).is_some()
                    && self.oryva.as_str().trim_end_matches('/') == ORYVA_API;
                let until = video_attempt_deadline(now, deadline, count - position, try_relay);
                tried.insert(other.id.clone());
                if matches!(mode, AudioLoad::Playback) { report_load_progress(progress, 30); }
                match self.retrieve_audio(&other.id, quality, cancelled, mode, Some(until), progress) {
                    Ok((audio, q)) => {
                        self.alternatives.remember(track, &other);
                        return Ok(Some((audio.alternate(&other.id), q)));
                    }
                    Err(error) if audio_sources::stop(&error) || cancelled.load(Ordering::Relaxed) => return Err(error),
                    Err(error) => {
                        playback_debug(format_args!("stage=alternate_failed provider={index} error={error}"));
                        // Spend the existing retry on the highest-ranked
                        // eligible recording, without adding another request.
                        if let Some(target) = retry_target.as_deref_mut()
                            && target.is_none() && !youtube_unavailable(&error)
                            && let Some(id) = youtube_video_id(&other.id) {
                            *target = Some(id.to_owned());
                        }
                        // A SoundCloud original has no video relay of its own.
                        // Only the first verified match gets a relay attempt.
                        if try_relay
                            && !youtube_unavailable(&error) && let Some(id) = youtube_video_id(&other.id) {
                            let timeout = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(6));
                            if !timeout.is_zero() {
                                match mode.video_relay(id, timeout, cancelled, progress) {
                                    Ok(file) => return Ok(Some((file.alternate(&other.id), oryva_core::player_state::AudioQuality::Standard))),
                                    Err(error) if is_rate_limited(&error) || cancelled.load(Ordering::Relaxed) => return Err(error),
                                    Err(error) => playback_debug(format_args!("stage=alternate_failed provider=Invidious error={error}")),
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// Acquire the same genuine anonymous visitor context as the desktop
    /// client. Keep it in memory only, never an account token or signed URL.
    fn youtube_visitor(&self, cancelled: &AtomicBool, deadline: Instant) -> Result<Option<String>, String> {
        // A cancelled prefetch may still be waiting for HTTP headers. Do not
        // spend the foreground recovery budget waiting on its optional context.
        let Ok(mut session) = self.youtube_visitor.try_lock() else { return Ok(None); };
        let now = Instant::now();
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        if session.expires.is_some_and(|until| now < until) {
            return Ok(session.id.clone());
        }
        let started = Instant::now();
        let timeout = deadline.saturating_duration_since(started).min(Duration::from_secs(6));
        if timeout.is_zero() { return Ok(None); }
        let request = self.youtube_direct.get("https://www.youtube.com/sw.js_data")
            .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
            .timeout(timeout);
        let response = match send(request, "YouTube visitor session") {
            Ok(response) => Some(response),
            Err(error) if is_rate_limited(&error) => return Err(error),
            Err(_) => None,
        };
        let result = response.and_then(|response| {
            let mut raw = String::new();
            response.take(2 * 1024 * 1024).read_to_string(&mut raw).ok()?;
            parse_youtube_visitor(&raw)
        });
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        playback_debug(format_args!("stage=visitor_context available={} elapsed_ms={}", result.is_some(), started.elapsed().as_millis()));
        if let Some(id) = result {
            session.id = Some(id);
            session.expires = Some(Instant::now() + Duration::from_secs(19800));
        } else {
            // Avoid repeatedly requesting a broken session endpoint.
            session.expires = Some(Instant::now() + Duration::from_secs(15));
        }
        Ok(session.id.clone())
    }

    /// Desktop parity: use the existing Oryva client's anonymous direct player
    /// profiles. Only already-available direct audio URLs are accepted; no
    /// signature deciphering, access-gate overrides or token minting.
    pub fn linked_youtube_audio(
        &self, access: &crate::integrations::Access, id: &str, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool,
    ) -> Option<(AudioFile, oryva_core::player_state::AudioQuality)> {
        self.linked_youtube_audio_with_progress(access, id, quality, cancelled, None)
    }

    pub fn linked_youtube_audio_with_progress(
        &self, access: &crate::integrations::Access, id: &str, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: Option<&AtomicU8>,
    ) -> Option<(AudioFile, oryva_core::player_state::AudioQuality)> {
        self.try_linked_youtube_audio(access, id, quality, cancelled, progress).ok()
    }

    pub fn try_linked_youtube_audio(
        &self, access: &crate::integrations::Access, id: &str, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: Option<&AtomicU8>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.linked_youtube_playback(access, id, quality, cancelled, progress, None)
    }

    pub fn linked_youtube_playback(
        &self, access: &crate::integrations::Access, id: &str, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: Option<&AtomicU8>, previous: Option<&AudioRecovery>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        let video = youtube_video_id(id).ok_or("Not a YouTube track")?;
        report_load_progress(progress, 18);
        let data = access.youtube("player", serde_json::json!({"videoId":video}))?;
        report_load_progress(progress, 40);
        self.probe_account_audio(&data, video, "Oryva", "linked", quality, cancelled, progress, previous)
    }

    fn probe_account_audio(
        &self, data: &serde_json::Value, id: &str, agent: &'static str, profile: &str, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: Option<&AtomicU8>, previous: Option<&AudioRecovery>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        let summary = youtube_player_summary(data);
        summary.check_video(data, id, profile)?;
        let mut choices: Vec<_> = direct_audio_formats(data, quality)
            .filter(|choice| previous.is_none_or(|old| !AudioLoad::Recovery(old).excludes(&choice.url))).collect();
        for choice in &mut choices { choice.agent = agent; }
        if choices.is_empty() {
            let source = if profile == "WEB_REMIX" { "YouTube Music" } else { "YouTube account" };
            return Err(format!("{source} player: {} (no supported audio; reason={}; formats={}, aac={}, opus={})",
                summary.status, summary.reason, summary.audio_count, summary.aac_direct, summary.opus_direct));
        }
        report_load_progress(progress, 55);
        let probe = |selected: &DirectAudio| crate::remote_audio::RemoteAudio::probe_youtube(
            self.youtube_direct.clone(), selected.url.clone(), agent, selected.length, cancelled, MEDIA_IO_TIMEOUT,
        );
        let remote = probe_compatible(&mut choices, cancelled, probe)?;
        let selected = &choices[0];
        let quality = selected.quality;
        report_load_progress(progress, 86);
        let audio = AudioFile::streaming(remote, selected.suffix)?;
        report_load_progress(progress, 89);
        Ok((audio.with_choices(choices), quality))
    }

    pub fn switch_stream(&self, file: &AudioFile, index: usize, cancel: &AtomicBool) -> Result<AudioFile, String> {
        if cancel.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        if let Some(AudioStream::Cached { cache, id, choices, .. }) = &file.1 {
            let (quality, _) = choices.get(index).ok_or("Unknown cached variant")?;
            return cache.get_playable(id, *quality).ok_or_else(|| "Cached audio unavailable".into());
        }
        let Some(AudioStream::Ranges(_, choices)) = &file.1 else { return Err("No stream variants".into()) };
        let index = index.checked_add(1).ok_or("Unknown stream variant")?;
        let selected = choices.get(index).ok_or("Unknown stream variant")?;
        let open = |choice: &DirectAudio| {
            let remote = crate::remote_audio::RemoteAudio::probe_youtube(
                self.youtube_direct.clone(), choice.url.clone(), choice.agent, choice.length, cancel, MEDIA_IO_TIMEOUT,
            )?;
            let mut audio = AudioFile::streaming(remote, choice.suffix)?;
            audio.2 = file.2.clone();
            Ok::<_, String>(audio)
        };
        let mut next = choices.clone();
        match open(selected) {
            Ok(audio) => {
                next.swap(0, index);
                Ok(audio.with_choices(next))
            }
            Err(error) => {
                if cancel.load(Ordering::Relaxed) || is_rate_limited(&error)
                    || error.contains("HTTP 401") || error.contains("HTTP 403") { return Err(error); }
                next.remove(index);
                let Some(best) = next.iter().enumerate().max_by_key(|(_, c)| c.info.rank()).map(|(i, _)| i)
                    else { return Err(error) };
                if best == 0 || next[best].info.rank() <= next[0].info.rank() { return Err(error); }
                next.swap(0, best);
                Ok(open(&next[0])?.with_choices(next))
            }
        }
    }

    /// Only the foreground account profile receives authorization. Never pass
    /// its headers to media probes, downloads, relays or guest profiles.
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    pub fn youtube_account_stream(
        &self, owner: &str, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool,
    ) -> Option<AudioFile> {
        self.youtube_account_stream_with_progress(owner, track, quality, cancelled, None)
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    pub fn youtube_account_stream_with_progress(
        &self, owner: &str, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: Option<&AtomicU8>,
    ) -> Option<AudioFile> {
        self.try_youtube_account_stream(owner, track, quality, cancelled, progress).ok()
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    pub fn try_youtube_account_stream(
        &self, owner: &str, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: Option<&AtomicU8>,
    ) -> Result<AudioFile, String> {
        self.youtube_account_playback(owner, track, quality, cancelled, progress, None)
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    pub fn youtube_account_playback(
        &self, owner: &str, track: &Track, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, progress: Option<&AtomicU8>, previous: Option<&AudioRecovery>,
    ) -> Result<AudioFile, String> {
        use crate::provider_auth::{Attempt, youtube::{TV_AGENT, TV_VERSION}};
        report_load_progress(progress, 18);
        let id = youtube_video_id(&track.id).ok_or("Not a YouTube track")?;
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        if !matches!(self.oryva.as_str().trim_end_matches('/'), ORYVA_API | "https://lane-app.site") {
            return Err("Account playback unavailable for this catalog".into());
        }
        let access = Attempt::youtube_access(owner).map_err(|error| match error {
            crate::provider_auth::Error::RateLimited => "YouTube authorization: rate limited".to_owned(),
            _ => format!("YouTube authorization: {error:?}"),
        })?.ok_or("YouTube account disconnected")?;
        // The anonymous web bootstrap belongs to direct playback, not this TV session.
        let mut context = serde_json::json!({"client":{
            "clientName":"TVHTML5", "clientVersion":TV_VERSION, "userAgent":TV_AGENT,
            "hl":"ru", "gl":"US"
        }});
        context["user"] = access.youtube_user();
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        let request = self.youtube_direct.post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
            .header("User-Agent", TV_AGENT)
            .header("X-YouTube-Client-Name", "7")
            .header("X-YouTube-Client-Version", TV_VERSION)
            .header("Origin", "https://www.youtube.com")
            .header("X-Origin", "https://www.youtube.com")
            .header("Authorization", access.youtube_authorization()?)
            .header("Accept", "application/json");
        let reload = request.try_clone();
        let mut prepare = |mut request: RequestBuilder, visitor: Option<&str>| {
            if let Some(visitor) = visitor {
                context["client"]["visitorData"] = serde_json::json!(visitor);
                request = request.header("X-Goog-Visitor-Id", visitor);
            }
            request.json(&serde_json::json!({"videoId":id, "context":context}))
        };
        let request = prepare(request, None);
        let started = Instant::now();
        let retry = request.try_clone();
        let response = account_player_request(cancelled,
            || send(request.timeout(Duration::from_secs(8)), "YouTube account player"),
            retry.map(|request| move || send(request.timeout(Duration::from_secs(4)), "YouTube account player")))?;
        playback_debug(format_args!("stage=account_response track={id} profile=TVHTML5 token_state=available http_status={} elapsed_ms={} cancelled={}",
            response.status().as_u16(), started.elapsed().as_millis(), cancelled.load(Ordering::Relaxed)));
        let mut body = read_json(response).map_err(|_| "YouTube account player: invalid catalog response")?;
        // Keep account visitor data local to this request, outside the guest cache.
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        if let Some(request) = reload && player_reason(&body) == "reload" {
            match account_reload_visitor(&body, id, &self.account_reload) {
                Ok(fresh) => {
                    playback_debug(format_args!("stage=account_reload track={id} profile=TVHTML5"));
                    let response = send(prepare(request, Some(fresh)).timeout(Duration::from_secs(4)), "YouTube account player")?;
                    body = read_json(response).map_err(|_| "YouTube account player: invalid catalog response")?;
                }
                Err(reason) => playback_debug(format_args!("stage=account_reload_skipped track={id} reason={reason}")),
            }
        }
        self.probe_account_audio(&body, id, TV_AGENT, "TVHTML5", quality, cancelled, progress, previous).map(|(audio, _)| audio)
    }

    fn original_music_audio(&self, id: &str, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, mode: AudioLoad<'_>, deadline: Instant, progress: Option<&AtomicU8>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        let stopped = || cancelled.load(Ordering::Relaxed);
        if stopped() { return Err("Audio load cancelled".into()); }
        let remaining = || deadline.saturating_duration_since(Instant::now());
        if remaining().is_zero() { return Err("YouTube Music: request timed out".into()); }
        let visitor = self.youtube_visitor.try_lock().ok()
            .and_then(|v| v.expires.filter(|at| *at > Instant::now()).and(v.id.clone()));
        let mut context = music_search::music_context();
        let mut request = self.player_request("https://music.youtube.com")
            .header("Origin", "https://music.youtube.com")
            .header("X-Origin", "https://music.youtube.com")
            .header("X-YouTube-Client-Name", "67")
            .header("X-YouTube-Client-Version", music_search::WEB_REMIX_VERSION)
            .header("User-Agent", "Oryva/1.8 (native)")
            .timeout(remaining().min(Duration::from_secs(3)));
        if let Some(visitor) = visitor {
            context["client"]["visitorData"] = serde_json::json!(visitor);
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        let request = request.json(&serde_json::json!({"videoId":id, "context":context}));
        let response = send(request, "YouTube Music player")?;
        let body: serde_json::Value = read_json(response).map_err(|_| "YouTube Music player: invalid response")?;
        if stopped() { return Err("Audio load cancelled".into()); }
        let previous = match mode { AudioLoad::Recovery(old) => Some(old), _ => None };
        if body.pointer("/playabilityStatus/status").and_then(|v| v.as_str()) == Some("OK") {
            let audio = self.probe_account_audio(&body, id, "Oryva/1.8 (native)", "WEB_REMIX", quality, cancelled, progress, previous)?;
            playback_debug(format_args!("stage=original_ready track={id} source=WEB_REMIX"));
            return Ok(audio);
        }
        let summary = youtube_player_summary(&body);
        summary.check_video(&body, id, "WEB_REMIX")?;
        if summary.status == "LOGIN_REQUIRED" {
            return Err("YouTube playback restricted: LOGIN_REQUIRED".into());
        }
        if summary.status != "UNPLAYABLE" || !matches!(summary.reason, "unavailable" | "reload") {
            return Err(format!("YouTube Music player: {} reason={}", summary.status, summary.reason));
        }
        mode.original_from_relays(self.audio_relays(), id, deadline, cancelled, progress)
    }

    fn audio_relays(&self) -> impl Iterator<Item = Url> {
        let legacy = (self.oryva.as_str().trim_end_matches('/') == ORYVA_API)
            .then(|| Url::parse(ORYVA_PUBLIC_API).expect("valid public origin"));
        legacy.into_iter().chain(std::iter::once(self.oryva.clone()))
    }


    fn player_request(&self, origin: &str) -> RequestBuilder {
        #[cfg(test)]
        let origin = if self.oryva.path() == "/fixture-player" && self.oryva.scheme() == "http" {
            self.oryva.as_str()
        } else { origin };
        self.youtube_direct.post(format!("{origin}/youtubei/v1/player?prettyPrint=false"))
    }

    fn download_direct_youtube(
        &self, id: &str, quality: oryva_core::player_state::AudioQuality,
        cancelled: &AtomicBool, mode: AudioLoad<'_>, limit: Option<Instant>,
        progress: Option<&AtomicU8>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        let prefetch = matches!(mode, AudioLoad::Prefetch);
        let deadline = Instant::now() + Duration::from_secs(if prefetch { 8 } else if mode.interactive() { 18 } else { 40 });
        let deadline = deadline.min(limit.unwrap_or(deadline));
        let now = Instant::now();
        let visitor = self.youtube_visitor(cancelled, now + deadline.saturating_duration_since(now) / 3)?;
        report_load_progress(progress, 10);
        let mut last_error = "YouTube direct audio unavailable".to_owned();
        let mut login_required = false;
        let mut denied = None;
        let mut attempted = HashSet::new();
        let preferred = self.last_audio_profile.load(Ordering::Relaxed) as usize;
        let profiles = YOUTUBE_AUDIO_PROFILES.len();
        let mut metadata_ok = true;
        let mut generic_misses = 0;
        for offset in 0..=profiles {
            // Only refresh a refused media link after successful player
            // metadata. Keep attempted URLs across the single extra lookup.
            let index = (preferred + offset) % YOUTUBE_AUDIO_PROFILES.len();
            let profile = &YOUTUBE_AUDIO_PROFILES[index];
            if cancelled.load(Ordering::Relaxed) {
                return Err("Audio load cancelled".into());
            }
            let now = Instant::now();
            let remaining = profile_budget(mode, limit, offset, deadline.saturating_duration_since(now),
                metadata_ok, denied.is_some());
            if remaining.is_zero() { break; }
            let deadline = now + remaining;
            let mut context = serde_json::json!({
                "clientName": profile.name, "clientVersion": profile.version,
                "hl": "ru", "gl": "US"
            });
            // Preserve each public client's official device context.
            let extra = match profile.name {
                "VISIONOS" => serde_json::json!({
                    "osName": "visionOS", "osVersion": "26.6.0.23O770",
                    "deviceMake": "Apple", "deviceModel": "RealityDevice17,1",
                    "platform": "MOBILE"
                }),
                "ANDROID_VR" => serde_json::json!({
                    "osName": "Android", "osVersion": "12L",
                    "deviceMake": "Oculus", "deviceModel": "Quest 3",
                    "androidSdkVersion": 32, "buildId": "SQ3A.220605.009.A1",
                    "packageName": "com.google.android.apps.youtube.vr.oculus",
                    "userAgent": profile.user_agent
                }),
                _ => serde_json::json!({
                    "osName": "iPhone", "osVersion": "18.1.0.22B83",
                    "deviceMake": "Apple", "deviceModel": "iPhone16,2"
                }),
            };
            if let (Some(client), Some(extra)) = (context.as_object_mut(), extra.as_object()) {
                client.extend(extra.clone());
            }
            if let Some(visitor) = &visitor {
                context["visitorData"] = serde_json::json!(visitor);
            }
            let mut request = self.player_request(profile.origin)
                .header("User-Agent", profile.user_agent)
                .header("X-YouTube-Client-Name", profile.header_id)
                .header("X-YouTube-Client-Version", profile.version)
                .header("X-Origin", profile.origin)
                .header("Origin", profile.origin)
                .timeout(remaining.min(Duration::from_secs(if prefetch { 3 } else { 8 })))
                .json(&serde_json::json!({
                    "videoId": id,
                    "context": { "client": context }
                }));
            if let Some(visitor) = &visitor {
                request = request.header("X-Goog-Visitor-Id", visitor.as_str());
            }
            let started = Instant::now();
            playback_debug(format_args!("stage=direct_resolve track={id} profile={}", profile.name));
            let response = player_metadata(request, cancelled,
                deadline.min(started + Duration::from_secs(if prefetch { 3 } else { 8 })));
            playback_debug(format_args!("stage=direct_response track={id} profile={} elapsed_ms={} result={}",
                profile.name, started.elapsed().as_millis(),
                match &response { Ok(_) => "ok", Err(error) => error.as_str() }));
            let body = match response {
                Ok(body) => body,
                Err(error) if is_rate_limited(&error) => return Err(error),
                Err(error) => { metadata_ok = false; last_error = error; continue; }
            };
            let summary = youtube_player_summary(&body);
            summary.check_video(&body, id, profile.name)?;
            metadata_ok &= summary.status == "OK";
            if summary.status == "UNPLAYABLE" && summary.reason == "unavailable" && summary.audio_count == 0 {
                generic_misses += 1;
            }
            login_required |= summary.status == "LOGIN_REQUIRED";
            playback_debug(format_args!("stage=direct_formats track={id} profile={} status={} audio_itags={:?} aac_direct={} aac_cipher={} opus_direct={}",
                profile.name, summary.status, summary.itags, summary.aac_direct, summary.aac_cipher, summary.opus_direct));
            let mut formats = direct_audio_formats(&body, quality)
                .filter(|format| !mode.excludes(&format.url) && attempted.insert(format.url.clone()))
                .take(if prefetch { 1 } else { 2 }).peekable();
            if formats.peek().is_none() {
                playback_debug(format_args!("stage=direct_no_format profile={}", profile.name));
                if summary.status != "OK" || attempted.is_empty() {
                    last_error = format!("YouTube direct player: {} (no supported direct audio; reason={})", summary.status, summary.reason);
                }
                continue;
            }
            for DirectAudio { url, quality: actual_quality, suffix, length, info, .. } in formats {
                if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
                let timeout = deadline.saturating_duration_since(Instant::now());
                if timeout.is_zero() { break; }
                playback_debug(format_args!("stage=direct_selected track={id} profile={} quality={actual_quality:?} format={suffix} requested={quality:?} itag={} codec={} kbps={}", profile.name, info.id, info.codec, info.kbps));
                let result = if mode.progressive() {
                    report_load_progress(progress, 18);
                    let probe_timeout = timeout.min(Duration::from_secs(if prefetch { 3 } else { 8 }));
                    crate::remote_audio::RemoteAudio::probe_youtube(self.media_client(probe_timeout)?, url.clone(),
                        profile.user_agent, length, cancelled, probe_timeout).and_then(|remote| {
                        let bytes = remote.len();
                        report_load_progress(progress, 86);
                        let audio = AudioFile::streaming(remote, suffix)?;
                        report_load_progress(progress, 89);
                        playback_debug(format_args!("stage=stream_ready track={id} profile={} bytes={bytes}", profile.name));
                        let mut choices = stream_choices(&body, quality, profile.user_agent, &url);
                        choices.retain(|choice| !mode.excludes(&choice.url));
                        Ok(audio.with_choices(choices))
                    })
                } else {
                    let request = self.media_client(timeout)?.get(url).header("User-Agent", profile.user_agent);
                    mode.transfer_audio(request, suffix, "YouTube direct audio",
                        timeout.min(Duration::from_secs(30)),
                        length, || cancelled.load(Ordering::Relaxed), progress)
                };
                match result {
                    Ok(audio) => {
                        if !prefetch && !cancelled.load(Ordering::Relaxed) {
                            self.last_audio_profile.store(index as u8, Ordering::Relaxed);
                        }
                        return Ok((audio, actual_quality));
                    }
                    Err(error) if is_rate_limited(&error) || cancelled.load(Ordering::Relaxed) => return Err(error),
                    Err(error) => {
                        playback_debug(format_args!("stage=direct_audio_failed track={id} error={error}"));
                        if error.contains("HTTP 403") {
                            denied = Some(error.clone());
                            if mode.interactive() {
                                last_error = error;
                                break;
                            }
                        }
                        last_error = error;
                    }
                }
            }
        }
        if generic_misses == profiles { return Err(GENERIC_VIDEO_MISS.into()); }
        if login_required && !last_error.starts_with("YouTube direct player: LOGIN_REQUIRED") {
            last_error = format!("YouTube direct player: LOGIN_REQUIRED (earlier profile); {last_error}");
        }
        if let Some(media) = denied && !last_error.contains(&media) {
            last_error = format!("{last_error}; {media}");
        }
        Err(last_error)
    }

    pub fn download_audio_with_quality(
        &self, id: &str, quality: oryva_core::player_state::AudioQuality, cancelled_flag: &AtomicBool,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.retrieve_audio(id, quality, cancelled_flag, AudioLoad::Download, None, None)
    }

    pub fn download_audio_with_quality_and_progress(
        &self, id: &str, quality: oryva_core::player_state::AudioQuality, cancelled_flag: &AtomicBool,
        progress: &AtomicU8,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        self.retrieve_audio(id, quality, cancelled_flag, AudioLoad::Download, None, Some(progress))
    }

    fn retrieve_audio(
        &self, id: &str, quality: oryva_core::player_state::AudioQuality, cancelled_flag: &AtomicBool,
        mode: AudioLoad<'_>, alternate_deadline: Option<Instant>, progress: Option<&AtomicU8>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        use oryva_core::player_state::AudioQuality;
        let progressive = mode.progressive();
        let prefetch = matches!(mode, AudioLoad::Prefetch);
        let cancelled = || cancelled_flag.load(Ordering::Relaxed);
        if cancelled() {
            return Err("Audio load cancelled".into());
        }
        let source = audio_source_id(id).ok_or("No native playback source for this provider")?;
        report_load_progress(progress, 8);
        if let AudioSourceId::Element(song) = source {
            return self.element.audio(song,cancelled_flag,progressive).map(|audio|(audio,quality));
        }
        if let AudioSourceId::Audius(raw) = source {
            if prefetch { return Err("Audius deferred to foreground".into()); }
            playback_debug(format_args!("stage=provider track={id} source=Audius"));
            let url = Url::parse(&format!("{AUDIUS_API}/tracks/{raw}/stream?app_name=Oryva"))
                .map_err(|_| "Invalid Audius stream endpoint")?;
            if mode.excludes(&url) { return Err("Audius audio: HTTP 403".into()); }
            if progressive {
                report_load_progress(progress, 15);
                let timeout = alternate_deadline.map_or(Duration::from_secs(8), |end|
                    end.saturating_duration_since(Instant::now()).min(Duration::from_secs(8)));
                match crate::remote_audio::RemoteAudio::probe_with_timeout(self.client.clone(), url.clone(),
                    "Oryva/1.8 (native)", None, cancelled_flag, timeout) {
                    Ok(remote) => {
                        report_load_progress(progress, 86);
                        let audio = AudioFile::streaming(remote, ".mp3")?;
                        report_load_progress(progress, 89);
                        return Ok((audio, quality));
                    }
                    Err(error) if error == "Remote audio source does not support verified byte ranges" && !cancelled() => {}
                    Err(error) => return Err(error),
                }
            }
            let request = self.client.get(url);
            let timeout = alternate_deadline.map_or(Duration::from_secs(35), |end|
                end.saturating_duration_since(Instant::now()).min(Duration::from_secs(35)));
            if timeout.is_zero() { return Err("Audius audio timed out".into()); }
            return mode.transfer_audio(request, ".mp3", "Audius audio",
                timeout, None, cancelled, progress).map(|audio| (audio, quality));
        }
        if let AudioSourceId::SoundCloud(raw) = source {
            if prefetch && !self.soundcloud.can_prefetch() {
                return Err("SoundCloud cold discovery deferred to foreground".into());
            }
            // Warm public identifiers can resolve and stage a clear stream
            // ahead of playback, but speculative work never runs a full
            // alternate-provider chain or an unbounded HLS transfer.
            let alternate_deadline = if prefetch { Some(Instant::now() + Duration::from_secs(3)) }
                else { alternate_deadline };
            playback_debug(format_args!("stage=provider track={id} source=SoundCloud"));
            return self.soundcloud.download(raw, cancelled_flag, alternate_deadline, |client, url, suffix, hls| {
                if mode.excludes(&url) { return Err("SoundCloud audio: HTTP 403".into()); }
                if hls {
                    return crate::soundcloud::save_hls(client, url, suffix, cancelled_flag, alternate_deadline, mode, progress);
                }
                if progressive {
                    report_load_progress(progress, 15);
                    let probe = if let Some(deadline) = alternate_deadline {
                        crate::remote_audio::RemoteAudio::probe_with_timeout(client.clone(), url.clone(),
                            crate::soundcloud::USER_AGENT, None, cancelled_flag,
                            deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(8)))
                    } else {
                        crate::remote_audio::RemoteAudio::probe(client.clone(), url.clone(),
                            crate::soundcloud::USER_AGENT, None, cancelled_flag)
                    };
                    match probe {
                        Ok(remote) => {
                            let bytes = remote.len();
                            report_load_progress(progress, 86);
                            let audio = AudioFile::streaming(remote, suffix)?;
                            report_load_progress(progress, 89);
                            playback_debug(format_args!("stage=sc_stream_ready track={id} bytes={bytes}"));
                            return Ok(audio);
                        }
                        Err(error) if error.contains("HTTP ") || cancelled() => return Err(error),
                        Err(error) => playback_debug(format_args!("stage=sc_stream_probe_failed track={id} error={error}")),
                    }
                }
                let timeout = alternate_deadline.map_or(Duration::from_secs(35), |deadline| deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(35)));
                mode.transfer_audio(client.get(url), suffix, "SoundCloud audio", timeout, None, cancelled, progress)
            }).map(|audio| (audio, quality));
        }
        if let AudioSourceId::YouTube(id) = source {
            // The desktop client resolves a direct stream first. Keep explicit
            // catalog overrides (including loopback tests) isolated from it.
            let mut direct_error = None;
            let use_player = matches!(self.oryva.as_str().trim_end_matches('/'), ORYVA_API | "https://lane-app.site");
            #[cfg(test)]
            let use_player = use_player || (self.oryva.scheme() == "http" && self.oryva.path() == "/fixture-player");
            if use_player {
                // A stalled player host must not consume the relay's entire
                // window for this recording (including matching releases).
                let direct_deadline = if mode.recovering() {
                    let now = Instant::now();
                    alternate_deadline.map(|end| now + end.saturating_duration_since(now) / 2)
                } else { alternate_deadline };
                match self.download_direct_youtube(id, quality, cancelled_flag, mode, direct_deadline, progress) {
                    Ok(audio) => return Ok(audio),
                    Err(error) if cancelled() || is_rate_limited(&error) || playback_restricted(&error) => return Err(error),
                    Err(error) => direct_error = Some(error),
                }
            }
            if prefetch {
                return Err(direct_error.unwrap_or_else(|| "YouTube look-ahead unavailable".into()));
            }
            // An explicit player restriction/unavailability is not resolved by
            // retrying the same recording against every proxy. The caller
            // may still find an independently available matched recording.
            if mode.interactive() && direct_error.as_deref().is_some_and(youtube_unavailable) {
                return Err(direct_error.expect("checked direct error"));
            }
            // The browser reference uses lane-app.site for its public relay,
            // not the account-worker origin. Keep configured overrides intact.
            let mut relay_error = "Oryva audio relay unavailable".to_owned();
            for relay in self.audio_relays() {
                playback_debug(format_args!("stage=provider track={id} source=OryvaRelay host={}", relay.host_str().unwrap_or("unknown")));
                let proxy = relay.join(&format!("/v1/public/youtube/stream/{id}")).expect("valid endpoint");
                // 141 is not offered by Electron's supported Invidious relay
                // formats. High falls back to actual standard AAC, not 141.
                let itags: &[(&str, AudioQuality)] = if quality == AudioQuality::Low {
                    &[("139", AudioQuality::Low), ("140", AudioQuality::Standard)]
                } else {
                    &[("140", AudioQuality::Standard)]
                };
                for &(itag, actual_quality) in itags {
                    if cancelled() { return Err("Audio load cancelled".into()); }
                    playback_debug(format_args!("stage=relay_format track={id} itag={itag} quality={actual_quality:?}"));
                    let timeout = Duration::from_secs(if mode.interactive() { 6 } else { 12 });
                    let timeout = alternate_deadline.map_or(timeout, |deadline| timeout.min(deadline.saturating_duration_since(Instant::now())));
                    if timeout.is_zero() { break; }
                    let client = if mode.interactive() { Self::catalog_client(timeout)? } else { self.client.clone() };
                    let request = client.get(proxy.clone()).query(&[("itag", itag)]);
                    let result = if mode.interactive() {
                        mode.transfer_relay(request, "Oryva YouTube audio", cancelled, progress)
                    } else {
                        mode.transfer_audio(request, ".m4a", "Oryva YouTube audio", timeout, None, cancelled, progress)
                    };
                    match result {
                        Ok(audio) => return Ok((audio, actual_quality)),
                        Err(error) if cancelled() || is_rate_limited(&error) => return Err(error),
                        Err(error) => relay_error = error,
                    }
                }
            }
            if mode.interactive() {
                return Err(match direct_error {
                    Some(error) => format!("{error}; {relay_error}"),
                    None => relay_error,
                });
            }
            playback_debug(format_args!("stage=provider track={id} source=Invidious"));
            let request = self
                .client
                .get(format!("{INVIDIOUS}/latest_version"))
                .query(&[("id", id), ("itag", "140"), ("local", "true")]);
            return mode
                .transfer_audio(request, ".m4a", "Invidious audio", Duration::from_secs(45), None, cancelled, progress)
                .map(|audio| (audio, AudioQuality::Standard))
                .map_err(|fallback| {
                    match direct_error {
                        Some(error) => format!("{error}; {relay_error}; {fallback}"),
                        None => format!("{relay_error}; {fallback}"),
                    }
                });
        }
        Err("No native playback source for this provider".into())
    }

    #[cfg(test)]
    fn save_audio(
        &self,
        request: RequestBuilder,
        suffix: &str,
        service: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<AudioFile, String> {
        AudioLoad::Download.transfer_audio(request, suffix, service, Duration::from_secs(35), None, cancelled, None)
    }
}

impl AudioLoad<'_> {
    fn original_from_relays(self, mut origins: impl Iterator<Item = Url>, id: &str, deadline: Instant,
        cancelled: &AtomicBool, progress: Option<&AtomicU8>,
    ) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        let attempt = |origin: Url| {
            let timeout = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(6));
            self.original_relay(&origin, id, timeout, cancelled, progress)
        };
        let first = origins.next().ok_or("Oryva audio relay unavailable")?;
        match attempt(first) {
            Err(error) if error == "Oryva YouTube audio: HTTP 404" && Instant::now() < deadline => {
                let Some(next) = origins.next() else { return Err(error) };
                attempt(next).map_err(|other| format!("{error}; {other}"))
            }
            result => result,
        }
    }

    fn original_relay(self, origin: &Url, id: &str, timeout: Duration, cancelled: &AtomicBool,
        progress: Option<&AtomicU8>) -> Result<(AudioFile, oryva_core::player_state::AudioQuality), String> {
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        if timeout.is_zero() { return Err("Oryva YouTube audio: request timed out".into()); }
        let url = origin.join(&format!("/v1/public/youtube/stream/{id}?itag=140")).expect("valid endpoint");
        if self.excludes(&url) { return Err("Oryva YouTube audio: HTTP 403".into()); }
        playback_debug(format_args!("stage=original_relay track={id} source=OryvaRelay host={}", origin.host_str().unwrap_or("unknown")));
        let client = Catalog::catalog_client(timeout)?;
        let request = client.get(url.clone());
        let stream = matches!(self, Self::Playback).then_some((client, url));
        let audio = self.read_audio(request, ".m4a", "Oryva YouTube audio", Duration::from_secs(45),
            None, || cancelled.load(Ordering::Relaxed), progress, stream)?;
        playback_debug(format_args!("stage=original_ready track={id} source=OryvaRelay"));
        Ok((audio, oryva_core::player_state::AudioQuality::Standard))
    }

    fn video_relay(self, id: &str, timeout: Duration, cancelled: &AtomicBool,
        progress: Option<&AtomicU8>) -> Result<AudioFile, String> {
        let client = Catalog::catalog_client(timeout)?;
        let url = Url::parse_with_params(&format!("{INVIDIOUS}/latest_version"),
            &[("id", id), ("itag", "140"), ("local", "true")]).expect("valid relay");
        if self.excludes(&url) { return Err("Invidious audio: HTTP 403".into()); }
        self.public_relay(client, url, || cancelled.load(Ordering::Relaxed), progress)
    }

    fn public_relay(self, client: Client, url: Url, cancelled: impl Fn() -> bool,
        progress: Option<&AtomicU8>) -> Result<AudioFile, String> {
        let request = client.get(url.clone());
        let stream = matches!(self, Self::Playback).then_some((client, url));
        self.read_audio(request, ".m4a", "Invidious audio", Duration::from_secs(45),
            None, cancelled, progress, stream)
    }

    // The blocking relay client already bounds connect, headers and each read.
    // A six-second request deadline also cuts off healthy, slower responses.
    fn transfer_relay(
        self, request: RequestBuilder, service: &str, cancelled: impl Fn() -> bool,
        progress: Option<&AtomicU8>,
    ) -> Result<AudioFile, String> {
        self.read_audio(request, ".m4a", service, Duration::from_secs(45), None, cancelled, progress, None)
    }

    fn transfer_audio(
        self, mut request: RequestBuilder, suffix: &str, service: &str, timeout: Duration,
        expected: Option<u64>, cancelled: impl Fn() -> bool, progress: Option<&AtomicU8>,
    ) -> Result<AudioFile, String> {
        if cancelled() { return Err("Audio load cancelled".into()); }
        // Recovery clients already constrain headers and individual reads to
        // the selection budget. A moving download can outlive that budget,
        // but remains subject to cancellation and a hard transfer ceiling.
        if timeout.is_zero() { return Err(format!("{service}: request timed out")); }
        let timeout = if self.recovering() {
            Duration::from_secs(45)
        } else {
            request = request.timeout(timeout);
            timeout
        };
        self.read_audio(request, suffix, service, timeout, expected, cancelled, progress, None)
    }

    fn read_audio(
        self, request: RequestBuilder, suffix: &str, service: &str, timeout: Duration,
        expected: Option<u64>, cancelled: impl Fn() -> bool, progress: Option<&AtomicU8>,
        stream: Option<(Client, Url)>,
    ) -> Result<AudioFile, String> {
        if cancelled() { return Err("Audio load cancelled".into()); }
        let started = Instant::now();
        report_load_progress(progress, 12);
        playback_debug(format_args!("stage=http_start source={service:?} timeout_ms={}", timeout.as_millis()));
        let mut response = match send(request, service) {
            Ok(response) => response,
            Err(error) => {
                playback_debug(format_args!("stage=http_failed source={service:?} elapsed_ms={} error={error}", started.elapsed().as_millis()));
                return Err(error);
            }
        };
        playback_debug(format_args!("stage=http_headers source={service:?} status={} elapsed_ms={} bytes={:?}",
            response.status().as_u16(), started.elapsed().as_millis(), response.content_length()));
        if cancelled() { return Err("Audio load cancelled".into()); }
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        if response.status() != reqwest::StatusCode::OK
            || response.headers().contains_key(reqwest::header::CONTENT_RANGE)
            || !(mime.starts_with("audio/") || mime == "application/octet-stream" || mime == "video/mp4")
        {
            return Err(format!(
                "{service}: incomplete or unsupported audio response"
            ));
        }
        let content_length = response.content_length();
        if content_length.is_some_and(|length| length > MAX_AUDIO_BYTES) {
            return Err(format!("{service}: audio exceeds the download limit"));
        }
        if expected.zip(content_length).is_some_and(|(advertised, actual)| advertised != actual) {
            return Err(format!("{service}: audio size mismatch"));
        }
        report_load_progress(progress, 20);
        if let Some((client, url)) = stream && content_length.is_some_and(|size| size > 65_536)
            && matches!(mime.as_str(), "audio/mp4" | "audio/m4a" | "video/mp4" | "application/octet-stream") {
            let remote = crate::remote_audio::RemoteAudio::from_relay(client, url, response, cancelled, started + timeout)?;
            let audio = AudioFile::streaming(remote, suffix)?;
            report_load_progress(progress, 89);
            return Ok(audio);
        }
        let mut file = tempfile::Builder::new()
            .prefix("oryva-audio-")
            .suffix(suffix)
            .tempfile()
            .map_err(|error| format!("Create temporary audio: {error}"))?;
        let mut buffer = [0; 32 * 1024];
        let mut total = 0;
        let mut next_progress = started + Duration::from_secs(2);
        loop {
            if cancelled() {
                return Err("Audio load cancelled".into());
            }
            let read = match response.read(&mut buffer) {
                Ok(read) => read,
                Err(error) => {
                    playback_debug(format_args!("stage=transfer_failed source={service:?} bytes={total} expected={content_length:?} elapsed_ms={} kind={:?}",
                        started.elapsed().as_millis(), error.kind()));
                    return Err(format!("{service}: audio transfer failed ({total} bytes received)"));
                }
            };
            if started.elapsed() >= timeout { return Err(format!("{service}: request timed out")); }
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > MAX_AUDIO_BYTES || expected.is_some_and(|length| total > length) {
                return Err(format!("{service}: audio exceeds the download limit"));
            }
            report_transfer_progress(progress, total, content_length.or(expected));
            file.write_all(&buffer[..read])
                .map_err(|error| format!("Write temporary audio: {error}"))?;
            self.received_audio();
            if Instant::now() >= next_progress {
                playback_debug(format_args!("stage=transfer_progress source={service:?} bytes={total} expected={content_length:?} elapsed_ms={}", started.elapsed().as_millis()));
                next_progress = Instant::now() + Duration::from_secs(2);
            }
        }
        if cancelled() { return Err("Audio load cancelled".into()); }
        if total == 0 || content_length.or(expected).is_some_and(|length| length != total) {
            return Err(format!("{service}: incomplete audio"));
        }
        file.flush().map_err(|_| format!("{service}: audio file flush failed"))?;
        self.validate(file.path())
            .map_err(|error| format!("{service}: invalid audio: {error}"))?;
        if cancelled() { return Err("Audio load cancelled".into()); }
        report_load_progress(progress, 89);
        playback_debug(format_args!("stage=media_ready source={service:?} bytes={total} elapsed_ms={}", started.elapsed().as_millis()));
        Ok(AudioFile(file, None, None))
    }
}

#[derive(Default)]
struct YoutubeVisitor {
    id: Option<String>,
    expires: Option<Instant>,
}

fn parse_youtube_visitor(raw: &str) -> Option<String> {
    // The guest bootstrap is JSON with an anti-XSSI prefix. Match only the
    // expected identifier alphabet; never return a complete response or URL.
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let regex = PATTERN.get_or_init(|| regex::Regex::new(r"Cg[s-v][A-Za-z0-9_-]{20,}(?:%3D|=){0,2}").expect("valid visitor regex"));
    let json = if raw.starts_with(")]}'") { raw.split_once('\n').map_or("", |(_, body)| body) } else { raw };
    let parsed = serde_json::from_str::<serde_json::Value>(json).ok();
    let candidate = parsed.as_ref().and_then(|body| body.pointer("/0/2/0/0/13")).and_then(|value| value.as_str());
    candidate.and_then(|id| regex.find(id).filter(|m| m.as_str() == id))
        .or_else(|| regex.find(raw))
        .filter(|m| m.as_str().len() <= 2048)
        .map(|m| m.as_str().to_owned())
}

struct YoutubePlayerSummary {
    status: &'static str,
    reason: &'static str,
    audio_count: usize,
    direct_count: usize,
    protected_count: usize,
    itags: Vec<u64>,
    aac_direct: usize,
    aac_cipher: usize,
    opus_direct: usize,
}

impl YoutubePlayerSummary {
    fn check_video(&self, body: &serde_json::Value, id: &str, profile: &str) -> Result<(), String> {
        let matches = body.pointer("/videoDetails/videoId").map(|v| v.as_str() == Some(id));
        playback_debug(format_args!("stage=player track={id} profile={profile} returned_id_matches={matches:?} playability={} reason_category={} adaptive_audio_count={} direct_audio_count={}",
            self.status, self.reason, self.audio_count, self.direct_count));
        if matches == Some(false) { return Err("YouTube player: video ID mismatch".into()); }
        if matches!(self.status, "AGE_CHECK_REQUIRED" | "CONTENT_CHECK_REQUIRED")
            || (self.status != "OK" && matches!(self.reason, "age" | "private" | "region" | "subscription" | "verification"))
            || (self.audio_count > 0 && self.protected_count == self.audio_count) {
            let reason = if self.protected_count > 0 && self.protected_count == self.audio_count { "drm" } else { self.reason };
            return Err(format!("YouTube playback restricted: {} reason={reason}", self.status));
        }
        Ok(())
    }
}

// Only fixed categories may leave the player response, even for debug builds.
fn player_reason(body: &serde_json::Value) -> &'static str {
    let Some(status) = body.get("playabilityStatus") else { return "unknown" };
    let renderer = status.pointer("/errorScreen/playerErrorMessageRenderer");
    let texts = [status.get("reason"), renderer.and_then(|v| v.get("reason")), renderer.and_then(|v| v.get("subreason"))];
    let messages = status.get("messages").and_then(|v| v.as_array()).into_iter().flatten();
    let mut fallback = "unknown";
    for value in texts.into_iter().flatten().chain(messages) {
        let runs = value.get("runs").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.get("text"));
        for text in std::iter::once(value).chain(value.get("simpleText")).chain(runs).filter_map(|v| v.as_str()) {
            let text = text.to_lowercase();
            // A generic heading can be followed by a specific restriction.
            if matches!(text.trim().trim_end_matches('.'), "видео недоступно" | "это видео недоступно"
                | "video unavailable" | "this video is unavailable" | "this video isn't available") {
                fallback = "unavailable";
            }
            if matches!(text.trim().trim_end_matches('.'), "необходимо перезагрузить страницу"
                | "please reload the page" | "reload the page") {
                fallback = "reload";
            }
            for (category, words) in [
                ("region", &["your country", "your region", "вашей стран", "вашем регион"][..]),
                ("age", &["confirm your age", "age-restricted", "возраст"]),
                ("private", &["private video", "video is private", "ограниченным доступом"]),
                ("subscription", &["members-only", "premium", "подписк"]),
                ("verification", &["not a bot", "не робот"]),
                ("login", &["sign in", "войдите"]),
                ("removed", &["removed", "удален", "удалён"]),
                ("client", &["this app", "this client", "этом приложении"]),
            ] {
                if words.iter().any(|word| text.contains(word)) { return category; }
            }
        }
    }
    fallback
}

fn youtube_player_summary(body: &serde_json::Value) -> YoutubePlayerSummary {
    let status = match body.pointer("/playabilityStatus/status").and_then(|v| v.as_str()) {
        Some("OK") => "OK",
        Some("LOGIN_REQUIRED") => "LOGIN_REQUIRED",
        Some("UNPLAYABLE") => "UNPLAYABLE",
        Some("ERROR") => "ERROR",
        Some("AGE_CHECK_REQUIRED") => "AGE_CHECK_REQUIRED",
        Some("CONTENT_CHECK_REQUIRED") => "CONTENT_CHECK_REQUIRED",
        _ => "UNKNOWN",
    };
    let mut summary = YoutubePlayerSummary { status, reason: player_reason(body), audio_count: 0, direct_count: 0, protected_count: 0,
        itags: Vec::new(), aac_direct: 0, aac_cipher: 0, opus_direct: 0 };
    if let Some(formats) = body.pointer("/streamingData/adaptiveFormats").and_then(|v| v.as_array()) {
        for format in formats {
            let mime = format.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
            if !mime.starts_with("audio/") { continue; }
            summary.audio_count += 1;
            if format.get("drmFamilies").is_some() { summary.protected_count += 1; }
            if summary.itags.len() < 24 {
                if let Some(itag) = format.get("itag").and_then(|v| v.as_u64()) { summary.itags.push(itag); }
            }
            let direct = format.get("url").and_then(|v| v.as_str())
                .and_then(|url| Url::parse(url).ok()).is_some_and(|url| youtube_media_url(&url));
            if direct { summary.direct_count += 1; }
            if mime.split(';').next() == Some("audio/mp4") {
                if direct { summary.aac_direct += 1; }
                if format.get("signatureCipher").and_then(|v| v.as_str()).is_some() { summary.aac_cipher += 1; }
            } else if mime.contains("opus") && direct { summary.opus_direct += 1; }
        }
    }
    summary
}

struct YoutubeAudioProfile {
    name: &'static str,
    version: &'static str,
    header_id: &'static str,
    origin: &'static str,
    user_agent: &'static str,
}

// Same publicly used playback profiles as Electron's playbackProfiles.ts.
// Only clear, directly supplied AAC and WebM Opus audio is accepted.
const YOUTUBE_AUDIO_PROFILES: &[YoutubeAudioProfile] = &[
    YoutubeAudioProfile {
        name: "VISIONOS", version: "1.04", header_id: "101",
        origin: "https://music.youtube.com",
        user_agent: "com.google.visionos.youtube/1.04(RealityDevice17,1; U; CPU visionOS 26_6_0 like Mac OS X; en_US)",
    },
    YoutubeAudioProfile {
        name: "ANDROID_VR", version: "1.65.10", header_id: "28",
        origin: "https://www.youtube.com",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
    },
    YoutubeAudioProfile {
        name: "IOS", version: "20.10.4", header_id: "5",
        origin: "https://www.youtube.com",
        user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_1_0 like Mac OS X;)",
    },
];

fn liner_media_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.host_str().is_some_and(|host| host == "r2.cloudflarestorage.com"
            || host.ends_with(".r2.cloudflarestorage.com") || host == "lane-app.site"
            || host == "api.oryva.ink" || host == "lane-account-api.nidenseekn.workers.dev")
}

fn liner_audio_suffix(mime_type: &str, codec: Option<&str>) -> Option<&'static str> {
    let mut parts = mime_type.split(';');
    let mime = parts.next()?.trim().to_ascii_lowercase();
    let declared = parts.find_map(|param| {
        let (key, value) = param.split_once('=')?;
        key.trim().eq_ignore_ascii_case("codecs").then(|| value.trim().trim_matches('"'))
    });
    let codec = codec.map(str::trim).filter(|s| !s.is_empty()).or(declared).unwrap_or("").to_ascii_lowercase();
    // Both containers are covered by the registered Opus decoder. Reject
    // conflicting declarations and unsupported codec/container pairs.
    if codec.contains("opus") || declared.is_some_and(|s| s.eq_ignore_ascii_case("opus")) {
        if codec != "opus" || declared.is_some_and(|s| !s.eq_ignore_ascii_case("opus")) { return None; }
        return match mime.as_str() {
            "audio/webm" => Some(".webm"),
            "audio/ogg" => Some(".ogg"),
            _ => None,
        };
    }
    match mime.as_str() {
        "audio/mpeg" | "audio/mp3" => Some(".mp3"),
        "audio/mp4" | "audio/aac" | "audio/x-m4a" => Some(".m4a"),
        "audio/flac" | "audio/x-flac" => Some(".flac"),
        "audio/wav" | "audio/x-wav" => Some(".wav"),
        "audio/ogg" if codec == "vorbis" => Some(".ogg"),
        _ => None,
    }
}

pub fn soundcloud_track_id(id: &str) -> Option<u64> {
    let AudioSourceId::SoundCloud(raw) = audio_source_id(id)? else { return None };
    raw.parse().ok().filter(|n| *n > 0)
}

pub fn youtube_video_id(id: &str) -> Option<&str> {
    match audio_source_id(id) {
        Some(AudioSourceId::YouTube(video_id)) => Some(video_id),
        _ => None,
    }
}

fn youtube_media_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.host_str().is_some_and(|host| host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
        && url.path() == "/videoplayback"
}

#[derive(Clone)]
pub(crate) struct DirectAudio {
    info: crate::streaming::StreamFormat,
    agent: &'static str,
    url: Url,
    quality: oryva_core::player_state::AudioQuality,
    suffix: &'static str,
    length: Option<u64>,
}

fn stream_choices(body: &serde_json::Value, quality: oryva_core::player_state::AudioQuality,
    agent: &'static str, current: &Url) -> Vec<DirectAudio> {
    let mut choices: Vec<_> = direct_audio_formats(body, quality)
        .map(|mut choice| { choice.agent = agent; choice }).collect();
    choices.sort_by_key(|choice| choice.url != *current);
    choices
}

fn probe_compatible<T>(choices: &mut Vec<DirectAudio>, cancelled: &AtomicBool,
    probe: impl Fn(&DirectAudio) -> Result<T, String>) -> Result<T, String> {
    if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
    let first = choices.first().ok_or("No audio formats")?;
    match probe(first) {
        Err(error) if choices.len() > 1 && !cancelled.load(Ordering::Relaxed) && matches!(error.as_str(),
            "Remote audio source does not support verified byte ranges" | "Remote audio size is unsupported"
            | "Remote audio probe did not return the promised bytes") => {
            let failed = choices.remove(0);
            choices.retain(|choice| choice.url != failed.url);
            let Some(next) = choices.first() else { return Err(error) };
            probe(next).map_err(|other| format!("{error}; {other}"))
        }
        result => result,
    }
}

fn direct_audio_formats(
    body: &serde_json::Value,
    requested: oryva_core::player_state::AudioQuality,
) -> impl Iterator<Item = DirectAudio> + '_ {
    use oryva_core::player_state::AudioQuality;
    let formats = body.pointer("/streamingData/adaptiveFormats").and_then(|v| v.as_array())
        .filter(|_| body.pointer("/playabilityStatus/status").and_then(|v| v.as_str()) == Some("OK"))
        .map_or(&[][..], Vec::as_slice);
    let order = match requested {
        AudioQuality::High | AudioQuality::Kbps320 | AudioQuality::Lossless => [141, 140, 251, 250, 139, 249],
        AudioQuality::Standard => [140, 251, 141, 250, 139, 249],
        AudioQuality::Low => [139, 249, 250, 140, 251, 141],
    };
    let mut choices: Vec<_> = order.into_iter().filter_map(move |itag| {
        formats.iter().find_map(|format| {
            if format.get("itag")?.as_u64()? != itag || format.get("drmFamilies").is_some() { return None; }
            let mime = format.get("mimeType")?.as_str()?;
            let suffix = match (itag, mime.split(';').next()) {
                (139..=141, Some("audio/mp4")) if mime.split(';').skip(1)
                    .all(|p| !p.trim().starts_with("codecs=") || p.trim().trim_start_matches("codecs=").trim_matches('"') == "mp4a.40.2") => ".m4a",
                (249..=251, Some("audio/webm")) if mime.split(';').skip(1)
                    .any(|param| matches!(param.trim(), "codecs=\"opus\"" | "codecs=opus")) => ".webm",
                _ => return None,
            };
            let url = Url::parse(format.get("url")?.as_str()?).ok().filter(youtube_media_url)?;
            let length = format.get("contentLength").and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
            if length.is_some_and(|length| !(1..=MAX_AUDIO_BYTES).contains(&length)) { return None; }
            let quality = match itag {
                141 => AudioQuality::High,
                139 | 249 | 250 => AudioQuality::Low,
                _ => AudioQuality::Standard,
            };
            let codec = if suffix == ".webm" { "Opus" } else { "AAC" };
            let number = |name| format.get(name).and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
            let reported = |name| number(name).filter(|rate| (1000..=100_000_000).contains(rate));
            let rate = reported("averageBitrate").or_else(|| reported("bitrate"));
            let channels = number("audioChannels");
            if channels.is_some_and(|c| !(1..=2).contains(&c)) { return None; }
            let quality = if matches!(rate, Some(319_500..=320_499)) { AudioQuality::Kbps320 } else { quality };
            let info = crate::streaming::StreamFormat {
                codec: codec.into(), kbps: rate.map_or(0, |v| ((v + 500) / 1000) as u32),
                id: itag as u32,
                declared_kbps: reported("bitrate").or(rate).map_or(0, |v| ((v + 500) / 1000) as u32),
                container: if suffix == ".webm" { "WebM" } else { "MP4" },
                channels: channels.filter(|c| (1..=32).contains(c)).map(|n| n as u32),
                hz: number("audioSampleRate").filter(|h| (8000..=768000).contains(h)).map(|h| h as u32),
                bits: None,
            };
            Some(DirectAudio { url, quality, suffix, length, info, agent: "Oryva" })
        })
    }).collect();
    choices.sort_by_key(|choice| (
        !matches!(requested, AudioQuality::Lossless | AudioQuality::High) && choice.quality != requested,
        std::cmp::Reverse(choice.info.rank()),
    ));
    choices.into_iter()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioSourceId<'a> {
    Element(u64),
    Audius(&'a str),
    SoundCloud(&'a str),
    YouTube(&'a str),
}

fn audio_source_id(id: &str) -> Option<AudioSourceId<'_>> {
    if let Some(raw)=id.strip_prefix("el:") {
        let n=raw.parse::<u64>().ok()?;
        return ((1..=9_007_199_254_740_991).contains(&n) && n.to_string()==raw).then_some(AudioSourceId::Element(n));
    }
    if let Some(raw) = id.strip_prefix("au:") {
        return (raw.len() <= 128 && valid_id(raw)).then_some(AudioSourceId::Audius(raw));
    }
    if id.starts_with("sc:") || id.starts_with("soundcloud:") || id.bytes().all(|b| b.is_ascii_digit()) {
        return crate::soundcloud::track_id(id).map(AudioSourceId::SoundCloud);
    }
    let raw = id.strip_prefix("yt:").or_else(|| id.strip_prefix("youtube:")).unwrap_or(id);
    (raw.len() == 11 && valid_id(raw)).then_some(AudioSourceId::YouTube(raw))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

const GENERIC_VIDEO_MISS: &str = "YouTube direct player: UNPLAYABLE (all app profiles; reason=unavailable)";

pub fn youtube_unplayable(error: &str) -> bool {
    error.strip_prefix("YouTube direct player: ").and_then(|s| s.split_whitespace().next()) == Some("UNPLAYABLE")
}

fn profile_budget(mode: AudioLoad<'_>, limit: Option<Instant>, offset: usize, remaining: Duration,
    metadata_ok: bool, denied: bool) -> Duration {
    let profiles = YOUTUBE_AUDIO_PROFILES.len();
    if offset < profiles {
        let share = remaining / (profiles - offset) as u32;
        // Keep the preferred profile's full probe; stalled backups delay every later source.
        if offset > 0 && matches!(mode, AudioLoad::Playback) && limit.is_none() {
            return share.min(Duration::from_secs(2));
        }
        return share;
    }
    if offset == profiles && matches!(mode, AudioLoad::Playback) && limit.is_none() && metadata_ok && denied {
        return remaining.min(Duration::from_secs(3));
    }
    Duration::ZERO
}

fn original_video_duration(id: &str, rows: &[Track]) -> Option<f64> {
    let original = youtube_video_id(id)?;
    rows.iter().find(|row| youtube_video_id(&row.id) == Some(original)
        && row.duration_ms.is_finite() && row.duration_ms > 0.).map(|row| row.duration_ms)
}

fn youtube_releases(source: &Track, tracks: Vec<Track>, tried: &std::collections::HashSet<String>) -> Vec<Track> {
    let original = youtube_video_id(&source.id);
    chart_match::playback_candidates(source, tracks.into_iter().filter_map(|mut track| {
        let id = youtube_video_id(&track.id)?;
        if Some(id) == original { return None; }
        // Keep numeric video IDs distinct from bare SoundCloud IDs.
        track.id = format!("yt:{id}");
        if tried.contains(&track.id) { return None; }
        Some(track)
    }))
}

fn youtube_unavailable(error: &str) -> bool {
    matches!(error.strip_prefix("YouTube direct player: ").and_then(|rest| rest.split_whitespace().next()),
        Some("LOGIN_REQUIRED" | "UNPLAYABLE" | "AGE_CHECK_REQUIRED" | "CONTENT_CHECK_REQUIRED"))
}

pub fn playback_restricted(error: &str) -> bool {
    error.starts_with("YouTube playback restricted:") || error.starts_with("YouTube player: video ID mismatch")
}

pub fn is_rate_limited(error: &str) -> bool {
    error.contains("HTTP 429") || error.contains("rate limited")
}

fn video_attempt_deadline(now: Instant, deadline: Instant, remaining: usize, try_relay: bool) -> Instant {
    let budget = deadline.saturating_duration_since(now);
    let share = budget / remaining as u32;
    let reserve = if try_relay { (budget / 2).min(Duration::from_secs(6)) } else { Duration::ZERO };
    now + share.min(budget - reserve)
}

fn account_reload_visitor<'a>(body: &'a serde_json::Value, id: &str, last: &Mutex<Option<Instant>>) -> Result<&'a str, &'static str> {
    let summary = youtube_player_summary(body);
    if summary.status != "UNPLAYABLE" || summary.reason != "reload" || summary.audio_count != 0
        || body.pointer("/videoDetails/videoId").and_then(|v| v.as_str()) != Some(id) {
        return Err("ineligible");
    }
    let visitor = body.pointer("/responseContext/visitorData").and_then(|v| v.as_str()).ok_or("missing_context")?;
    if visitor.len() > 2048 || parse_youtube_visitor(visitor).as_deref() != Some(visitor) {
        return Err("invalid_context");
    }
    let mut last = last.lock().map_err(|_| "unavailable")?;
    if last.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) { return Err("cooldown"); }
    *last = Some(Instant::now());
    Ok(visitor)
}

fn account_player_request<T>(cancelled: &AtomicBool, first: impl FnOnce() -> Result<T, String>,
    retry: Option<impl FnOnce() -> Result<T, String>>) -> Result<T, String> {
    let result = first();
    if matches!(result.as_ref().err().map(String::as_str), Some("YouTube account player: request timed out" | "YouTube account player: network request failed"))
        && let Some(retry) = retry {
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        playback_debug(format_args!("stage=account_retry profile=TVHTML5"));
        return retry();
    }
    result
}

fn retry_public_relay(error: &str) -> bool {
    !is_rate_limited(error) && matches!(error.rsplit_once("; Invidious audio: ").map(|(_, reason)| reason),
        Some("request timed out" | "network request failed" | "HTTP 500" | "HTTP 502" | "HTTP 503" | "HTTP 504"))
}

fn send(request: RequestBuilder, service: &str) -> Result<Response, String> {
    let response = request.send().map_err(|error| {
        let reason = if error.is_timeout() {
            "request timed out"
        } else {
            "network request failed"
        };
        format!("{service}: {reason}")
    })?;
    if !response.status().is_success() {
        return Err(format!("{service}: HTTP {}", response.status().as_u16()));
    }
    Ok(response)
}

// The player POST is a read-only metadata lookup. A connection can close
// after successful headers but before the last JSON bytes arrive.
fn player_metadata(request: RequestBuilder, cancelled: &AtomicBool, deadline: Instant)
    -> Result<serde_json::Value, String>
{
    metadata_json(request, "YouTube direct player", cancelled, deadline)
}

fn metadata_json<T: DeserializeOwned>(request: RequestBuilder, service: &str, cancelled: &AtomicBool,
    deadline: Instant) -> Result<T, String> {
    let request = request.header(reqwest::header::ACCEPT, "application/json");
    let retry = request.try_clone();
    let response = send(request, service)?;
    match read_json(response) {
        Ok(body) => Ok(body),
        Err(error) if error.is_io() || error.is_eof() => {
            if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let Some(request) = retry.filter(|_| !remaining.is_zero()) {
                return json(request.timeout(remaining), service);
            }
            Err(format!("{service}: interrupted response"))
        }
        Err(_) => Err(format!("{service}: invalid catalog response")),
    }
}

fn json<T: DeserializeOwned>(request: RequestBuilder, service: &str) -> Result<T, String> {
    let response = send(
        request.header(reqwest::header::ACCEPT, "application/json"),
        service,
    )?;
    read_json(response).map_err(|error| {
        eprintln!("{service} response: {error}");
        format!("{service}: invalid catalog response")
    })
}

fn read_json<T: DeserializeOwned>(response: Response) -> serde_json::Result<T> {
    // serde_json's reader requests individual bytes. Buffer below the
    // parser so a large chart/search body doesn't re-enter reqwest's
    // blocking runtime for every byte within the same request deadline.
    let reader = std::io::BufReader::new(response.take(2 * 1024 * 1024));
    serde_json::from_reader(reader)
}

#[derive(Deserialize)]
struct AudiusTrack {
    release_date: Option<String>,
    id: String,
    title: String,
    duration: Option<f64>,
    is_streamable: Option<bool>,
    is_delete: Option<bool>,
    access: Option<AudiusAccess>,
    stream_conditions: Option<serde_json::Value>,
    artwork: Option<AudiusArtwork>,
    user: Option<AudiusUser>,
}

#[derive(Deserialize)]
struct AudiusUser {
    id: Option<String>,
    name: Option<String>,
    handle: Option<String>,
    profile_picture: Option<AudiusArtwork>,
}

impl AudiusUser {
    fn credit(self) -> Option<catalog::ArtistCredit> {
        Some(catalog::ArtistCredit { id: format!("au_user_{}", self.id?), name: self.name.or(self.handle)? })
    }
}

#[derive(Deserialize)]
struct AudiusPlaylist {
    id: String,
    playlist_name: String,
    #[serde(default)]
    is_album: bool,
    artwork: Option<AudiusArtwork>,
    user: Option<AudiusUser>,
}

#[derive(Deserialize)]
struct AudiusAccess {
    stream: Option<bool>,
}

#[derive(Deserialize)]
struct AudiusArtwork {
    #[serde(rename = "480x480")]
    medium: Option<String>,
    #[serde(rename = "1000x1000")]
    large: Option<String>,
    #[serde(rename = "150x150")]
    small: Option<String>,
}

impl AudiusArtwork {
    fn cover(self) -> Option<catalog::Cover> {
        [(self.medium, 480.0), (self.large, 1000.0), (self.small, 150.0)]
            .into_iter().find_map(|(url, size)| Some(catalog::Cover {
                url: url.filter(|url| !url.is_empty())?, width: size, height: size, fallback_url: None,
            }))
    }
}

impl AudiusTrack {
    fn into_track(self) -> Option<Track> {
        if !valid_id(&self.id)
            || self.title.is_empty()
            || self.is_delete == Some(true)
            || self.is_streamable == Some(false)
            || self.stream_conditions.is_some()
            || self.access.and_then(|access| access.stream) == Some(false)
        {
            return None;
        }
        let cover_url = self.artwork.and_then(|artwork| {
            [artwork.medium, artwork.large, artwork.small]
                .into_iter()
                .flatten()
                .find(|url| !url.is_empty())
        });
        let (artist_id, artist) = self.user.map_or((None, None), |user| {
            (
                user.id.map(|id| format!("au_user_{id}")),
                user.name.filter(|name| !name.is_empty()).or(user.handle),
            )
        });
        let artists = artist.unwrap_or_else(|| "Audius".into());
        Some(Track {
            id: format!("au:{}", self.id),
            release_date: self.release_date,
            title: self.title,
            artist_list: Some(vec![oryva_core::client_track::ArtistCredit {
                id: artist_id.clone(),
                name: artists.clone(),
            }]),
            artist_id,
            artists,
            cover_url: cover_url.unwrap_or_default(),
            duration_ms: (self.duration.unwrap_or_default() * 1000.0).round(),
            ..Track::default()
        })
    }
}

#[cfg(any(test, feature = "audio-test-fixtures"))]
#[doc(hidden)]
pub mod audio_test_fixtures {
    use super::*;
    use std::{io::{BufRead, BufReader}, net::TcpListener};

    /// An isolated loopback provider: no account, public service or licensed
    /// media. Responses are deliberately controllable for failure tests.
    pub(super) fn serve(responses: Vec<(&'static str, &'static str, Vec<u8>)>)
        -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, mime, body) in responses {
                let deadline = Instant::now() + Duration::from_secs(8);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("fixture HTTP accept: {error}"),
                    }
                };
                // On Windows the accepted socket inherits the listener's nonblocking mode.
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                requests.push(request);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                    if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = size.trim().parse::<usize>().unwrap();
                    }
                }
                assert!(length <= 64 * 1024);
                reader.read_exact(&mut vec![0; length]).unwrap();
                drop(reader);
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\n").unwrap();
                if status.starts_with("206 ") {
                    // Partial responses in this fixture are prefixes of the bundled WAV.
                    write!(stream, "Content-Range: bytes 0-{}/{}\r\n", body.len() - 1, fixture().len()).unwrap();
                }
                write!(stream, "Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(&body).unwrap();
            }
            requests
        });
        (origin, worker)
    }

    pub(super) fn fixture() -> Vec<u8> {
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../oryva-ui/assets/data/oryva-fixture.wav")).unwrap()
    }

    pub fn recovery_track() -> Track {
        Track { id: "yt:abcdefghijk".into(), title: "Test tone".into(), artists: "Fixture artist".into(),
            duration_ms: 15_000., ..Default::default() }
    }

    /// One anonymous station reply, then one WAV over the foreground relay.
    /// A separate copy of the test tone is for the next track's warm cache.
    pub fn offline_tone() -> AudioFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&fixture()).unwrap();
        AudioFile(file, None, None)
    }

    pub fn switchable_tone() -> (Catalog, AudioFile, std::thread::JoinHandle<Vec<String>>) {
        use oryva_core::player_state::AudioQuality;
        let (origin, server) = serve(vec![
            ("206 Partial Content", "audio/wav", fixture()),
            ("429 Too Many Requests", "text/plain", vec![]),
            ("502 Bad Gateway", "text/plain", vec![]),
            ("206 Partial Content", "audio/wav", fixture()),
        ]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let choices: Vec<_> = [("current", 48000), ("requested", 128000), ("best", 256000)]
            .into_iter().map(|(name, bitrate)| DirectAudio {
                url: catalog.oryva.join(name).unwrap(), agent: "test", length: None,
                quality: AudioQuality::Standard, suffix: ".wav",
                info: crate::streaming::StreamFormat { codec: name.into(), kbps: bitrate / 1000, ..Default::default() },
            }).collect();
        let remote = crate::remote_audio::RemoteAudio::probe_youtube(catalog.youtube_direct.clone(),
            choices[0].url.clone(), "test", None, &AtomicBool::new(false), MEDIA_IO_TIMEOUT).unwrap();
        (catalog, AudioFile::streaming(remote, ".wav").unwrap().with_choices(choices), server)
    }

    pub fn vibe_and_tone() -> (Catalog, AudioFile, std::thread::JoinHandle<Vec<String>>) {
        let songs = (0..20).map(|i| serde_json::json!({
            "id": format!("fixture{i:04}"), "title": format!("Synth {i}"), "durationMs": 15_000,
            "artists": [{"id":format!("artist{i}"), "name":format!("Fixture artist {i}")}],
            "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"
        })).collect::<Vec<_>>();
        let bytes = fixture();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        let (origin, server) = serve(vec![
            ("200 OK", "application/json", serde_json::to_vec(&serde_json::json!({"items": songs})).unwrap()),
            ("200 OK", "audio/wav", bytes),
        ]);
        (Catalog::with_origin(&origin).unwrap(), AudioFile(file, None, None), server)
    }

    pub fn denied_stream_and_replacement() -> (Catalog, AudioFile, std::thread::JoinHandle<Vec<String>>) {
        let item = |id: &str, title: &str, duration: u64| serde_json::json!({
            "type": "track", "id": id, "title": title, "durationMs": duration,
            "artists": [{"id":"artist", "name":"Fixture artist"}]
        });
        let search = serde_json::json!({"items": [
            item("youtube:abcdefghijk", "Test tone", 15_000),
            item("abcdefghij1", "Test tone (Remix)", 15_000),
            item("abcdefghij2", "Test tone", 5_000),
            item("abcdefghij3", "Test tone", 15_000)
        ]});
        let bytes = fixture();
        let (origin, server) = serve(vec![
            ("206 Partial Content", "audio/wav", bytes[..65_536].to_vec()),
            ("403 Forbidden", "text/plain", vec![]),
            ("502 Bad Gateway", "text/plain", vec![]),
            ("200 OK", "application/json", search.to_string().into_bytes()),
            ("200 OK", "audio/wav", bytes),
        ]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let remote = crate::remote_audio::RemoteAudio::probe_youtube(catalog.youtube_direct.clone(),
            catalog.oryva.join("/prefix").unwrap(), "test", None, &AtomicBool::new(false),
            crate::remote_audio::MEDIA_IO_TIMEOUT).unwrap();
        (catalog, AudioFile::streaming(remote, ".wav").unwrap(), server)
    }
}

#[cfg(test)]
mod audio_transport_tests {
    use super::*;
    use super::audio_test_fixtures::*;
    use oryva_core::player_state::AudioQuality;
    use std::{io::{BufRead, BufReader}, net::TcpListener};

    #[test]
    fn queued_search_is_reused_cancelled_and_isolated_on_owner_change() {
        let mut catalog = Catalog::new().unwrap();
        let track = recovery_track();
        catalog.allow_soundcloud = false;
        assert!(catalog.start_playback_search(&track).is_none());
        catalog.allow_soundcloud = true;
        catalog.prefetch_playback_search(Some(&track));
        assert!(catalog.next_search.lock().unwrap().is_none());
        let insert = || {
            let (send, rows) = std::sync::mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let job = PlaybackSearch { id: track.id.clone(), query: chart_match::playback_search_query(&track),
                stop: stop.clone(), rows };
            (job, send, stop)
        };
        let (job, send, stop) = insert();
        *catalog.next_search.lock().unwrap() = Some(job);
        catalog.prefetch_playback_search(Some(&track));
        send.send(Ok(vec![track.clone()])).unwrap();
        let job = catalog.next_search.lock().unwrap().take().unwrap();
        assert_eq!(job.finish(&AtomicBool::new(false), None).unwrap()[0].id, track.id);
        assert!(stop.load(Ordering::Relaxed));
        let (job, _send, stop) = insert();
        *catalog.next_search.lock().unwrap() = Some(job);
        let old = catalog.clone();
        catalog.reset_playback_search();
        assert!(stop.load(Ordering::Relaxed));
        assert!(!Arc::ptr_eq(&old.next_search, &catalog.next_search));
        let (job, _send, stop) = insert();
        assert!(job.finish(&AtomicBool::new(true), None).is_err());
        assert!(stop.load(Ordering::Relaxed));
    }

    #[test]
    fn switch_respects_throttling_and_recovers_from_gateway_failure() {
        let (catalog, file, server) = switchable_tone();
        let cancel = AtomicBool::new(false);
        assert!(catalog.switch_stream(&file, 9, &cancel).is_err());
        assert!(catalog.switch_stream(&file, 0, &cancel).err().unwrap().contains("429"));
        let next = catalog.switch_stream(&file, 0, &cancel).unwrap();
        assert_eq!(next.alternatives().next().unwrap().codec, "current");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[3].contains("best"));
    }

    #[test]
    fn primary_selection_probes_recovery_after_repeated_network_failures() {
        let mut state = PlaybackBackoff::default();
        let now = Instant::now();
        let denied = Some("Remote audio range: HTTP 403; Oryva YouTube audio: HTTP 502");
        assert_eq!(state.playback_limit("a", now), None);
        state.observe_track("a", now, denied);
        assert_eq!(state.playback_limit("b", now), Some(Duration::from_secs(6)));
        state.observe_track("b", now, denied);
        assert_eq!(state.playback_limit("c", now), Some(Duration::from_secs(3)));
        assert_eq!(state.playback_limit("d", now + Duration::from_secs(61)), Some(Duration::from_secs(6)));
        assert_eq!(state.playback_limit("e", now + Duration::from_secs(120)), None);
        state.observe_track("c", now + Duration::from_secs(62), None);
        assert_eq!(state.playback_limit("d", now + Duration::from_secs(63)), None);
    }

    #[test]
    fn different_tracks_need_two_combined_failures_before_shortening_the_primary_chain() {
        let mut state = PlaybackBackoff::default();
        let now = Instant::now();
        let denied = Some("Remote audio range: HTTP 403; Oryva YouTube audio: HTTP 502");
        state.observe_track("a", now, denied);
        assert_eq!(state.primary_budget("b", now), None);
        state.observe_track("b", now, Some("HTTP 429"));
        state.observe_track("c", now, denied);
        assert_eq!(state.primary_budget("d", now), None);
        state.observe_track("d", now, denied);
        assert_eq!(state.primary_budget("e", now), Some(Duration::from_secs(3)));
        state.observe_track("e", now + Duration::from_secs(59), denied);
        assert_eq!(state.primary_budget("f", now + Duration::from_secs(60)), None);
        state.observe_track("e", now + Duration::from_secs(60), denied);
        state.observe_track("f", now + Duration::from_secs(61), denied);
        state.observe_track("g", now + Duration::from_secs(62), None);
        assert_eq!(state.primary_budget("h", now + Duration::from_secs(63)), None);
    }

    #[test]
    fn playback_backoff_requires_repeated_failures_expires_and_resets_on_success() {
        let mut state = PlaybackBackoff::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let denied = Some("Remote audio range: HTTP 403; Oryva YouTube audio: HTTP 502");
        state.observe(at(0), denied);
        state.observe(at(91), denied);
        assert!(!state.shortened(at(92)));
        state.observe(at(93), Some("HTTP 429"));
        state.observe(at(94), denied);
        assert!(!state.shortened(at(95)));
        state.observe(at(96), denied);
        assert!(state.shortened(at(97)));
        state.observe(at(150), denied);
        assert!(!state.shortened(at(156)));
        state.observe(at(157), denied);
        assert!(!state.shortened(at(158)));
        state.observe(at(159), denied);
        assert!(state.shortened(at(160)));
        assert!(!state.for_track("other").shortened(at(160)));
        state.observe(at(160), denied);
        state.observe(at(160), denied);
        assert!(state.shortened(at(160)));
        state.observe(at(161), None);
        assert!(!state.shortened(at(162)));
    }

    #[test]
    fn matched_video_keeps_time_for_relay_and_later_candidates() {
        let now = Instant::now();
        let budget = |seconds, candidates, relay| video_attempt_deadline(now,
            now + Duration::from_secs(seconds), candidates, relay) - now;
        assert_eq!(budget(10, 1, true), Duration::from_secs(5));
        assert_eq!(budget(3, 1, true), Duration::from_millis(1500));
        assert_eq!(budget(9, 3, true), Duration::from_secs(3));
        assert_eq!(budget(10, 1, false), Duration::from_secs(10));
    }

    #[test]
    fn relay_retry_checks_the_last_provider_and_preserves_terminal_failures() {
        let failed = |reason| format!("Remote audio range: HTTP 403; Oryva YouTube audio: HTTP 502; Invidious audio: {reason}");
        for reason in ["HTTP 500", "request timed out", "HTTP 503"] {
            assert!(retry_public_relay(&failed(reason)));
        }
        for reason in ["HTTP 403", "HTTP 404", "HTTP 429", "Audio load cancelled", "audio transfer failed (123 bytes received)"] {
            assert!(!retry_public_relay(&failed(reason)));
        }
        assert!(!retry_public_relay("Oryva YouTube audio: HTTP 502"));
        assert!(!retry_public_relay("HTTP 429; Invidious audio: HTTP 500"));
    }

    #[test]
    fn public_relay_starts_before_eof_and_reuses_the_accepted_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (ready, wait) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            for line in BufReader::new(&socket).lines() {
                if line.unwrap().is_empty() { break; }
            }
            let bytes = fixture();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\n\r\n", bytes.len()).unwrap();
            socket.write_all(&bytes[..65_536]).unwrap();
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            socket.write_all(&bytes[65_536..]).unwrap();
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let file = AudioLoad::Playback.public_relay(client, url, || false, None).unwrap();
        let Some(AudioStream::Ranges(remote, ..)) = &file.1 else { panic!("expected stream"); };
        ready.send(()).unwrap();
        let mut bytes = vec![];
        remote.independent_reader().open(Default::default()).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, fixture());
        server.join().unwrap();
    }

    #[test]
    fn relay_transfer_can_outlive_the_header_timeout_while_data_arrives() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bytes = fixture();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\n\r\n", bytes.len()).unwrap();
            for chunk in bytes.chunks(bytes.len().div_ceil(6)) {
                std::thread::sleep(Duration::from_millis(100));
                socket.write_all(chunk).unwrap();
            }
        });
        let client = Client::builder().no_proxy().timeout(Duration::from_millis(400)).build().unwrap();
        let progress = AtomicU8::new(18);
        let result = AudioLoad::Playback.transfer_relay(client.get(url), "fixture", || false, Some(&progress));
        server.join().unwrap();
        assert!(result.is_ok(), "{:?}", result.err());
        assert_eq!(progress.load(Ordering::Relaxed), 89);
    }

    #[test]
    fn interrupted_player_metadata_retries_once_but_respects_rate_limits() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/player", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (status, body) in [(200, "{\"ok\":"), (200, "{\"ok\":true}"), (429, "")] {
                let (mut socket, _) = listener.accept().unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() { break; }
                }
                write!(socket, "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let load = || player_metadata(client.post(&url), &AtomicBool::new(false),
            Instant::now() + Duration::from_secs(3));
        assert_eq!(load().unwrap()["ok"], true);
        assert!(is_rate_limited(&load().unwrap_err()));
        server.join().unwrap();
    }

    #[test]
    fn country_results_fill_gaps_without_reordering_the_chart() {
        let track = |id: usize| Track { id: id.to_string(), duration_ms: 180_000.0, ..Default::default() };
        let mut tracks = Vec::new();
        extend_country(&mut tracks, [track(3), track(2), Track::default(), track(3)]);
        extend_country(&mut tracks, (1..50).map(track));
        assert_eq!(tracks.len(), 25);
        assert_eq!(tracks.iter().take(4).map(|t| t.id.as_str()).collect::<Vec<_>>(), ["3", "2", "1", "4"]);
        assert_eq!(tracks.last().unwrap().id, "25");
    }

    #[test]
    fn rate_limit_does_not_trigger_another_chart_request() {
        let (origin, server) = serve(vec![("429 Too Many Requests", "application/json", vec![])]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        assert!(is_rate_limited(&catalog.apple_feed("ru", 50).unwrap_err()));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn apple_feed_skips_invalid_rows_and_preserves_staleness() {
        let body = br#"{"stale":true,"feed":{"results":[{},null,{"id":"1","name":"Song","artworkUrl100":"https://example.invalid/100x100bb.jpg"},{"id":"1","name":"Duplicate"}]}}"#;
        let (origin, server) = serve(vec![("200 OK", "application/json", body.to_vec())]);
        let feed = load_apple(Client::new().get(origin), 50).unwrap();
        assert!(feed.stale);
        assert_eq!(feed.songs.len(), 1);
        assert!(feed.songs[0].cover.ends_with("/300x300bb.jpg"));
        server.join().unwrap();
    }

    #[test]
    fn relay_retry_uses_only_a_distinct_matching_release_and_stops_on_429() {
        let item = |id: &str, title: &str| serde_json::json!({
            "type":"track", "id":id, "title":title, "durationMs":15000,
            "artists":[{"id":"artist", "name":"Fixture artist"}]
        });
        let search = serde_json::json!({"items":[
            item("youtube:abcdefghijk", "Test tone"),
            item("abcdefghij1", "Test tone (Remix)"),
            item("abcdefghij2", "Test tone"),
            item("abcdefghij3", "Test tone")
        ]});
        let (origin, server) = serve(vec![
            ("200 OK", "application/json", search.to_string().into_bytes()),
            ("502 Bad Gateway", "text/plain", vec![]),
            ("429 Too Many Requests", "text/plain", vec![]),
        ]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let mut target = None;
        let result = catalog.matching_youtube_audio(&recovery_track(), "test tone", AudioQuality::Standard,
            &AtomicBool::new(false), AudioLoad::Playback, Instant::now() + Duration::from_secs(3),
            None, Some(&mut target));
        assert!(is_rate_limited(&result.err().unwrap()));
        assert_eq!(target.as_deref(), Some("abcdefghij2"));
        let requests = server.join().unwrap();
        assert!(requests[1].contains("/stream/abcdefghij2?"));
        assert!(requests[2].contains("/stream/abcdefghij3?"));
    }

    #[test]
    fn foreground_bad_gateway_recovers_after_interrupted_catalog_search() {
        let search = serde_json::json!({"items": [{
            "type":"track", "id":"abcdefghij3", "title":"Test tone", "durationMs":15000,
            "artists":[{"id":"artist", "name":"Fixture artist"}]
        }]});
        let (origin, server) = serve(vec![
            ("502 Bad Gateway", "text/plain", vec![]),
            ("200 OK", "application/json", br#"{"items":["#.to_vec()),
            ("200 OK", "application/json", search.to_string().into_bytes()),
            ("200 OK", "audio/wav", fixture()),
        ]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let (audio, _) = catalog.playable_track_audio_with_progress(&recovery_track(),
            AudioQuality::Standard, &AtomicBool::new(false), &AtomicU8::new(0)).unwrap();
        assert_eq!(std::fs::read(audio.path()).unwrap(), fixture());
        let requests = server.join().unwrap();
        assert_eq!(requests[1], requests[2]);
        assert!(requests[3].contains("/stream/abcdefghij3?itag=140"));
    }

    #[test]
    fn denied_range_and_broken_relay_recover_a_complete_matching_recording() {
        let (catalog, file, server) = denied_stream_and_replacement();
        let Some(AudioStream::Ranges(remote, ..)) = &file.1 else { panic!("expected stream"); };
        let mut bytes = vec![];
        let error = remote.independent_reader().open(Default::default()).read_to_end(&mut bytes).unwrap_err();
        assert!(error.to_string().contains("HTTP 403"));
        assert_eq!(bytes, &fixture()[..65_536]);
        let previous = file.recovery(4_032);
        assert!(AudioLoad::Recovery(&previous).excludes(&catalog.oryva.join("/prefix").unwrap()));
        drop(file);
        let progress = AtomicU8::new(5);
        let (full, quality) = catalog.recover_track_audio_with_progress(&recovery_track(), AudioQuality::High,
            &AtomicBool::new(false), &progress, &previous).unwrap();
        assert!(!full.is_streaming());
        assert_eq!(full.alternate_id().and_then(youtube_video_id), Some("abcdefghij3"));
        assert_eq!(std::fs::read(full.path()).unwrap(), fixture());
        assert_eq!(quality, AudioQuality::Standard);
        assert_eq!(progress.load(Ordering::Relaxed), 89);
        assert!(previous.take_progress());
        assert!(!previous.take_progress());
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("GET /prefix "));
        assert!(requests[1].starts_with("GET /prefix "));
        assert!(requests[2].contains("/stream/abcdefghijk?itag=140"));
        assert!(requests[3].contains("/v1/search?q=fixture+artist+test+tone&type=track"));
        assert!(requests[4].contains("/stream/abcdefghij3?itag=140"));
    }

    #[test]
    fn public_profiles_include_the_ios_direct_audio_client() {
        let ios = YOUTUBE_AUDIO_PROFILES.iter().find(|p| p.name == "IOS").expect("IOS profile");
        assert_eq!((ios.version, ios.header_id, ios.origin), ("20.10.4", "5", "https://www.youtube.com"));
        assert!(ios.user_agent.starts_with("com.google.ios.youtube/20.10.4 "));
        assert_eq!(YOUTUBE_AUDIO_PROFILES.len(), 3);
    }

    #[test]
    fn refused_link_refresh_only_runs_once_for_primary_playback_with_ok_metadata() {
        let n = YOUTUBE_AUDIO_PROFILES.len();
        let budget = |mode, limit, offset, ok, denied| profile_budget(mode, limit, offset, Duration::from_secs(9), ok, denied);
        assert_eq!(budget(AudioLoad::Playback, None, 0, true, true), Duration::from_secs(3));
        assert_eq!(budget(AudioLoad::Playback, None, 1, true, true), Duration::from_secs(2));
        assert_eq!(budget(AudioLoad::Download, None, n - 1, true, true), Duration::from_secs(9));
        assert_eq!(budget(AudioLoad::Playback, None, n, true, true), Duration::from_secs(3));
        assert_eq!(profile_budget(AudioLoad::Playback, None, n, Duration::from_millis(70), true, true), Duration::from_millis(70));
        assert!(budget(AudioLoad::Playback, None, n + 1, true, true).is_zero());
        assert!(budget(AudioLoad::Playback, None, n, false, true).is_zero());
        assert!(budget(AudioLoad::Playback, None, n, true, false).is_zero());
        assert!(budget(AudioLoad::Playback, Some(Instant::now()), n, true, true).is_zero());
        assert!(budget(AudioLoad::Prefetch, None, n, true, true).is_zero());
        assert!(budget(AudioLoad::Download, None, n, true, true).is_zero());
    }

    #[test]
    fn soundcloud_original_can_use_an_exact_music_release() {
        let mut track = recovery_track();
        track.id = "sc:123".into();
        let mut remix = recovery_track();
        remix.title.push_str(" (Remix)");
        remix.id = "yt:abcdefghij2".into();
        let releases = youtube_releases(&track, vec![remix, recovery_track()], &Default::default());
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].id, "yt:abcdefghijk");
    }

    #[test]
    fn fourth_release_is_tried_after_three_missing_streams() {
        let items = ["abcdefghij1","abcdefghij2","abcdefghij3","abcdefghij4"].map(|id|
            serde_json::json!({"type":"track", "id":id, "title":"Test tone", "durationMs":15_000,
                "artists":[{"id":"artist","name":"Fixture artist"}]}));
        let (origin, server) = serve(vec![
            ("403 Forbidden","text/plain",vec![]),
            ("200 OK","application/json",serde_json::json!({"items":items}).to_string().into_bytes()),
            ("502 Bad Gateway","text/plain",vec![]),
            ("502 Bad Gateway","text/plain",vec![]),
            ("502 Bad Gateway","text/plain",vec![]),
            ("200 OK","audio/wav",fixture()),
        ]);
        let source = recovery_track();
        let catalog = Catalog::with_origin(&origin).unwrap();
        let (audio,_) = catalog.playable_track_audio_with_quality(&source,AudioQuality::Standard,&AtomicBool::new(false)).unwrap();
        assert_eq!(audio.alternate_id(), Some("yt:abcdefghij4"));
        assert_eq!(source.id,"yt:abcdefghijk");
        assert_eq!(server.join().unwrap().len(),6);
        assert_eq!(catalog.alternatives.get(&source).unwrap().id,"yt:abcdefghij4");
        catalog.clear_alternatives();
        assert!(catalog.alternatives.get(&source).is_none());
    }

    #[test]
    fn alternate_release_continues_after_a_failed_first_match() {
        let items = ["abcdefghij4", "abcdefghij5"].map(|id|
            serde_json::json!({"type":"track", "id":id, "title":"Test tone", "durationMs":15_000,
                "artists":[{"id":"artist","name":"Fixture artist"}]}));
        let search = serde_json::json!({"items": items});
        let (origin, server) = serve(vec![
            ("403 Forbidden", "text/plain", vec![]),
            ("200 OK", "application/json", search.to_string().into_bytes()),
            ("502 Bad Gateway", "text/plain", vec![]),
            ("200 OK", "audio/wav", fixture()),
        ]);
        let track = recovery_track();
        let catalog = Catalog::with_origin(&origin).unwrap();
        let (audio, _) = catalog.playable_track_audio_with_quality(&track,
            AudioQuality::Standard, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(audio.path()).unwrap(), fixture());
        let requests = server.join().unwrap();
        assert!(requests[2].contains("/stream/abcdefghij4?"));
        assert!(requests[3].contains("/stream/abcdefghij5?"));
        assert_eq!(track.id, "yt:abcdefghijk");
    }

    #[test]
    fn initial_forbidden_media_can_use_a_matching_release_without_cold_discovery() {
        let search = serde_json::json!({"items": [{
            "type": "track", "id": "abcdefghij4", "title": "Test tone", "durationMs": 15_000,
            "artists": [{"id":"artist", "name":"Fixture artist"}]
        }]});
        let (origin, server) = serve(vec![
            ("403 Forbidden", "text/plain", vec![]),
            ("200 OK", "application/json", search.to_string().into_bytes()),
            ("200 OK", "audio/wav", fixture()),
        ]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let (audio, _) = catalog.playable_track_audio_with_quality(&recovery_track(),
            AudioQuality::Standard, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(audio.path()).unwrap(), fixture());
        let requests = server.join().unwrap();
        assert!(requests[1].contains("/v1/search?"));
        assert!(requests[2].contains("/stream/abcdefghij4?itag=140"));
    }

    #[test]
    fn recovery_rejects_a_decodable_prefix_disguised_as_a_complete_file() {
        let bytes = fixture();
        let (origin, server) = serve(vec![("200 OK", "audio/wav", bytes[..65_536].to_vec())]);
        let request = Client::builder().no_proxy().build().unwrap().get(&origin);
        let previous = AudioRecovery { position_ms: 5_000, ..Default::default() };
        let error = AudioLoad::Recovery(&previous).transfer_audio(request, ".wav", "test", MEDIA_IO_TIMEOUT, Some(bytes.len() as u64),
            || false, None).err().unwrap();
        assert_eq!(error, "test: audio size mismatch");
        server.join().unwrap();

        // A relay may not supply the original provider's size. Its short
        // response must still be rejected if the resume point is missing.
        let (origin, server) = serve(vec![("200 OK", "audio/wav", bytes[..65_536].to_vec())]);
        let request = Client::builder().no_proxy().build().unwrap().get(&origin);
        let error = AudioLoad::Recovery(&previous).transfer_audio(request, ".wav", "test", MEDIA_IO_TIMEOUT,
            None, || false, None).err().unwrap();
        assert!(error.starts_with("test: invalid audio:"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn recovery_stops_on_rate_limit_during_relay_or_catalog_search() {
        for search in [false, true] {
            let mut replies = Vec::new();
            if search { replies.push(("502 Bad Gateway", "text/plain", vec![])); }
            replies.push(("429 Too Many Requests", "text/plain", vec![]));
            let (origin, server) = serve(replies);
            let catalog = Catalog::with_origin(&origin).unwrap();
            let retrieve = |cancelled| catalog.recover_track_audio_with_progress(&recovery_track(),
                AudioQuality::Standard, &AtomicBool::new(cancelled), &AtomicU8::new(0), &AudioRecovery::default());
            assert_eq!(retrieve(true).err().unwrap(), "Audio load cancelled");
            assert!(is_rate_limited(&retrieve(false).err().unwrap()));
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), 1 + usize::from(search));
            if search { assert!(requests[1].contains("/v1/search?")); }
        }
    }

    #[test]
    fn recovery_excludes_refused_sources_and_accepts_only_supported_opus_containers() {
        let url = "https://bucket.r2.cloudflarestorage.com/audio?fixture=1";
        let previous = AudioRecovery { refused: Some(Url::parse(url).unwrap()), ..Default::default() };
        let stream = crate::account::LinerAudioStream {
            url: url.into(), mime_type: "audio/webm".into(), codec: Some("opus".into()), size: 100,
        };
        let catalog = Catalog::with_origin("http://127.0.0.1:1").unwrap();
        let error = catalog.recover_liner_audio(&stream, 15_000., &AtomicBool::new(false),
            &AtomicU8::new(0), &previous).err().unwrap();
        assert_eq!(error, "Oryva server returned the refused audio source");
        assert_eq!(liner_audio_suffix("audio/webm; codecs=\"opus\"", None), Some(".webm"));
        assert_eq!(liner_audio_suffix("audio/ogg", Some("Opus")), Some(".ogg"));
        assert_eq!(liner_audio_suffix("audio/ogg; codecs=vorbis", None), Some(".ogg"));
        assert_eq!(liner_audio_suffix("audio/webm; codecs=vorbis", Some("opus")), None);
        assert_eq!(liner_audio_suffix("audio/webm; codecs=opus", Some("vorbis")), None);
        assert_eq!(liner_audio_suffix("audio/webm", None), None);
        assert_eq!(liner_audio_suffix("audio/mp4; codecs=opus", None), None);
    }

    #[test]
    #[ignore = "requires a configured output device (CI uses ALSA null)"]
    fn actual_output_transport_resumes_after_denied_range_and_failed_relay() {
        use crate::streaming::StreamingPlayer;
        let (catalog, file, server) = denied_stream_and_replacement();
        let mut player = StreamingPlayer::new().unwrap();
        player.prepare_audio_file_at(&file, 0).unwrap();
        player.play();
        let deadline = Instant::now() + Duration::from_secs(8);
        while player.is_playing() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(player.failed() && player.needs_source_refresh() && player.range_denied());
        let at = player.position().as_millis() as u64;
        assert!(at > 0 && at < 5_000 && player.submitted_ms() > 0);
        let previous = file.recovery(at);
        drop(player);
        drop(file);
        let (complete, _) = catalog.recover_track_audio_with_progress(&recovery_track(),
            AudioQuality::Standard, &AtomicBool::new(false), &AtomicU8::new(5), &previous).unwrap();
        assert_eq!(server.join().unwrap().len(), 5);
        let mut player = StreamingPlayer::new().unwrap();
        player.prepare_audio_file_at(&complete, at).unwrap();
        assert_eq!(player.position().as_millis() as u64, at);
        assert_eq!(player.submitted_ms(), 0);
        player.play();
        let deadline = Instant::now() + Duration::from_secs(5);
        while player.submitted_ms() < 400 && player.is_playing() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(player.is_playing() && player.submitted_ms() >= 400);
        assert!(player.position().as_millis() as u64 >= at + 400);
        println!("HTTP_AUDIO_RECOVERY_OK range=403 relay=502 resume_ms={at} pcm=true");
    }

    #[test]
    fn unavailable_video_uses_distinct_matching_releases_only() {
        let song = |id: &str| Track {
            id: id.into(), title: "Song".into(), artists: "Artist".into(), duration_ms: 180_000.,
            ..Default::default()
        };
        let source = song("yt:abcdefghijk");
        assert_eq!(original_video_duration(&source.id, &[song("abcdefghij1")]), None);
        assert_eq!(original_video_duration(&source.id, &[song("abcdefghijk")]), Some(180_000.));
        let candidates = vec![
            song("abcdefghijk"), song("youtube:abcdefghijk"), song("sc:123"),
            song("yt:abcdefghij1"), song("abcdefghij1"), song("abcdefghij2"),
            Track { title: "Song (Remix)".into(), ..song("abcdefghij3") },
        ];
        let releases = youtube_releases(&source, candidates.clone(), &Default::default());
        assert_eq!(releases.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["yt:abcdefghij1", "yt:abcdefghij2"]);
        let tried = [releases[0].id.clone()].into_iter().collect();
        let rest = youtube_releases(&source, candidates, &tried);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, "yt:abcdefghij2");
        let numeric = youtube_releases(&source, vec![song("youtube:12345678901")], &tried);
        assert_eq!(youtube_video_id(&numeric[0].id), Some("12345678901"));
        assert!(!youtube_unplayable("YouTube direct player: LOGIN_REQUIRED"));
    }

    #[test]
    fn authenticated_media_urls_are_limited_to_known_https_services() {
        for allowed in ["https://bucket.r2.cloudflarestorage.com/audio?fixture=1", "https://lane-app.site/media"] {
            assert!(liner_media_url(&Url::parse(allowed).unwrap()));
        }
        for blocked in ["http://bucket.r2.cloudflarestorage.com/audio", "https://r2.cloudflarestorage.com.evil.invalid/audio", "https://user@lane-app.site/audio", "https://127.0.0.1/audio"] {
            assert!(!liner_media_url(&Url::parse(blocked).unwrap()));
        }
        assert_eq!(youtube_video_id("yt:abcdefghijk"), Some("abcdefghijk"));
        assert_eq!(youtube_video_id("12345678901"), None);
    }

    #[test]
    fn source_ids_are_validated_without_reinterpreting_explicit_provider() {
        for id in ["abcdefghijk", "yt:abcdefghijk", "youtube:abcdefghijk", "yt:12345678901"] {
            assert!(matches!(audio_source_id(id), Some(AudioSourceId::YouTube(_))));
        }
        assert_eq!(audio_source_id("12345678901"), Some(AudioSourceId::SoundCloud("12345678901")));
        assert_eq!(audio_source_id("soundcloud:tracks:123"), Some(AudioSourceId::SoundCloud("123")));
        assert_eq!(audio_source_id("au:abc_123"), Some(AudioSourceId::Audius("abc_123")));
        assert_eq!(audio_source_id("el:123"), Some(AudioSourceId::Element(123)));
        for id in ["el:","el:0","el:-1","el:abc","el:01","el:1/2","el:99999999999999999999"] {
            assert_eq!(audio_source_id(id),None);
        }
        assert_eq!(youtube_video_id("el:12345678"),None);
        for id in ["", "yt:short", "au:../x", "sc:bad", "local:abcdefghijk", "https://example.com/x"] {
            assert_eq!(audio_source_id(id), None);
        }
    }

    #[test]
    fn comparable_opus_wins_over_higher_aac_but_manual_and_decoder_limits_apply() {
        let mut body = serde_json::json!({
            "playabilityStatus":{"status":"OK"},
            "streamingData":{"adaptiveFormats":[
                {"itag":141,"mimeType":"audio/mp4","bitrate":140000,"url":"https://rr1.googlevideo.com/videoplayback"},
                {"itag":251,"mimeType":"audio/webm; codecs=\"opus\"","averageBitrate":128000,"bitrate":155000,"url":"https://rr2.googlevideo.com/videoplayback"},
                {"itag":139,"mimeType":"audio/mp4","url":"https://rr3.googlevideo.com/videoplayback"}
            ]}
        });
        let best = direct_audio_formats(&body, AudioQuality::High).next().unwrap().info;
        assert_eq!((best.id, best.declared_kbps, best.kbps), (251,155,128));
        let low = direct_audio_formats(&body, AudioQuality::Low).next().unwrap().info;
        assert_eq!((low.id, low.kbps), (139,0));
        body["streamingData"]["adaptiveFormats"][1]["audioChannels"] = serde_json::json!(6);
        assert_eq!(direct_audio_formats(&body, AudioQuality::High).next().unwrap().info.id, 141);
    }

    #[test]
    fn prefers_reported_320_and_falls_back_to_highest_available_rate() {
        let mut body = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": { "adaptiveFormats": [
                { "itag": 141, "mimeType": "audio/mp4", "averageBitrate": 256000, "url": "https://rr1.googlevideo.com/videoplayback" },
                { "itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "averageBitrate": 320000, "url": "https://rr2.googlevideo.com/videoplayback" }
            ]}
        });
        let preferred = direct_audio_formats(&body, AudioQuality::Kbps320).next().unwrap();
        assert_eq!((preferred.info.codec.as_str(), preferred.info.kbps), ("Opus", 320));
        assert_eq!(preferred.quality, AudioQuality::Kbps320);
        body["streamingData"]["adaptiveFormats"][1]["averageBitrate"] = serde_json::json!(128000);
        let fallback = direct_audio_formats(&body, AudioQuality::Kbps320).next().unwrap();
        assert_eq!((fallback.info.codec.as_str(), fallback.info.kbps), ("AAC", 256));
        assert_eq!(fallback.quality, AudioQuality::High);
    }

    #[test]
    fn account_format_fallback_only_retries_incompatible_media() {
        let body = serde_json::json!({"playabilityStatus":{"status":"OK"}, "streamingData":{"adaptiveFormats":[
            {"itag":140,"mimeType":"audio/mp4","url":"https://rr1.googlevideo.com/videoplayback"},
            {"itag":139,"mimeType":"audio/mp4","url":"https://rr2.googlevideo.com/videoplayback"}
        ]}});
        let mut choices: Vec<_> = direct_audio_formats(&body, AudioQuality::Standard).collect();
        let cancel = AtomicBool::new(false);
        for error in ["HTTP 403", "HTTP 429", "Audio load cancelled", "Remote audio probe timed out"] {
            assert_eq!(probe_compatible(&mut choices, &cancel, |c| {
                assert_eq!(c.info.id, 140);
                Err::<(), _>(error.to_owned())
            }), Err(error.to_owned()));
        }
        let result = probe_compatible(&mut choices, &cancel, |c| {
            if c.info.id == 140 { Err("Remote audio size is unsupported".into()) } else { Ok(c.info.id) }
        });
        assert_eq!(result, Ok(139));
        assert_eq!(choices[0].info.id, 139);
    }

    #[test]
    fn direct_aac_selection_respects_quality_and_rejects_untrusted_media() {
        use oryva_core::player_state::AudioQuality;
        let mut body = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": { "adaptiveFormats": [
                { "itag": 141, "mimeType": "audio/mp4", "url": "https://googlevideo.com.evil.invalid/videoplayback" },
                { "itag": 141, "mimeType": "audio/mp4", "signatureCipher": "not-a-direct-url" },
                { "itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "url": "https://rr1.googlevideo.com/videoplayback?fixture=1" },
                { "itag": 139, "mimeType": "audio/mp4", "url": "https://rr2.googlevideo.com/videoplayback?fixture=2" },
                { "itag": 251, "mimeType": "audio/webm", "url": "https://rr3.googlevideo.com/videoplayback" }
            ]}
        });
        let DirectAudio { url, quality, suffix, .. } = direct_audio_formats(&body, AudioQuality::High).next().unwrap();
        assert_eq!(suffix, ".m4a");
        assert_eq!(quality, AudioQuality::Standard);
        assert_eq!(url.host_str(), Some("rr1.googlevideo.com"));
        let choices = stream_choices(&body, AudioQuality::Lossless, "test", &url);
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].quality, AudioQuality::Standard);
        assert_eq!(choices[1].quality, AudioQuality::Low);
        assert!(choices.iter().all(|c| c.info.codec == "AAC"));
        assert_eq!(direct_audio_formats(&body, AudioQuality::Low).next().unwrap().quality, AudioQuality::Low);
        let formats = body["streamingData"]["adaptiveFormats"].as_array_mut().unwrap();
        formats.drain(..4);
        assert!(direct_audio_formats(&body, AudioQuality::High).next().is_none());
        body["streamingData"]["adaptiveFormats"][0]["mimeType"] = serde_json::json!("audio/webm; codecs=\"opus\"");
        assert_eq!(direct_audio_formats(&body, AudioQuality::High).next().unwrap().suffix, ".webm");
        body["playabilityStatus"]["status"] = serde_json::json!("LOGIN_REQUIRED");
        assert!(direct_audio_formats(&body, AudioQuality::Standard).next().is_none());
        for raw in [
            "http://rr1.googlevideo.com/videoplayback",
            "https://user@rr1.googlevideo.com/videoplayback",
            "https://rr1.googlevideo.com:8443/videoplayback",
            "https://rr1.googlevideo.com/other",
        ] {
            assert!(!youtube_media_url(&Url::parse(raw).unwrap()));
        }
    }

    #[test]
    fn loading_progress_is_monotonic_and_bounded() {
        let progress = AtomicU8::new(0);
        report_load_progress(Some(&progress), 15);
        report_load_progress(Some(&progress), 8);
        assert_eq!(progress.load(Ordering::Relaxed), 15);
        report_load_progress(Some(&progress), 100);
        assert_eq!(progress.load(Ordering::Relaxed), 99);
        report_load_progress(None, 50);

        let transfer = AtomicU8::new(0);
        report_transfer_progress(Some(&transfer), 50, Some(100));
        assert_eq!(transfer.load(Ordering::Relaxed), 50);
        report_transfer_progress(Some(&transfer), 100, Some(100));
        assert_eq!(transfer.load(Ordering::Relaxed), 85);
        report_transfer_progress(Some(&transfer), 200, Some(100));
        assert_eq!(transfer.load(Ordering::Relaxed), 85);
        let unknown = AtomicU8::new(0);
        report_transfer_progress(Some(&unknown), 0, None);
        assert_eq!(unknown.load(Ordering::Relaxed), 15);
        report_transfer_progress(Some(&unknown), 64 * 1024 * 65, None);
        assert_eq!(unknown.load(Ordering::Relaxed), 80);
    }

    #[test]
    fn corrupt_preferred_response_falls_back_to_valid_audio_and_actual_quality() {
        let bytes = fixture();
        let (origin, server) = serve(vec![
            ("200 OK", "audio/mp4", b"<html>not audio</html>".to_vec()),
            ("200 OK", "Audio/WAV; charset=binary", bytes.clone()),
        ]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let (file, quality) = catalog.download_audio_with_quality("yt:abcdefghijk", AudioQuality::Low, &AtomicBool::new(false)).unwrap();
        assert_eq!(quality, AudioQuality::Standard);
        assert_eq!(std::fs::read(file.path()).unwrap(), bytes);
        let requests = server.join().unwrap();
        assert!(requests[0].contains("/v1/public/youtube/stream/abcdefghijk?itag=139"));
        assert!(requests[1].contains("/v1/public/youtube/stream/abcdefghijk?itag=140"));
    }

    #[test]
    fn guest_context_and_player_summary_are_bounded_and_do_not_expose_urls() {
        let visitor = "CgsABCDEFGHIJKLMNOPQRSTUV1234567890%3D";
        assert_eq!(parse_youtube_visitor(&format!(")]}}'\n[\"{visitor}\"]")).as_deref(), Some(visitor));
        assert!(parse_youtube_visitor("invalid guest bootstrap").is_none());
        let body = serde_json::json!({
            "playabilityStatus": { "status": "LOGIN_REQUIRED" },
            "streamingData": { "adaptiveFormats": [
                {"itag": 140, "mimeType": "audio/mp4", "signatureCipher": "private-fixture"},
                {"itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "url": "https://rr1.googlevideo.com/videoplayback"}
            ]}
        });
        let summary = youtube_player_summary(&body);
        assert_eq!(summary.status, "LOGIN_REQUIRED");
        assert_eq!(summary.itags, vec![140, 251]);
        assert_eq!(summary.aac_cipher, 1);
        assert_eq!(summary.opus_direct, 1);
        assert!(direct_audio_formats(&body, AudioQuality::Standard).next().is_none());
    }

    #[test]
    fn generic_unavailability_keeps_more_specific_reasons_and_allows_ordinary_matching() {
        let mut body = serde_json::json!({"playabilityStatus":{"status":"UNPLAYABLE","reason":"Видео недоступно."}});
        let summary = youtube_player_summary(&body);
        assert_eq!(summary.reason, "unavailable");
        assert_eq!(summary.audio_count, 0);
        assert!(summary.check_video(&body, "VjOnXyx6Y04", "test").is_ok());
        body["playabilityStatus"]["messages"] = serde_json::json!(["This video is not available in your country."]);
        assert_eq!(player_reason(&body), "region");
        body["playabilityStatus"] = serde_json::json!({"reason":"Video unavailable"});
        assert_eq!(player_reason(&body), "unavailable");
        body["playabilityStatus"] = serde_json::json!({"reason":"Видео недоступно. private-fixture"});
        assert_eq!(player_reason(&body), "unknown");
    }

    #[test]
    fn player_reason_filters_nested_text_and_rejects_mismatched_ids() {
        let body = serde_json::json!({
            "videoDetails": {"videoId":"private-fixture"},
            "playabilityStatus": {"status":"UNPLAYABLE", "errorScreen":{"playerErrorMessageRenderer":{
                "subreason":{"runs":[{"text":"Недоступно в вашей стране private-fixture"}]}
            }}}
        });
        let summary = youtube_player_summary(&body);
        assert_eq!(summary.reason, "region");
        assert_eq!(summary.check_video(&body, "VjOnXyx6Y04", "test").unwrap_err(), "YouTube player: video ID mismatch");
        assert!(playback_restricted(&summary.check_video(&body, "private-fixture", "test").unwrap_err()));
        let protected = serde_json::json!({"playabilityStatus":{"status":"OK"},
            "streamingData":{"adaptiveFormats":[{"mimeType":"audio/mp4","drmFamilies":["test"]}]}});
        assert!(youtube_player_summary(&protected).check_video(&protected, "id", "test").unwrap_err().contains("reason=drm"));
    }

    #[test]
    fn account_reload_requires_fresh_context_and_the_same_unrestricted_video() {
        let visitor = "CgsABCDEFGHIJKLMNOPQRSTUV1234567890%3D";
        let mut body = serde_json::json!({
            "responseContext":{"visitorData":visitor},
            "videoDetails":{"videoId":"abcdefghijk"},
            "playabilityStatus":{"status":"UNPLAYABLE","reason":"Please reload the page."}
        });
        let last = Mutex::new(None);
        assert_eq!(account_reload_visitor(&body, "abcdefghijk", &last), Ok(visitor));
        assert_eq!(account_reload_visitor(&body, "abcdefghijk", &last), Err("cooldown"));
        assert_eq!(account_reload_visitor(&body, "abcdefghij2", &last), Err("ineligible"));
        body["playabilityStatus"]["messages"] = serde_json::json!(["Private video"]);
        assert_eq!(account_reload_visitor(&body, "abcdefghijk", &last), Err("ineligible"));
        body["playabilityStatus"]["messages"] = serde_json::json!([]);
        body["responseContext"]["visitorData"] = serde_json::json!(format!("{visitor}\r\nbad"));
        assert_eq!(account_reload_visitor(&body, "abcdefghijk", &last), Err("invalid_context"));
        body["responseContext"] = serde_json::json!({});
        assert_eq!(account_reload_visitor(&body, "abcdefghijk", &last), Err("missing_context"));
    }

    #[test]
    fn account_player_retries_transport_failure_once_only_while_active() {
        let stop = AtomicBool::new(false);
        let timeout = || Err("YouTube account player: request timed out".to_string());
        assert_eq!(account_player_request(&stop, timeout, Some(|| Ok(1))), Ok(1));
        for error in ["YouTube account player: HTTP 429", "YouTube account player: HTTP 403"] {
            assert_eq!(account_player_request(&stop, || Err::<u8, _>(error.into()), Some(|| panic!())), Err(error.into()));
        }
        stop.store(true, Ordering::Relaxed);
        assert_eq!(account_player_request(&stop, timeout, Some(|| panic!())), Err("Audio load cancelled".into()));
    }

    #[test]
    fn account_player_preserves_status_without_private_response_data() {
        let catalog = Catalog::with_origin("http://127.0.0.1:1").unwrap();
        for (status, expected) in [("LOGIN_REQUIRED", "LOGIN_REQUIRED"), ("UNPLAYABLE", "UNPLAYABLE"),
            ("OK", "OK"), ("private-fixture", "UNKNOWN")] {
            let body = serde_json::json!({
                "playabilityStatus": {"status": status, "reason": "private-fixture"},
                "streamingData": {"adaptiveFormats": [{"itag": 140, "mimeType": "audio/mp4",
                    "signatureCipher": "private-fixture"}]}
            });
            let error = catalog.probe_account_audio(&body, "VjOnXyx6Y04", "test", "test", AudioQuality::Standard,
                &AtomicBool::new(false), None, None).err().unwrap();
            assert!(error.starts_with(&format!("YouTube account player: {expected} ")));
            assert!(!error.contains("private-fixture"));
        }
    }

    #[test]
    fn original_relay_uses_primary_after_legacy_404_only() {
        let catalog = Catalog::with_origin(ORYVA_API).unwrap();
        let hosts: Vec<_> = catalog.audio_relays().map(|u| u.as_str().trim_end_matches('/').to_owned()).collect();
        assert_eq!(hosts, [ORYVA_PUBLIC_API, ORYVA_API]);
        let (legacy, first) = serve(vec![
            ("404 Not Found", "text/plain", vec![]),
            ("429 Too Many Requests", "text/plain", vec![]),
            ("403 Forbidden", "text/plain", vec![]),
        ]);
        let (primary, second) = serve(vec![("200 OK", "audio/wav", fixture())]);
        assert_eq!(Catalog::with_origin(&legacy).unwrap().audio_relays().count(), 1);
        let play = || AudioLoad::Playback.original_from_relays(
            [&legacy, &primary].into_iter().map(|s| Url::parse(s).unwrap()), "VjOnXyx6Y04",
            Instant::now() + Duration::from_secs(5), &AtomicBool::new(false), None);
        let (file, quality) = play().unwrap();
        assert_eq!(quality, AudioQuality::Standard);
        assert!(file.alternate_id().is_none());
        assert_eq!(std::fs::read(file.path()).unwrap(), fixture());
        assert!(is_rate_limited(&play().err().unwrap()));
        assert_eq!(play().err().unwrap(), "Oryva YouTube audio: HTTP 403");
        let requests = first.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(second.join().unwrap(), requests[..1]);
        assert!(requests[0].starts_with("GET /v1/public/youtube/stream/VjOnXyx6Y04?itag=140 "));
    }

    #[test]
    fn music_reload_tries_the_original_once_and_preserves_rate_limits() {
        let reply = serde_json::json!({"videoDetails":{"videoId":"VjOnXyx6Y04"},
            "playabilityStatus":{"status":"UNPLAYABLE","reason":"Необходимо перезагрузить страницу."}});
        let miss = ("200 OK", "application/json", serde_json::json!({"videoDetails":{"videoId":"VjOnXyx6Y04"},
            "playabilityStatus":{"status":"UNPLAYABLE","reason":"Видео недоступно."}}).to_string().into_bytes());
        let (origin, server) = serve(vec![
            miss.clone(), miss.clone(), miss.clone(),
            ("200 OK", "application/json", reply.to_string().into_bytes()),
            ("200 OK", "audio/wav", fixture()),
            miss.clone(), miss.clone(), miss,
            ("200 OK", "application/json", reply.to_string().into_bytes()),
            ("429 Too Many Requests", "text/plain", vec![]),
        ]);
        let catalog = Catalog::with_origin(&format!("{origin}/fixture-player")).unwrap();
        catalog.youtube_visitor.lock().unwrap().expires = Some(Instant::now() + Duration::from_secs(60));
        let track = Track { id: "yt:VjOnXyx6Y04".into(), ..recovery_track() };
        let play = |mode| catalog.retrieve_track_audio(&track, AudioQuality::Lossless, &AtomicBool::new(false), mode, None);
        let (file, quality) = play(AudioLoad::Playback).unwrap();
        assert_eq!(quality, AudioQuality::Standard);
        assert_eq!(file.alternate_id(), None);
        assert_eq!(std::fs::read(file.path()).unwrap(), fixture());
        let previous = file.recovery(100);
        assert!(is_rate_limited(&play(AudioLoad::Recovery(&previous)).err().unwrap()));
        for batch in server.join().unwrap().chunks_exact(5) {
            assert!(batch[..4].iter().all(|request| request.starts_with("POST /fixture-player/youtubei/v1/player")));
            assert!(batch[4].starts_with("GET /v1/public/youtube/stream/VjOnXyx6Y04?itag=140 "));
        }
    }

    #[test]
    fn music_restrictions_and_mismatched_ids_never_request_media() {
        let (origin, server) = serve(["LOGIN_REQUIRED", "AGE_CHECK_REQUIRED", "UNPLAYABLE"].map(|status| {
            let id = if status == "UNPLAYABLE" { "abcdefghijk" } else { "VjOnXyx6Y04" };
            ("200 OK", "application/json", serde_json::json!({"videoDetails":{"videoId":id},
                "playabilityStatus":{"status":status,"reason":"Видео недоступно."}}).to_string().into_bytes())
        }).to_vec());
        let catalog = Catalog::with_origin(&format!("{origin}/fixture-player")).unwrap();
        for _ in 0..3 {
            let error = catalog.original_music_audio("VjOnXyx6Y04", AudioQuality::Standard,
                &AtomicBool::new(false), AudioLoad::Playback, Instant::now() + Duration::from_secs(5), None).err().unwrap();
            assert!(playback_restricted(&error), "{error}");
        }
        assert!(server.join().unwrap().iter().all(|r| r.starts_with("POST ")));
    }

    #[test]
    fn high_quality_relay_uses_supported_aac_and_reports_actual_quality() {
        use oryva_core::player_state::AudioQuality;
        let (origin, server) = serve(vec![("200 OK", "audio/wav", fixture())]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let (_, actual) = catalog.download_audio_with_quality("yt:abcdefghijk", AudioQuality::High, &AtomicBool::new(false)).unwrap();
        assert_eq!(actual, AudioQuality::Standard);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("itag=140"));
    }

    #[test]
    fn rate_limit_stops_quality_and_provider_fallback() {
        let (origin, server) = serve(vec![("429 Too Many Requests", "text/plain", Vec::new())]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let track = Track { id: "yt:abcdefghijk".into(), title: "Synthetic title".into(),
            artists: "Synthetic artist".into(), duration_ms: 60_000.0, ..Default::default() };
        let error = catalog.download_track_audio_with_quality(&track, AudioQuality::High, &AtomicBool::new(false)).err().unwrap();
        assert!(is_rate_limited(&error));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    #[ignore = "requires a configured output device (CI uses ALSA null)"]
    fn actual_output_transport_http_cache_and_playback() {
        use crate::{audio_cache::AudioCache, streaming::StreamingPlayer};
        let profile = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(profile.path(), "synthetic-account", 1024 * 1024);
        let id = "yt:abcdefghijk";
        let bytes = fixture();
        let (origin, server) = serve(vec![("200 OK", "audio/wav", bytes.clone())]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        let (downloaded, quality) = catalog.download_audio_with_quality(id, AudioQuality::Standard, &AtomicBool::new(false)).unwrap();
        assert_eq!(quality, AudioQuality::Standard);
        assert_eq!(server.join().unwrap().len(), 1);
        cache.put(id, quality, &downloaded, cache.generation()).unwrap();
        let mut audio = StreamingPlayer::new().unwrap();
        audio.play_file(downloaded.path()).unwrap();
        let wait_pcm = |audio: &StreamingPlayer| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while audio.submitted_ms() < 400 && !audio.failed() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(audio.is_playing() && audio.submitted_ms() >= 400, "no PCM from fixture");
        };
        wait_pcm(&audio);
        // Keep the source alive until the first stream has stopped.
        drop(audio);
        drop(downloaded);
        let cached = cache.get_playable(id, quality).unwrap();
        assert_eq!(std::fs::read(cached.path()).unwrap(), bytes);
        let mut audio = StreamingPlayer::new().unwrap();
        audio.play_file(cached.path()).unwrap();
        wait_pcm(&audio);
        println!("HTTP_AUDIO_TRANSPORT_OK download=true cache=true pcm=true");
    }

    #[test]
    fn rejects_partial_media_and_cancelled_requests() {
        let (origin, server) = serve(vec![("206 Partial Content", "audio/wav", fixture()[..44].to_vec())]);
        let catalog = Catalog::with_origin(&origin).unwrap();
        assert!(catalog.save_audio(catalog.client.get(&origin), ".wav", "fixture", || false).is_err());
        assert_eq!(server.join().unwrap().len(), 1);
        // No server is listening now; cancellation must happen before I/O.
        assert_eq!(catalog.save_audio(catalog.client.get(&origin), ".wav", "fixture", || true).err().as_deref(), Some("Audio load cancelled"));
    }
}

#[cfg(test)]
mod chart_tests {
    use super::*;
    #[test]
    fn original_chart_windows_and_statistics() {
        assert_eq!(ChartWindow::Week.parameter(), "7d");
        assert_eq!(ChartWindow::AllTime.parameter(), "all");
        let response: ChartResponse = serde_json::from_str(r#"{"items":[{"track":{"id":"track-id","title":"A","artists":[],"durationMs":180000},"playCount":42,"playedDurationMs":120000},{"track":{"id":"other","title":"B","artists":[],"durationMs":1000},"playCount":1}]}"#).unwrap();
        assert_eq!(response.items[0].play_count, 42.0);
        assert_eq!(response.items[0].played_duration_ms, Some(120000.0));
        assert_eq!(response.items[1].played_duration_ms, None);
    }
}

#[cfg(test)]
mod public_profile_tests {
    #[test]
    fn bio_share_requires_matching_public_identity() {
        let token = "abcdefghijklmnopqrst-_";
        let share = |public| serde_json::from_value(serde_json::json!({
            "id": token, "type": "profile", "entityId": "user",
            "profile": {"id":"user", "username":"listener", "authBackend":"hyprr",
                        "displayName":"  Имя ", "privacy":{"isPublic":public}}
        })).unwrap();
        let preview = super::bio_preview(token, share(true)).unwrap();
        assert_eq!(preview.target, "hyprr:listener");
        assert_eq!(preview.title, "Имя");
        assert!(super::bio_preview(token, share(false)).is_none());
        assert!(super::bio_preview("other", share(true)).is_none());
        assert_eq!(super::public_playlist_target(&format!("https://oryva.ink/s/{token}")),
            Some(format!("share:{token}")));
        assert!(super::public_playlist_target(&format!("https://lane-app.site/s/{token}")).is_none());
    }

    #[test]
    fn bio_media_uses_snapshot_and_known_types_only() {
        for kind in ["artist", "playlist", "album", "track", "unknown"] {
            let share = serde_json::from_value(serde_json::json!({
                "id":"token", "type":kind, "entityId":"item",
                "snapshot":{"title":"Title", "artistAvatarUrl":"avatar"}
            })).unwrap();
            let preview = super::bio_preview("token", share);
            if kind == "unknown" { assert!(preview.is_none()); continue; }
            let preview = preview.unwrap();
            assert_eq!(preview.target, "item");
            assert_eq!(preview.avatar.as_deref(), Some("avatar"));
        }
    }

    #[test]
    fn public_card_keeps_music_and_nullable_statistics() {
        let profile: super::PublicProfile = serde_json::from_value(serde_json::json!({
            "id": "test", "username": "listener", "displayName": null,
            "followersCount": 17, "listenedDurationMs": null, "banner": "cover.jpg",
            "artist": {"id": "artist", "name": "Artist"},
            "tracks": [
                {"id": "example", "title": "Title", "artists": "Artist", "coverUrl": "", "playCount": 0, "durationMs": 40000},
                {"id": "unavailable"}
            ]
        })).unwrap();
        assert_eq!(profile.social.followers_count, Some(17));
        assert_eq!(profile.social.listened_duration_ms, None);
        assert_eq!(profile.customization.banner.as_deref(), Some("cover.jpg"));
        assert_eq!(profile.customization.tracks().len(), 1);
        assert_eq!(profile.customization.artist.unwrap().name, "Artist");
    }

    use super::*;
    #[test]
    fn original_username_search_validates_exact_and_partial_queries() {
        assert!(valid_profile_query("Рикки_1", true));
        assert!(valid_profile_query("public name", false));
        assert!(!valid_profile_query("public name", true));
        assert!(!valid_profile_query("a?backend=x", false));
        assert!(!valid_profile_query(&"a".repeat(65), false));
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires public network; no credentials or account writes"]
fn live_home_catalog_smoke() {
    let catalog = Catalog::new().expect("public catalog client");
    for (period, window) in [("weekly", ChartWindow::Week), ("all-time", ChartWindow::AllTime)] {
        let entries = catalog.chart(window).expect("public Oryva chart");
        assert!(!entries.is_empty(), "{period} chart is empty");
        assert!(entries.len() <= 20);
        assert!(entries.iter().all(|entry| !entry.track.id.is_empty() && !entry.track.title.is_empty()));
        assert!(entries.windows(2).all(|pair| pair[0].track.play_count >= pair[1].track.play_count));
        println!("LIVE_HOME_CHART {period} count={}", entries.len());
    }
    let apple = catalog.apple_chart("ru", 50).expect("public Apple chart");
    assert!(!apple.is_empty());
    println!("LIVE_HOME_APPLE count={}", apple.len());
}

#[cfg(test)]
#[test]
#[ignore = "public catalog metadata only; requires network access"]
fn live_music_search_smoke() {
    let catalog = Catalog::new().expect("public catalog client");
    for (query, expected_title, expected_artist) in [
        ("Daft Punk One More Time", "one more time", "daft punk"),
        ("Кино Группа крови", "группа крови", "кино"),
    ] {
        let (tracks, collections) = catalog.search_music(query, true).expect("public Music results");
        assert!(tracks.iter().take(10).any(|track| {
            track.title.to_lowercase().contains(expected_title)
                && track.artists.to_lowercase().contains(expected_artist)
        }), "no matching song near the top for {query}");
        println!("LIVE_MUSIC_SEARCH query={query:?} songs={} collections={}", tracks.len(), collections.len());
    }
}
pub use crate::chart_match::{artist_name_matches, release_key, same_artist_recording};
