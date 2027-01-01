mod stream;
mod sync;
#[cfg(test)]
mod tests;
mod wire;
use crate::catalog::AudioFile;
use crate::{KeyringAdapter, KeyringImpl};
use oryva_core::{
    catalog::{AlbumCredit, Artist, Cover, SearchResult},
    client_track::Track,
};
use rmpv::Value;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
pub(crate) use stream::Audio;
use wire::{AUTH, Client};
use zeroize::Zeroizing;

const SERVICE: &str = "oryva-native.element.v1";
static VAULT: Mutex<()> = Mutex::new(());

const INVALID: &str = "Invalid Element response";
pub fn track_link(id: &str) -> Option<String> {
    let raw = id.strip_prefix("el:")?;
    let n: u64 = raw.parse().ok()?;
    ((1..=9_007_199_254_740_991).contains(&n) && n.to_string() == raw)
        .then(|| format!("https://elemsocial.com/music/t/{n}"))
}
#[derive(Default)]
struct State {
    sync: sync::SessionSync,
    epoch: u64,
    owner: Option<String>,
    legacy: bool,
    slugs: HashMap<String, String>,
    client: Option<Arc<Client>>,
    songs: HashMap<u64, (Instant, Song)>,
}

#[derive(Clone, Default)]
pub struct Element {
    state: Arc<Mutex<State>>,
    revision: Arc<AtomicU64>,
}

#[derive(Clone, Debug)]
pub struct Song {
    pub track: Track,
    pub file_id: u64,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub number: Option<u64>,
    pub bitrate_kbps: Option<f64>,
    pub format: Option<String>,
    pub date_added: Option<String>,
    pub liked: Option<bool>,
}

fn number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok())
}
fn id(v: &Value) -> Option<u64> {
    number(v).filter(|n| (1..=9_007_199_254_740_991).contains(n))
}
fn decimal(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|n| n.is_finite() && *n > 0.)
}
fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::to_owned)
        .or_else(|| Some(v.as_u64()?.to_string()))
}
fn artwork(v: &Value) -> String {
    if let Some(raw) = v.as_str() {
        if raw.starts_with("https://") {
            return raw.to_owned();
        }
        if raw.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<Value>(raw)
        {
            return artwork(&parsed);
        }
    }
    if let Some(file) = id(&v["file_id"]) {
        return format!("element:{file}");
    }
    if v["path"].as_str() == Some("music/covers")
        && let Some(file) = v["file"].as_str().filter(|s| safe_file(s))
    {
        return format!("element:cover/{file}");
    }
    String::new()
}
fn safe_file(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.starts_with('.')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}
fn artist_id(row: &Value) -> Option<String> {
    Some(format!("el_artist:{}", id(&row["id"])?))
}

fn artists(reply: &Value) -> Result<Vec<SearchResult>, String> {
    let mut ids = std::collections::HashSet::new();
    Ok(reply["results"]
        .as_array()
        .ok_or(INVALID)?
        .iter()
        .filter_map(|row| {
            if row["type"].as_str()? != "artist" {
                return None;
            }
            let id = artist_id(row)?;
            let name = row["name"].as_str()?.trim();
            if name.is_empty() || !ids.insert(id.clone()) {
                return None;
            }
            let avatar = &row["avatar"];
            let url = artwork(avatar);
            let cover = (!url.is_empty()).then(|| Cover {
                url,
                width: decimal(&avatar["width"]).unwrap_or(256.),
                height: decimal(&avatar["height"]).unwrap_or(256.),
                fallback_url: None,
            });
            Some(SearchResult::Artist(Artist {
                id,
                name: name.into(),
                cover,
            }))
        })
        .collect())
}

fn track(row: &Value) -> Option<Track> {
    let artists = row["artist"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            row["artists"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["name"].as_str().or(s.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        });
    // Element 26.1 stores music-metadata seconds. The current service sends
    // milliseconds, including short songs where a magnitude heuristic fails.
    let modern = row["artists"].is_array() || !row["original_file_id"].is_nil();
    let duration_ms = decimal(&row["duration"])
        .map(|value| if modern { value } else { value * 1000. })
        .filter(|ms| *ms <= 86_400_000.)
        .unwrap_or_default();
    let artist_list = row["artists"].as_array().map(|list| {
        list.iter()
            .filter_map(|s| {
                Some(oryva_core::client_track::ArtistCredit {
                    id: artist_id(s),
                    name: s["name"].as_str().or(s.as_str())?.into(),
                })
            })
            .collect()
    });
    let mut track = Track {
        id: format!("el:{}", id(&row["id"])?),
        title: row["title"].as_str()?.to_owned(),
        artists,
        cover_url: {
            let cover = artwork(&row["cover"]);
            if cover.is_empty()
                && let Some(file) = id(&row["cover_file_id"])
            {
                format!("element:{file}")
            } else {
                cover
            }
        },
        duration_ms,
        artist_id: artist_id(&row["artists"][0]),
        artist_list,
        explicit: row["explicit"]
            .as_bool()
            .or_else(|| number(&row["explicit"]).map(|n| n != 0)),
        release_date: text(&row["release_year"]),
        album: row["album"]
            .as_str()
            .or(row["album"]["title"].as_str())
            .map(|title| AlbumCredit {
                id: String::new(),
                title: title.to_owned(),
            }),
        ..Default::default()
    };
    track.separate_artists();
    Some(track)
}
fn results(response: &Value) -> Result<Vec<Track>, String> {
    let mut ids = std::collections::HashSet::new();
    Ok(response["results"]
        .as_array()
        .ok_or(INVALID)?
        .iter()
        .filter(|r| r["type"].as_str() == Some("song"))
        .filter_map(track)
        .filter(|t| ids.insert(t.id.clone()))
        .collect())
}
fn parse_song(row: &Value, expected: u64) -> Result<Song, String> {
    if id(&row["id"]) != Some(expected) {
        return Err(INVALID.into());
    }
    Ok(Song {
        track: track(row).ok_or(INVALID)?,
        file_id: id(&row["original_file"])
            .or_else(|| id(&row["original_file_id"]))
            .ok_or(INVALID)?,
        genre: text(&row["genre"]),
        composer: text(&row["composer"]),
        number: number(&row["track_number"]),
        bitrate_kbps: decimal(&row["bitrate"]).map(|n| n / 1000.),
        format: text(&row["audio_format"]),
        date_added: text(&row["date_added"]),
        liked: row["liked"]
            .as_bool()
            .or_else(|| number(&row["liked"]).map(|n| n != 0)),
    })
}

impl Element {
    pub fn connected(&self) -> bool {
        self.client().is_ok()
    }
    fn client(&self) -> Result<Arc<Client>, String> {
        self.state
            .lock()
            .unwrap()
            .client
            .clone()
            .filter(|c| c.active.load(Ordering::Acquire))
            .ok_or_else(|| AUTH.into())
    }
    pub fn epoch(&self) -> u64 {
        self.state.lock().unwrap().epoch
    }
    pub fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some(c) = state.client.take() {
            c.active.store(false, Ordering::Release)
        }
        state.epoch = state.epoch.wrapping_add(1);
        state.owner = None;
        state.sync = Default::default();
        state.legacy = false;
        state.slugs.clear();
        state.songs.clear();
        self.cancel_search();
    }
    pub fn restore(&self, owner: &str) {
        self.reset();
        let owner = format!("{:x}", Sha256::digest(owner.as_bytes()));
        self.state.lock().unwrap().owner = Some(owner.clone());
        let epoch = self.epoch();
        let element = self.clone();
        // A stored grant opens no network connection until the first request.
        let _ = std::thread::Builder::new()
            .name("element-restore".into())
            .spawn(move || {
                let _guard = VAULT.lock().unwrap();
                let saved = KeyringImpl.get_password(SERVICE, &owner);
                let mut state = element.state.lock().unwrap();
                if state.epoch == epoch && state.client.is_none() {
                    if let Ok(Some(key)) = saved {
                        state.sync.fingerprint = Some(Sha256::digest(key.as_bytes()).into());
                        state.client = Client::new(Some(Zeroizing::new(key))).ok().map(Arc::new);
                    }
                    state.sync.ready = true;
                }
            });
    }
    pub fn sign_out(&self) {
        let (client, owner, fingerprint) = {
            let mut state = self.state.lock().unwrap();
            state.epoch = state.epoch.wrapping_add(1);
            state.sync.disconnect = true;
            state.sync.login = false;
            state.songs.clear();
            state.slugs.clear();
            (state.client.take(), state.owner.clone(), state.sync.fingerprint)
        };
        self.cancel_search();
        if let Some(client) = client {
            let _ = std::thread::Builder::new()
                .name("element-logout".into())
                .spawn(move || {
                    if let Some(owner) = owner {
                        let _guard = VAULT.lock().unwrap();
                        if let Ok(Some(key)) = KeyringImpl.get_password(SERVICE, &owner)
                            && Some(<[u8; 32]>::from(Sha256::digest(key.as_bytes()))) == fingerprint
                        {
                            let _ = KeyringImpl.delete_password(SERVICE, &owner);
                        }
                    }
                    client.logout();
                });
        }
    }
    pub fn login(
        &self,
        epoch: u64,
        email: &str,
        secret: &str,
        verify: bool,
    ) -> Result<bool, String> {
        let client = Arc::new(Client::new(None)?);
        let mut request = json!({"type":"social","email":email.trim(),"device_type":if cfg!(target_os="android"){"mobile"}else{"desktop"},
            "device":"Oryva Native","client_name":"Oryva Native","device_name":std::env::consts::OS});
        if verify {
            request["action"] = json!("auth/verify_email");
            request["code"] = json!(secret.trim())
        } else {
            request["action"] = json!("auth/login");
            request["password"] = json!(secret)
        }
        let response = client.request(request, || self.epoch() != epoch)?;
        if response["status"].as_str() == Some("verify_email") {
            return Ok(false);
        }
        let key = response.as_str().ok_or(AUTH)?;
        let _guard = VAULT.lock().unwrap();
        let owner = {
            let state = self.state.lock().unwrap();
            if state.epoch != epoch {
                return Err(AUTH.into());
            }
            state.owner.clone()
        };
        if let Some(owner) = owner {
            KeyringImpl.set_password(SERVICE, &owner, key).map_err(|_| "Check your system keyring.")?;
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.epoch != epoch { return Err(AUTH.into()); }
            state.songs.clear();
            state.slugs.clear();
            state.client = Some(client);
            state.sync.ready = true;
            state.sync.login = true;
            state.sync.disconnect = false;
            state.sync.fingerprint = Some(Sha256::digest(key.as_bytes()).into());
        }
        Ok(true)
    }
    pub fn cancel_search(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
    }
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    pub fn search(&self, query: &str, revision: u64) -> Result<Vec<Track>, String> {
        self.search_until(query, || self.revision() != revision)
    }

    pub fn artist_link(&self, artist: &str) -> Option<String> {
        let state = self.state.lock().unwrap();
        let slug = state.slugs.get(artist)?;
        if !slug
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        {
            return None;
        }
        Some(format!("https://elemsocial.com/music/artist/{slug}"))
    }

    pub fn search_artists(&self, query: &str, revision: u64) -> Result<Vec<SearchResult>, String> {
        let cancelled = || self.revision() != revision;
        let reply = self.client()?.request(
            json!({"type":"social","action":"search","category":"artists","value":query}),
            cancelled,
        )?;
        if cancelled() {
            return Ok(Vec::new());
        }
        let rows = artists(&reply)?;
        let mut state = self.state.lock().unwrap();
        if cancelled() {
            return Ok(Vec::new());
        }
        if state.slugs.len() >= 512 {
            state.slugs.clear();
        }
        for row in reply["results"].as_array().into_iter().flatten().take(100) {
            if row["type"].as_str() == Some("artist")
                && let Some(key) = artist_id(row)
                && let Some(slug) = row["slug"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 256)
            {
                state.slugs.insert(key, slug.into());
            }
        }
        Ok(rows)
    }

    pub fn artist_tracks(
        &self,
        name: &str,
        artist: &str,
        epoch: u64,
    ) -> Result<Vec<Track>, String> {
        self.artist_page(name, artist, epoch)
            .map(|(_, tracks)| tracks)
    }

    pub fn artist_page(
        &self,
        name: &str,
        artist: &str,
        epoch: u64,
    ) -> Result<(String, Vec<Track>), String> {
        let stopped = || self.epoch() != epoch;
        let mut portrait = String::new();
        if artist.starts_with("el_artist:") {
            let slug = || self.state.lock().unwrap().slugs.get(artist).cloned();
            if slug().is_none() && !stopped() {
                if let Ok(rows) = self.search_artists(name, self.revision()) {
                    portrait = rows
                        .into_iter()
                        .find_map(|r| match r {
                            SearchResult::Artist(a) if a.id == artist => a.cover.map(|c| c.url),
                            _ => None,
                        })
                        .unwrap_or_default();
                }
            }
            if let Some(slug) = slug() {
                let reply = self.client()?.request(
                    json!({"type":"social","action":"music/artists/get","payload":{"slug":slug}}),
                    stopped,
                )?;
                let profile = &reply["artist"];
                if artist_id(profile).as_deref() == Some(artist) && !stopped() {
                    if let Some(image) = ["banner", "avatar", "cover"]
                        .into_iter()
                        .map(|field| artwork(&profile[field]))
                        .find(|url| !url.is_empty())
                    {
                        portrait = image;
                    }
                    let mut seen = std::collections::HashSet::new();
                    let tracks: Vec<_> = profile["songs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(track)
                        .filter(|t| seen.insert(t.id.clone()))
                        .collect();
                    if !tracks.is_empty() {
                        return Ok((portrait, tracks));
                    }
                }
            }
        }
        let name = name.trim().to_lowercase();
        if name.is_empty() {
            return Ok((portrait, Vec::new()));
        }
        let rows = self.search_until(&name, || self.epoch() != epoch)?;
        Ok((
            portrait,
            rows.into_iter()
                .filter(|t| {
                    if let Some(list) = &t.artist_list
                        && !list.is_empty()
                    {
                        return list.iter().any(|a| {
                            if artist.starts_with("el_artist:")
                                && let Some(id) = &a.id
                            {
                                return id == artist;
                            }
                            a.name.trim().to_lowercase() == name
                        });
                    }
                    t.artists
                        .split(',')
                        .any(|a| a.trim().to_lowercase() == name)
                })
                .collect(),
        ))
    }

    pub fn favorites(&self, cancelled: impl Fn() -> bool) -> Result<Vec<Track>, String> {
        let client = self.client()?;
        let mut reply = client.request(
            json!({"type":"social","action":"music/get_tracks","payload":{"type":"favorites"}}),
            &cancelled,
        )?;
        if reply["songs"].is_nil() {
            reply = client.request(
                json!({"type":"social","action":"load_songs","songs_type":"favorites"}),
                &cancelled,
            )?;
        }
        let mut ids = std::collections::HashSet::new();
        let rows = reply["songs"].as_array().ok_or(INVALID)?;
        Ok(rows
            .iter()
            .filter_map(track)
            .filter(|t| ids.insert(t.id.clone()))
            .collect())
    }

    pub fn lyrics(&self, track: &Track, cancel: &AtomicBool) -> Option<crate::lyrics::Lyrics> {
        let epoch = self.epoch();
        let stopped = || cancel.load(Ordering::Acquire) || self.epoch() != epoch;
        if track.id.starts_with("local:") || stopped() {
            return None;
        }
        let client = self.client().ok()?;
        let song = if let Some(raw) = track.id.strip_prefix("el:") {
            raw.parse::<u64>().ok()?
        } else {
            let rows = self.search_until(&track.title, stopped).ok()?;
            rows.iter()
                .find(|row| crate::chart_match::same_artist_recording(row, track))?
                .id
                .strip_prefix("el:")?
                .parse()
                .ok()?
        };
        for action in ["music/get_song", "music/get_track"] {
            if stopped() { return None; }
            let Ok(reply) = client.request(json!({"type":"social","action":action,
                "payload":{"song_id":song,"includes":["lyrics"]}}), stopped) else { continue };
            if stopped() { return None; }
            let item = &reply["song"];
            if !item["id"].is_nil() && id(&item["id"]) != Some(song) { continue; }
            if let Some(lyrics) = Self::parse_lyrics(&item["lyrics"]) { return Some(lyrics); }
        }
        None
    }

    fn parse_lyrics(value: &Value) -> Option<crate::lyrics::Lyrics> {
        if !value["lines"].is_nil() { return Self::parse_lines(&value["lines"]); }
        let versions = value.as_array()?;
        versions.iter().filter(|v| v["type"].as_str() == Some("original"))
            .chain(versions.iter().filter(|v| v["type"].as_str() != Some("original")))
            .find_map(|v| Self::parse_lines(&v["lines"]))
    }

    fn parse_lines(lines: &Value) -> Option<crate::lyrics::Lyrics> {
        let decoded;
        let lines = if let Some(raw) = lines.as_str() {
            decoded = match serde_json::from_str::<Value>(raw) {
                Ok(value) => value,
                Err(_) => {
                    let text = raw.trim_start();
                    if text.starts_with('{') || text.strip_prefix('[').is_some_and(|s| s.trim_start().starts_with(['{', '"'])) {
                        return None;
                    }
                    let lyrics = crate::lyrics::Lyrics::from_text(text);
                    return (!lyrics.lines.is_empty()).then_some(lyrics);
                }
            };
            &decoded
        } else {
            lines
        };
        crate::lyrics::timed_lines(
            lines.as_array()?.iter().filter_map(|line| {
                Some((number(&line["start_time_ms"])?, line["words"].as_str()?))
            }),
        ).or_else(|| {
            let text = lines.as_array()?.iter().filter_map(|line| line["words"].as_str().or_else(|| line.as_str()))
                .collect::<Vec<_>>().join("\n");
            let lyrics = crate::lyrics::Lyrics::from_text(&text);
            (!lyrics.lines.is_empty()).then_some(lyrics)
        })
    }

    fn search_until(
        &self,
        query: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<Track>, String> {
        let reply = self.client()?.request(
            json!({"type":"social","action":"search","category":"music","value":query}),
            &cancelled,
        )?;
        if cancelled() {
            return Err("Cancelled".into());
        }
        if let Some(row) = reply["results"].as_array().and_then(|rows| rows.first()) {
            self.state.lock().unwrap().legacy =
                row["artist"].is_str() && !row["artists"].is_array();
        }
        results(&reply)
    }
    pub fn cached(&self, song_id: u64) -> Option<Song> {
        self.state
            .lock()
            .unwrap()
            .songs
            .get(&song_id)
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(900))
            .map(|(_, song)| song.clone())
    }
    fn song(
        &self,
        client: &Arc<Client>,
        song_id: u64,
        cancel: &AtomicBool,
    ) -> Result<Song, String> {
        if let Some(song) = self.cached(song_id) {
            return Ok(song);
        }
        let stopped = || cancel.load(Ordering::Relaxed);
        let legacy = json!({"type":"social","action":"load_song","song_id":song_id});
        let current = json!({"type":"social","action":"music/get_track","payload":{"song_id":song_id,"includes":["album","genre","track_number","release_year","composer","bitrate"]}});
        let (first, second) = if self.state.lock().unwrap().legacy {
            (legacy, current)
        } else {
            (current, legacy)
        };
        let mut reply = client.request(first, stopped)?;
        if reply["song"].is_nil() {
            reply = client.request(second, stopped)?;
        }
        let song = parse_song(&reply["song"], song_id)?;
        let mut state = self.state.lock().unwrap();
        if !state
            .client
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, client))
        {
            return Err(AUTH.into());
        }
        if state.songs.len() >= 128 {
            state.songs.clear()
        }
        state.songs.insert(song_id, (Instant::now(), song.clone()));
        Ok(song)
    }
    // Foreground fallback only. Pin the connected client across search,
    // canonical song lookup and stream opening, even during account changes.
    pub fn matching_audio(&self, owner: &str, epoch: u64, source: &Track,
        cancel: &AtomicBool) -> Option<AudioFile> {
        let owner = format!("{:x}", Sha256::digest(owner.as_bytes()));
        let client = {
            let state = self.state.lock().ok()?;
            if state.epoch != epoch || state.owner.as_deref() != Some(&owner) { return None; }
            state.client.clone()?
        };
        let stopped = || cancel.load(Ordering::Acquire) || !client.active.load(Ordering::Acquire)
            || !self.state.lock().is_ok_and(|state| state.epoch == epoch
                && state.client.as_ref().is_some_and(|c| Arc::ptr_eq(c, &client)));
        if stopped() || source.title.trim().is_empty() || source.artists.trim().is_empty()
            || !source.duration_ms.is_finite() || source.duration_ms <= 0. { return None; }
        let deadline = Instant::now() + Duration::from_secs(3);
        // Element indexes the title separately from the artist name.
        let reply = client.request(
            json!({"type":"social","action":"search","category":"music","value":source.title.trim()}),
            || stopped() || Instant::now() >= deadline,
        ).ok()?;
        let candidate = matching_recording(source, results(&reply).ok()?)?;
        if stopped() { return None; }
        let id = candidate.id.strip_prefix("el:")?.parse().ok()?;
        let song = self.song(&client, id, cancel).ok()?;
        matching_recording(source, [song.track.clone()])?;
        if stopped() { return None; }
        let file = stream::open(client.clone(), song, cancel, true).ok()?;
        (!stopped()).then(|| file.alternate(&candidate.id))
    }

    pub(crate) fn audio(
        &self,
        song_id: u64,
        cancel: &AtomicBool,
        progressive: bool,
    ) -> Result<AudioFile, String> {
        let client = self.client()?;
        let song = self.song(&client, song_id, cancel)?;
        stream::open(client, song, cancel, progressive)
    }
    pub fn account_avatar(&self, epoch: u64) -> Result<String, String> {
        let reply = self.client()?.request(json!({"action":"__avatar"}), || self.epoch() != epoch)?;
        if self.epoch() != epoch { return Err(AUTH.into()); }
        Ok(reply.as_str().unwrap_or_default().to_owned())
    }

    /// Resolve artwork from the canonical track, never a file reference supplied by a playlist.
    pub fn share_cover(&self, track_id: &str, epoch: u64) -> Option<Vec<u8>> {
        let song = track_id.strip_prefix("el:")?.parse::<u64>().ok()?;
        let stale = || self.epoch() != epoch;
        if stale() { return None; }
        let reply = self.client().ok()?.request(
            json!({"type":"social","action":"music/get_track","payload":{"song_id":song}}), stale,
        ).ok()?;
        let item = track(&reply["song"])?;
        if item.id != track_id || stale() { return None; }
        let bytes = self.cover(&item.cover_url).ok()?;
        (!stale()).then_some(bytes)
    }

    pub fn cover(&self, url: &str) -> Result<Vec<u8>, String> {
        let raw = url.strip_prefix("element:").ok_or(INVALID)?;
        let client = self.client()?;
        if let Some(file) = raw.strip_prefix("cover/").filter(|s| safe_file(s)) {
            let reply=client.request(json!({"type":"download","action":"image","image":{"path":"music/covers","file":file},"lossless":false}),||false)?;
            return reply["file"]["buffer"]
                .as_slice()
                .map(Vec::from)
                .ok_or_else(|| INVALID.into());
        }
        stream::cover(client, raw.parse().map_err(|_| INVALID)?)
    }
}

fn matching_recording(source: &Track, rows: impl IntoIterator<Item = Track>) -> Option<Track> {
    let rows = rows.into_iter().filter(|row| row.id.starts_with("el:")
        && (source.duration_ms - row.duration_ms).abs() <= 2_000.
        && !matches!((source.explicit, row.explicit), (Some(a), Some(b)) if a != b)
        && crate::chart_match::same_artist_recording(source, row));
    crate::chart_match::playback_candidates(source, rows).into_iter().next()
}
