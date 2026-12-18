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
const LIMIT: u64 = 12 * 1024 * 1024;
type Songs = Vec<(String, String)>;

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
            let endpoint = if let Some((_, id)) =
                url.query_pairs().find(|(k, v)| k == "list" && safe(v))
            {
                format!(
                    "https://www.youtube.com/playlist?list={}",
                    id.strip_prefix("VL").unwrap_or(&id)
                )
            } else {
                let id = match parts.as_slice() {
                    [id] if host == "youtu.be" => id.to_string(),
                    ["embed" | "v" | "shorts", id] => id.to_string(),
                    _ => url.query_pairs().find(|(k, _)| k == "v")?.1.into_owned(),
                };
                if id.len() != 11 || !safe(&id) || crate::catalog::youtube_video_id(&id).is_none() {
                    return None;
                }
                format!("https://www.youtube.com/watch?v={id}")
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
                format!("https://api.deezer.com/playlist/{id}"),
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
        ("music.apple.com" | "geo.music.apple.com" | "itunes.apple.com", path) => {
            let (country, path) = match path {
                [country, rest @ ..]
                    if country.len() == 2 && country.bytes().all(|b| b.is_ascii_alphabetic()) =>
                {
                    (*country, rest)
                }
                _ => ("us", path),
            };
            let [kind @ ("playlist" | "album"), .., id] = path else {
                return None;
            };
            let valid = match *kind {
                "playlist" => id.strip_prefix("pl.").is_some_and(safe),
                "album" => id.parse::<u64>().is_ok(),
                _ => false,
            };
            if !valid {
                return None;
            }
            (
                "Apple Music",
                "apple",
                format!("https://music.apple.com/{country}/{kind}/{id}"),
            )
        }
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
        if self.source != "yandex" {
            return Err(FAILED);
        }
        let data = super::yandex_import::request(super::client()?.get(&self.endpoint), &cancelled)?;
        let list = &data["result"];
        let title = list["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Imported Yandex Music playlist")
            .chars()
            .take(200)
            .collect();
        let rows = list["tracks"].as_array().ok_or(FAILED)?;
        let songs = rows
            .iter()
            .filter_map(|row| {
                super::yandex_import::Song::parse(&row["track"]).map(|(_, song)| song)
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

    fn fetch(request: RequestBuilder) -> Result<String, &'static str> {
        let response = request
            .send()
            .and_then(|r| r.error_for_status())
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
            return apple(store, kind, id, |path| {
                if cancelled() {
                    return Err("");
                }
                let reply = api
                    .get(format!("https://api.music.apple.com{path}"))
                    .bearer_auth(token.trim())
                    .send()
                    .map_err(|_| FAILED)?;
                match reply.status().as_u16() {
                    401 => Err("Apple Music rejected the developer token. Check its validity and expiration."),
                    403 => Err("Access denied. Check app permissions."),
                    404 => Err("Apple Music item was not found."),
                    429 => Err("Too many requests. Wait a bit and try again."),
                    200 => serde_json::from_reader(std::io::BufReader::new(reply.take(LIMIT)))
                        .map_err(|_| FAILED),
                    _ => Err(FAILED),
                }
            });
        }
        if self.endpoint.starts_with("https://spotify.link/") {
            let target = self.resolve(&client)?;
            return target
                .decode(&Self::fetch(client.get(target.endpoint.clone()))?)
                .ok_or(FAILED);
        }
        let html = Self::fetch(client.get(&self.endpoint))?;
        if self.source == "deezer" {
            let data: Value = serde_json::from_str(&html).map_err(|_| FAILED)?;
            drop(html);
            return deezer(data, |offset| {
                if cancelled() {
                    return Err("");
                }
                let url = format!("{}/tracks?index={offset}&limit=100", self.endpoint);
                serde_json::from_str(&Self::fetch(client.get(url))?).map_err(|_| FAILED)
            });
        }
        self.decode(&html).ok_or(FAILED)
    }

    fn decode(&self, html: &str) -> Option<(String, Songs)> {
        let (title, songs): (Value, Songs) = match self.source {
            "spotify" => {
                let entity = ["__NEXT_DATA__", "initial-state", "session"]
                    .iter()
                    .find_map(|id| {
                        let data = embedded(html, &format!("id=\"{id}\""))?;
                        super::find_field(&data, "entity").cloned()
                    })?;
                let title = entity.get("title").unwrap_or(&entity["name"]);
                let spotify_song = |title: &Value, subtitle: &Value| {
                    let title = title.as_str()?.trim();
                    let artist = subtitle
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .replace(",\u{a0}", ", ");
                    let artist = if artist.is_empty() {
                        "Spotify Artist".to_owned()
                    } else {
                        artist
                    };
                    (!title.is_empty()).then(|| (title.to_owned(), artist))
                };
                let mut tracks: Songs = rows(&entity["trackList"])
                    .filter_map(|t| spotify_song(&t["title"], &t["subtitle"]))
                    .collect();
                if tracks.is_empty() && self.endpoint.contains("/embed/track/") {
                    tracks.extend(spotify_song(title, &entity["subtitle"]));
                }
                (title.clone(), tracks)
            }
            "apple" => {
                let data = embedded(html, "id=\"serialized-server-data\"").unwrap_or(Value::Null);
                let page = &data.get("data").unwrap_or(&data)[0]["data"];
                let header = &page["sections"][0]["items"][0];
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
                        tracks = linked;
                        title = schema["name"].clone();
                    }
                }
                if header["trackCount"]
                    .as_u64()
                    .is_some_and(|count| count > tracks.len() as u64)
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
        for t in rows(&page["data"]) {
            let attrs = &t["attributes"];
            items.extend(apple_song(&attrs["name"], &attrs["artistName"]));
        }
        let Some(next) = page["next"].as_str() else {
            return if items.is_empty() {
                Err(FAILED)
            } else {
                Ok((title, items))
            };
        };
        let next = next
            .strip_prefix("https://api.music.apple.com")
            .unwrap_or(next);
        if seen.len() >= 50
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
    mut fetch: impl FnMut(usize) -> Result<Value, &'static str>,
) -> Result<(String, Songs), &'static str> {
    let title = data["title"]
        .as_str()
        .unwrap_or("Deezer")
        .chars()
        .take(200)
        .collect();
    let total = data["nb_tracks"]
        .as_u64()
        .or_else(|| data["tracks"]["total"].as_u64())
        .unwrap_or_default();
    let mut page = data.get_mut("tracks").ok_or(FAILED)?.take();
    drop(data);
    let mut songs = vec![];
    let mut offset = 0;
    for index in 0..=60 {
        let tracks = page["data"].as_array().ok_or(FAILED)?;
        if tracks.is_empty() {
            return Err(FAILED);
        }
        offset += tracks.len();
        songs.extend(
            tracks
                .iter()
                .filter_map(|t| song(&t["title"], &t["artist"]["name"])),
        );
        if offset as u64 >= total && !page["next"].is_string() {
            return if songs.is_empty() {
                Err(FAILED)
            } else {
                Ok((title, songs))
            };
        }
        if index == 60 {
            return Err(FAILED);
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
        byline.and_then(model_text).unwrap_or("Unknown Artist"),
        duration.unwrap_or_default(),
    )?;
    track.artist_id = byline
        .and_then(|v| find_field(v, "browseId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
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
            if seen.insert(track.id.clone()) {
                tracks.push(track);
            }
        });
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
        if seen.insert(id) {
            ids.push(id);
        }
        if let Some((_, track)) = convert(row) {
            tracks.insert(id, track);
        }
    }
    let missing: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| !tracks.contains_key(id))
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
        .filter_map(|id| tracks.remove(&id))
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
                let html = Self::fetch(client.get(&endpoint)).ok()?;
                let (_, rest) = html.split_once("window.__sc_hydration")?;
                let mut data = embedded(rest.trim_start(), "=")?;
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
                if list["tracks"].as_array()?.is_empty() {
                    return None;
                }
                Some(list.take())
            };
            let list = match hydrated() {
                Some(data) => data,
                None => catalog
                    .soundcloud
                    .import_collection(&endpoint, &cancelled)
                    .map_err(|_| FAILED)?,
            };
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
            serde_json::from_str(&Self::fetch(request)?).map_err(|_| FAILED)
        };
        if let Some(id) = self
            .endpoint
            .strip_prefix("https://www.youtube.com/watch?v=")
        {
            let url = format!(
                "https://www.youtube.com/oembed?url=https://www.youtube.com/watch?v={id}&format=json"
            );
            let data: Value = Self::fetch(client.get(url))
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
        let load = |music| {
            let browse = |body| innertube(music, "browse", body);
            let page = browse(json!({"browseId":format!("VL{id}")}))?;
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
    fn apple_fallback_only_for_missing_store_and_rejects_foreign_continuations() {
        let mut calls = Vec::new();
        let result = apple("de", "playlist", "pl.x", |path| {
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
            apple("de", "playlist", "pl.x", |path| {
                assert!(path.contains("/de/"));
                Err("Too many requests. Wait a bit and try again.")
            })
            .is_err()
        );
        assert!(apple("us", "album", "123", |_| Ok(json!({"data":[]}))).is_err());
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
    fn deezer_large_collection_has_no_two_thousand_track_cutoff() {
        let page = |start: usize| {
            json!({"data": (start..start+100).map(|id|
            json!({"title":id.to_string(),"artist":{"name":"Artist"}})).collect::<Vec<_>>()})
        };
        let (_, songs) = deezer(json!({"tracks": page(0), "nb_tracks": 3100}), |i| {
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
        let (_, songs) = deezer(data, |offset| {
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
