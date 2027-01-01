//! Public playlist metadata only. Never forward account cookies or fetch a pasted URL directly.
use oryva_core::client_track::Track;
use reqwest::{
    Url,
    blocking::{Client, RequestBuilder},
    redirect::Policy,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    time::Duration,
};

const FAILED: &str = "Failed to import playlist";
const INCOMPLETE: &str = "Incomplete playlist. Check access and try again.";
use super::yandex_import::{ImportTrack, send_import};
const LIMIT: u64 = 12 * 1024 * 1024;
type Songs = Vec<(String, String)>;

pub struct ImportAlbum {
    pub title: String,
    pub songs: Songs,
    pub recordings: Vec<Option<Track>>,
    pub(super) durations: Vec<f64>,
    pub(super) numbers: Vec<Option<u32>>,
    artist: String,
}

impl ImportAlbum {
    fn from_lookup(data: &Value, id: u64, art: &mut Artwork) -> Option<Self> {
        let album = rows(&data["results"]).find(|r| r["collectionId"] == id && r["wrapperType"] == "collection")?;
        let mut tracks: Vec<_> = rows(&data["results"])
            .filter(|r| r["collectionId"] == id && r["kind"] == "song").collect();
        // Apple includes bonus videos in the collection count but not in the audio track list.
        let videos = rows(&data["results"])
            .filter(|r| r["collectionId"] == id && r["kind"] == "music-video").count();
        if tracks.is_empty() || (tracks.len() + videos) as u64 != album["trackCount"].as_u64()? { return None; }
        tracks.sort_by_key(|r| (r["discNumber"].as_u64(), r["trackNumber"].as_u64()));
        let mut songs = Vec::new();
        let mut durations = Vec::new();
        for row in tracks {
            songs.push(song(&row["trackName"], &row["artistName"])?);
            durations.push(row["trackTimeMillis"].as_f64()?);
        }
        let title = album["collectionName"].as_str()?.to_owned();
        let artist = album["artistName"].as_str()?.to_owned();
        art.cover = image(&album["artworkUrl100"]).unwrap_or_default();
        for pair in songs.iter().take(3) { art.previews.insert(pair.clone(), art.cover.clone()); }
        Some(Self::new(title, artist, songs, durations))
    }

    pub(crate) fn match_release(&mut self, candidates: Vec<Track>) {
        let mut used: HashSet<_> = self.recordings.iter().flatten().map(|t| t.id.clone()).collect();
        for (i, (title, credits)) in self.songs.iter().enumerate() {
            if self.recordings[i].is_some() || self.durations[i] <= 0. { continue; }
            // Apple puts guests in the artist field. Other services often put
            // them in the title. Preserve numbered parts, live and remix tags.
            let lead = credits.split(',').next().unwrap_or("").split(" & ").next().unwrap_or("").trim();
            let mut candidates = candidates.iter().enumerate().filter(|(_,t)| !used.contains(&t.id)
                && crate::chart_match::album_match(title, lead, self.durations[i], t)
                && crate::chart_match::import_version_matches(title, &t.title)).collect::<Vec<_>>();
            let distance = |(index, t): &(usize, &Track)| {
                let position_match = self.numbers.get(i).copied().flatten() == Some(*index as u32 + 1);
                (t.duration_ms - self.durations[i]).abs() - if position_match { 1500. } else { 0. }
            };
            candidates.sort_by(|a,b| distance(a).total_cmp(&distance(b)));
            if let Some(first) = candidates.first()
                && candidates.get(1).is_none_or(|t| distance(t) - distance(first) > 1000.) {
                let track = first.1;
                used.insert(track.id.clone());
                self.recordings[i] = Some(track.clone());
            }
        }
    }

    pub(crate) fn catalog_tracks(self, id: &str, cover: &str) -> Vec<Track> {
        self.songs.into_iter().zip(self.recordings).enumerate().map(|(i, ((title, artists), track))| {
            track.unwrap_or_else(|| Track {
                id: format!("unavailable:{id}:{i}"), title, artists, duration_ms: self.durations[i],
                cover_url: cover.into(), catalog_unavailable: Some(true), ..Default::default()
            })
        }).collect()
    }

    pub(super) fn resolve(&mut self, catalog: &crate::catalog::Catalog, cancelled: impl Fn() -> bool) {
        self.resolve_cached(catalog, cancelled, &mut HashMap::new());
    }

    pub(super) fn resolve_cached(&mut self, catalog: &crate::catalog::Catalog, cancelled: impl Fn() -> bool,
        cache: &mut HashMap<String, Vec<Track>>) {
        use oryva_core::catalog::{DetailKind, Details, SearchResult};
        let query = format!("{} {}", self.artist, self.title);
        if cancelled() { return; }
        let hits = catalog.search_typed_collections(&query, "album").unwrap_or_default();
        let key = crate::chart_match::normalize(&self.title);
        let same_release = |title: &str| {
            let name = crate::chart_match::normalize(title);
            name == key || matches!(name.strip_prefix(&key), Some(" deluxe" | " deluxe version" | " deluxe edition" | " expanded edition"))
        };
        let releases = |hits: Vec<SearchResult>| hits.into_iter().filter_map(|hit| match hit {
            SearchResult::Album(hit) if same_release(&hit.title) => Some(hit.id),
            _ => None,
        }).take(3).collect::<Vec<_>>();
        let mut ids = releases(hits);
        let mut retried = false;
        for i in 0..4 {
            // Some catalog indexes only return the release for its exact title.
            if !retried && i == ids.len() && self.recordings.iter().all(Option::is_none) && !cancelled() {
                retried = true;
                let alternatives = releases(catalog.search_typed_collections(&self.title, "album").unwrap_or_default());
                for id in alternatives { if !ids.contains(&id) { ids.push(id); } }
            }
            let Some(id) = ids.get(i) else { break };
            if cancelled() { return; }
            if let Some(tracks) = cache.get(id) {
                self.match_release(tracks.clone());
                if self.recordings.iter().all(Option::is_some) { break; }
                continue;
            }
            let details = if let Some((details, editions)) = catalog.album_with_editions(id, true) {
                for edition in editions {
                    if same_release(&edition.title) && !ids.contains(&edition.id) { ids.push(edition.id); }
                }
                details
            } else if let Ok(Details::Album(details)) = catalog.details(DetailKind::Album, id) {
                details
            } else { continue };
            if !same_release(&details.album.title) { continue; }
            let tracks: Vec<_> = details.tracks.into_iter().map(|t| catalog.oryva_track(t.track)).collect();
            if cache.len() < 32 && tracks.len() <= 300 { cache.insert(ids[i].clone(), tracks.clone()); }
            self.match_release(tracks);
            if self.recordings.iter().all(Option::is_some) { break; }
        }
    }

    pub(super) fn new(title: String, artist: String, songs: Songs, durations: Vec<f64>) -> Self {
        Self { title, artist, recordings: vec![None; songs.len()], songs, durations, numbers: Vec::new() }
    }
}

#[derive(Default)]
pub struct Artwork {
    pub metadata: Vec<ImportTrack>,
    pub received: usize,
    pub total: Option<usize>,
    pub cover: String,
    pub previews: HashMap<(String, String), String>,
    album_artist: String,
    timings: HashMap<(String, String), f64>,
}

impl Artwork {
    fn complete_spotify_playlist(&self) -> bool {
        self.received > 0 && self.total == Some(self.received)
    }

    pub fn resolve_album(&self, catalog: &crate::catalog::Catalog, title: &str, songs: &Songs,
        cancelled: impl Fn() -> bool) -> Option<ImportAlbum> {
        if self.album_artist.is_empty() || self.timings.is_empty() { return None; }
        // Authenticated Spotify results may differ from the embed's preview.
        // Never transfer a duration using only its position.
        let durations = songs.iter().map(|pair| self.timings.get(pair).copied().unwrap_or_default()).collect();
        let mut album = ImportAlbum::new(title.into(), self.album_artist.clone(), songs.clone(), durations);
        album.resolve(catalog, cancelled);
        Some(album)
    }
}

pub(crate) fn image(value: &Value) -> Option<String> {
    if let Some(items) = value.as_array() {
        return items.iter().filter_map(|v| Some((v["width"].as_u64().unwrap_or(0), image(v)?)))
            .max_by_key(|(width, _)| *width).map(|(_, url)| url);
    }
    if value.is_object() {
        return ["url", "uri", "sources", "thumbnails", "items", "artwork", "image"]
            .iter().find_map(|k| value.get(k).and_then(image));
    }
    let raw = value.as_str()?.replace("{w}", "600").replace("{h}", "600")
        .replace("{f}", "jpg").replace("%%", "600x600");
    let raw = if raw.starts_with("//") { format!("https:{raw}") }
        else if raw.starts_with("avatars.yandex.net/") { format!("https://{raw}") } else { raw };
    let url = Url::parse(&raw).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https" || url.port().is_some() || !url.username().is_empty()
        || url.password().is_some() || url.as_str().len() > 1500
        || !["scdn.co", "spotifycdn.com", "mzstatic.com", "dzcdn.net", "deezer.com",
            "sndcdn.com", "ytimg.com", "ggpht.com", "googleusercontent.com", "avatars.yandex.net", "yastatic.net"]
            .iter().any(|d| host == *d || host.strip_suffix(d).is_some_and(|s| s.ends_with('.'))) {
        return None;
    }
    Some(url.to_string())
}

impl Artwork {
    fn preview(&mut self, song: &(String, String), value: &Value) {
        if self.previews.len() < 3 && let Some(url) = image(value) {
            self.previews.insert(song.clone(), url);
        }
    }
}

pub struct Playlist {
    pub name: &'static str,
    pub source: &'static str,
    endpoint: String,
}

pub fn parse(input: &str) -> Option<Playlist> {
    let input = input.trim();
    let url = Url::parse(input)
        .or_else(|_| Url::parse(&format!("https://{input}")))
        .ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    let parts: Vec<_> = url.path().trim_matches('/').split('/').collect();
    let safe = |id: &str| {
        !id.is_empty()
            && id.len() <= 160
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    };
    let (name, source, endpoint) = match (host, parts.as_slice()) {
        ("youtube.com" | "music.youtube.com" | "m.youtube.com" | "youtu.be", _) => {
            let video = match parts.as_slice() {
                [id] if host == "youtu.be" => Some(id.to_string()),
                ["embed" | "v" | "shorts", id] => Some(id.to_string()),
                _ => url.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v.into_owned()),
            };
            let endpoint = if let Some(id) = video.filter(|id| id.len() == 11 && safe(id) && crate::catalog::youtube_video_id(id).is_some()) {
                format!("https://www.youtube.com/watch?v={id}")
            } else if let Some((_, id)) =
                url.query_pairs().find(|(k, v)| k == "list" && safe(v))
            {
                format!(
                    "https://www.youtube.com/playlist?list={}",
                    id.strip_prefix("VL").unwrap_or(&id)
                )
            } else {
                return None;
            };
            ("YouTube", "youtube", endpoint)
        }
        ("open.spotify.com" | "spotify.com", [.., "collection", "tracks"]) => (
            "Spotify",
            "spotify",
            "https://open.spotify.com/collection/tracks".into(),
        ),
        ("spotify.link", [id]) if safe(id) => {
            ("Spotify", "spotify", format!("https://spotify.link/{id}"))
        }
        ("open.spotify.com" | "spotify.com", [.., kind @ ("playlist" | "album" | "track"), id])
            if safe(id) =>
        {
            (
                "Spotify",
                "spotify",
                format!("https://open.spotify.com/embed/{kind}/{id}"),
            )
        }
        (domain, [.., id])
            if (domain == "deezer.com" || domain.ends_with(".deezer.com"))
                && !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (
                "Deezer",
                "deezer",
                format!("https://api.deezer.com/{}/{id}", match parts.as_slice() {
                    [.., "track", _] => "track",
                    [.., "album", _] => "album",
                    [.., "playlist", _] => "playlist",
                    _ => return None,
                }),
            )
        }
        ("on.soundcloud.com", [id]) if safe(id) => (
            "SoundCloud",
            "soundcloud",
            format!("https://on.soundcloud.com/{id}"),
        ),
        ("soundcloud.com" | "m.soundcloud.com", [artist] | [artist, "likes"]) if safe(artist) => (
            "SoundCloud",
            "soundcloud",
            format!("https://soundcloud.com/{artist}/likes"),
        ),
        ("soundcloud.com" | "m.soundcloud.com", [artist, "sets", set])
            if safe(artist) && safe(set) =>
        {
            (
                "SoundCloud",
                "soundcloud",
                format!("https://soundcloud.com/{artist}/sets/{set}"),
            )
        }
        ("soundcloud.com" | "m.soundcloud.com", [artist, slug]) if safe(artist) && safe(slug) && *slug != "sets" =>
            ("SoundCloud", "soundcloud", format!("https://soundcloud.com/{artist}/{slug}")),
        ("music.apple.com" | "geo.music.apple.com" | "itunes.apple.com", path) => {
            let (country, path) = match path {
                [country, rest @ ..]
                    if country.len() == 2 && country.bytes().all(|b| b.is_ascii_alphabetic()) =>
                {
                    (*country, rest)
                }
                _ => ("us", path),
            };
            let [kind @ ("playlist" | "album" | "song"), .., id] = path else {
                return None;
            };
            let valid = match *kind {
                "playlist" => id.strip_prefix("pl.").is_some_and(safe),
                "album" | "song" => id.parse::<u64>().is_ok(),
                _ => false,
            };
            if !valid {
                return None;
            }
            let endpoint = if *kind == "album" && let Some((_, song)) = url.query_pairs().find(|(k, _)| k == "i") {
                format!("https://music.apple.com/{country}/song/{}", song.parse::<u64>().ok()?)
            } else {
                format!("https://music.apple.com/{country}/{kind}/{id}")
            };
            (
                "Apple Music",
                "apple",
                endpoint,
            )
        }
        ("music.yandex.ru" | "music.yandex.com" | "music.yandex.kz" | "music.yandex.by",
            ["track", id] | ["album", _, "track", id]) if id.parse::<u64>().is_ok() =>
            ("Yandex Music", "yandex", format!("https://api.music.yandex.net/tracks/{id}")),
        (
            "music.yandex.ru" | "music.yandex.com" | "music.yandex.kz" | "music.yandex.by",
            ["playlists", id],
        ) if id.strip_prefix("ps.").is_some_and(safe) => (
            "Yandex Music",
            "yandex",
            format!("https://api.music.yandex.net/playlist/{id}"),
        ),
        (
            "music.yandex.ru" | "music.yandex.com" | "music.yandex.kz" | "music.yandex.by",
            ["users", user, "playlists", id],
        ) if safe(user) && id.parse::<u64>().is_ok() => (
            "Yandex Music",
            "yandex",
            format!("https://api.music.yandex.net/users/{user}/playlists/{id}"),
        ),
        _ => return None,
    };
    Some(Playlist {
        name,
        source,
        endpoint,
    })
}

fn embedded(html: &str, marker: &str) -> Option<Value> {
    let (_, rest) = html.split_once(marker)?;
    let json = if marker.starts_with("id=") {
        rest.split_once('>')?.1
    } else {
        rest
    };
    serde_json::Deserializer::from_str(json)
        .into_iter()
        .next()?
        .ok()
}

fn song(title: &Value, artist: &Value) -> Option<(String, String)> {
    let title = title.as_str()?.trim();
    let artist = artist.as_str()?.trim();
    (!title.is_empty() && !artist.is_empty()).then(|| (title.into(), artist.into()))
}

fn apple_song(title: &Value, artist: &Value) -> Option<(String, String)> {
    let title = title.as_str()?.trim();
    let artists = artist
        .as_str()
        .unwrap_or("")
        .split([',', '&'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let artists = if artists.is_empty() {
        "Apple Music Artist".into()
    } else {
        artists
    };
    (!title.is_empty()).then(|| (title.to_owned(), artists))
}

fn rows(value: &Value) -> impl Iterator<Item = &Value> + Clone {
    value.as_array().into_iter().flatten()
}

impl Playlist {
    pub fn yandex_tracks(
        &self,
        cancelled: impl Fn() -> bool,
    ) -> Result<(String, usize, Vec<super::yandex_import::Song>), &'static str> {
        self.yandex_with_art(cancelled, &mut Artwork::default())
    }

    pub fn yandex_with_art(&self, cancelled: impl Fn() -> bool, art: &mut Artwork)
        -> Result<(String, usize, Vec<super::yandex_import::Song>), &'static str> {
        if self.source != "yandex" {
            return Err(FAILED);
        }
        let data = super::yandex_import::request(super::client()?.get(&self.endpoint), &cancelled)?;
        let list = &data["result"];
        art.cover = image(&list["cover"]).or_else(|| image(&list["ogImage"])).unwrap_or_default();
        if self.endpoint.contains("/tracks/") {
            let (_, song) = super::yandex_import::Song::parse(&list[0]).ok_or(FAILED)?;
            return Ok((song.preview().0, 1, vec![song]));
        }
        let title = list["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Imported Yandex Music playlist")
            .chars()
            .take(200)
            .collect();
        let rows = list["tracks"].as_array().ok_or(FAILED)?;
        if list["trackCount"].as_u64().is_some_and(|n| n != rows.len() as u64) {
            return Err(INCOMPLETE);
        }
        let songs = rows
            .iter()
            .enumerate()
            .filter_map(|(i,row)| {
                let (_, mut song) = super::yandex_import::Song::parse(&row["track"])?;
                song.position = Some(i);
                if art.previews.len() < 3 { art.preview(&song.preview(), &row["track"]["coverUri"]); }
                Some(song)
            })
            .collect();
        Ok((title, rows.len(), songs))
    }

    fn client() -> Result<Client, &'static str> {
        Client::builder()
            .user_agent(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36",
            )
            .timeout(Duration::from_secs(20))
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() < 3
                    && attempt.url().scheme() == "https"
                    && attempt.url().host_str() == attempt.previous()[0].host_str()
                {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .map_err(|_| FAILED)
    }

    fn fetch(request: RequestBuilder, cancelled: &impl Fn() -> bool) -> Result<String, &'static str> {
        let response = send_import(request, cancelled, FAILED)?
            .error_for_status()
            .map_err(|_| FAILED)?;
        let mut html = String::new();
        response
            .take(LIMIT + 1)
            .read_to_string(&mut html)
            .map_err(|_| FAILED)?;
        if html.len() as u64 > LIMIT {
            return Err(FAILED);
        }
        Ok(html)
    }

    // Rebuild a known provider endpoint instead of following a cross-host redirect.
    fn resolve(&self, client: &Client) -> Result<Playlist, &'static str> {
        let response = client.get(&self.endpoint).send().map_err(|_| FAILED)?;
        response
            .headers()
            .get("location")
            .and_then(|h| h.to_str().ok())
            .and_then(parse)
            .filter(|p| {
                p.source == self.source
                    && (p.endpoint.starts_with("https://open.spotify.com/embed/")
                        || p.endpoint.starts_with("https://soundcloud.com/"))
            })
            .ok_or(FAILED)
    }

    pub fn apple_album(&self, catalog: &crate::catalog::Catalog, cancelled: impl Fn() -> bool,
        art: &mut Artwork) -> Option<ImportAlbum> {
        let path = self.endpoint.strip_prefix("https://music.apple.com/")?;
        let (country, id) = path.split_once("/album/")?;
        let id = id.parse::<u64>().ok()?;
        if cancelled() { return None; }
        let url = format!("https://itunes.apple.com/lookup?id={id}&entity=song&country={country}&limit=200");
        let body = Self::fetch(Self::client().ok()?.get(url), &cancelled).ok()?;
        let mut album = ImportAlbum::from_lookup(&serde_json::from_str(&body).ok()?, id, art)?;
        album.resolve(catalog, cancelled);
        Some(album)
    }

    pub fn spotify_page(&self) -> Option<String> {
        if self.source != "spotify" {
            return None;
        }
        if self.endpoint.starts_with("https://spotify.link/") {
            return self.resolve(&Self::client().ok()?).ok()?.spotify_page();
        }
        Some(self.endpoint.replace("/embed/", "/"))
    }

    pub fn read(&self, cancelled: impl Fn() -> bool) -> Result<(String, Songs), &'static str> {
        self.read_with_art(cancelled, &mut Artwork::default())
    }

    pub fn read_with_art(&self, cancelled: impl Fn() -> bool, art: &mut Artwork) -> Result<(String, Songs), &'static str> {
        if cancelled() {
            return Err("");
        }
        let client = Self::client()?;
        if self.endpoint.ends_with("/collection/tracks") {
            return Err("Sign in to Spotify");
        }
        if self.source == "apple"
            && let Ok(token) = std::env::var("ORYVA_APPLE_MUSIC_DEVELOPER_TOKEN")
            && !token.trim().is_empty()
        {
            let api = Client::builder()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(20))
                .build()
                .map_err(|_| FAILED)?;
            let path = self
                .endpoint
                .strip_prefix("https://music.apple.com/")
                .ok_or(FAILED)?;
            let mut parts = path.split('/');
            let store = parts.next().ok_or(FAILED)?;
            let kind = parts.next().ok_or(FAILED)?;
            let id = parts.next().ok_or(FAILED)?;
            return apple(store, kind, id, art, |path| {
                if cancelled() {
                    return Err("");
                }
                let reply = send_import(api
                    .get(format!("https://api.music.apple.com{path}"))
                    .bearer_auth(token.trim()), &cancelled, FAILED)?;
                match reply.status().as_u16() {
                    401 => Err("Apple Music rejected the developer token. Check its validity and expiration."),
                    403 => Err("Access denied. Check app permissions."),
                    404 => Err("Apple Music item was not found."),
                    429 => Err("Too many requests. Wait a bit and try again."),
                    200 => {
                        let data: Value = serde_json::from_reader(std::io::BufReader::new(reply.take(LIMIT)))
                            .map_err(|_| FAILED)?;
                        Ok(data)
                    }
                    _ => Err(FAILED),
                }
            });
        }
        if self.endpoint.starts_with("https://spotify.link/") {
            let target = self.resolve(&client)?;
            return target.read_with_art(cancelled, art);
        }
        if self.source == "apple" && let Some((prefix, id)) = self.endpoint.split_once("/song/") {
            let country = prefix.rsplit('/').next().ok_or(FAILED)?;
            let reply = Self::fetch(client.get(format!("https://itunes.apple.com/lookup?id={id}&country={country}")), &cancelled)?;
            let data: Value = serde_json::from_str(&reply).map_err(|_| FAILED)?;
            let row = rows(&data["results"]).find(|t| t["trackId"].as_u64() == id.parse().ok()).ok_or(FAILED)?;
            let item = apple_song(&row["trackName"], &row["artistName"]).ok_or(FAILED)?;
            art.preview(&item, &row["artworkUrl100"]);
            return Ok((item.0.clone(), vec![item]));
        }
        let html = Self::fetch(client.get(&self.endpoint), &cancelled)?;
        if self.source == "deezer" {
            let data: Value = serde_json::from_str(&html).map_err(|_| FAILED)?;
            if self.endpoint.contains("/album/") {
                art.album_artist = data["artist"]["name"].as_str().unwrap_or_default().into();
                for track in rows(&data["tracks"]["data"]) {
                    if let Some(pair) = song(&track["title"], &track["artist"]["name"])
                        && let Some(seconds) = track["duration"].as_f64() {
                        art.timings.insert(pair, seconds * 1000.);
                    }
                }
            }
            art.cover = ["cover_xl", "cover_big", "cover_medium", "cover", "picture_xl", "picture_big", "picture_medium", "picture"].iter()
                .find_map(|key| image(&data[key])).unwrap_or_default();
            for t in rows(&data["tracks"]["data"]).take(3) {
                if let Some(pair) = song(&t["title"], &t["artist"]["name"]) {
                    art.preview(&pair, &t["album"]["cover_medium"]);
                }
            }
            drop(html);
            if self.endpoint.contains("/track/") {
                let item = song(&data["title"], &data["artist"]["name"]).ok_or(FAILED)?;
                return Ok((item.0.clone(), vec![item]));
            }
            return deezer(data, art, |offset| {
                if cancelled() {
                    return Err("");
                }
                let url = format!("{}/tracks?index={offset}&limit=100", self.endpoint);
                serde_json::from_str(&Self::fetch(client.get(url), &cancelled)?).map_err(|_| FAILED)
            });
        }
        let mut result = self.decode_with_art(&html, art).ok_or(FAILED)?;
        if self.source == "spotify" && (result.0 == "Spotify" || art.cover.is_empty())
            && !cancelled() && let Some(page) = self.spotify_page()
            && let Ok(raw) = Self::fetch(client.get("https://open.spotify.com/oembed").query(&[("url", page)]), &cancelled)
            && let Ok(meta) = serde_json::from_str::<Value>(&raw) {
            if result.0 == "Spotify" && let Some(title) = meta["title"].as_str().filter(|s| !s.trim().is_empty()) {
                result.0 = title.trim().chars().take(200).collect();
            }
            if art.cover.is_empty() { art.cover = image(&meta["thumbnail_url"]).unwrap_or_default(); }
        }
        if self.source == "spotify" && self.endpoint.contains("/playlist/")
            && !art.complete_spotify_playlist() {
            return Err(INCOMPLETE);
        }
        Ok(result)
    }

    #[cfg(test)]
    fn decode(&self, html: &str) -> Option<(String, Songs)> {
        self.decode_with_art(html, &mut Artwork::default())
    }

    fn decode_with_art(&self, html: &str, art: &mut Artwork) -> Option<(String, Songs)> {
        let (title, songs): (Value, Songs) = match self.source {
            "spotify" => {
                let entity = ["__NEXT_DATA__", "initial-state", "session"]
                    .iter()
                    .find_map(|id| {
                        let data = embedded(html, &format!("id=\"{id}\""))?;
                        super::find_field(&data, "entity").cloned()
                    })?;
                art.cover = image(&entity["coverArt"]).or_else(|| image(&entity["visualIdentity"]["image"]))
                    .or_else(|| image(&entity["images"])).unwrap_or_default();
                let title = [&entity["name"], &entity["title"]].into_iter()
                    .find(|v| v.as_str().is_some_and(|s| !s.trim().is_empty() && s != "Spotify"))
                    .unwrap_or(&entity["title"]);
                let spotify_song = |title: &Value, item: &Value| {
                    let title = title.as_str()?.trim();
                    let subtitle = item["subtitle"].as_str().unwrap_or_default().trim();
                    let artist = if subtitle.is_empty() {
                        let artists = &item["artists"];
                        rows(artists.get("items").unwrap_or(artists))
                            .filter_map(|a| a["name"].as_str().or_else(|| a["profile"]["name"].as_str()).or_else(|| a.as_str()))
                            .map(str::trim).filter(|name| !name.is_empty())
                            .collect::<Vec<_>>().join(", ")
                    } else {
                        subtitle.replace(",\u{a0}", ", ")
                    };
                    (!title.is_empty()).then(|| (title.to_owned(), artist))
                };
                let tracks: Songs = if self.endpoint.contains("/embed/track/") {
                    vec![spotify_song(title, &entity)?]
                } else {
                    if self.endpoint.contains("/embed/album/") {
                        art.album_artist = entity["subtitle"].as_str().unwrap_or_default().trim().into();
                    }
                    art.received = entity["trackList"].as_array()?.len();
                    art.total = entity["totalCount"].as_u64().or_else(|| entity["trackCount"].as_u64())
                        .and_then(|n| usize::try_from(n).ok());
                    rows(&entity["trackList"]).enumerate()
                    .filter_map(|(i,t)| {
                        let pair = spotify_song(&t["title"], t)?;
                        let ms = t["duration"].as_f64().filter(|v| *v > 0.);
                        art.metadata.push(ImportTrack {
                            source: "spotify", source_id: t["uri"].as_str().map(str::to_owned),
                            title: pair.0.clone(), artists: pair.1.split(", ").filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                            position: Some(i), duration_ms: ms, explicit: t["isExplicit"].as_bool(),
                            ..Default::default()
                        });
                        if !art.album_artist.is_empty() && let Some(ms) = t["duration"].as_f64() {
                            art.timings.insert(pair.clone(), ms);
                        }
                        art.preview(&pair, t.get("coverArt").unwrap_or(&t["albumOfTrack"]["coverArt"]));
                        Some(pair)
                    })
                    .collect()
                };
                (title.clone(), tracks)
            }
            "apple" => {
                let data = embedded(html, "id=\"serialized-server-data\"").unwrap_or(Value::Null);
                let page = &data.get("data").unwrap_or(&data)[0]["data"];
                let header = &page["sections"][0]["items"][0];
                art.cover = image(&header["artwork"]).or_else(|| image(&page["seoData"]["ogImage"])).unwrap_or_default();
                let mut tracks: Songs = rows(&page["sections"])
                    .flat_map(|s| rows(&s["items"]))
                    .filter_map(|item| {
                        let t = &item["contentDescriptor"];
                        if !matches!(t["kind"].as_str(), Some("song" | "songs")) {
                            return None;
                        }
                        apple_song(&t["name"], &t["artistName"]).or_else(|| {
                            apple_song(
                                &item["title"],
                                item.get("artistName").unwrap_or(&item["subtitle"]),
                            )
                        }).inspect(|pair| {
                            art.preview(pair, &item["artwork"]);
                            let mut artists: Vec<_> = rows(&item["subtitleLinks"])
                                .filter_map(|a| a["title"].as_str()).filter(|s| !s.trim().is_empty())
                                .map(str::to_owned).collect();
                            if artists.is_empty() { artists.push(pair.1.clone()); }
                            art.metadata.push(ImportTrack {
                                source: "apple", position: Some(art.metadata.len()), title: pair.0.clone(), artists,
                                source_id: t["identifiers"]["storeAdamID"].as_str().map(str::to_owned),
                                source_url: t["url"].as_str().map(str::to_owned),
                                duration_ms: item["duration"].as_f64().filter(|v| *v > 0.),
                                track_number: item["trackNumber"].as_u64().and_then(|n| n.try_into().ok()),
                                cover_url: image(&item["artwork"]), explicit: item["showExplicitBadge"].as_bool(),
                                ..Default::default()
                            });
                        })
                    })
                    .collect();
                let mut title = header
                    .get("title")
                    .unwrap_or(&page["seoData"]["title"])
                    .clone();
                if let Some(schema) = html
                    .split("application/ld+json")
                    .skip(1)
                    .find_map(|s| embedded(s, ">"))
                {
                    let linked: Songs = rows(&schema["track"])
                        .chain(rows(&schema["tracks"]))
                        .chain(rows(&schema["track"]["itemListElement"]))
                        .filter_map(|row| {
                            let t = row.get("item").unwrap_or(row);
                            let artist = &t["byArtist"];
                            song(&t["name"], &artist["name"])
                                .or_else(|| song(&t["name"], &artist[0]["name"]))
                                .or_else(|| song(&t["name"], &schema["byArtist"]["name"]))
                        })
                        .collect();
                    if linked.len() > tracks.len() {
                        art.metadata.clear();
                        tracks = linked;
                        title = schema["name"].clone();
                    }
                    if art.cover.is_empty() { art.cover = image(&schema["image"]).unwrap_or_default(); }
                }
                art.received = tracks.len();
                art.total = header["trackCount"].as_u64().or_else(|| header["numTracks"].as_u64())
                    .and_then(|n| n.try_into().ok());
                if art.total.is_some_and(|count| count != tracks.len())
                {
                    return None;
                }
                (title, tracks)
            }
            _ => return None,
        };
        if songs.is_empty() {
            return None;
        }
        let title = title
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.name);
        Some((title.chars().take(200).collect(), songs))
    }
}

fn apple(
    store: &str,
    kind: &str,
    id: &str,
    art: &mut Artwork,
    mut fetch: impl FnMut(&str) -> Result<Value, &'static str>,
) -> Result<(String, Songs), &'static str> {
    let path = |store: &str| format!("/v1/catalog/{store}/{kind}s/{id}");
    let mut prefix = path(store);
    let mut data = fetch(&prefix).or_else(|err| {
        if store == "us" || err != "Apple Music item was not found." {
            return Err(err);
        }
        prefix = path("us");
        fetch(&prefix)
    })?;
    let resource = data.pointer_mut("/data/0").ok_or(FAILED)?;
    art.cover = image(&resource["attributes"]["artwork"]).unwrap_or_default();
    art.total = resource["attributes"]["trackCount"].as_u64().and_then(|n| usize::try_from(n).ok());
    if kind == "song" {
        let attrs = &resource["attributes"];
        let item = apple_song(&attrs["name"], &attrs["artistName"]).ok_or(FAILED)?;
        return Ok((item.0.clone(), vec![item]));
    }
    let title = resource["attributes"]["name"]
        .as_str()
        .unwrap_or("Apple Music")
        .chars()
        .take(200)
        .collect();
    let mut page = resource
        .pointer_mut("/relationships/tracks")
        .ok_or(FAILED)?
        .take();
    drop(data);
    let mut items = vec![];
    let mut seen = HashSet::new();
    loop {
        let batch = page["data"].as_array().ok_or(FAILED)?;
        if batch.is_empty() || art.received + batch.len() > 100_000 { return Err(INCOMPLETE); }
        if let Some(n) = page["meta"]["total"].as_u64() {
            let n = usize::try_from(n).map_err(|_| INCOMPLETE)?;
            if *art.total.get_or_insert(n) != n { return Err(INCOMPLETE); }
        }
        for t in batch {
            let position = art.received;
            art.received += 1;
            let attrs = &t["attributes"];
            if let Some(pair) = apple_song(&attrs["name"], &attrs["artistName"]) {
                art.preview(&pair, &attrs["artwork"]);
                art.metadata.push(ImportTrack {
                    source: "apple", position: Some(position), title: pair.0.clone(), artists: vec![pair.1.clone()],
                    source_id: t["id"].as_str().map(str::to_owned), source_url: attrs["url"].as_str().map(str::to_owned),
                    duration_ms: attrs["durationInMillis"].as_f64().filter(|v| *v > 0.),
                    album: attrs["albumName"].as_str().map(str::to_owned),
                    release_date: attrs["releaseDate"].as_str().map(str::to_owned),
                    isrc: attrs["isrc"].as_str().map(str::to_owned), cover_url: image(&attrs["artwork"]),
                    track_number: attrs["trackNumber"].as_u64().and_then(|v| v.try_into().ok()),
                    disc_number: attrs["discNumber"].as_u64().and_then(|v| v.try_into().ok()),
                    explicit: attrs["contentRating"].as_str().map(|s| s == "explicit"),
                    ..Default::default()
                });
                items.push(pair);
            }
        }
        let Some(next) = page["next"].as_str() else {
            if art.total.is_some_and(|n| art.received != n) { return Err(INCOMPLETE); }
            return if items.is_empty() {
                Err(FAILED)
            } else {
                Ok((title, items))
            };
        };
        let next = next
            .strip_prefix("https://api.music.apple.com")
            .unwrap_or(next);
        if seen.len() >= 2048
            || !next.starts_with(&format!("{prefix}/tracks?"))
            || !seen.insert(next.to_owned())
        {
            return Err(FAILED);
        }
        page = fetch(next)?;
    }
}

fn deezer(
    mut data: Value,
    art: &mut Artwork,
    mut fetch: impl FnMut(usize) -> Result<Value, &'static str>,
) -> Result<(String, Songs), &'static str> {
    let title = data["title"]
        .as_str()
        .unwrap_or("Deezer")
        .chars()
        .take(200)
        .collect();
    art.total = data["nb_tracks"]
        .as_u64()
        .or_else(|| data["tracks"]["total"].as_u64())
        .and_then(|n| usize::try_from(n).ok());
    let mut page = data.get_mut("tracks").ok_or(FAILED)?.take();
    drop(data);
    let mut songs = vec![];
    let mut offset = 0;
    let mut seen = HashSet::new();
    for index in 0..=2048 {
        let tracks = page["data"].as_array().ok_or(FAILED)?;
        if let Some(n) = page["total"].as_u64()
            && *art.total.get_or_insert(usize::try_from(n).map_err(|_| INCOMPLETE)?) as u64 != n {
            return Err(INCOMPLETE);
        }
        if tracks.is_empty() || offset + tracks.len() > 100_000
            || art.total.is_some_and(|n| n > 100_000 || offset + tracks.len() > n)
            || page["next"].as_str().is_some_and(|s| !seen.insert(s.to_owned())) {
            return Err(INCOMPLETE);
        }
        for (i,t) in tracks.iter().enumerate() {
            let Some(pair) = song(&t["title"], &t["artist"]["name"]) else { continue };
            let mut artists = vec![pair.1.clone()];
            for name in rows(&t["contributors"]).filter_map(|a| a["name"].as_str()) {
                if !artists.iter().any(|a| a == name) { artists.push(name.into()); }
            }
            art.metadata.push(ImportTrack {
                source: "deezer", source_id: t["id"].as_u64().map(|n| n.to_string()),
                source_url: t["link"].as_str().map(str::to_owned), position: Some(offset+i),
                title: pair.0.clone(), artists, album: t["album"]["title"].as_str().map(str::to_owned),
                duration_ms: t["duration"].as_f64().filter(|d| *d > 0.).map(|s| s*1000.),
                isrc: t["isrc"].as_str().map(str::to_owned), release_date: t["release_date"].as_str().map(str::to_owned),
                track_number: t["track_position"].as_u64().and_then(|n| n.try_into().ok()),
                disc_number: t["disk_number"].as_u64().and_then(|n| n.try_into().ok()),
                explicit: t["explicit_lyrics"].as_bool(), cover_url: image(&t["album"]["cover_medium"]),
                ..Default::default()
            });
            songs.push(pair);
        }
        offset += tracks.len();
        art.received = offset;
        if art.total.is_none_or(|n| n == offset) && !page["next"].is_string() {
            return if songs.is_empty() {
                Err(FAILED)
            } else {
                Ok((title, songs))
            };
        }
        if index == 2048 {
            return Err(INCOMPLETE);
        }
        page = fetch(offset)?;
    }
    Err(FAILED)
}

fn video(id: &str, title: &str, artist: &str, duration_ms: f64) -> Option<Track> {
    if id.len() != 11 || crate::catalog::youtube_video_id(id)? != id || title.trim().is_empty() {
        return None;
    }
    Some(Track {
        id: id.into(),
        title: title.trim().into(),
        artists: artist.trim_end_matches(" - Topic").into(),
        duration_ms,
        cover_url: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
        ..Default::default()
    })
}

fn model_text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| super::tile_text(value))
        .or_else(|| value["content"].as_str())
}

fn youtube_row(item: &Value) -> Option<Track> {
    use super::{duration_ms, find_field};
    let (id, title, byline, duration) = if let Some(t) = item.get("lockupViewModel") {
        if !matches!(
            t["contentType"].as_str()?,
            "LOCKUP_CONTENT_TYPE_VIDEO"
                | "LOCKUP_CONTENT_TYPE_MOVIE"
                | "LOCKUP_CONTENT_TYPE_SHORT"
                | "LOCKUP_CONTENT_TYPE_STATION"
        ) {
            return None;
        }
        let meta = find_field(&t["metadata"], "lockupMetadataViewModel")?;
        let mut parts = find_field(meta, "metadataRows")
            .into_iter()
            .flat_map(rows)
            .flat_map(|line| rows(&line["metadataParts"]))
            .map(|part| &part["text"]);
        let first = parts.clone().next();
        let artist = parts
            .find(|part| find_field(part, "browseEndpoint").is_some())
            .or(first);
        let duration = ["badgeText", "text"].into_iter().find_map(|key| {
            find_field(&t["contentImage"], key)
                .and_then(model_text)
                .and_then(duration_ms)
        });
        (
            t["contentId"].as_str()?,
            model_text(&meta["title"])?,
            artist,
            duration,
        )
    } else if let Some(t) = item.get("musicResponsiveListItemRenderer") {
        let column =
            |i: usize| &t["flexColumns"][i]["musicResponsiveListItemFlexColumnRenderer"]["text"];
        let id = t["playlistItemData"]["videoId"]
            .as_str()
            .or_else(|| find_field(column(0), "videoId")?.as_str())?;
        let duration = find_field(&t["fixedColumns"], "text")
            .and_then(model_text)
            .and_then(duration_ms);
        (id, model_text(column(0))?, Some(column(1)), duration)
    } else if let Some(t) = item.get("tileRenderer") {
        if t["contentType"] != "TILE_CONTENT_TYPE_VIDEO" {
            return None;
        }
        let artist = t.pointer(
            "/metadata/tileMetadataRenderer/lines/0/lineRenderer/items/0/lineItemRenderer/text",
        );
        let duration = find_field(&t["header"], "thumbnailOverlayTimeStatusRenderer")
            .and_then(|v| model_text(&v["text"]))
            .and_then(duration_ms);
        (
            t["contentId"].as_str()?,
            super::tile_title(t)?,
            artist,
            duration,
        )
    } else {
        let t = [
            "playlistVideoRenderer",
            "playlistPanelVideoRenderer",
            "videoRenderer",
        ]
        .iter()
        .find_map(|key| item.get(*key))?;
        if t["isPlayable"] == false
            || t["style"] == "PLAYLIST_VIDEO_RENDERER_STYLE_RECOMMENDED_VIDEO"
        {
            return None;
        }
        let artist = ["shortBylineText", "longBylineText", "ownerText"]
            .iter()
            .find_map(|key| t.get(*key));
        let duration = t["lengthSeconds"]
            .as_f64()
            .or_else(|| t["lengthSeconds"].as_str()?.parse().ok())
            .filter(|s| s.is_finite() && *s > 0.)
            .map(|s| s * 1000.)
            .or_else(|| model_text(&t["lengthText"]).and_then(duration_ms));
        (
            t["videoId"].as_str()?,
            model_text(&t["title"])?,
            artist,
            duration,
        )
    };
    let mut track = video(
        id,
        title,
        byline.and_then(model_text).unwrap_or_default(),
        duration.unwrap_or_default(),
    )?;
    track.artist_id = byline
        .and_then(|v| find_field(v, "browseId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    track.playlist_item_id = find_field(item, "setVideoId").and_then(Value::as_str).map(str::to_owned);
    Some(track)
}

fn visit_rows(value: &Value, visit: &mut impl FnMut(Track)) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| visit_rows(item, visit)),
        Value::Object(map) => {
            if let Some(track) = youtube_row(value) {
                visit(track);
            } else {
                for child in map.values() {
                    visit_rows(child, visit);
                }
            }
        }
        _ => {}
    }
}

fn youtube(
    mut page: Value,
    mut fetch: impl FnMut(&str) -> Result<Value, &'static str>,
) -> Result<(String, Vec<Track>), &'static str> {
    let title = page["metadata"]["playlistMetadataRenderer"]["title"]
        .as_str()
        .unwrap_or("YouTube")
        .chars()
        .take(200)
        .collect();
    let mut seen = HashSet::new();
    let mut cursors = HashSet::new();
    let mut tracks = vec![];
    for _ in 0..500 {
        let tabs = super::find_field(&page, "tabs")
            .into_iter()
            .flat_map(rows)
            .map(|t| &t["tabRenderer"]);
        let main = tabs
            .clone()
            .find(|t| t["selected"] == true)
            .and_then(|t| t.get("content"))
            .or_else(|| tabs.filter_map(|t| t.get("content")).next())
            .or_else(|| page.get("contents"))
            .unwrap_or(&page);
        let items = super::find_field(&page, "continuationItems")
            .filter(|v| rows(v).next().is_some())
            .or_else(|| {
                [
                    "playlistVideoListRenderer",
                    "playlistVideoListContinuation",
                    "musicPlaylistShelfRenderer",
                    "musicPlaylistShelfContinuation",
                ]
                .iter()
                .filter_map(|key| super::find_field(main, key))
                .find(|v| rows(&v["contents"]).next().is_some())
            })
            .unwrap_or(main);
        visit_rows(items, &mut |track| {
            if seen.insert((track.id.clone(), track.playlist_item_id.clone())) {
                tracks.push(track);
            }
        });
        if tracks.len() > 100_000 || page["continuationItems"].as_array().is_some_and(Vec::is_empty) {
            return Err(INCOMPLETE);
        }
        let Some(token) = super::continuation(items).or_else(|| super::continuation(&page)) else {
            return if tracks.is_empty() {
                Err(FAILED)
            } else {
                Ok((title, tracks))
            };
        };
        if !cursors.insert(token.to_owned()) {
            return Err(FAILED);
        }
        page = fetch(token)?;
    }
    Err(FAILED)
}

fn soundcloud(
    list: &Value,
    mut fetch: impl FnMut(&[u64]) -> Result<Vec<Value>, &'static str>,
) -> Result<(String, Vec<Track>), &'static str> {
    let title = list["title"]
        .as_str()
        .unwrap_or("SoundCloud")
        .chars()
        .take(200)
        .collect();
    if list["track_count"].as_u64().is_some_and(|n| n != rows(&list["tracks"]).count() as u64) {
        return Err(INCOMPLETE);
    }
    let mut ids = Vec::new();
    let mut tracks = HashMap::new();
    let mut seen = HashSet::new();
    let convert = |t: &Value| {
        let id = t["id"].as_u64()?;
        let publisher = &t["publisher_metadata"]["artist"];
        let published = publisher.as_str().is_some_and(|s| !s.trim().is_empty());
        let (mut title, artists) = song(
            &t["title"],
            if published {
                publisher
            } else {
                &t["user"]["username"]
            },
        )?;
        if published
            && let Some((prefix, name)) = title.split_once(['-', '–', '—'])
            && !name.trim().is_empty()
            && prefix.trim().to_lowercase() == artists.to_lowercase()
        {
            title = name.trim().into();
        }
        let cover_url = [
            &t["artwork_url"],
            &list["artwork_url"],
            &t["user"]["avatar_url"],
        ]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|s| s.starts_with("https://i1.sndcdn.com/"))
        .unwrap_or_default()
        .into();
        Some((
            id,
            Track {
                id: format!("sc:{id}"),
                title,
                artists,
                cover_url,
                artist_id: t["user"]["id"].as_u64().map(|id| format!("sc_user_{id}")),
                duration_ms: t["duration"].as_f64().unwrap_or_default(),
                ..Default::default()
            },
        ))
    };
    for row in rows(&list["tracks"]) {
        let Some(id) = row["id"].as_u64() else {
            continue;
        };
        ids.push(id);
        if let Some((_, track)) = convert(row) {
            tracks.insert(id, track);
        }
    }
    let missing: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| !tracks.contains_key(id) && seen.insert(*id))
        .collect();
    for batch in missing.chunks(50) {
        tracks.extend(
            fetch(batch)?
                .iter()
                .filter_map(convert)
                .filter(|(id, _)| batch.contains(id)),
        );
    }
    let tracks: Vec<_> = ids
        .into_iter()
        .filter_map(|id| tracks.get(&id).cloned())
        .collect();
    if tracks.is_empty() {
        return Err(FAILED);
    }
    Ok((title, tracks))
}

impl Playlist {
    pub fn canonical_tracks(
        &self,
        catalog: &crate::catalog::Catalog,
        cancelled: impl Fn() -> bool,
    ) -> Result<(String, Vec<Track>), &'static str> {
        self.canonical_with_art(catalog, cancelled, &mut Artwork::default())
    }

    pub fn canonical_with_art(&self, catalog: &crate::catalog::Catalog, cancelled: impl Fn() -> bool,
        art: &mut Artwork) -> Result<(String, Vec<Track>), &'static str> {
        if cancelled() {
            return Err("");
        }
        let client = Self::client()?;
        if self.source == "soundcloud" {
            let endpoint = if self.endpoint.starts_with("https://on.soundcloud.com/") {
                self.resolve(&client)?.endpoint
            } else {
                self.endpoint.clone()
            };
            let hydrated = || {
                if endpoint.ends_with("/likes") {
                    return None;
                }
                let html = Self::fetch(client.get(&endpoint), &cancelled).ok()?;
                let (_, rest) = html.split_once("window.__sc_hydration")?;
                let mut data = embedded(rest.trim_start(), "=")?;
                if !endpoint.contains("/sets/") {
                    let track = data.as_array_mut()?.iter_mut().find(|v| v["hydratable"] == "sound")?
                        .get_mut("data")?.take();
                    return Some(json!({"title": track["title"], "tracks": [track]}));
                }
                let list = data
                    .as_array_mut()?
                    .iter_mut()
                    .find(|v| {
                        matches!(
                            v["hydratable"].as_str(),
                            Some("playlist" | "system_playlist" | "set")
                        )
                    })?
                    .get_mut("data")?;
                if list["tracks"].as_array()?.is_empty()
                    || list["track_count"].as_u64().is_some_and(|n| n != rows(&list["tracks"]).count() as u64) {
                    return None;
                }
                Some(list.take())
            };
            let list = match hydrated() {
                Some(data) => data,
                None if !endpoint.ends_with("/likes") && !endpoint.contains("/sets/") => return Err(FAILED),
                None => catalog
                    .soundcloud
                    .import_collection(&endpoint, &cancelled)
                    .map_err(|_| FAILED)?,
            };
            art.cover = image(&list["artwork_url"]).unwrap_or_default().replace("-large.", "-t500x500.");
            art.received = rows(&list["tracks"]).count();
            return soundcloud(&list, |ids| {
                if cancelled() {
                    return Err("");
                }
                catalog.soundcloud.import_tracks(ids).map_err(|_| FAILED)
            });
        }
        if self.source != "youtube" {
            return Err(FAILED);
        }
        let innertube = |music: bool,
                         action: &str,
                         mut body: Value|
         -> Result<Value, &'static str> {
            if cancelled() {
                return Err("");
            }
            let (host, profile, version, client_id) = if music {
                ("music", "WEB_REMIX", "1.20260911.08.00", "67")
            } else {
                ("www", "WEB", "2.20260911.00.00", "1")
            };
            body["context"] = json!({"client":{"clientName":profile,"clientVersion":version,"hl":"ru","gl":"US"},
                       "user":{"lockedSafetyMode":false}});
            let request = client
                .post(format!(
                    "https://{host}.youtube.com/youtubei/v1/{action}?prettyPrint=false"
                ))
                .header("x-youtube-client-name", client_id)
                .header("x-youtube-client-version", version)
                .header("x-origin", format!("https://{host}.youtube.com"))
                .json(&body);
            serde_json::from_str(&Self::fetch(request, &cancelled)?).map_err(|_| FAILED)
        };
        if let Some(id) = self
            .endpoint
            .strip_prefix("https://www.youtube.com/watch?v=")
        {
            let url = format!(
                "https://www.youtube.com/oembed?url=https://www.youtube.com/watch?v={id}&format=json"
            );
            let data: Value = Self::fetch(client.get(url), &cancelled)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let next = innertube(true, "next", json!({"videoId":id})).unwrap_or_default();
            if cancelled() {
                return Err("");
            }
            let item = next.pointer("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents/0/playlistPanelVideoRenderer")
                .filter(|item| item["videoId"].as_str().is_none_or(|v| v == id));
            let text = |key: &str| {
                item.and_then(|row| model_text(&row[key]))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            let name = text("title")
                .or_else(|| data["title"].as_str())
                .unwrap_or("YouTube Track");
            let artist = text("longBylineText")
                .or_else(|| data["author_name"].as_str())
                .unwrap_or("YouTube");
            let name = name
                .split_once(['-', '–', '—'])
                .filter(|(prefix, title)| {
                    prefix.trim().to_lowercase() == artist.trim().to_lowercase()
                        && !title.trim().is_empty()
                })
                .map_or(name, |(_, title)| title.trim());
            let track = video(id, name, artist, 0.).ok_or(FAILED)?;
            return Ok((name.chars().take(200).collect(), vec![track]));
        }
        let id = self.endpoint.split_once("list=").ok_or(FAILED)?.1;
        let mut load = |music| {
            let browse = |body| innertube(music, "browse", body);
            let page = browse(json!({"browseId":format!("VL{id}")}))?;
            art.cover = image(&page["microformat"]["microformatDataRenderer"]["thumbnail"])
                .or_else(|| super::find_field(&page["header"], "thumbnails").and_then(image))
                .or_else(|| super::find_field(&page["sidebar"], "thumbnails").and_then(image))
                .unwrap_or_default();
            youtube(page, |token| browse(json!({"continuation":token})))
        };
        load(false).or_else(|err| {
            if err.is_empty() || cancelled() {
                return Err("");
            }
            load(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "read-only public Spotify, Deezer and YouTube Music metadata"]
    fn live_public_album_imports() {
        let catalog = crate::catalog::Catalog::new().unwrap();
        for (link, count) in [("deezer.com/us/album/302127", 14),
            ("open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy", 18)] {
            let list = parse(link).unwrap();
            let mut art = Artwork::default();
            let (title, songs) = list.read_with_art(|| false, &mut art).unwrap();
            assert_eq!(songs.len(), count);
            let album = art.resolve_album(&catalog, &title, &songs, || false).unwrap();
            let missing: Vec<_> = album.recordings.iter().enumerate()
                .filter_map(|(i, t)| t.is_none().then_some(i+1)).collect();
            eprintln!("{link}: {title}, missing before individual search: {missing:?}");
            let result = crate::integrations::yandex_import::match_album(&catalog, &album, |_, _| true, |_, _| {}).unwrap();
            let ids: HashSet<_> = result.iter().filter(|t| t.proposal.is_none()).map(|r| &r.track.id).collect();
            eprintln!("{}: {}/{} confirmed", list.name, ids.len(), count);
            // Spotify also lists two bonus remixes absent from the 16-song
            // deluxe edition. Never fill these with the original recordings.
            let required = if list.source == "spotify" { 16 } else { count };
            assert!(ids.len() >= required);
            assert!(album.recordings[..required].iter().all(Option::is_some));
            for row in result.iter().filter(|r| r.proposal.is_none()).skip(required) {
                assert!(songs[required..].iter().zip(&album.durations[required..]).any(|((name, _), ms)|
                    crate::chart_match::album_match(name, "Pitbull", *ms, &row.track)));
            }
        }
    }

    #[test]
    #[ignore = "read-only public YouTube Music recording lookup"]
    fn live_playlist_recording_duration() {
        let catalog = crate::catalog::Catalog::new().unwrap();
        let tracks = catalog.recording_candidates("Daft Punk One More Time", "track", "One More Time", "Daft Punk").unwrap();
        assert!(tracks.iter().any(|t| t.title == "One More Time" && (t.duration_ms - 320000.).abs() <= 4000.));
    }

    #[test]
    fn deezer_album_is_not_a_playlist() {
        assert_eq!(parse("deezer.com/us/album/302127").unwrap().endpoint, "https://api.deezer.com/album/302127");
        assert!(parse("deezer.com/artist/302127").is_none());
    }

    #[test]
    #[ignore = "read-only public Apple Music and YouTube Music album check"]
    fn live_apple_score() {
        let link = parse("https://music.apple.com/us/album/grand-theft-auto-vi-original-score/6844984231?l=ru").unwrap();
        let catalog = crate::catalog::Catalog::new().unwrap();
        let album = link.apple_album(&catalog, || false, &mut Artwork::default()).unwrap();
        assert_eq!(album.songs.len(), 51);
        let missing: Vec<_> = album.recordings.iter().enumerate()
            .filter_map(|(i, t)| t.is_none().then_some(i + 1)).collect();
        assert!(missing.is_empty(), "unmatched positions: {missing:?}");
        let rows = crate::integrations::yandex_import::match_album(&catalog, &album, |_, _| true, |_, _| {}).unwrap();
        assert_eq!(rows.iter().map(|r| &r.track.id).collect::<HashSet<_>>().len(), 51);
        assert!(rows.iter().zip(&album.recordings).all(|(row, t)| row.track.id == t.as_ref().unwrap().id && row.proposal.is_none()));
    }

    #[test]
    fn apple_album_counts_bonus_video_but_rejects_missing_audio() {
        let mut data = json!({"results":[
            {"collectionId":1,"wrapperType":"collection","collectionName":"Album","artistName":"A","trackCount":2},
            {"collectionId":1,"kind":"song","trackNumber":1,"trackName":"Song","artistName":"A","trackTimeMillis":120000},
            {"collectionId":1,"kind":"music-video","trackNumber":2}
        ]});
        let album = ImportAlbum::from_lookup(&data, 1, &mut Artwork::default()).unwrap();
        assert_eq!(album.songs.len(), 1);
        data["results"][2]["collectionId"] = json!(2);
        assert!(ImportAlbum::from_lookup(&data, 1, &mut Artwork::default()).is_none());
    }

    #[test]
    fn apple_album_preserves_parts_and_rejects_wrong_recordings() {
        let data = json!({"results":[
            {"collectionId":1,"wrapperType":"collection","collectionName":"Score","artistName":"A","trackCount":2},
            {"collectionId":1,"kind":"song","trackNumber":2,"trackName":"Finale (II)","artistName":"A","trackTimeMillis":120000},
            {"collectionId":1,"kind":"song","trackNumber":1,"trackName":"Finale (I)","artistName":"A","trackTimeMillis":120000}
        ]});
        let mut album = ImportAlbum::from_lookup(&data, 1, &mut Artwork::default()).unwrap();
        let track = |id: &str, title: &str, artists: &str, duration_ms| Track {
            id: id.into(), title: title.into(), artists: artists.into(), duration_ms, ..Default::default()
        };
        album.match_release(vec![track("other", "Finale (I)", "B", 120000.),
            track("long", "Finale (I)", "A", 140000.), track("second", "Finale (II)", "A", 121000.)]);
        assert!(album.recordings[0].is_none());
        assert_eq!(album.recordings[1].as_ref().unwrap().id, "second");
        let tracks = album.catalog_tracks("apple-release:1", "");
        assert_eq!(tracks[0].catalog_unavailable, Some(true));
        assert_eq!(tracks[0].title, "Finale (I)");
        assert_eq!(tracks[1].id, "second");
    }

    #[test]
    fn apple_fallback_only_for_missing_store_and_rejects_foreign_continuations() {
        let mut calls = Vec::new();
        let result = apple("de", "playlist", "pl.x", &mut Artwork::default(), |path| {
            calls.push(path.to_owned());
            if path.contains("/de/") {
                return Err("Apple Music item was not found.");
            }
            Ok(
                json!({"data":[{"relationships":{"tracks":{"data":[{"attributes":{"name":"A","artistName":"B"}}],
                "next":"https://other.invalid/v1/catalog/us/playlists/pl.x/tracks?offset=1"}}}]}),
            )
        });
        assert!(result.is_err());
        assert_eq!(calls.len(), 2);
        assert!(
            apple("de", "playlist", "pl.x", &mut Artwork::default(), |path| {
                assert!(path.contains("/de/"));
                Err("Too many requests. Wait a bit and try again.")
            })
            .is_err()
        );
        assert!(apple("us", "album", "123", &mut Artwork::default(), |_| Ok(json!({"data":[]}))).is_err());
    }

    #[test]
    fn youtube_prefers_appended_rows_over_empty_tabs_and_follows_sibling_cursors() {
        let first = json!({"contents":{"playlistVideoListRenderer":{"contents":[]},"gridRenderer":{"items":[
            {"lockupViewModel":{"contentId":"abcdefghijk","contentType":"LOCKUP_CONTENT_TYPE_VIDEO",
                "metadata":{"lockupMetadataViewModel":{"title":{"content":"Title"}}}}}
        ]}},"nextContinuationData":{"continuation":"page2"}});
        let (_, tracks) = youtube(first, |token| {
            assert_eq!(token, "page2");
            Ok(json!({"tabs":[{"tabRenderer":{"selected":true,"content":{}}}],
                "appendContinuationItemsAction":{"continuationItems":[
                {"musicResponsiveListItemRenderer":{"playlistItemData":{"videoId":"lmnopqrstuv"},
                 "flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Track"}]}}}]}},
                {"playlistVideoRenderer":{"videoId":"abcdefghijk","title":"Duplicate"}},
                {"videoRenderer":{"videoId":"zzzzzzzzzzz","title":"Suggested","style":"PLAYLIST_VIDEO_RENDERER_STYLE_RECOMMENDED_VIDEO"}}
            ]}}))
        }).unwrap();
        assert_eq!(
            tracks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["Title", "Track"]
        );
    }

    #[test]
    fn spotify_embed_needs_independent_total_even_at_fifty() {
        let mut art = Artwork { received: 50, ..Default::default() };
        assert!(!art.complete_spotify_playlist());
        art.total = Some(1069);
        assert!(!art.complete_spotify_playlist());
        art.total = Some(50);
        assert!(art.complete_spotify_playlist());
    }

    #[test]
    fn deezer_short_initial_page_and_continuations() {
        let page = |n| json!({"data":vec![json!({"title":"Short","artist":{"name":"A"},"duration":34}); n]});
        let mut art = Artwork::default();
        let (_, songs) = deezer(json!({"nb_tracks":1069,"tracks":page(148)}), &mut art, |offset| {
            Ok(page((1069-offset).min(100)))
        }).unwrap();
        assert_eq!((songs.len(), art.received, art.metadata[1068].duration_ms), (1069,1069,Some(34000.)));
        assert!(deezer(json!({"nb_tracks":101,"tracks":page(50)}), &mut Artwork::default(), |_| Ok(page(0))).is_err());
    }

    #[test]
    fn apple_rejects_missing_tail_and_cursor_loops() {
        for next in [Value::Null, json!("/v1/catalog/us/playlists/pl.x/tracks?offset=1")] {
            let page = json!({"data":[{"attributes":{"artistName":"A","name":"Song"}}],"next":next});
            let mut calls = 0;
            assert!(apple("us","playlist","pl.x", &mut Artwork::default(), |_| {
                calls += 1;
                Ok(if calls == 1 { json!({"data":[{"attributes":{"trackCount":3},"relationships":{"tracks":page}}]}) }
                    else { page.clone() })
            }).is_err());
            assert!(calls <= 2);
        }
    }

    #[test]
    fn deezer_large_collection_has_no_two_thousand_track_cutoff() {
        let page = |start: usize| {
            json!({"data": (start..start+100).map(|id|
            json!({"title":id.to_string(),"artist":{"name":"Artist"}})).collect::<Vec<_>>()})
        };
        let (_, songs) = deezer(json!({"tracks": page(0), "nb_tracks": 3100}), &mut Artwork::default(), |i| {
            Ok(page(i))
        })
        .unwrap();
        assert_eq!(songs.len(), 3100);
        assert!(songs.iter().enumerate().all(|(i, s)| s.0 == i.to_string()));
    }

    #[test]
    fn youtube_preserves_identity_across_pages_and_skips_unavailable_videos() {
        let item = |id: &str| {
            json!({"playlistVideoRenderer":{"videoId":id,"title":{"runs":[{"text":"Same title"}]},
            "shortBylineText":{"runs":[{"text":"Artist - Topic"}]},"lengthSeconds":"123"}})
        };
        let first = json!({"metadata":{"playlistMetadataRenderer":{"title":"List"}},
            "playlistVideoListRenderer":{"contents":[item("abcdefghijk"),{"playlistVideoRenderer":{"videoId":"unavailable"}},
            {"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"next"}}}}]}});
        let (title,tracks)=youtube(first,|token|{
            assert_eq!(token,"next");
            Ok(json!({"appendContinuationItemsAction":{"continuationItems":[item("abcdefghijk"),item("lmnopqrstuv")]}}))
        }).unwrap();
        assert_eq!(title, "List");
        assert_eq!(
            tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["abcdefghijk", "lmnopqrstuv"]
        );
        assert_eq!(tracks[0].artists, "Artist");
        assert_eq!(tracks[0].duration_ms, 123000.);
        assert_eq!(
            parse("youtu.be/abcdefghijk?si=x").unwrap().endpoint,
            "https://www.youtube.com/watch?v=abcdefghijk"
        );
    }

    #[test]
    fn soundcloud_fetches_each_missing_id_once_and_preserves_positions() {
        let list = json!({"tracks":[{"id":3},{"id":3}],"track_count":2});
        let (_, tracks) = soundcloud(&list, |ids| {
            assert_eq!(ids, &[3]);
            Ok(vec![json!({"id":3,"title":"Intro","duration":23000,"user":{"username":"A"}})])
        }).unwrap();
        assert_eq!(tracks.len(),2);
        assert_eq!(tracks[0].duration_ms,23000.);
        assert!(soundcloud(&json!({"tracks":[{"id":3}],"track_count":51}), |_| panic!()).is_err());
    }

    #[test]
    fn soundcloud_resolves_sparse_rows_in_playlist_order() {
        let track = |id: u64| json!({"id":id,"title":"Same name","user":{"username":"Artist"}});
        let list = json!({"title":"Set","tracks":[track(3),{"id":2},{"id":1}]});
        let (_, tracks) = soundcloud(&list, |ids| {
            assert_eq!(ids, [2, 1]);
            Ok(vec![track(1), track(99), track(2)])
        })
        .unwrap();
        assert_eq!(
            tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["sc:3", "sc:2", "sc:1"]
        );
    }

    #[test]
    fn deezer_advances_past_unavailable_rows_without_following_external_urls() {
        let data = json!({"title":"List","nb_tracks":3,"tracks":{"next":"https://invalid.example/",
            "data":[{},{"title":"A","artist":{"name":"Artist"}}]}});
        let (_, songs) = deezer(data, &mut Artwork::default(), |offset| {
            assert_eq!(offset, 2);
            Ok(json!({"data":[{"title":"B","artist":{"name":"Artist"}}]}))
        })
        .unwrap();
        assert_eq!(songs.len(), 2);
        assert_eq!(songs[1].0, "B");
    }

    #[test]
    fn alternate_embed_and_album_links() {
        let track = parse("spotify.com/intl-de/track/abc?si=ignored").unwrap();
        let related = r#"<script id="initial-state">{"data":{"entity":{"name":"Song","subtitle":"Artist","trackList":[{"title":"Other","subtitle":"Else"}]}}}</script>"#;
        assert_eq!(track.decode(related).unwrap().1, [("Song".into(), "Artist".into())]);
        assert_eq!(parse("music.apple.com/de/album/name/123?i=456").unwrap().endpoint, "https://music.apple.com/de/song/456");
        assert_eq!(parse("music.yandex.ru/album/1/track/2").unwrap().endpoint, "https://api.music.yandex.net/tracks/2");
        assert_eq!(parse("deezer.com/us/track/9").unwrap().endpoint, "https://api.deezer.com/track/9");
        assert_eq!(parse("youtube.com/watch?v=abcdefghijk&list=PL_1").unwrap().endpoint, "https://www.youtube.com/watch?v=abcdefghijk");
        assert_eq!(parse("soundcloud.com/artist/song").unwrap().endpoint, "https://soundcloud.com/artist/song");
        let html = r#"<script id="initial-state">{"data":{"entity":{"name":"Song","subtitle":"Artist"}}}</script>"#;
        assert_eq!(
            track.decode(html).unwrap().1,
            [("Song".into(), "Artist".into())]
        );
        assert_eq!(
            parse("open.spotify.com/album/xyz").unwrap().endpoint,
            "https://open.spotify.com/embed/album/xyz"
        );
        assert_eq!(
            parse("geo.music.apple.com/album/example/123")
                .unwrap()
                .endpoint,
            "https://music.apple.com/us/album/123"
        );
    }

    #[test]
    fn playlist_links_use_canonical_public_endpoints() {
        for bad in [
            "https://open.spotify.com.fake/playlist/x",
            "https://soundcloud.com/a/sets/%2F",
            "https://youtube.com/watch?v=x",
            "https://user@music.apple.com/us/playlist/pl.x",
        ] {
            assert!(parse(bad).is_none());
        }
        let link = parse(" https://music.youtube.com/watch?v=abc&list=PL_1&si=ignored ").unwrap();
        assert_eq!(link.endpoint, "https://www.youtube.com/playlist?list=PL_1");
    }

    #[test]
    fn spotify_track_without_subtitle_uses_only_its_own_credits() {
        let track = parse("open.spotify.com/track/abc").unwrap();
        for (artists, expected) in [
            (json!([{"name":"Justice"}, {"name":"Tame Impala"}, {"name":"SZA"}]), "Justice, Tame Impala, SZA"),
            (json!({"items":[{"profile":{"name":"Justice"}}]}), "Justice"),
            (Value::Null, ""),
        ] {
            let data = json!({"entity":{"name":"Flower In A Hurricane","artists":artists,
                "trackList":[{"title":"Other","subtitle":"Else"}]}});
            let html = format!("<script id=\"__NEXT_DATA__\">{data}</script>");
            assert_eq!(track.decode(&html).unwrap().1[0].1, expected);
        }
    }

    #[test]
    fn public_artwork_keeps_the_playlist_separate_from_song_previews() {
        let list = parse("open.spotify.com/playlist/test").unwrap();
        let data = json!({"entity":{"name":"Fixture","title":"Spotify",
            "coverArt":{"sources":[{"width":64,"url":"https://i.scdn.co/small"},
                {"width":640,"url":"https://mosaic.scdn.co/large"}]},
            "trackList":[{"title":"Test","subtitle":"Artist","coverArt":{"sources":[{"url":"https://i.scdn.co/song"}]}}]}});
        let mut art = Artwork::default();
        let (name, songs) = list.decode_with_art(&format!("<script id=\"__NEXT_DATA__\">{data}</script>"), &mut art).unwrap();
        assert_eq!(name, "Fixture");
        assert_eq!(art.cover, "https://mosaic.scdn.co/large");
        assert_eq!(art.previews[&songs[0]], "https://i.scdn.co/song");
        for bad in ["https://scdn.co.invalid/test", "http://i.scdn.co/test", "https://user@i.scdn.co/test", "file:///test"] {
            assert!(image(&json!(bad)).is_none());
        }
        for host in ["i.ytimg.com", "i1.sndcdn.com", "is1-ssl.mzstatic.com", "cdn-images.dzcdn.net"] {
            assert!(image(&json!(format!("https://{host}/a"))).is_some());
        }
        assert_eq!(image(&json!("avatars.yandex.net/test/%%")).unwrap(), "https://avatars.yandex.net/test/600x600");
    }

    #[test]
    fn reads_public_track_metadata_without_script_execution() {
        let link = parse("open.spotify.com/intl-de/playlist/test").unwrap();
        let html = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"title":"List","trackList":[{"title":"Song","subtitle":"Artist"}]}}}}}}</script>"#;
        assert_eq!(
            link.decode(html),
            Some(("List".into(), vec![("Song".into(), "Artist".into())]))
        );
        assert!(link.decode("<html>login</html>").is_none());
    }
}
