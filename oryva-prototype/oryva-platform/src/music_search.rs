//! Catalog-only YouTube Music search through the public Oryva web transport.
use std::{collections::HashSet, io::Read, time::Instant};
#[cfg(test)]
use std::time::Duration;

use oryva_core::catalog::{
    Album, AlbumCredit, Artist, ArtistCredit, Cover, Playlist, SearchResult, Track,
};
use reqwest::{Url, blocking::Client};
use serde_json::{Value, json};

#[path = "release_metadata.rs"]
mod releases;
#[path = "music_vibe.rs"]
mod vibe;
#[path = "public_music.rs"]
mod public_music;

const PROXY_PATH: &str = "/v1/public/youtube/innertube/search";
pub(super) const WEB_REMIX_VERSION: &str = "1.20260911.08.00";
const ARTIST: &str = "MUSIC_PAGE_TYPE_ARTIST";
const ALBUM: &str = "MUSIC_PAGE_TYPE_ALBUM";
const PLAYLIST: &str = "MUSIC_PAGE_TYPE_PLAYLIST";

pub(super) fn search_until(
    client: &Client, origin: &Url, query: &str, kind: &str, deadline: Instant,
) -> Result<Vec<SearchResult>, String> {
    let payload = search_payload(query, kind)?;
    let request = client.post(origin.join(PROXY_PATH).expect("valid Oryva origin")).json(&payload);
    let response = music_response(request, "YouTube Music search", deadline)?;
    Ok(search_items(&response, kind))
}

pub(super) fn music_context() -> Value {
    // Match the original client's catalog locale. It keeps Cyrillic artist
    // names where the English Music response uses a transliterated name.
    json!({
        "client": {"clientName": "WEB_REMIX", "clientVersion": WEB_REMIX_VERSION, "hl": "ru", "gl": "US"},
        "user": {"lockedSafetyMode": false}
    })
}

fn search_payload(query: &str, kind: &str) -> Result<Value, String> {
    let mut payload = json!({ "query": query, "context": music_context() });
    let params = match kind {
        "all" => None,
        "track" => Some("EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D"),
        "artist" => Some("EgWKAQIgAWoKEAkQBRAKEAMQBA%3D%3D"),
        "album" => Some("EgWKAQIYAWoKEAkQBRAKEAMQBA%3D%3D"),
        "playlist" => Some("EgWKAQIoAWoKEAkQBRAKEAMQBA%3D%3D"),
        _ => return Err("Invalid music search type".into()),
    };
    if let Some(params) = params {
        payload["params"] = params.into();
    }
    Ok(payload)
}

fn search_items(response: &Value, kind: &str) -> Vec<SearchResult> {
    map(response)
        .into_iter()
        .filter(|item| kind == "all" || identity(item).0 == kind)
        .collect()
}

// A read-only POST. Keep the existing deadline across both attempts and
// request compressed JSON to reduce exposure to mid-body disconnects.
fn music_response(request: reqwest::blocking::RequestBuilder, service: &str, deadline: Instant) -> Result<Value, String> {
    use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONNECTION, CONTENT_ENCODING};
    const LIMIT: u64 = 2 * 1024 * 1024;
    for attempt in 0..2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { break; }
        let mut request = request.try_clone().ok_or("Invalid Music request")?
            .header(ACCEPT, "application/json")
            .header(ACCEPT_ENCODING, "gzip")
            .timeout(remaining);
        if attempt != 0 { request = request.header(CONNECTION, "close"); }
        let response = super::send(request, service)?;
        let gzip = response.headers().get(CONTENT_ENCODING)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"gzip"));
        let mut bytes = Vec::new();
        let read = if gzip {
            flate2::read::GzDecoder::new(response.take(LIMIT + 1)).take(LIMIT + 1).read_to_end(&mut bytes)
        } else {
            response.take(LIMIT + 1).read_to_end(&mut bytes)
        };
        if bytes.len() as u64 > LIMIT { return Err(format!("{service}: response too large")); }
        if read.is_err() { continue; }
        match serde_json::from_slice(&bytes) {
            Ok(value) => return Ok(value),
            Err(error) if error.is_eof() => continue,
            Err(_) => return Err(format!("{service}: invalid catalog response")),
        }
    }
    Err(format!("{service}: interrupted response"))
}

fn values(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(value: &Value) -> Option<String> {
    let value = value["simpleText"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            values(&value["runs"])
                .iter()
                .filter_map(|run| run["text"].as_str())
                .collect()
        });
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn browse_kind(endpoint: &Value) -> Option<&str> {
    endpoint
        .pointer(
            "/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
        )?
        .as_str()
}

fn linked_artist(run: &Value) -> Option<ArtistCredit> {
    let endpoint = &run["navigationEndpoint"]["browseEndpoint"];
    if !matches!(
        browse_kind(endpoint),
        Some(ARTIST | "MUSIC_PAGE_TYPE_USER_CHANNEL")
    ) {
        return None;
    }
    Some(ArtistCredit {
        id: endpoint["browseId"]
            .as_str()
            .filter(|id| super::valid_id(id))?
            .into(),
        name: run["text"].as_str()?.trim().into(),
    })
    .filter(|artist| !artist.name.is_empty())
}

fn linked_album(run: &Value) -> Option<AlbumCredit> {
    let endpoint = &run["navigationEndpoint"]["browseEndpoint"];
    if browse_kind(endpoint) != Some(ALBUM) { return None; }
    Some(AlbumCredit {
        id: endpoint["browseId"].as_str().filter(|id| super::valid_id(id))?.into(),
        title: run["text"].as_str()?.into(),
    })
}

fn cover(thumbnail: &Value) -> Option<Cover> {
    let root = thumbnail
        .pointer("/musicThumbnailRenderer/thumbnail")
        .unwrap_or(thumbnail);
    values(&root["thumbnails"])
        .iter()
        .filter_map(|item| {
            // The desktop artwork decoder caps both axes at 2048. Music
            // immersive headers also offer a 2880-wide original.
            if ["width", "height"].iter().any(|key| item[key].as_u64().is_some_and(|px| px > 2048)) {
                return None;
            }
            let url = item["url"].as_str()?;
            let parsed = Url::parse(url).ok()?;
            if parsed.scheme() != "https" {
                return None;
            }
            Some(Cover {
                url: url.into(),
                width: item["width"].as_f64().unwrap_or_default(),
                height: item["height"].as_f64().unwrap_or_default(),
                fallback_url: None,
            })
        })
        .max_by(|a, b| {
            let rank = |item: &Cover| {
                (
                    item.width > 0.0 && item.width == item.height,
                    item.width.max(item.height),
                )
            };
            rank(a)
                .partial_cmp(&rank(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

fn duration_ms(text: &str) -> Option<f64> {
    let parts: Vec<_> = text
        .rsplit(['•', '·']).next()?
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{200e}' | '\u{200f}'))
        .split(':')
        .map(str::parse::<u64>)
        .collect::<Result<_, _>>()
        .ok()?;
    let seconds = match parts.as_slice() {
        [minutes, seconds] if *seconds < 60 && *minutes < 1000 => minutes * 60 + seconds,
        [hours, minutes, seconds] if *seconds < 60 && *minutes < 60 && *hours < 1000 => {
            hours * 3600 + minutes * 60 + seconds
        }
        _ => return None,
    };
    (seconds > 0).then_some(seconds as f64 * 1000.0)
}

fn explicit(value: &Value) -> bool {
    values(&value["badges"]).iter().chain(values(&value["subtitleBadges"])).any(|badge| {
        badge
            .pointer("/musicInlineBadgeRenderer/icon/iconType")
            .and_then(Value::as_str)
            == Some("MUSIC_EXPLICIT_BADGE")
    })
}

fn search_item(row: &Value, is_card: bool) -> Option<SearchResult> {
    music_item(row, is_card, false)
}

fn music_item(row: &Value, is_card: bool, album_track: bool) -> Option<SearchResult> {
    parse_music_item(row, is_card, album_track, false)
}

fn parse_music_item(row: &Value, is_card: bool, album_track: bool, playlist: bool) -> Option<SearchResult> {
    let columns = &row["flexColumns"];
    let title_field = if is_card {
        &row["title"]
    } else {
        columns.pointer("/0/musicResponsiveListItemFlexColumnRenderer/text")?
    };
    let metadata_field = if is_card {
        &row["subtitle"]
    } else {
        &columns[1]["musicResponsiveListItemFlexColumnRenderer"]["text"]
    };
    let title = text(title_field)?;
    let metadata = values(&metadata_field["runs"]);
    let play = row.get(if is_card { "thumbnailOverlay" } else { "overlay" })
        .and_then(|overlay| overlay.pointer("/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint"));
    let mut links = vec![
        &row["navigationEndpoint"],
        &title_field["runs"][0]["navigationEndpoint"],
        &row["onTap"],
    ];
    links.extend(play);
    if is_card {
        for button in values(&row["buttons"]) {
            links.push(&button["buttonRenderer"]["command"]);
            links.push(&button["buttonRenderer"]["navigationEndpoint"]);
        }
    }
    let mut artists: Vec<_> = metadata.iter().filter_map(linked_artist).collect();
    let artwork = cover(&row["thumbnail"]);
    for browse in links.iter().map(|link| &link["browseEndpoint"]) {
        let Some(id) = browse["browseId"].as_str().filter(|id| super::valid_id(id)) else {
            continue;
        };
        match browse_kind(browse) {
            Some(ARTIST) => {
                return Some(SearchResult::Artist(Artist {
                    id: id.into(),
                    name: title,
                    cover: artwork,
                }));
            }
            Some(ALBUM) => {
                return Some(SearchResult::Album(Album {
                    id: id.into(),
                    title,
                    artists,
                    cover: artwork,
                    year: metadata
                        .iter()
                        .filter_map(|run| run["text"].as_str())
                        .find_map(|text| {
                            (text.len() == 4)
                                .then(|| text.parse::<u16>().ok())
                                .flatten()
                                .map(f64::from)
                        }),
                }));
            }
            Some(PLAYLIST) => {
                return Some(SearchResult::Playlist(Playlist {
                    id: id.into(),
                    title,
                    cover: artwork,
                    author: metadata
                        .iter()
                        .find_map(|run| run["text"].as_str())
                        .map(str::to_owned),
                }));
            }
            _ => {}
        }
    }
    let watch = links
        .iter()
        .map(|link| &link["watchEndpoint"])
        .find(|watch| watch["videoId"].is_string());
    let id = row
        .pointer("/playlistItemData/videoId")
        .and_then(Value::as_str)
        .or_else(|| watch.and_then(|watch| watch["videoId"].as_str()))?;
    if id.len() != 11
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    let video_type = links.iter().find_map(|link| {
        link.pointer(
        "/watchEndpoint/watchEndpointMusicSupportedConfigs/watchEndpointMusicConfig/musicVideoType"
    ).and_then(Value::as_str)
    });
    // Some official releases (e.g. BORN PINK) are served entirely as
    // official videos in the album's numbered track list.
    if !playlist && is_video(video_type, artwork.as_ref()) && !(album_track && video_type == Some("MUSIC_VIDEO_TYPE_OMV")) {
        return None;
    }
    if artists.is_empty()
        && let Some(name) = metadata
            .iter()
            .filter_map(|run| run["text"].as_str())
            .map(str::trim)
            .find(|name| {
                name.chars().any(char::is_alphabetic)
                    && !matches!(
                        name.to_lowercase().as_str(),
                        "song" | "track" | "песня" | "трек"
                    )
            })
    {
        artists.push(ArtistCredit {
            id: String::new(),
            name: name.into(),
        });
    }
    let duration = values(&row["fixedColumns"]).iter()
        .map(|column| &column["musicResponsiveListItemFixedColumnRenderer"]["text"])
        .chain(values(columns).iter().skip(1).rev()
            .map(|column| &column["musicResponsiveListItemFlexColumnRenderer"]["text"]))
        .chain([&row["subtitle"], &row["secondSubtitle"], &row["lengthText"]])
        .find_map(|field| {
            field["simpleText"].as_str().and_then(duration_ms).or_else(||
                values(&field["runs"]).iter().rev().filter(|run| run.get("navigationEndpoint").is_none())
                    .find_map(|run| duration_ms(run["text"].as_str()?)))
        });
    let album = metadata.iter().find_map(linked_album);
    Some(SearchResult::Track {
        track: Track {
            id: id.into(),
            title,
            artists,
            album,
            duration_ms: duration.unwrap_or_default(),
            plays: None,
            cover: artwork,
            explicit: Some(explicit(row)),
            music_video_type: video_type.map(str::to_owned),
            catalog_unavailable: None,
            release_date: row["releaseDate"].as_str().map(str::to_owned),
        },
        viewer: None,
    })
}

pub(super) fn is_video(kind: Option<&str>, cover: Option<&Cover>) -> bool {
    match kind {
        Some("MUSIC_VIDEO_TYPE_OMV" | "MUSIC_VIDEO_TYPE_UGC" | "MUSIC_VIDEO_TYPE_PODCAST_EPISODE") => true,
        Some("MUSIC_VIDEO_TYPE_ATV" | "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC") => false,
        _ => cover
            .and_then(|cover| Url::parse(&cover.url).ok())
            .is_some_and(|url| {
                let host = url.host_str().unwrap_or_default();
                host.strip_suffix(".ytimg.com").is_some_and(|label| {
                    label == "i"
                        || label.strip_prefix('i').is_some_and(|digit| {
                            digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit()
                        })
                }) && (url.path().starts_with("/vi/") || url.path().starts_with("/vi_webp/"))
            }),
    }
}

fn identity(item: &SearchResult) -> (&'static str, &str) {
    match item {
        SearchResult::Track { track, .. } => ("track", &track.id),
        SearchResult::Artist(item) => ("artist", &item.id),
        SearchResult::Album(item) => ("album", &item.id),
        SearchResult::Playlist(item) => ("playlist", &item.id),
    }
}

fn map(response: &Value) -> Vec<SearchResult> {
    map_rows(response, false)
}

fn map_rows(response: &Value, import: bool) -> Vec<SearchResult> {
    let parse = |row: &Value, card| {
        let mut item = search_item(row, card);
        // A related track can lead to the requested recording on the same album.
        if import && let Some(SearchResult::Track { track, .. }) = &mut item
            && track.album.is_none() {
            track.album = values(&row["menu"]["menuRenderer"]["items"]).iter().find_map(|entry| {
                let nav = &entry["menuNavigationItemRenderer"];
                let id = nav["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str()?;
                (nav["icon"]["iconType"] == "ALBUM" && id.starts_with("MPRE") && super::valid_id(id))
                    .then(|| AlbumCredit { id: id.into(), title: String::new() })
            });
        }
        item
    };
    let sections = response.pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .map(values).unwrap_or_default();
    let mut out = Vec::new();
    let mut seen = std::collections::HashMap::new();
    let mut add = |item: Option<SearchResult>| {
        if let Some(item) = item {
            let (kind, id) = identity(&item);
            let key = (kind, id.to_owned());
            if let Some(&index) = seen.get(&key) {
                if let (SearchResult::Track { track: old, .. }, SearchResult::Track { track, .. }) =
                    (&mut out[index], &item) && old.duration_ms <= 0. {
                    old.duration_ms = track.duration_ms;
                    if old.album.is_none() { old.album.clone_from(&track.album); }
                }
            } else {
                seen.insert(key, out.len());
                out.push(item);
            }
        }
    };
    for section in sections {
        let items = if let Some(card) = section.get("musicCardShelfRenderer") {
            add(parse(card, true));
            &card["contents"]
        } else if let Some(shelf) = section.get("musicShelfRenderer") {
            &shelf["contents"]
        } else {
            &section["itemSectionRenderer"]["contents"]
        };
        for item in values(items) {
            if let Some(row) = item.get("musicResponsiveListItemRenderer") {
                add(parse(row, false));
            }
        }
    }
    out
}

fn normalized(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|ch| match ch {
            'ё' => 'е',
            '!' => 'i',
            '$' => 's',
            ch if ch.is_alphanumeric() => ch,
            _ => ' ',
        })
        .collect()
}

// Keep the top result, then matching artist-filtered hits, then the mixed shelf.
// Deduplicate by catalog ID: unrelated artists can share a display name.
pub(super) fn merge_artists(query: &str, mixed: Vec<SearchResult>, artists: Vec<SearchResult>) -> Vec<SearchResult> {
    if artists.is_empty() { return mixed; }
    let query = normalized(query);
    let mut seen = HashSet::new();
    let mut mixed = mixed.into_iter();
    let top = mixed.next();
    top.into_iter().chain(artists.into_iter().filter(|item| {
        let SearchResult::Artist(artist) = item else { return false };
        let name = normalized(&artist.name);
        query.split_whitespace().all(|word| name.contains(word))
    })).chain(mixed).filter(|item| match item {
        SearchResult::Artist(artist) => seen.insert(artist.id.clone()),
        _ => true,
    }).collect()
}

pub(super) fn ordered_music(
    query: &str,
    songs: Vec<SearchResult>,
    mixed: Vec<SearchResult>,
) -> (Vec<Track>, Vec<SearchResult>) {
    fn playable_song(item: SearchResult) -> Option<Track> {
        match item {
            SearchResult::Track { track, .. }
                if track.catalog_unavailable != Some(true)
                    && !is_video(track.music_video_type.as_deref(), track.cover.as_ref()) =>
            {
                Some(track)
            }
            _ => None,
        }
    }

    let query = normalized(query);
    let terms: Vec<_> = query
        .split_whitespace()
        .filter(|term| {
            !matches!(
                *term,
                "the"
                    | "a"
                    | "an"
                    | "of"
                    | "in"
                    | "on"
                    | "to"
                    | "and"
                    | "or"
                    | "feat"
                    | "ft"
                    | "official"
                    | "audio"
                    | "video"
                    | "music"
                    | "lyrics"
                    | "и"
                    | "в"
                    | "на"
                    | "с"
                    | "со"
                    | "к"
                    | "по"
                    | "о"
                    | "об"
                    | "из"
                    | "клип"
                    | "трек"
                    | "песня"
            )
        })
        .collect();
    let (matched, other): (Vec<_>, Vec<_>) =
        songs
            .into_iter()
            .filter_map(playable_song)
            .partition(|track| {
                let title_and_artists = normalized(&format!(
                    "{} {}",
                    track.title,
                    track
                        .artists
                        .iter()
                        .map(|artist| artist.name.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                ));
                let hits = terms
                    .iter()
                    .filter(|&&term| title_and_artists.contains(term))
                    .count();
                hits >= if terms.len() <= 2 {
                    terms.len()
                } else {
                    (terms.len() * 3).div_ceil(4)
                }
            });
    let (mixed_songs, collections): (Vec<_>, Vec<_>) = mixed
        .into_iter()
        .partition(|item| matches!(item, SearchResult::Track { .. }));
    let mut tracks: Vec<Track> = Vec::new();
    let mut positions = std::collections::HashMap::<String, usize>::new();
    for track in matched
        .into_iter()
        .chain(mixed_songs.into_iter().filter_map(playable_song))
        .chain(other)
    {
        if let Some(&index) = positions.get(&track.id) {
            if tracks[index].duration_ms <= 0. { tracks[index].duration_ms = track.duration_ms; }
        } else if tracks.len() < 30 {
            positions.insert(track.id.clone(), tracks.len());
            tracks.push(track);
        }
    }
    (tracks, collections)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_search_recovers_with_compressed_response() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&stream);
                let headers = reader.by_ref().lines().map(Result::unwrap)
                    .take_while(|line| !line.is_empty()).collect::<Vec<_>>();
                assert!(headers.iter().any(|h| h.eq_ignore_ascii_case("accept-encoding: gzip")));
                let mut body = [0; 2];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
                if attempt == 0 {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\nConnection: close\r\n\r\n{\"ok\":").unwrap();
                } else {
                    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
                    gzip.write_all(br#"{"ok":true}"#).unwrap();
                    let bytes = gzip.finish().unwrap();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
                    stream.write_all(&bytes).unwrap();
                }
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let request = client.post(origin.join(PROXY_PATH).unwrap()).json(&json!({}));
        assert_eq!(music_response(request, "YouTube Music search", Instant::now() + Duration::from_secs(6)).unwrap(), json!({"ok":true}));
        server.join().unwrap();
    }

    #[test]
    fn artist_search_keeps_top_and_distinct_namesakes() {
        let hit = |id: &str, name: &str| SearchResult::Artist(Artist {
            id: id.into(), name: name.into(), cover: None,
        });
        let rows = merge_artists("Band", vec![hit("1", "Band"), hit("3", "Related")],
            vec![hit("2", "BAND"), hit("1", "Band"), hit("4", "Other")]);
        assert_eq!(rows.iter().map(|r| identity(r).1).collect::<Vec<_>>(), ["1", "2", "3"]);
    }

    #[test]
    fn artist_cover_uses_largest_decodable_banner() {
        let image = cover(&json!({"thumbnails":[
            {"width":1920,"height":800,"url":"https://example.org/banner"},
            {"width":2880,"height":1200,"url":"https://example.org/original"}
        ]})).unwrap();
        assert_eq!(image.url, "https://example.org/banner");
    }

    fn row(id: &str, title: &str, artist: &str, kind: &str) -> Value {
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": id},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": title}]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                    {"text": artist, "navigationEndpoint": {"browseEndpoint": {
                        "browseId": "UCFixtureArtist", "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig": {"pageType": ARTIST}}}}},
                    {"text": " • "}, {"text": "2:30"}
                ]}}}
            ],
            "overlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {
                "playNavigationEndpoint": {"watchEndpoint": {"videoId": id,
                    "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig": {"musicVideoType": kind}}}}
            }}}}
        }})
    }

    fn response(rows: Vec<Value>) -> Value {
        json!({"contents": {"tabbedSearchResultsRenderer": {"tabs": [
            {"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                {"musicShelfRenderer": {"contents": rows}}
            ]}}}}
        ]}}})
    }

    #[test]
    fn music_search_results_supply_distinct_playable_releases() {
        let body = response(vec![
            row("fixture0001", "Song", "Artist", "MUSIC_VIDEO_TYPE_ATV"),
            row("fixture0002", "Song (Remix)", "Artist", "MUSIC_VIDEO_TYPE_ATV"),
            row("fixture0003", "Song (Official Audio)", "Artist", "MUSIC_VIDEO_TYPE_ATV"),
        ]);
        let tracks = search_items(&body, "track").into_iter().filter_map(|item| match item {
            SearchResult::Track { track, .. } => Some(oryva_core::client_track::Track::from(track)),
            _ => None,
        }).collect::<Vec<_>>();
        let releases = super::super::youtube_releases(&tracks[0], tracks.clone(), &Default::default());
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].id, "yt:fixture0003");
    }

    #[test]
    fn import_can_follow_album_menu_without_changing_normal_search() {
        let mut item = row("fixture0001", "Song", "Artist", "MUSIC_VIDEO_TYPE_ATV");
        let renderer = &mut item["musicResponsiveListItemRenderer"];
        renderer["menu"] = json!({"menuRenderer":{"items":[{"menuNavigationItemRenderer":{
            "icon":{"iconType":"ALBUM"}, "navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_fixture"}}
        }}]}});
        let timed = response(vec![item.clone()]);
        let SearchResult::Track { track, .. } = &map_rows(&timed, true)[0] else { panic!() };
        assert_eq!(track.album.as_ref().unwrap().id, "MPREb_fixture");
        item["musicResponsiveListItemRenderer"]["flexColumns"][1]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][2]["text"] = json!("");
        let page = response(vec![item]);
        let SearchResult::Track { track, .. } = &map_rows(&page, true)[0] else { panic!() };
        assert_eq!(track.album.as_ref().unwrap().id, "MPREb_fixture");
        let SearchResult::Track { track, .. } = &map(&page)[0] else { panic!() };
        assert!(track.album.is_none());
    }

    #[test]
    fn search_recovers_duration_from_other_columns_and_duplicate_cards() {
        let mut missing = row("fixture0001", "Song", "Artist", "MUSIC_VIDEO_TYPE_ATV");
        missing["musicResponsiveListItemRenderer"]["flexColumns"][1]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][2]["text"] = json!("");
        let mut timed = missing.clone();
        timed["musicResponsiveListItemRenderer"]["fixedColumns"] = json!([
            {}, {"musicResponsiveListItemFixedColumnRenderer":{"text":{"simpleText":"3:46"}}}
        ]);
        let (tracks, _) = ordered_music("song", map(&response(vec![missing.clone()])), map(&response(vec![timed.clone()])));
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].duration_ms, 226_000.);
        let (tracks, _) = ordered_music("song", map(&response(vec![missing, timed])), vec![]);
        assert_eq!(tracks[0].duration_ms, 226_000.);
        assert_eq!(duration_ms("Song • 1:02:03"), Some(3_723_000.));
    }

    #[test]
    fn keeps_music_found_only_in_mixed_and_promotes_matching_songs() {
        let exact = row("fixture0001", "До свидания", "Ёлка", "MUSIC_VIDEO_TYPE_ATV");
        let unrelated = row(
            "fixture0002",
            "Unrelated",
            "Example",
            "MUSIC_VIDEO_TYPE_ATV",
        );
        let mixed_only = row(
            "fixture0003",
            "До свидания (живьём)",
            "Ёлка",
            "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC",
        );
        let video = row("fixture0004", "До свидания", "Ёлка", "MUSIC_VIDEO_TYPE_OMV");
        let (tracks, _) = ordered_music(
            "елка до свидания",
            map(&response(vec![unrelated, exact.clone()])),
            map(&response(vec![video, mixed_only, exact])),
        );
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["fixture0001", "fixture0003", "fixture0002"]
        );
        assert_eq!(tracks[0].duration_ms, 150_000.0);
        assert_eq!(tracks[0].artists[0].name, "Ёлка");
    }

    #[test]
    fn video_thumbnail_is_a_fallback_when_music_type_is_missing() {
        let thumbnail = Cover {
            url: "https://i9.ytimg.com/vi_webp/fixture0001/default.webp".into(),
            width: 120.0,
            height: 90.0,
            fallback_url: None,
        };
        assert!(is_video(None, Some(&thumbnail)));
        assert!(!is_video(Some("MUSIC_VIDEO_TYPE_ATV"), Some(&thumbnail)));
    }
}
