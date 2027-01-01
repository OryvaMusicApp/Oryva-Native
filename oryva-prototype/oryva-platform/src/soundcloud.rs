//! Progressive SoundCloud playback using the same public track/transcoding
//! contract as the Electron resolver. No Oryva credentials are sent to SoundCloud.
//! Clear HLS VOD segments share a bounded temporary file. Mapped AAC playback
//! can start with the first fragment; explicit downloads still wait for EOF.
use std::{
    io::{Read, Write, Seek, SeekFrom},
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU8, Ordering}},
    time::{Duration, Instant},
};
use regex::Regex;
use reqwest::{Url, StatusCode, blocking::{Client, Response}, redirect::Policy};
use serde::Deserialize;

mod hls;
pub(crate) use hls::HlsAudio;

const MAX_JSON: usize = 2 * 1024 * 1024;
const MAX_SCRIPT: usize = 8 * 1024 * 1024;
const DISCOVERY_BUDGET: Duration = Duration::from_secs(15);
const RESOLVE_BUDGET: Duration = Duration::from_secs(25);
const RETRY_DELAY: Duration = Duration::from_secs(60);
const API: &str = "https://api-v2.soundcloud.com";
pub(crate) const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

#[derive(Clone)]
pub(crate) struct SoundCloud {
    client: Client,
    cache: Arc<Mutex<Cache>>,
}

#[derive(Default)]
struct Cache {
    id: Option<String>,
    retry_at: Option<Instant>,
    discovery_error: Option<String>,
    blocked_until: Option<Instant>,
}

#[derive(Deserialize)]
struct Track {
    id: u64,
    #[serde(default)]
    policy: String,
    #[serde(default = "yes")]
    streamable: bool,
    duration: Option<u64>,
    full_duration: Option<u64>,
    track_authorization: Option<String>,
    #[serde(default)]
    media: Media,
}

fn yes() -> bool { true }

#[derive(Default, Deserialize)]
struct Media {
    #[serde(default)]
    transcodings: Vec<Transcoding>,
}

#[derive(Deserialize)]
struct Transcoding {
    url: String,
    #[serde(default)]
    preset: String,
    #[serde(default)]
    snipped: bool,
    format: Format,
}

#[derive(Deserialize)]
struct Format {
    protocol: String,
    #[serde(default)]
    mime_type: String,
}

#[derive(Deserialize)]
struct Stream {
    url: String,
}

#[derive(Deserialize)]
struct SearchTrack {
    release_date: Option<String>,
    #[serde(flatten)]
    audio: Track,
    title: String,
    artwork_url: Option<String>,
    playback_count: Option<f64>,
    user: Option<SearchUser>,
    publisher_metadata: Option<PublisherMetadata>,
}
#[derive(Deserialize)]
struct PublisherMetadata { artist: Option<String> }
#[derive(Deserialize)]
struct SearchUser {
    id: u64,
    username: Option<String>,
    full_name: Option<String>,
    avatar_url: Option<String>,
}

impl SearchTrack {
    fn into_client(self) -> Option<oryva_core::client_track::Track> {
        if candidates(&self.audio).is_err() || self.title.trim().is_empty() { return None; }
        let duration = self.audio.duration.filter(|duration| *duration > 0)?;
        let user = self.user?;
        let name = user.username.filter(|name| !name.trim().is_empty())
            .or_else(|| user.full_name.filter(|name| !name.trim().is_empty()))?;
        let artist_id = format!("sc_user_{}", user.id);
        let mut credits = vec![oryva_core::client_track::ArtistCredit { id: Some(artist_id.clone()), name: name.clone() }];
        if let Some(artist) = self.publisher_metadata.and_then(|m| m.artist).filter(|s| !s.trim().is_empty() && s != &name) {
            credits.push(oryva_core::client_track::ArtistCredit { id: None, name: artist });
        }
        let cover_url = self.artwork_url.or(user.avatar_url).filter(|url|
            Url::parse(url).is_ok_and(|url| allowed(&url))).unwrap_or_default();
        Some(oryva_core::client_track::Track {
            id: format!("sc:{}", self.audio.id), title: self.title, artists: name.clone(),
            release_date: self.release_date,
            artist_id: Some(artist_id.clone()), artist_list: Some(credits),
            cover_url, duration_ms: duration as f64, play_count: self.playback_count.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or_default(),
            ..Default::default()
        })
    }
}

pub(crate) fn track_id(id: &str) -> Option<&str> {
    let raw = id.trim().strip_prefix("sc:")
        .or_else(|| id.trim().strip_prefix("soundcloud:tracks:"))
        .or_else(|| id.trim().strip_prefix("soundcloud:track:"))
        .or_else(|| id.trim().strip_prefix("soundcloud:"))
        .unwrap_or(id.trim());
    (!raw.is_empty() && raw.len() <= 20 && raw.bytes().all(|b| b.is_ascii_digit())
        && raw.parse::<u64>().is_ok()).then_some(raw)
}

fn public_https(url: &Url) -> bool {
    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
        && url.port_or_known_default() == Some(443)
}

fn allowed(url: &Url) -> bool {
    public_https(url) && url.host_str().is_some_and(|host| host == "soundcloud.com"
        || host.ends_with(".soundcloud.com") || host == "sndcdn.com" || host.ends_with(".sndcdn.com"))
}

pub(crate) fn chart_artwork(ids: &[u64], rows: &[serde_json::Value]) -> Vec<(String, String)> {
    rows.iter().filter_map(|row| {
        let id = row["id"].as_u64().filter(|id| ids.contains(id))?;
        let url = [ &row["artwork_url"], &row["user"]["avatar_url"] ].into_iter()
            .filter_map(|value| value.as_str())
            .find(|url| Url::parse(url).is_ok_and(|url| allowed(&url)))?;
        Some((format!("sc:{id}"), url.to_owned()))
    }).collect()
}

#[test]
fn chart_artwork_matches_requested_ids_and_checks_hosts() {
    let rows = serde_json::json!([
        {"id": 3, "artwork_url": "https://i1.sndcdn.com/three.jpg"},
        {"id": 2, "artwork_url": "https://sndcdn.com.invalid/bad.jpg"},
        {"id": 4, "artwork_url": "https://i1.sndcdn.com/unrequested.jpg"},
        {"id": 1, "artwork_url": null, "user":{"avatar_url":"https://i1.sndcdn.com/one.jpg"}}
    ]);
    assert_eq!(chart_artwork(&[1, 2, 3], rows.as_array().unwrap()), vec![
        ("sc:3".into(), "https://i1.sndcdn.com/three.jpg".into()),
        ("sc:1".into(), "https://i1.sndcdn.com/one.jpg".into()),
    ]);
}

// Current SoundCloud AAC playlists, initialization and media fragments use
// this separate CDN. Keep it out of API, artwork and script discovery.
fn media_allowed(url: &Url) -> bool {
    allowed(url) || (public_https(url) && url.host_str() == Some("playback.media-streaming.soundcloud.cloud"))
}

fn api_url(raw: &str) -> Option<Url> {
    // Electron resolves relative public transcoding paths against the API
    // origin. Do the same, but keep the host allowlist and HTTPS checks.
    if raw.trim().is_empty() { return None; }
    let url = Url::parse(API).ok()?.join(raw).ok()?;
    (allowed(&url) && matches!(url.host_str(), Some("api-v2.soundcloud.com" | "api.soundcloud.com"))).then_some(url)
}

// Match both HTML quote styles and optional cache-busting query strings.
// Only the provider's known public script origin is accepted.
fn script_urls(html: &str) -> Vec<Url> {
    let pattern = Regex::new(r#"(?i)\bsrc\s*=\s*["']((?:https:)?//a-v2\.sndcdn\.com/assets/[^"'\s]+?\.js(?:\?[^"'\s]*)?)["']"#).expect("constant regex");
    pattern.captures_iter(html).filter_map(|capture| {
        let raw = capture.get(1)?.as_str();
        let raw = if raw.starts_with("//") { format!("https:{raw}") } else { raw.to_owned() };
        let url = Url::parse(&raw).ok()?;
        (allowed(&url) && url.host_str() == Some("a-v2.sndcdn.com")).then_some(url)
    }).collect()
}

fn public_client_id(script: &str) -> Option<String> {
    let pattern = Regex::new(r#"\bclient_id["']?\s*[:=]\s*["']([a-zA-Z0-9]{32})["']"#).expect("constant regex");
    Some(pattern.captures(script)?.get(1)?.as_str().to_owned())
}

fn suffix(format: &Transcoding) -> Option<&'static str> {
    if format.snipped || !matches!(format.format.protocol.as_str(), "progressive" | "hls") { return None; }
    let mime = format.format.mime_type.to_ascii_lowercase();
    let preset = format.preset.to_ascii_lowercase();
    // A playlist MIME type is not an encryption flag. Only the explicit
    // clear HLS protocol is eligible, and its playlist must still pass the
    // strict key/session-key checks before any media bytes are fetched.
    if mime.contains("mpegurl") && format.format.protocol != "hls" { return None; }
    if mime.contains("opus") || preset.starts_with("opus") { return Some(".ogg"); }
    if mime.split(';').next().is_some_and(|kind| kind.trim() == "audio/mpeg") || preset.starts_with("mp3") { Some(".mp3") }
    else if mime.starts_with("audio/mp4") || mime.starts_with("audio/aac") || preset.starts_with("aac")
        || preset.starts_with("mp4") || preset.starts_with("m4a") { Some(".m4a") }
    else { None }
}

fn candidates(track: &Track) -> Result<Vec<(&Transcoding, &'static str)>, String> {
    let policy = track.policy.to_ascii_uppercase();
    if policy == "BLOCK" { return Err("SoundCloud track blocked".into()); }
    if policy == "SNIP" || matches!((track.duration, track.full_duration),
        (Some(duration), Some(full)) if duration > 0 && full > duration.saturating_add(5_000)) {
        return Err("SoundCloud preview-only track".into());
    }
    if !track.streamable { return Err("SoundCloud track is not streamable".into()); }
    let mut result: Vec<_> = track.media.transcodings.iter()
        .filter_map(|item| suffix(item).map(|extension| (item, extension))).collect();
    result.sort_by_key(|(item, extension)| match (item.format.protocol.as_str(), *extension) {
        ("progressive", ".mp3") => 0, ("progressive", _) => 1,
        ("hls", ".mp3") => 2, ("hls", ".m4a") => 3, _ => 4,
    });
    if result.is_empty() { return Err("SoundCloud has no supported clear MP3/AAC/Opus stream".into()); }
    Ok(result)
}

fn remaining(deadline: Instant, cancelled: &AtomicBool) -> Result<Duration, String> {
    if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
    deadline.checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero()).ok_or_else(|| "SoundCloud resolution timed out".into())
}

fn bounded_text(response: Response, max: usize) -> Result<String, String> {
    let mut bytes = Vec::new();
    response.take((max + 1) as u64).read_to_end(&mut bytes)
        .map_err(|_| "SoundCloud response could not be read")?;
    if bytes.len() > max { return Err("SoundCloud response exceeds size limit".into()); }
    String::from_utf8(bytes).map_err(|_| "Invalid SoundCloud text response".into())
}

impl SoundCloud {
    /// Look-ahead must never start a cold public-script discovery.
    pub(crate) fn can_prefetch(&self) -> bool {
        self.cache.try_lock().is_ok_and(|cache| cache.id.is_some()
            && cache.blocked_until.is_none_or(|until| Instant::now() >= until))
    }

    pub(crate) fn new() -> Result<Self, String> {
        let client = Client::builder()
            .connect_timeout(crate::remote_audio::MEDIA_IO_TIMEOUT)
            .timeout(Duration::from_secs(12))
            .user_agent(USER_AGENT)
            .redirect(Policy::custom(|attempt| {
                let url = attempt.url();
                let same_origin = attempt.previous().first().is_some_and(|start| start.origin() == url.origin());
                if attempt.previous().len() >= 5 || !(allowed(url) || (same_origin && media_allowed(url))) {
                    attempt.error("unsafe SoundCloud redirect")
                } else { attempt.follow() }
            }))
            .build().map_err(|_| "Could not initialize SoundCloud client")?;
        Ok(Self { client, cache: Arc::new(Mutex::new(Cache::default())) })
    }

    fn discover(&self, deadline: Instant, cancelled: &AtomicBool) -> Result<String, String> {
        let mut cache = self.cache.lock().map_err(|_| "SoundCloud cache unavailable")?;
        if let Some(id) = &cache.id { return Ok(id.clone()); }
        if cache.retry_at.is_some_and(|at| Instant::now() < at) {
            return Err(cache.discovery_error.clone().unwrap_or_else(|| "SoundCloud discovery is cooling down".into()));
        }
        let deadline = deadline.min(Instant::now() + DISCOVERY_BUDGET);
        let result = self.discover_uncached(deadline, cancelled);
        match &result {
            Ok(id) => { cache.id = Some(id.clone()); cache.retry_at = None; cache.discovery_error = None; }
            Err(error) if !cancelled.load(Ordering::Relaxed) => {
                cache.retry_at = Some(Instant::now() + RETRY_DELAY);
                cache.discovery_error = Some(error.clone());
            },
            Err(_) => {}
        }
        result
    }

    fn discover_uncached(&self, deadline: Instant, cancelled: &AtomicBool) -> Result<String, String> {
        let start = Instant::now();
        let home = self.client.get("https://soundcloud.com")
            .header("accept", "text/html,application/xhtml+xml")
            .header("accept-encoding", "identity")
            .timeout(remaining(deadline, cancelled)?).send()
            .map_err(|error| if error.is_timeout() { "SoundCloud home timed out" } else { "SoundCloud home network failure" })?;
        let status = home.status();
        crate::catalog::playback_debug(format_args!("stage=sc_home status={} elapsed_ms={}", status.as_u16(), start.elapsed().as_millis()));
        if !status.is_success() { return Err(format!("SoundCloud home HTTP {}", status.as_u16())); }
        let html = bounded_text(home, MAX_JSON)?;
        let scripts = script_urls(&html);
        crate::catalog::playback_debug(format_args!("stage=sc_discovery_scripts count={}", scripts.len()));
        if scripts.is_empty() { return Err("SoundCloud home contained no recognized public scripts".into()); }
        for (index, url) in scripts.into_iter().rev().take(24).enumerate() {
            let started = Instant::now();
            let Some(response) = self.discovery_script(url, index, deadline, cancelled)? else {
                crate::catalog::playback_debug(format_args!("stage=sc_script_failed index={index} elapsed_ms={}", started.elapsed().as_millis()));
                continue;
            };
            let status = response.status();
            crate::catalog::playback_debug(format_args!("stage=sc_script index={index} status={} elapsed_ms={}", status.as_u16(), started.elapsed().as_millis()));
            if status == StatusCode::TOO_MANY_REQUESTS {
                return Err("SoundCloud discovery HTTP 429".into());
            }
            if !status.is_success() { continue; }
            let Ok(script) = bounded_text(response, MAX_SCRIPT) else { continue };
            if let Some(id) = public_client_id(&script) {
                crate::catalog::playback_debug(format_args!("stage=sc_discovery_ready elapsed_ms={}", start.elapsed().as_millis()));
                return Ok(id);
            }
        }
        Err("SoundCloud public client identifier unavailable".into())
    }

    fn discovery_script(&self, url: Url, index: usize, deadline: Instant, cancelled: &AtomicBool)
        -> Result<Option<Response>, String>
    {
        // The last bundle often contains the only public ID. A single lost
        // connection here otherwise scans unrelated bundles and cools down
        // all playback for a minute. Never replay an HTTP response or redirect.
        for attempt in 0..=1 {
            let time = remaining(deadline, cancelled)?;
            match self.client.get(url.clone()).header("accept", "*/*")
                .header("accept-encoding", "identity").timeout(time.min(Duration::from_secs(4))).send() {
                Ok(response) => return Ok(Some(response)),
                Err(e) if index == 0 && attempt == 0 && (e.is_timeout() || e.is_connect()) => continue,
                Err(_) => return Ok(None),
            }
        }
        Ok(None)
    }

    fn observe_rate_limit(&self, response: &Response) {
        let delay = response.headers().get("retry-after")
            .and_then(|value| value.to_str().ok()).and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(60).clamp(1, 3600);
        if let Ok(mut cache) = self.cache.lock() {
            cache.blocked_until = Some(Instant::now() + Duration::from_secs(delay));
        }
    }

    fn invalidate(&self, id: &str) {
        if let Ok(mut cache) = self.cache.lock() {
            if cache.id.as_deref() == Some(id) { cache.id = None; }
        }
    }

    fn get(&self, url: Url, id: &str, auth: Option<&str>, deadline: Instant, cancelled: &AtomicBool)
        -> Result<Response, String> {
        // Match URLSearchParams.set in Electron: replace any stale public
        // identifier instead of appending ambiguous duplicate parameters.
        let mut url = url;
        let pairs: Vec<_> = url.query_pairs().filter(|(key, _)| key.as_ref() != "client_id" &&
            (auth.is_none() || key.as_ref() != "track_authorization")).map(|(key, value)| (key.into_owned(), value.into_owned())).collect();
        url.query_pairs_mut().clear().extend_pairs(pairs).append_pair("client_id", id);
        if let Some(auth) = auth { url.query_pairs_mut().append_pair("track_authorization", auth); }
        let request = self.client.get(url);
        request.timeout(remaining(deadline, cancelled)?).send()
            .map_err(|_| "SoundCloud request failed".into())
    }

    pub(crate) fn search(&self, query: &str) -> Result<Vec<oryva_core::client_track::Track>, String> {
        if self.cache.lock().map_err(|_| "SoundCloud cache unavailable")?.blocked_until.is_some_and(|at| Instant::now() < at) {
            return Err("SoundCloud rate limited; try again later".into());
        }
        self.search_cancellable(query, &AtomicBool::new(false))
    }

    pub(crate) fn search_cancellable(&self, query: &str, cancelled: &AtomicBool) -> Result<Vec<oryva_core::client_track::Track>, String> {
        self.search_until(query, cancelled, None)
    }

    pub(crate) fn search_until(&self, query: &str, cancelled: &AtomicBool, limit: Option<Instant>) -> Result<Vec<oryva_core::client_track::Track>, String> {
        self.search_rows(query, cancelled, limit).map(|rows| rows.into_iter()
            .filter_map(|raw| serde_json::from_value::<SearchTrack>(raw).ok())
            .filter_map(SearchTrack::into_client).take(20).collect())
    }

    pub(crate) fn import_search(&self, query: &str) -> Result<Vec<(oryva_core::client_track::Track, Option<String>)>, String> {
        let rows = self.search_rows(query, &AtomicBool::new(false), None)?;
        Ok(rows.into_iter().filter_map(|raw| {
            let isrc = raw["publisher_metadata"]["isrc"].as_str().map(str::to_owned);
            let track = serde_json::from_value::<SearchTrack>(raw).ok()?.into_client()?;
            Some((track, isrc))
        }).take(20).collect())
    }

    fn search_rows(&self, query: &str, cancelled: &AtomicBool, limit: Option<Instant>) -> Result<Vec<serde_json::Value>, String> {
        let deadline = (Instant::now() + RESOLVE_BUDGET).min(limit.unwrap_or_else(|| Instant::now() + RESOLVE_BUDGET));
        remaining(deadline, cancelled)?;
        let mut url = api_url(&format!("{API}/search/tracks")).ok_or("Invalid SoundCloud search URL")?;
        url.query_pairs_mut().append_pair("q", query).append_pair("limit", "20");
        #[derive(Deserialize)]
        struct Results { collection: Vec<serde_json::Value> }
        let results: Results = self.catalog_json(url, deadline, cancelled)?;
        Ok(results.collection)
    }

    fn catalog_json<T: serde::de::DeserializeOwned>(&self, url: Url, deadline: Instant, cancelled: &AtomicBool) -> Result<T, String> {
        if self.cache.lock().map_err(|_| "SoundCloud cache unavailable")?.blocked_until.is_some_and(|at| Instant::now() < at) {
            return Err("SoundCloud rate limited; try again later".into());
        }
        let mut client_id = self.discover(deadline, cancelled)?;
        let mut response = self.get(url.clone(), &client_id, None, deadline, cancelled)?;
        if matches!(response.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            self.invalidate(&client_id);
            let fresh = self.discover(deadline, cancelled)?;
            if fresh == client_id { return Err("SoundCloud rejected its public client identifier".into()); }
            client_id = fresh;
            response = self.get(url, &client_id, None, deadline, cancelled)?;
        }
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            self.observe_rate_limit(&response);
            return Err("SoundCloud rate limited; try again later".into());
        }
        if !response.status().is_success() { return Err(format!("SoundCloud catalog HTTP {}", response.status())); }
        serde_json::from_str(&bounded_text(response, MAX_JSON)?).map_err(|_| "Invalid SoundCloud catalog response".into())
    }

    pub(crate) fn profile_link(&self, query: &str) -> Option<serde_json::Value> {
        let mut link = Url::parse(query).ok()?;
        if !public_https(&link) || !matches!(link.host_str()?, "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com" | "on.soundcloud.com") {
            return None;
        }
        link.set_query(None);
        link.set_fragment(None);
        let mut url = api_url("/resolve")?;
        url.query_pairs_mut().append_pair("url", link.as_str());
        let row: serde_json::Value = self.catalog_json(url, Instant::now() + RESOLVE_BUDGET, &AtomicBool::new(false))
            .unwrap_or_default();
        Some(if row["sharing"] == "private" { serde_json::Value::Null } else { row })
    }

    pub(crate) fn profile_track(row: serde_json::Value) -> Option<oryva_core::client_track::Track> {
        if row["kind"] != "track" { return None; }
        serde_json::from_value::<SearchTrack>(row).ok()?.into_client()
    }

    pub(crate) fn profile_artist(row: serde_json::Value) -> Option<oryva_core::catalog::Artist> {
        if row["kind"] != "user" { return None; }
        let user: SearchUser = serde_json::from_value(row).ok()?;
        let cover = user.avatar_url.filter(|s| Url::parse(s).is_ok_and(|url| allowed(&url)))
            .map(|url| oryva_core::catalog::Cover { url, width: 0., height: 0., fallback_url: None });
        Some(oryva_core::catalog::Artist {
            id: format!("sc_user_{}", user.id), name: user.username.or(user.full_name)?, cover,
        })
    }

    pub(crate) fn artist_image(&self, user: u64) -> Option<String> {
        let url = api_url(&format!("/users/{user}"))?;
        let owner: SearchUser = self.catalog_json(url, Instant::now() + RESOLVE_BUDGET, &AtomicBool::new(false)).ok()?;
        let url = owner.avatar_url?;
        (owner.id == user && allowed(&Url::parse(&url).ok()?)).then(|| url.replace("-large.", "-t500x500."))
    }

    pub(crate) fn artist_tracks(&self, user: u64) -> Result<(String, Vec<oryva_core::client_track::Track>), String> {
        #[derive(Deserialize)]
        struct Results { collection: Vec<serde_json::Value> }
        let url = api_url(&format!("/users/{user}/toptracks?limit=50")).ok_or("Invalid artist")?;
        let result: Results = self.catalog_json(url, Instant::now() + RESOLVE_BUDGET, &AtomicBool::new(false))?;
        let mut avatar = String::new();
        let tracks = result.collection.into_iter()
            .filter(|raw| raw["sharing"] != "private")
            .filter_map(|raw| serde_json::from_value::<SearchTrack>(raw).ok())
            .filter_map(|row| {
                let owner = row.user.as_ref()?;
                if owner.id != user { return None; }
                if avatar.is_empty() && let Some(url) = owner.avatar_url.as_ref()
                    && Url::parse(url).is_ok_and(|url| allowed(&url)) {
                    avatar = url.replace("-large.", "-t500x500.");
                }
                row.into_client()
            }).collect();
        Ok((avatar, tracks))
    }

    pub(crate) fn releases(&self, user: u64) -> Result<Vec<serde_json::Value>, String> {
        #[derive(Deserialize)]
        struct Results { collection: Vec<serde_json::Value> }
        let url = api_url(&format!("/users/{user}/albums?limit=50")).ok_or("Invalid artist")?;
        let result: Results = self.catalog_json(url, Instant::now() + RESOLVE_BUDGET, &AtomicBool::new(false))?;
        Ok(result.collection)
    }

    pub(crate) fn import_collection(&self, canonical: &str, cancelled: &impl Fn() -> bool)
        -> Result<serde_json::Value, String> {
        let profile = canonical.strip_suffix("/likes").unwrap_or(canonical);
        let mut url = api_url("/resolve").ok_or("Invalid SoundCloud URL")?;
        url.query_pairs_mut().append_pair("url", profile);
        let fetch = |url| -> Result<serde_json::Value, String> {
            if cancelled() { return Err("Cancelled".into()); }
            self.catalog_json(url, Instant::now() + RESOLVE_BUDGET, &AtomicBool::new(false))
        };
        let data = fetch(url)?;
        if data["kind"] != "user" { return Ok(data); }
        let user = data["id"].as_u64().ok_or("Invalid SoundCloud user")?;
        let name = data["username"].as_str().unwrap_or("SoundCloud");
        let path = format!("/users/{user}/likes");
        let mut next = api_url(&format!("{path}?limit=50")).ok_or("Invalid SoundCloud likes URL")?;
        let mut tracks = Vec::new();
        let mut seen = std::collections::HashSet::new();
        loop {
            if seen.len() >= 2048 || tracks.len() >= 100_000 || !seen.insert(next.clone()) {
                return Err("Incomplete SoundCloud collection".into());
            }
            let mut page = fetch(next)?;
            for item in page["collection"].as_array_mut().ok_or("Invalid SoundCloud likes")? {
                if let Some(track) = item.get_mut("track").filter(|t| t.is_object()) {
                    tracks.push(track.take());
                } else if item["kind"] == "track" {
                    tracks.push(item.take());
                }
            }
            let Some(href) = page["next_href"].as_str().filter(|v| !v.is_empty()) else {
                let mut collection = serde_json::json!({"title":format!("{name} — Likes")});
                collection["tracks"] = serde_json::Value::Array(tracks);
                return Ok(collection);
            };
            let raw = api_url(href).filter(|u| u.path() == path).ok_or("Invalid SoundCloud page")?;
            next = api_url(&format!("{path}?limit=50")).ok_or("Invalid SoundCloud likes URL")?;
            for (key,value) in raw.query_pairs().filter(|(k,_)|matches!(k.as_ref(),"offset"|"cursor"|"before"|"after")) {
                next.query_pairs_mut().append_pair(&key,&value);
            }
        }
    }

    pub(crate) fn import_tracks(&self, ids: &[u64]) -> Result<Vec<serde_json::Value>, String> {
        let mut url = api_url("/tracks").ok_or("Invalid SoundCloud tracks URL")?;
        let ids = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        url.query_pairs_mut().append_pair("ids", &ids);
        self.catalog_json(url, Instant::now() + RESOLVE_BUDGET, &AtomicBool::new(false))
    }

    pub(crate) fn album(&self, id: u64) -> Result<serde_json::Value, String> {
        let url = api_url(&format!("/playlists/{id}?representation=full")).ok_or("Invalid album")?;
        self.catalog_json(url, Instant::now() + RESOLVE_BUDGET, &AtomicBool::new(false))
    }

    pub(crate) fn download<R>(&self, raw: &str, cancelled: &AtomicBool, limit: Option<Instant>,
        mut save: impl FnMut(Client, Url, &str, bool) -> Result<R, String>) -> Result<R, String> {
        if self.cache.lock().map_err(|_| "SoundCloud cache unavailable")?.blocked_until.is_some_and(|at| Instant::now() < at) {
            return Err("SoundCloud rate limited playback; retry later".into());
        }
        let deadline = (Instant::now() + RESOLVE_BUDGET).min(limit.unwrap_or_else(|| Instant::now() + RESOLVE_BUDGET));
        let url = api_url(&format!("{API}/tracks/{raw}")).ok_or("Invalid SoundCloud track URL")?;
        let mut client_id = self.discover(deadline, cancelled)?;
        let mut response = self.get(url.clone(), &client_id, None, deadline, cancelled)?;
        if matches!(response.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            self.invalidate(&client_id);
            let fresh = self.discover(deadline, cancelled)?;
            if fresh == client_id { return Err("SoundCloud rejected its public client identifier".into()); }
            client_id = fresh;
            response = self.get(url, &client_id, None, deadline, cancelled)?;
        }
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            self.observe_rate_limit(&response);
            return Err("SoundCloud rate limited playback; retry later".into());
        }
        if !response.status().is_success() { return Err(format!("SoundCloud track lookup HTTP {}", response.status())); }
        let track: Track = serde_json::from_str(&bounded_text(response, MAX_JSON)?)
            .map_err(|_| "Invalid SoundCloud track response")?;
        if raw.parse::<u64>().ok() != Some(track.id) { return Err("SoundCloud track ID mismatch".into()); }
        // Log only bounded format metadata, never signed URLs or public
        // client identifiers. Distinguish an empty list from unsupported
        // codecs, snippets, and encrypted protocols.
        crate::catalog::playback_debug(format_args!("stage=sc_format_inventory track={raw} count={}", track.media.transcodings.len()));
        for format in track.media.transcodings.iter().take(24) {
            let safe = |value: &str| value.chars().filter(|c| c.is_ascii_alphanumeric() || " _-./;=\":".contains(*c)).take(80).collect::<String>();
            crate::catalog::playback_debug(format_args!("stage=sc_format track={raw} protocol={:?} mime={:?} preset={:?} snipped={} supported={}",
                safe(&format.format.protocol), safe(&format.format.mime_type), safe(&format.preset), format.snipped, suffix(format).is_some()));
        }
        let mut last = "SoundCloud playback unavailable".to_owned();
        let candidates = candidates(&track)?;
        crate::catalog::playback_debug(format_args!("stage=sc_formats track={raw} count={}", candidates.len()));
        for (transcoding, extension) in candidates {
            crate::catalog::playback_debug(format_args!("stage=sc_candidate track={raw} protocol={} suffix={extension}", transcoding.format.protocol));
            remaining(deadline, cancelled)?;
            let Some(url) = api_url(&transcoding.url) else {
                last = "SoundCloud transcoding URL is invalid or outside the public API origin".into();
                crate::catalog::playback_debug(format_args!("stage=sc_candidate_failed track={raw} protocol={} error={last}", transcoding.format.protocol));
                continue;
            };
            let response = match self.get(url, &client_id, track.track_authorization.as_deref(), deadline, cancelled) {
                Ok(response) => response,
                Err(error) => {
                    last = error;
                    crate::catalog::playback_debug(format_args!("stage=sc_candidate_failed track={raw} protocol={} error={last}", transcoding.format.protocol));
                    continue;
                }
            };
            if response.status() == StatusCode::TOO_MANY_REQUESTS {
                self.observe_rate_limit(&response);
                return Err("SoundCloud rate limited playback; retry later".into());
            }
            if !response.status().is_success() {
                last = format!("SoundCloud transcoding HTTP {}", response.status());
                crate::catalog::playback_debug(format_args!("stage=sc_candidate_failed track={raw} protocol={} error={last}", transcoding.format.protocol));
                continue;
            }
            let parsed: Stream = match bounded_text(response, MAX_JSON).and_then(|body|
                serde_json::from_str(&body).map_err(|_| "Invalid SoundCloud transcoding response".into())) {
                Ok(stream) => stream,
                Err(error) => {
                    last = error;
                    crate::catalog::playback_debug(format_args!("stage=sc_candidate_failed track={raw} protocol={} error={last}", transcoding.format.protocol));
                    continue;
                }
            };
            let media = match Url::parse(&parsed.url) {
                Ok(url) if media_allowed(&url) => url,
                _ => {
                    last = "SoundCloud returned an invalid or unsupported media origin".into();
                    crate::catalog::playback_debug(format_args!("stage=sc_candidate_failed track={raw} protocol={} error={last}", transcoding.format.protocol));
                    continue;
                }
            };
            remaining(deadline, cancelled)?;
            match save(self.client.clone(), media, extension, transcoding.format.protocol == "hls") {
                Ok(audio) => return Ok(audio),
                Err(error) if error.contains("HTTP 429") => return Err(error),
                Err(error) => {
                    crate::catalog::playback_debug(format_args!("stage=sc_candidate_failed track={raw} protocol={} error={error}", transcoding.format.protocol));
                    last = error;
                }
            }
        }
        Err(last)
    }
}

const MAX_HLS_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HLS_SEGMENT: u64 = 8 * 1024 * 1024;
const MAX_HLS_SEGMENTS: usize = 4096;

enum HlsPlaylist {
    Variant(Url),
    Media { parts: Vec<Url>, map: bool, duration: Option<Duration> },
}

fn hls_url(base: &Url, raw: &str) -> Result<Url, String> {
    let url = base.join(raw).map_err(|_| "Invalid SoundCloud HLS URL")?;
    if !media_allowed(&url) { return Err("Unsafe SoundCloud HLS URL".into()); }
    Ok(url)
}

fn parse_hls(text: &str, base: &Url) -> Result<HlsPlaylist, String> {
    let lines: Vec<_> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    if lines.first() != Some(&"#EXTM3U") { return Err("Invalid SoundCloud HLS playlist".into()); }
    // Never fetch or decrypt restricted, discontinuous, or unsupported range
    // playlists as if they were ordinary clear segments.
    for line in &lines {
        if line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-SESSION-KEY:") {
            if !line.split_once(':').is_some_and(|(_, attrs)| attrs.trim() == "METHOD=NONE") {
                return Err("SoundCloud HLS encrypted media is unsupported".into());
            }
        }
        if line.starts_with("#EXT-X-BYTERANGE") || line.starts_with("#EXT-X-DISCONTINUITY")
            || line.starts_with("#EXT-X-GAP") || line.starts_with("#EXT-X-MAP:") && line.contains("BYTERANGE") {
            return Err("SoundCloud HLS segment layout is unsupported".into());
        }
    }
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("#EXT-X-STREAM-INF:") {
            let raw = lines.get(i + 1).filter(|line| !line.starts_with('#')).ok_or("SoundCloud HLS has no variant")?;
            return Ok(HlsPlaylist::Variant(hls_url(base, raw)?));
        }
    }
    if !lines.contains(&"#EXT-X-ENDLIST") { return Err("SoundCloud HLS requires a complete VOD playlist".into()); }
    let mut parts = Vec::new();
    let mut map = false;
    let mut duration = Some(Duration::ZERO);
    let mut next_duration = None;
    for line in lines {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            next_duration = info.split(',').next().and_then(|s| s.trim().parse::<f64>().ok())
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .filter(|d| !d.is_zero() && *d <= Duration::from_secs(3600));
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            if map || !parts.is_empty() { return Err("SoundCloud HLS changes initialization segments".into()); }
            // An empty reference would resolve back to the playlist itself.
            let uri = attrs.split_once("URI=\"").and_then(|(_, value)| value.split_once('"'))
                .map(|(uri, _)| uri.trim()).filter(|uri| !uri.is_empty())
                .ok_or("Invalid HLS initialization segment")?;
            parts.push(hls_url(base, uri)?);
            map = true;
        } else if !line.starts_with('#') {
            duration = duration.zip(next_duration.take()).and_then(|(total, part)| total.checked_add(part));
            parts.push(hls_url(base, line)?);
        }
        if parts.len() > MAX_HLS_SEGMENTS { return Err("SoundCloud HLS has too many segments".into()); }
    }
    if parts.len() <= (if map { 1 } else { 0 }) { return Err("SoundCloud HLS has no media segments".into()); }
    Ok(HlsPlaylist::Media { parts, map, duration })
}

fn hls_response(client: &Client, url: Url, deadline: Instant, cancelled: &AtomicBool) -> Result<Response, String> {
    if !media_allowed(&url) { return Err("Unsafe SoundCloud HLS URL".into()); }
    let response = client.get(url).timeout(remaining(deadline, cancelled)?.min(Duration::from_secs(12))).send()
        .map_err(|_| "SoundCloud HLS request failed")?;
    if response.status() != StatusCode::OK {
        return Err(format!("SoundCloud HLS HTTP {}", response.status().as_u16()));
    }
    Ok(response)
}

type HlsPart = (tempfile::NamedTempFile, u64);

fn fetch_hls_part<R: Read>(deadline: Instant, cancelled: &AtomicBool,
    mut request: impl FnMut() -> Result<(R, Option<u64>), String>) -> Result<HlsPart, String> {
    // Retry only an interrupted body, from byte zero in a fresh staging file.
    // Refusals, cancellation, limits and local I/O errors remain terminal.
    for _ in 0..2 {
        remaining(deadline, cancelled)?;
        let (response, expected) = request()?;
        if let Some(part) = stage_hls_part(response, expected, deadline, cancelled)? {
            return Ok(part);
        }
    }
    Err("Incomplete SoundCloud HLS segment".into())
}

fn stage_hls_part(mut response: impl Read, expected: Option<u64>, deadline: Instant,
    cancelled: &AtomicBool) -> Result<Option<HlsPart>, String> {
    if expected.is_some_and(|size| size == 0 || size > MAX_HLS_SEGMENT) {
        return Err("SoundCloud HLS segment exceeds limit".into());
    }
    let mut part = tempfile::NamedTempFile::new().map_err(|_| "Cannot create HLS segment")?;
    let mut buffer = [0; 32 * 1024];
    let mut size = 0u64;
    loop {
        remaining(deadline, cancelled)?;
        let Ok(read) = response.read(&mut buffer) else { return Ok(None); };
        if read == 0 { break; }
        size += read as u64;
        if size > MAX_HLS_SEGMENT { return Err("SoundCloud HLS segment exceeds limit".into()); }
        part.write_all(&buffer[..read]).map_err(|_| "Cannot write HLS segment")?;
    }
    if size == 0 || expected.is_some_and(|expected| expected != size) { return Ok(None); }
    part.as_file_mut().seek(SeekFrom::Start(0)).map_err(|_| "Cannot rewind HLS segment")?;
    Ok(Some((part, size)))
}

pub(crate) fn save_hls(client: Client, mut url: Url, suffix: &str, cancelled: &AtomicBool, limit: Option<Instant>, mode: crate::catalog::AudioLoad<'_>, progress: Option<&AtomicU8>)
    -> Result<crate::catalog::AudioFile, String> {
    let started = Instant::now();
    let deadline = (started + Duration::from_secs(60)).min(limit.unwrap_or(started + Duration::from_secs(60)));
    crate::catalog::report_load_progress(progress, 15);
    let mut media = None;
    for _ in 0..3 {
        let response = hls_response(&client, url, deadline, cancelled)?;
        let base = response.url().clone();
        let body = bounded_text(response, MAX_JSON)?;
        match parse_hls(&body, &base)? {
            HlsPlaylist::Variant(next) => url = next,
            HlsPlaylist::Media { parts, map, duration } => { media = Some((parts, map, duration)); break; }
        }
    }
    let (mut media, map, duration) = media.ok_or("SoundCloud HLS playlist nests too deep")?;
    crate::catalog::playback_debug(format_args!("stage=sc_hls_playlist segments={}", media.len()));
    crate::catalog::report_load_progress(progress, 20);
    let mut output = tempfile::Builder::new().prefix("oryva-hls-").suffix(suffix).tempfile()
        .map_err(|_| "Cannot create SoundCloud HLS audio")?;
    // A mapped AAC VOD can be decoded with just init + the first fragment.
    // Leave the tail dormant for look-ahead until the player opens it.
    let tail = if mode.progressive() && map && suffix == ".m4a" && media.len() > 2
        && let Some(duration) = duration {
        Some((media.split_off(2), duration))
    } else { None };
    let segment_count = media.len().max(1);
    let mut completed = 0usize;
    let deadline = if mode.recovering() { started + Duration::from_secs(45) } else { deadline };
    let total = append_hls(&client, &media, output.as_file_mut(), 0, deadline, cancelled, |_| {
        mode.received_audio();
        completed += 1;
        let percent = 20u8.saturating_add((completed.min(segment_count) * 65 / segment_count) as u8);
        crate::catalog::report_load_progress(progress, percent);
        Ok(())
    })?;
    remaining(deadline, cancelled)?;
    mode.validate(output.path()).map_err(|error| format!("SoundCloud HLS unsupported audio: {error}"))?;
    crate::catalog::report_load_progress(progress, 89);
    let stream = tail.map(|(parts, duration)| crate::catalog::AudioStream::Hls(
        HlsAudio::new(client, parts, duration, total)));
    crate::catalog::playback_debug(format_args!("stage=sc_hls_ready bytes={total} streaming={} elapsed_ms={}", stream.is_some(), started.elapsed().as_millis()));
    Ok(crate::catalog::AudioFile(output, stream, None))
}

fn append_hls(client: &Client, media: &[Url], output: &mut std::fs::File, total: u64,
    deadline: Instant, cancelled: &AtomicBool, publish: impl FnMut(u64) -> Result<(), String>) -> Result<u64, String> {
    assemble_hls(media, output, total, deadline, cancelled, publish, |url| {
        fetch_hls_part(deadline, cancelled, || {
            let response = hls_response(client, url.clone(), deadline, cancelled)?;
            let expected = response.content_length();
            Ok((response, expected))
        })
    })
}

fn assemble_hls(media: &[Url], output: &mut std::fs::File, mut total: u64,
    deadline: Instant, cancelled: &AtomicBool, mut publish: impl FnMut(u64) -> Result<(), String>,
    fetch: impl Fn(&Url) -> Result<HlsPart, String> + Sync) -> Result<u64, String> {
    // Bounded parallel fetches like desktop Electron, but use temporary
    // segment files rather than buffering an entire recording in memory.
    for batch in media.chunks(4) {
        remaining(deadline, cancelled)?;
        let fetch = &fetch;
        std::thread::scope(|scope| -> Result<(), String> {
            let jobs: Vec<_> = batch.iter().map(|url| {
                scope.spawn(move || fetch(url))
            }).collect();
            // Publish each contiguous prefix without waiting for later segments.
            for job in jobs {
                let (mut part, size) = job.join().map_err(|_| "SoundCloud HLS worker failed")??;
                remaining(deadline, cancelled)?;
                total += size;
                if total > MAX_HLS_BYTES { return Err("SoundCloud HLS audio exceeds limit".into()); }
                if std::io::copy(part.as_file_mut(), output).map_err(|_| "Cannot assemble SoundCloud HLS audio")? != size {
                    return Err("Incomplete SoundCloud HLS assembly".into());
                }
                output.flush().map_err(|_| "Cannot flush SoundCloud HLS audio")?;
                publish(total)?;
            }
            Ok(())
        })?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn discovery_retries_first_bundle_timeout_but_respects_http_refusal() {
        use std::{io::{BufRead, BufReader}, net::TcpListener};
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/bundle.js", server.local_addr().unwrap())).unwrap();
        let worker = std::thread::spawn(move || {
            // Hold the first connection open until the caller times out.
            let (_stalled, _) = server.accept().unwrap();
            let (mut second, _) = server.accept().unwrap();
            for line in BufReader::new(&second).lines() {
                if line.unwrap().is_empty() { break; }
            }
            second.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let mut sc = SoundCloud::new().unwrap();
        sc.client = Client::builder().no_proxy().build().unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let response = sc.discovery_script(url, 0, deadline, &AtomicBool::new(false)).unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        worker.join().unwrap();
    }

    #[test]
    fn hls_restarts_truncated_body_once_without_splicing_or_retrying_refusals() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let cancelled = AtomicBool::new(false);
        let mut bodies = [b"bad".as_slice(), b"good"].into_iter();
        let (mut part, size) = fetch_hls_part(deadline, &cancelled, || {
            Ok((bodies.next().unwrap(), Some(4)))
        }).unwrap();
        let mut bytes = Vec::new();
        part.read_to_end(&mut bytes).unwrap();
        assert_eq!(size, 4);
        assert_eq!(bytes, b"good");

        let mut attempts = 0;
        assert!(fetch_hls_part(deadline, &cancelled, || {
            attempts += 1;
            Ok((b"x".as_slice(), Some(4)))
        }).is_err());
        assert_eq!(attempts, 2);
        attempts = 0;
        assert!(fetch_hls_part::<&[u8]>(deadline, &cancelled, || {
            attempts += 1;
            Err("SoundCloud HLS HTTP 429".into())
        }).is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn hls_publishes_contiguous_prefix_before_slow_failed_segment() {
        let media = ["first", "slow", "last"].map(|name| {
            Url::parse(&format!("https://example.invalid/{name}")).unwrap()
        });
        let mut output = tempfile::tempfile().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let cancelled = AtomicBool::new(false);
        let (send, receive) = std::sync::mpsc::channel();
        let receive = Mutex::new(receive);
        let result = assemble_hls(&media, &mut output, 0, deadline, &cancelled, |end| {
            send.send(end).unwrap();
            Ok(())
        }, |url| {
            if url.path() == "/slow" {
                let end = receive.lock().unwrap().recv_timeout(Duration::from_secs(3))
                    .map_err(|_| "prefix stalled")?;
                assert_eq!(end, 6);
                return Err("interrupted segment".into());
            }
            fetch_hls_part(deadline, &cancelled, || Ok((url.path().as_bytes(), None)))
        });
        assert_eq!(result.unwrap_err(), "interrupted segment");
        output.rewind().unwrap();
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"/first");
    }

    fn item(protocol: &str, mime: &str, snipped: bool) -> serde_json::Value {
        json!({"url":"https://api-v2.soundcloud.com/media/test","snipped":snipped,
               "format":{"protocol":protocol,"mime_type":mime}})
    }

    #[test]
    fn hls_rejects_empty_or_unterminated_initialization_uri() {
        let base = Url::parse("https://playback.media-streaming.soundcloud.cloud/audio/test.m3u8").unwrap();
        for uri in ["\"\"", "\"   \"", "\"init.mp4"] {
            let list = format!("#EXTM3U\n#EXT-X-MAP:URI={uri}\n#EXTINF:1,\na.m4s\n#EXT-X-ENDLIST");
            assert_eq!(parse_hls(&list, &base).err().as_deref(), Some("Invalid HLS initialization segment"));
        }
    }

    #[test]
    fn aac_playback_cdn_is_media_only_and_exact() {
        let base = Url::parse("https://playback.media-streaming.soundcloud.cloud/audio/test.m3u8").unwrap();
        assert!(media_allowed(&base));
        assert!(!allowed(&base));
        assert!(api_url(base.as_str()).is_none());
        let list = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:10.007800,\na.m4s\n#EXTINF:9.984580,\nb.m4s\n#EXT-X-ENDLIST";
        let HlsPlaylist::Media { parts, map, duration } = parse_hls(list, &base).unwrap() else { panic!() };
        assert!(map);
        assert_eq!(duration, Some(Duration::from_micros(19_992_380)));
        assert!(parts.iter().all(|url| url.host_str() == base.host_str()));
        for bad in [
            "https://playback.media-streaming.soundcloud.cloud.example.org/a",
            "https://other.soundcloud.cloud/a",
            "http://playback.media-streaming.soundcloud.cloud/a",
            "https://playback.media-streaming.soundcloud.cloud:444/a",
            "https://user@playback.media-streaming.soundcloud.cloud/a",
        ] {
            assert!(parse_hls(&list.replace("b.m4s", bad), &base).is_err());
        }
    }

    #[test]
    fn public_transcoding_paths_resolve_like_desktop_without_allowing_other_origins() {
        assert_eq!(api_url("/media/example").unwrap().as_str(), "https://api-v2.soundcloud.com/media/example");
        assert_eq!(api_url("https://api.soundcloud.com/media/example").unwrap().host_str(), Some("api.soundcloud.com"));
        assert!(api_url("//example.test/media/example").is_none());
        assert!(api_url("https://api-v2.soundcloud.com.example.test/media").is_none());
        assert!(api_url("http://api-v2.soundcloud.com/media").is_none());
        assert!(api_url("https://user@api-v2.soundcloud.com/media").is_none());
    }

    #[test]
    fn search_maps_full_progressive_tracks_and_excludes_preview() {
        let mut raw = json!({"id":123,"title":"Track","policy":"ALLOW","duration":180000,
            "user":{"id":42,"username":"Artist"}, "playback_count":1200,
            "media":{"transcodings":[item("progressive","audio/mpeg",false)]}});
        let track = serde_json::from_value::<SearchTrack>(raw.clone()).unwrap().into_client().unwrap();
        assert_eq!(track.id, "sc:123");
        assert_eq!(track.artist_id.as_deref(), Some("sc_user_42"));
        assert_eq!(track.duration_ms, 180000.0);
        raw["policy"] = json!("SNIP");
        assert!(serde_json::from_value::<SearchTrack>(raw).unwrap().into_client().is_none());
    }
    #[test]
    fn public_discovery_accepts_quote_styles_and_rejects_other_hosts() {
        let html = r#"<script src='//a-v2.sndcdn.com/assets/a.js?v=1'></script><script src="https://a-v2.sndcdn.com/assets/b.js"></script><script src="https://elsewhere.test/assets/fake.js"></script>"#;
        assert_eq!(script_urls(html).len(), 2);
        // Synthetic identifier only.
        let id = "abcdefghijklmnopqrstuvwxyz012345";
        assert_eq!(public_client_id(&format!("client_id:'{id}'")).as_deref(), Some(id));
        assert_eq!(public_client_id(&format!(r#""client_id":"{id}""#)).as_deref(), Some(id));
    }

    #[test]
    fn original_id_contract_and_host_boundaries() {
        for input in ["123", "sc:123", "soundcloud:123", "soundcloud:track:123", "soundcloud:tracks:123"] {
            assert_eq!(track_id(input), Some("123"));
        }
        for input in ["sc:abc", "sc:1/2", "sc:", "au:123", "https://soundcloud.com/123"] {
            assert_eq!(track_id(input), None);
        }
        assert!(api_url("https://api-v2.soundcloud.com/media/test").is_some());
        assert!(api_url("https://api-v2.soundcloud.com.evil.example/media/test").is_none());
        assert!(api_url("http://api-v2.soundcloud.com/media/test").is_none());
        assert!(!allowed(&Url::parse("https://user@a.sndcdn.com/test").unwrap()));
        assert!(!allowed(&Url::parse("https://a.sndcdn.com:8443/test").unwrap()));
        assert!(allowed(&Url::parse("https://cf-media.sndcdn.com/test").unwrap()));
    }

    #[test]
    fn progressive_before_clear_hls_and_opus() {
        let track: Track = serde_json::from_value(json!({"id":123,"media":{"transcodings":[
            item("hls","audio/mpeg",false), item("progressive","audio/mp4",false),
            item("progressive","audio/mpeg",true), item("progressive","audio/ogg; codecs=opus",false),
            item("progressive","audio/mpeg",false)]}})).unwrap();
        let formats: Vec<_> = candidates(&track).unwrap().iter().map(|(_, ext)| *ext).collect();
        assert_eq!(formats, [".mp3",".m4a",".ogg",".mp3"]);
    }

    #[test]
    fn playlist_mime_with_known_audio_preset_is_eligible_only_for_clear_hls() {
        let mut abr = item("hls", "audio/mpegurl", false);
        abr["preset"] = json!("abr_sq");
        assert_eq!(suffix(&serde_json::from_value(abr).unwrap()), None);
        let mut raw = item("hls", "application/vnd.apple.mpegurl", false);
        raw["preset"] = json!("aac_160k");
        let format: Transcoding = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(suffix(&format), Some(".m4a"));
        raw["format"]["protocol"] = json!("encrypted-hls");
        let format: Transcoding = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(suffix(&format), None);
        raw["format"]["protocol"] = json!("progressive");
        let format: Transcoding = serde_json::from_value(raw).unwrap();
        assert_eq!(suffix(&format), None);
    }

    #[test]
    fn clear_hls_playlist_preserves_order_and_rejects_restricted_layouts() {
        let base = Url::parse("https://cf-media.sndcdn.com/path/playlist.m3u8").unwrap();
        let list = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:5,\npart1.m4a\n#EXTINF:5,\npart2.m4a\n#EXT-X-ENDLIST";
        let HlsPlaylist::Media { parts, map, duration } = parse_hls(list, &base).unwrap() else { panic!("expected media"); };
        assert!(map);
        assert_eq!(duration, Some(Duration::from_secs(10)));
        assert_eq!(parts.iter().map(|url| url.path()).collect::<Vec<_>>(), ["/path/init.mp4", "/path/part1.m4a", "/path/part2.m4a"]);
        for line in ["#EXT-X-KEY:METHOD=AES-128,URI=\"key\"", "#EXT-X-BYTERANGE:10@0", "#EXT-X-DISCONTINUITY"] {
            assert!(parse_hls(&format!("#EXTM3U\n{line}\npart.mp3\n#EXT-X-ENDLIST"), &base).is_err());
        }
        assert!(parse_hls("#EXTM3U\nhttps://unsafe.example/audio\n#EXT-X-ENDLIST", &base).is_err());
        assert!(parse_hls("#EXTM3U\npart.mp3", &base).is_err());
    }

    #[test]
    fn respects_preview_block_and_streamable_policy() {
        for mut data in [
            json!({"id":123,"policy":"SNIP"}),
            json!({"id":123,"policy":"BLOCK"}),
            json!({"id":123,"streamable":false}),
            json!({"id":123,"duration":30_000,"full_duration":180_000}),
        ] {
            data["media"] = json!({"transcodings":[item("progressive","audio/mpeg",false)]});
            let track: Track = serde_json::from_value(data).unwrap();
            assert!(candidates(&track).is_err());
        }
    }
}
