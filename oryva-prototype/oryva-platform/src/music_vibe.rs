//! Public, anonymous Music catalog for My Vibe. The regular Oryva radio
//! response often lacks musicVideoType. Never infer it from the thumbnail.
use super::{
    WEB_REMIX_VERSION, cover, duration_ms, explicit, linked_album, linked_artist, music_context,
    music_item, music_response, search_items, search_payload, text, values,
};
use crate::catalog::{Catalog, ORYVA_API, encode_id, is_rate_limited, json, valid_id, youtube_video_id};
use oryva_core::{
    catalog::{self, ArtistCredit, SearchResult},
    client_track::Track,
    vibe::{is_vibe_track, official_audio},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, sync::{Condvar, Mutex, mpsc}, time::{Duration, Instant}};

const RADIO_SIZE: usize = 25;

// A station can be replaced while its HTTP requests are finishing. Bound the
// number of large JSON trees across every station, including playlist children.
// Only the counter is shared; it never holds catalog or account data.
const MAX_RESPONSES: usize = 6;
static RESPONSES: Mutex<usize> = Mutex::new(0);
static AVAILABLE: Condvar = Condvar::new();

struct ResponseSlot;

impl ResponseSlot {
    fn acquire(deadline: Instant) -> Result<Self, String> {
        let count = RESPONSES.lock().unwrap_or_else(|e| e.into_inner());
        let (mut count, _) = AVAILABLE.wait_timeout_while(count, remaining(deadline)?,
            |count| *count >= MAX_RESPONSES).unwrap_or_else(|e| e.into_inner());
        if *count >= MAX_RESPONSES || Instant::now() >= deadline {
            return Err("My Vibe: request timed out".into());
        }
        *count += 1;
        Ok(Self)
    }
}

impl Drop for ResponseSlot {
    fn drop(&mut self) {
        *RESPONSES.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        AVAILABLE.notify_one();
    }
}

fn queue_items(body: &Value) -> &[Value] {
    let contents = &body["contents"];
    let single = &contents["singleColumnMusicWatchNextResultsRenderer"];
    for tab in values(&single["tabbedRenderer"]["watchNextTabbedResultsRenderer"]["tabs"]) {
        let queue = &tab["tabRenderer"]["content"]["musicQueueRenderer"]["content"];
        let items = values(&queue["playlistPanelRenderer"]["contents"]);
        if !items.is_empty() { return items; }
    }
    let items = values(&single["playlistPanelRenderer"]["contents"]);
    if !items.is_empty() { return items; }
    values(&contents["twoColumnWatchNextResults"]["playlist"]["playlist"]["contents"])
}

fn panel_song(raw: &Value) -> Option<catalog::Track> {
    let row = raw.get("playlistPanelVideoRenderer").unwrap_or(raw);
    let id = row["videoId"].as_str().filter(|id| id.len() == 11 && valid_id(id))?;
    if row["isPlayable"] == false || row["unplayableText"].is_object() { return None; }
    let kind = ["navigationEndpoint", "queueNavigationEndpoint"].into_iter().find_map(|key| {
        let watch = &row[key]["watchEndpoint"];
        if watch["videoId"].as_str().is_some_and(|video| video != id) { return None; }
        watch["watchEndpointMusicSupportedConfigs"]["watchEndpointMusicConfig"]["musicVideoType"].as_str()
    }).or_else(|| row["musicVideoType"].as_str())?;
    if !official_audio(Some(kind)) { return None; }
    let byline = ["longBylineText", "shortBylineText", "bylineText"].into_iter()
        .map(|key| &row[key]).find(|line| line.is_object())?;
    let runs = values(&byline["runs"]);
    let mut artists: Vec<_> = runs.iter().filter_map(linked_artist).collect();
    if artists.is_empty() {
        let name = text(byline)?.split('•').next()?.trim().to_owned();
        if name.is_empty() { return None; }
        artists.push(ArtistCredit { id: String::new(), name });
    }
    let length = text(&row["lengthText"]).or_else(|| text(&row["duration"]))?;
    Some(catalog::Track {
        id: id.into(), title: text(&row["title"])?, artists, duration_ms: duration_ms(&length)?,
        album: runs.iter().find_map(linked_album), cover: cover(&row["thumbnail"]),
        explicit: Some(explicit(row)), music_video_type: Some(kind.into()),
        plays: None, catalog_unavailable: None,
        release_date: row["releaseDate"].as_str().map(str::to_owned),
    })
}

fn playlist_songs(body: &Value) -> impl Iterator<Item = catalog::Track> + '_ {
    // Only the playlist shelf. Related carousels below it are not entries.
    let contents = &body["contents"];
    let two = &contents["twoColumnBrowseResultsRenderer"]["secondaryContents"];
    let single = &contents["singleColumnBrowseResultsRenderer"]["tabs"][0]["tabRenderer"]["content"];
    [two, single].into_iter()
        .flat_map(|column| values(&column["sectionListRenderer"]["contents"]))
        .flat_map(|section| values(&section["musicPlaylistShelfRenderer"]["contents"]))
        .filter_map(|item| {
            let row = &item["musicResponsiveListItemRenderer"];
            if row["musicItemRendererDisplayPolicy"] == "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT" {
                return None;
            }
            match music_item(row, false, false)? {
                SearchResult::Track { track, .. } => Some(track),
                _ => None,
            }
        })
}

fn youtube_lyrics_text(body: &Value) -> Option<crate::lyrics::Lyrics> {
    let contents = &body["contents"];
    let sections = contents["sectionListRenderer"]["contents"].as_array().map(Vec::as_slice).unwrap_or_default();
    for section in std::iter::once(contents).chain(sections) {
        let model = &section["elementRenderer"]["newElement"]["type"]["componentType"]["model"];
        let lyrics = &section["musicLyricsRenderer"]["lyrics"];
        for source in [model, lyrics] {
            let Some(rows) = source["timedLyricsModel"]["lyricsData"]["timedLyricsData"].as_array() else { continue };
            if let Some(lyrics) = crate::lyrics::timed_lines(rows.iter().filter_map(|row| {
                let start = &row["cueRange"]["startTimeMilliseconds"];
                Some((start.as_u64().or_else(|| start.as_str()?.parse().ok())?, row["lyricLine"].as_str()?))
            })) { return Some(lyrics); }
        }
    }
    let runs = sections.iter().find_map(|s| s["musicDescriptionShelfRenderer"]["description"]["runs"].as_array())?;
    let raw = runs.iter().filter_map(|r| r["text"].as_str()).collect::<String>();
    let lyrics = crate::lyrics::Lyrics::from_text(&raw);
    (!lyrics.lines.is_empty()).then_some(lyrics)
}

#[test]
fn youtube_lyrics_ignore_attribution_and_parse_timing() {
    let plain = json!({"contents":{"sectionListRenderer":{"contents":[{"musicDescriptionShelfRenderer":{
        "description":{"runs":[{"text":"One\nTwo"}]},"footer":{"runs":[{"text":"Credit"}]}}}]}}});
    assert_eq!(youtube_lyrics_text(&plain).unwrap().lines.len(), 2);
    let timed = json!({"contents":{"sectionListRenderer":{"contents":[{"musicLyricsRenderer":{"lyrics":{
        "timedLyricsModel":{"lyricsData":{"timedLyricsData":[{"cueRange":{"startTimeMilliseconds":"1000"},"lyricLine":"Test"}]}}
    }}}]}}});
    assert_eq!(youtube_lyrics_text(&timed).unwrap().lines[0].at_ms, Some(1000));
    let element = json!({"contents":{"elementRenderer":{"newElement":{"type":{"componentType":{"model":{
        "timedLyricsModel":{"lyricsData":{"timedLyricsData":[{"cueRange":{"startTimeMilliseconds":1500},"lyricLine":"Test"}]}}
    }}}}}}});
    assert_eq!(youtube_lyrics_text(&element).unwrap().lines[0].at_ms, Some(1500));
}

fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
        .ok_or_else(|| "My Vibe: request timed out".into())
}

impl Catalog {
    fn default_vibe_catalog(&self) -> bool {
        self.oryva.as_str().trim_end_matches('/') == ORYVA_API
    }

    pub(super) fn vibe_music(&self, endpoint: &str, body: Value, deadline: Instant) -> Result<Value, String> {
        let request = self.youtube_direct
            .post(format!("https://music.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false"))
            .header("origin", "https://music.youtube.com")
            .header("x-youtube-client-name", "67")
            .header("x-youtube-client-version", WEB_REMIX_VERSION)
            .header("user-agent", "Oryva/1.8 (native)")
            .json(&body);
        match music_response(request, "Music catalog", deadline) {
            Err(error) if !is_rate_limited(&error) && Instant::now() < deadline => {
                let url = self.oryva.join(&format!("/v1/public/youtube/innertube/{endpoint}"))
                    .expect("catalog URL");
                music_response(self.client.post(url).json(&body), "Music catalog", deadline)
            }
            result => result,
        }
    }

    // Discord cannot fetch authenticated Element images. Only use a public
    // catalogue match; never upload cover bytes or pass through a session URL.
    pub fn element_presence_cover(&self, track: &Track) -> Option<String> {
        if !self.default_vibe_catalog() || crate::element::track_link(&track.id).is_none()
            || track.only_on_device.is_some() || track.artists.trim().is_empty()
            || track.title.trim().is_empty() || track.duration_ms <= 0. { return None; }
        let query = format!("{} {}", track.artists, track.title);
        let rows = self.vibe_search(&query, "track", Instant::now() + Duration::from_secs(6)).ok()?;
        rows.into_iter().find_map(|row| {
            let SearchResult::Track { track: hit, .. } = row else { return None };
            let hit = self.oryva_track(hit);
            if youtube_video_id(&hit.id).is_none() || hit.duration_ms <= 0.
                || !crate::chart_match::same_artist_recording(track, &hit) { return None; }
            let url = &hit.cover_url;
            if url.len() <= 256 && !url.contains(['?', '#', '@']) && [
                "https://yt3.googleusercontent.com/", "https://lh3.googleusercontent.com/",
                "https://i.ytimg.com/", "https://yt3.ggpht.com/",
            ].iter().any(|prefix| url.starts_with(prefix)) {
                return Some(url.clone());
            }
            Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", youtube_video_id(&hit.id)?))
        })
    }

    pub fn youtube_music_lyrics(&self, track: &Track, cancel: &std::sync::atomic::AtomicBool) -> Option<crate::lyrics::Lyrics> {
        let stopped = || cancel.load(std::sync::atomic::Ordering::Acquire);
        if stopped() || track.id.starts_with("local:") || !self.default_vibe_catalog() { return None; }
        let deadline = Instant::now() + Duration::from_secs(8);
        let video = if let Some(video) = youtube_video_id(&track.id) { video.to_owned() } else {
            let q = format!("{} {}", track.artists, track.title);
            self.vibe_search(&q, "track", deadline).ok()?.into_iter().find_map(|r| {
                let SearchResult::Track { track: hit, .. } = r else { return None };
                let hit = self.oryva_track(hit);
                if !crate::chart_match::same_artist_recording(track, &hit) { return None; }
                youtube_video_id(&hit.id).map(str::to_owned)
            })?
        };
        if stopped() { return None; }
        let _slot = ResponseSlot::acquire(deadline).ok()?;
        let next = self.vibe_music("next", json!({"videoId":video,"context":music_context()}), deadline).ok()?;
        let tabs = &next["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"]["watchNextTabbedResultsRenderer"]["tabs"];
        let browse = tabs.as_array()?.iter().find_map(|t| t["tabRenderer"]["endpoint"]["browseEndpoint"]["browseId"]
            .as_str().filter(|id| id.starts_with("MPLY") && id.len() <= 512))?;
        if stopped() { return None; }
        let body = self.vibe_music("browse", json!({"browseId":browse,"context":music_context()}), deadline).ok()?;
        youtube_lyrics_text(&body)
    }

    fn music_radio(&self, video: &str, deadline: Instant) -> Result<Vec<Track>, String> {
        let mut payload = json!({
            "videoId": video, "playlistId": format!("RDAMVM{video}"), "context": music_context()
        });
        let mut body = self.vibe_music("next", payload.clone(), deadline)?;
        if queue_items(&body).is_empty() {
            drop(body);
            payload.as_object_mut().unwrap().remove("playlistId");
            body = self.vibe_music("next", payload, deadline)?;
        }
        Ok(queue_items(&body).iter().filter_map(panel_song)
            .map(|song| self.oryva_track(song)).filter(is_vibe_track).take(RADIO_SIZE).collect())
    }

    /// Electron requests 25 songs per seed, without sending the listener's
    /// library or playback history. Keep custom catalogs on their own origin.
    pub fn vibe_radio(&self, id: &str, deadline: Instant) -> Result<Vec<Track>, String> {
        #[derive(Deserialize)]
        struct Radio { items: Vec<catalog::Track> }
        if id.trim().is_empty() || id.len() > 200 || id.starts_with("local:") {
            return Err("Invalid My Vibe seed".into());
        }
        let _slot = ResponseSlot::acquire(deadline)?;
        if self.default_vibe_catalog() && let Some(video) = youtube_video_id(id) {
            match self.music_radio(video, deadline) {
                Err(error) if !is_rate_limited(&error) => {}
                result => return result,
            }
        }
        let url = self.oryva.join(&format!("/v1/tracks/{}/radio", encode_id(id)))
            .map_err(|_| "Invalid radio endpoint")?;
        let request = if self.default_vibe_catalog() {
            self.client.get(url).query(&[("k", RADIO_SIZE)])
        } else {
            self.client.post(url).json(&json!({ "k": RADIO_SIZE, "history": [] }))
        };
        let radio: Radio = json(request.timeout(remaining(deadline)?), "Oryva radio")?;
        Ok(radio.items.into_iter().map(|song| self.oryva_track(song))
            .filter(is_vibe_track).take(RADIO_SIZE).collect())
    }

    pub(in crate::catalog) fn vibe_search(&self, query: &str, kind: &str, deadline: Instant) -> Result<Vec<SearchResult>, String> {
        let _slot = ResponseSlot::acquire(deadline)?;
        if self.default_vibe_catalog() {
            match self.vibe_music("search", search_payload(query, kind)?, deadline) {
                Ok(body) => return Ok(search_items(&body, kind)),
                Err(error) if is_rate_limited(&error) => return Err(error),
                Err(_) => {}
            }
        }
        self.search_oryva_with_timeout(query, kind, Some(remaining(deadline)?))
    }

    fn vibe_playlist(&self, id: &str, deadline: Instant) -> Result<Vec<Track>, String> {
        let _slot = ResponseSlot::acquire(deadline)?;
        if self.default_vibe_catalog() && valid_id(id) && id.len() <= 200 {
            let id = if id.starts_with("VL") { id.to_owned() } else { format!("VL{id}") };
            let body = self.vibe_music("browse", json!({
                "browseId": id, "context": music_context()
            }), deadline)?;
            return Ok(playlist_songs(&body).map(|song| self.oryva_track(song))
                .filter(is_vibe_track).take(60).collect());
        }
        let mut url = self.oryva.clone();
        url.path_segments_mut().expect("HTTP base URL").clear()
            .extend(["v1", catalog::DetailKind::Playlist.endpoint(), id]);
        let details: catalog::Details = json(self.client.get(url).timeout(remaining(deadline)?), "Vibe playlist")?;
        let catalog::Details::Playlist(list) = details else { return Err("Invalid Vibe playlist".into()) };
        Ok(list.tracks.into_iter().map(|song| self.oryva_track(song.track))
            .filter(is_vibe_track).take(60).collect())
    }

    pub fn vibe_pool(&self, query: &str, playlists: bool, deadline: Instant) -> Result<Vec<Track>, String> {
        if !playlists {
            return Ok(self.vibe_search(query, "track", deadline)?.into_iter().filter_map(|item| match item {
                SearchResult::Track { track, .. } => Some(self.oryva_track(track)),
                _ => None,
            }).filter(is_vibe_track).take(30).collect());
        }
        let discovery = deadline.min(Instant::now() + Duration::from_secs(2));
        let ids = self.vibe_search(query, "playlist", discovery)?.into_iter().filter_map(|item| match item {
            SearchResult::Playlist(list) => Some(list.id),
            _ => None,
        }).take(2);
        let deadline = deadline.min(Instant::now() + Duration::from_millis(2500));
        let (send, receive) = mpsc::channel();
        let mut requested = 0;
        for id in ids {
            requested += 1;
            let catalog = self.clone();
            let send = send.clone();
            std::thread::spawn(move || {
                let _ = send.send(catalog.vibe_playlist(&id, deadline));
            });
        }
        drop(send);
        let mut completed = 0;
        let mut songs = Vec::new();
        let mut seen = HashSet::new();
        // Do not join the slower playlist after the first one has enough music.
        while let Ok(result) = receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if let Ok(tracks) = result {
                completed += 1;
                songs.extend(tracks.into_iter().filter(|t| seen.insert(t.id.clone())));
                if songs.len() >= 30 { break; }
            }
        }
        if requested > 0 && completed == 0 { return Err("Vibe playlists unavailable".into()); }
        Ok(songs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str) -> Value {
        let credit = |name: &str, page: &str| json!({
            "text": name, "navigationEndpoint": {"browseEndpoint": {
                "browseId": "fixture",
                "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": page}}
            }}
        });
        json!({"playlistPanelVideoRenderer": {
            "videoId":"fixture0001", "title":{"simpleText":"Night"},
            "longBylineText":{"runs":[credit("One", super::super::ARTIST), credit("Guest", super::super::ARTIST),
                credit("Record", super::super::ALBUM)]},
            "lengthText":{"runs":[{"text":"3:07"}]},
            "navigationEndpoint":{"watchEndpoint":{"watchEndpointMusicSupportedConfigs":{
                "watchEndpointMusicConfig":{"musicVideoType":kind}}}}
        }})
    }

    #[test]
    fn music_panels_keep_credits_and_only_classified_audio() {
        let audio = row("MUSIC_VIDEO_TYPE_ATV");
        let panels = json!([audio, row("MUSIC_VIDEO_TYPE_OMV"), row("MUSIC_VIDEO_TYPE_UGC"), row("")]);
        let tab = json!({"tabRenderer":{"content":{"musicQueueRenderer":{"content":{
            "playlistPanelRenderer":{"contents":panels}}}}}});
        for body in [
            json!({"contents":{"singleColumnMusicWatchNextResultsRenderer":{"tabbedRenderer":{
                "watchNextTabbedResultsRenderer":{"tabs":[{},tab]}}}}}),
            json!({"contents":{"singleColumnMusicWatchNextResultsRenderer":{"playlistPanelRenderer":{"contents":panels}}}}),
            json!({"contents":{"twoColumnWatchNextResults":{"playlist":{"playlist":{"contents":panels}}}}}),
        ] {
            let songs: Vec<_> = queue_items(&body).iter().filter_map(panel_song).collect();
            assert_eq!(songs.len(), 1);
            assert_eq!(songs[0].duration_ms, 187_000.);
            assert_eq!(songs[0].artists[1].name, "Guest");
            assert_eq!(songs[0].album.as_ref().unwrap().title, "Record");
        }
        let mut video = row("MUSIC_VIDEO_TYPE_OMV");
        video["playlistPanelVideoRenderer"]["menu"] = row("MUSIC_VIDEO_TYPE_ATV");
        assert!(panel_song(&video).is_none());
    }

    #[test]
    #[ignore = "public Music playlist discovery and browse metadata; no audio"]
    fn public_vibe_playlists() {
        let catalog = Catalog::new().unwrap();
        let started = Instant::now();
        let songs = catalog.try_vibe_playlist_search("русские хиты").unwrap();
        eprintln!("VIBE_PLAYLIST songs={} elapsed_ms={}", songs.len(), started.elapsed().as_millis());
        assert!(!songs.is_empty());
        assert!(songs.iter().all(is_vibe_track));
    }

    #[test]
    fn custom_catalog_gets_only_the_seed_and_no_account_or_history() {
        use std::io::{BufRead, BufReader, Read, Write};
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let catalog = Catalog::with_origin(&format!("http://{}", socket.local_addr().unwrap())).unwrap();
        let server = std::thread::spawn(move || {
            let (mut client, _) = socket.accept().unwrap();
            client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(&client);
            let headers = reader.by_ref().lines().map(Result::unwrap)
                .take_while(|line| !line.is_empty()).collect::<Vec<_>>();
            assert!(headers[0].starts_with("POST /v1/tracks/fixture0001/radio "));
            let length = headers.iter().map(|h| h.to_lowercase()).find_map(|h|
                h.strip_prefix("content-length: ")?.parse::<usize>().ok()).unwrap();
            assert!(!headers.iter().any(|h| h.to_lowercase().starts_with("authorization:")));
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"k":25,"history":[]}));
            let mut song = panel_song(&row("MUSIC_VIDEO_TYPE_ATV")).unwrap();
            let mut tracks = vec![song.clone()];
            song.music_video_type = None;
            tracks.push(song);
            let data = json!({"items":tracks}).to_string();
            write!(client, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len()).unwrap();
        });
        let result = catalog.vibe_radio("fixture0001", Instant::now() + Duration::from_secs(3)).unwrap();
        server.join().unwrap();
        assert_eq!(result.len(), 1);
        assert!(is_vibe_track(&result[0]));
    }
}
