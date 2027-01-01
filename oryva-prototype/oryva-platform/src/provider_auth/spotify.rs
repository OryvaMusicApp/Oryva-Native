use super::{Attempt, Provider, http};
use serde_json::Value;
use std::io::Read;
use crate::integrations::yandex_import::{ImportTrack, send_import};

const FAILED: &str = "Failed to import playlist";
const LOGIN: &str = "Sign in to Spotify";
type Collection = (String, Vec<ImportTrack>, usize);

fn metadata(track: &Value, position: usize, title: &str, artists: Vec<String>) -> ImportTrack {
    let album = track.get("album").unwrap_or(&track["albumOfTrack"]);
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let number = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
    ImportTrack {
        source: "spotify", position: Some(position), title: title.into(), artists,
        source_id: text(&track["id"]).or_else(|| text(&track["uri"])),
        source_url: text(&track["external_urls"]["spotify"]),
        album: text(&album["name"]), album_artist: text(&album["artists"][0]["name"]),
        release_date: text(&album["release_date"]).or_else(|| text(&album["date"]["isoString"])),
        duration_ms: track["duration_ms"].as_f64().or_else(|| track["duration"]["totalMilliseconds"].as_f64()).filter(|d| *d > 0.),
        isrc: text(&track["external_ids"]["isrc"]),
        track_number: number(&track["track_number"]).or_else(|| number(&track["trackNumber"])),
        disc_number: number(&track["disc_number"]).or_else(|| number(&track["discNumber"])),
        cover_url: crate::integrations::playlist::image(&album["images"])
            .or_else(|| crate::integrations::playlist::image(&album["coverArt"])),
        explicit: track["explicit"].as_bool(),
        availability: track["is_playable"].as_bool().or_else(|| track["playability"]["playable"].as_bool()),
        ..Default::default()
    }
}

impl Attempt {
    /// Electron signs in through the Spotify web player session by default.
    /// An explicit OAuth client id selects the PKCE browser flow instead.
    pub fn spotify_configured() -> bool {
        std::env::var("ORYVA_SPOTIFY_CLIENT_ID").is_ok_and(|s| !s.trim().is_empty())
    }

    pub fn spotify_collection(
        &self,
        page: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<(String, Vec<(String, String)>), &'static str> {
        let (title, rows, _) = self.spotify_metadata(page, cancelled, |_,_| {})?;
        Ok((title, rows.iter().map(ImportTrack::preview).collect()))
    }

    pub fn spotify_metadata(&self, page: &str, cancelled: impl Fn() -> bool, progress: impl Fn(usize, usize)) -> Result<Collection, &'static str> {
        self.read_spotify(page, cancelled, None, progress)
    }

    pub fn spotify_likes_csv(
        &self,
        cancelled: impl Fn() -> bool,
        progress: impl Fn(usize, usize),
    ) -> Result<String, &'static str> {
        let mut csv = String::from("Track URI,Track Name,Artist Name(s),Album Name,Track Duration (ms)\r\n");
        self.read_spotify("https://open.spotify.com/collection/tracks", cancelled,
            Some(&mut |items, done, total| {
                append_likes(&mut csv, items);
                if csv.len() > 16 * 1024 * 1024 { return Err("CSV is too large"); }
                progress(done, total);
                Ok(())
            }), |_,_| {})?;
        Ok(csv)
    }

    fn read_spotify(
        &self,
        page: &str,
        cancelled: impl Fn() -> bool,
        export: Option<&mut PageSink<'_>>,
        progress: impl Fn(usize, usize),
    ) -> Result<Collection, &'static str> {
        if self.provider != Provider::Spotify || cancelled() {
            return Err("");
        }
        let path = page
            .strip_prefix("https://open.spotify.com/")
            .ok_or(FAILED)?;
        let (kind, id) = path.split_once('/').ok_or(FAILED)?;
        if !matches!(kind, "album" | "playlist") && path != "collection/tracks"
            || id.is_empty()
            || !id.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(FAILED);
        }
        let client = http().map_err(|_| FAILED)?;
        // A refresh commits the attempt. Use the refreshed session directly
        // instead of calling load() on a completed attempt.
        let mut refreshed = false;
        let mut session = {
            let gate = self.gate();
            let _guard = gate.lock().map_err(|_| LOGIN)?;
            let mut session = self.load().map_err(|_| LOGIN)?.ok_or(LOGIN)?;
            if session.tokens.access_token.is_empty()
                || session.issued.saturating_add(session.tokens.expires_in) <= super::now() + 60
            {
                refreshed = true;
                if session.cookie.is_some() {
                    self.refresh_web(&mut session).map_err(|_| LOGIN)?;
                } else {
                    if session.tokens.refresh_token.is_empty() { return Err(LOGIN); }
                    self.refresh_locked(&client, &mut session).map_err(|_| LOGIN)?;
                    self.store_locked(&session).map_err(|_| LOGIN)?;
                }
            }
            session
        };
        let web_player = session.cookie.is_some();
        let mut fetch = |path: &str| {
            loop {
                if cancelled() {
                    return Err("");
                }
                let request = if let Some(offset) = path.strip_prefix("pathfinder:") {
                    client.get("https://api-partner.spotify.com/pathfinder/v1/query")
                        .header("app-platform", "WebPlayer")
                        .header("spotify-app-version", "1.3.2.216.g7f3fbea1")
                        .query(&[
                            ("operationName", "fetchPlaylistContents".to_owned()),
                            ("variables", serde_json::json!({
                                "uri":format!("spotify:playlist:{id}"),
                                "offset":offset.parse::<usize>().map_err(|_| FAILED)?, "limit":100
                            }).to_string()),
                            ("extensions", serde_json::json!({"persistedQuery":{
                                "version":1,"sha256Hash":"86dde7b9d9356e2369414647cf6950cfed96e778e129cfdfc99aea6c1613b3b0"
                            }}).to_string()),
                        ])
                } else {
                    client.get(format!("https://api.spotify.com/v1/{path}"))
                };
                let reply = send_import(request.bearer_auth(&session.tokens.access_token), &cancelled, FAILED)?;
                match reply.status().as_u16() {
                    200 => {
                        return serde_json::from_reader(std::io::BufReader::new(
                            reply.take(16 * 1024 * 1024),
                        ))
                        .map_err(|_| FAILED);
                    }
                    401 if !refreshed => {
                        refreshed = true;
                        let gate = self.gate();
                        let _guard = gate.lock().map_err(|_| LOGIN)?;
                        let current = self.load().map_err(|_| LOGIN)?.ok_or(LOGIN)?;
                        if current.tokens.access_token != session.tokens.access_token || cancelled() {
                            return Err(LOGIN);
                        }
                        if web_player {
                            self.refresh_web(&mut session).map_err(|_| LOGIN)?;
                        } else {
                            if session.tokens.refresh_token.is_empty() { return Err(LOGIN); }
                            self.refresh_locked(&client, &mut session).map_err(|_| LOGIN)?;
                            self.store_locked(&session).map_err(|_| LOGIN)?;
                        }
                    }
                    401 => return Err(LOGIN),
                    403 | 404 => return Err("Spotify access denied"),
                    _ => return Err(FAILED),
                }
            }
        };
        if web_player && kind == "playlist" {
            match pathfinder(|offset| {
                let page: Value = fetch(&format!("pathfinder:{offset}"))?;
                let content = &page["data"]["playlistV2"]["content"];
                if let Some(total) = content["totalCount"].as_u64().filter(|n| *n <= 100_000) {
                    progress(offset + content["items"].as_array().map_or(0, Vec::len), total as usize);
                }
                Ok(page)
            }) {
                Err(LOGIN | "Spotify access denied" | FAILED) => (),
                result => return result,
            }
        }
        spotify_pages(kind, id, fetch, export, progress)
    }
}

fn pathfinder(
    mut fetch: impl FnMut(usize) -> Result<Value, &'static str>,
) -> Result<Collection, &'static str> {
    let mut songs = Vec::new();
    let mut title = None;
    let mut total = None;
    let mut offset = 0;
    for _ in 0..2048 {
        let data = fetch(offset)?;
        let playlist = &data["data"]["playlistV2"];
        let content = &playlist["content"];
        let count = content["totalCount"].as_u64().ok_or(FAILED)?;
        let items = content["items"].as_array().ok_or(FAILED)?;
        if count > 100_000
            || count == 0
            || count <= offset as u64
            || *total.get_or_insert(count) != count
            || items.is_empty()
            || items.len() > (count as usize - offset).min(100)
            || content["offset"].as_u64().is_some_and(|n| n != offset as u64)
            || data["errors"].as_array().is_some_and(|e| !e.is_empty())
        {
            return Err(FAILED);
        }
        if title.is_none() {
            title = playlist["name"]
                .as_str()
                .map(|s| s.chars().take(200).collect());
        }
        for (i,item) in items.iter().enumerate() {
            let track = &item["itemV2"]["data"];
            if track["__typename"] != "Track" {
                continue;
            }
            let Some(name) = track["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let artist = track["artists"]["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["profile"]["name"].as_str().or_else(|| a["name"].as_str()))
                .filter(|s| !s.is_empty())
                .map(str::to_owned).collect();
            let song = metadata(track, offset+i, name, artist);
            if song.availability != Some(false) { songs.push(song); }
        }
        offset += items.len();
        if offset == count as usize {
            if songs.is_empty() {
                return Err(FAILED);
            }
            return Ok((title.unwrap_or_else(|| "Spotify".into()), songs, offset));
        }
    }
    Err(FAILED)
}

#[test]
fn import_benchmark_pages() {
    let mut calls = 0;
    let mut received = 0;
    for total in [1,49,50,51,99,100,101,1000,1069,2000,2001,5000,10000] {
        let result = pathfinder(|offset| {
            calls += 1;
            let size = (total-offset).min(if offset == 100 { 48 } else { 100 });
            let items = (offset..offset+size).map(|i| serde_json::json!({"itemV2":{"data":{
                "__typename":"Track","name":i.to_string(),"artists":{"items":[{"name":"Artist"}]}
            }}})).collect::<Vec<_>>();
            Ok(serde_json::json!({"data":{"playlistV2":{"content":{"items":items,"totalCount":total}}}}))
        });
        if let Ok((_, songs, _)) = result {
            assert_eq!(songs.len(),total);
            assert!(songs.iter().enumerate().all(|(i,s)| s.title == i.to_string()));
            received += songs.len();
        }
    }
    eprintln!("pages: {calls} calls, {received} received");
    assert_eq!(received, [1,49,50,51,99,100,101,1000,1069,2000,2001,5000,10000].iter().sum::<usize>());
}

#[test]
fn pathfinder_counts_unavailable_slots_and_rejects_truncation() {
    use serde_json::json;
    let page = |offset, total| {
        let mut items = vec![Value::Null; if offset == 0 { 100 } else { 1 }];
        items[0] = json!({"itemV2":{"data":{"__typename":"Track","name":format!("song {offset}"),
            "artists":{"items":[{"profile":{"name":"A"}},{"name":"B"}]}}}});
        json!({"data":{"playlistV2":{"name":"list","content":{"totalCount":total,"items":items}}}})
    };
    let (_, songs, received) = pathfinder(|offset| Ok(page(offset, 101))).unwrap();
    assert_eq!(received, 101);
    assert_eq!(
        songs.iter().map(ImportTrack::preview).collect::<Vec<_>>(),
        [
            ("song 0".into(), "A, B".into()),
            ("song 100".into(), "A, B".into())
        ]
    );
    assert_eq!(pathfinder(|offset| Ok(page(offset, 102))).unwrap().1.len(), 3);
    assert!(pathfinder(|offset| Ok(page(offset, if offset == 0 { 102 } else { 101 }))).is_err());
    assert!(pathfinder(|_| Ok(serde_json::json!({"data":{"playlistV2":{"content":{"items":[],"totalCount":51}}}}))).is_err());
}

type PageSink<'a> = dyn FnMut(&[Value], usize, usize) -> Result<(), &'static str> + 'a;

fn append_likes(csv: &mut String, items: &[Value]) {
    for item in items {
        let track = item.get("track").or_else(|| item.get("item")).unwrap_or(item);
        if track["type"] == "episode" || track["is_local"] == true { continue; }
        let Some(id) = track["uri"].as_str().and_then(|u| u.strip_prefix("spotify:track:"))
            .or_else(|| track["id"].as_str()) else { continue };
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric()) { continue; }
        let artists = track["artists"].as_array().into_iter().flatten()
            .filter_map(|a| a["name"].as_str()).map(|s| s.replace(',', "\\,"))
            .collect::<Vec<_>>().join(",");
        csv.push_str("spotify:track:");
        csv.push_str(id);
        for field in [track["name"].as_str().unwrap_or_default(), &artists,
                      track["album"]["name"].as_str().unwrap_or_default()] {
            csv.push_str(",\"");
            csv.push_str(&field.replace('"', "\"\""));
            csv.push('"');
        }
        csv.push(',');
        if let Some(ms) = track["duration_ms"].as_u64() { csv.push_str(&ms.to_string()); }
        csv.push_str("\r\n");
    }
}

fn spotify_pages(
    kind: &str,
    id: &str,
    mut fetch: impl FnMut(&str) -> Result<Value, &'static str>,
    mut export: Option<&mut PageSink<'_>>,
    progress: impl Fn(usize, usize),
) -> Result<Collection, &'static str> {
    let mut path = match kind {
        "collection" => "me/tracks".to_owned(),
        "album" => format!("albums/{id}/tracks"),
        _ => format!("playlists/{id}/items"),
    };
    let title = if kind == "collection" {
        "Spotify — Liked Songs".into()
    } else {
        let meta = fetch(&format!("{kind}s/{id}?fields=name"))?;
        meta["name"]
            .as_str()
            .unwrap_or("Spotify")
            .chars()
            .take(200)
            .collect()
    };
    let mut songs = vec![];
    let mut offset = 0;
    let mut total = None;
    let mut cursors = std::collections::HashSet::new();
    loop {
        if offset >= 100_000 {
            return Err(FAILED);
        }
        let data = match fetch(&format!("{path}?limit=50&offset={offset}")) {
            Err("Spotify access denied") if offset == 0 && path.ends_with("/items") => {
                path = format!("playlists/{id}/tracks");
                continue;
            }
            result => result?,
        };
        let items = data["items"].as_array().ok_or(FAILED)?;
        let end = offset + items.len();
        if data["offset"].as_u64().is_some_and(|n| n != offset as u64)
            || items.len() > 50 || end > 100_000
            || data["total"].as_u64().is_some_and(|n| n > 100_000 || *total.get_or_insert(n) != n)
            || total.is_some_and(|n| end as u64 > n)
            || data["next"].as_str().is_some_and(|s| s.is_empty() || !cursors.insert(s.to_owned()))
        {
            return Err(FAILED);
        }
        progress(end, total.unwrap_or_default() as usize);
        let rows = if let Some(sink) = &mut export {
            let done = offset + items.len();
            sink(items, done, data["total"].as_u64().unwrap_or(0) as usize)?;
            &[][..]
        } else {
            items.as_slice()
        };
        for (i,item) in rows.iter().enumerate() {
            let t = item
                .get("track")
                .or_else(|| item.get("item"))
                .unwrap_or(item);
            if t["type"] == "episode" || t["is_local"] == true || t["is_playable"] == false {
                continue;
            }
            let Some(title) = t["name"].as_str() else {
                continue;
            };
            let artists = t["artists"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["name"].as_str())
                .map(str::to_owned).collect();
            if !title.trim().is_empty() {
                songs.push(metadata(t, offset+i, title.trim(), artists));
            }
        }
        offset += items.len();
        if !data["next"].is_string() && total.is_none_or(|n| n == offset as u64) {
            if total.is_none() && !data.get("next").is_some_and(Value::is_null) { return Err(FAILED); }
            break;
        }
        if items.is_empty() {
            return Err(FAILED);
        }
    }
    if songs.is_empty() && export.is_none() {
        return Err(FAILED);
    }
    Ok((title, songs, offset))
}

#[test]
fn liked_offsets_count_unavailable_items_and_ignore_foreign_next_urls() {
    use serde_json::json;
    let (_, songs, _) = spotify_pages("collection", "tracks", |path| {
        let t = json!({"name":path,"artists":[{"name":"Artist"}]});
        match path {
            "me/tracks?limit=50&offset=0" => {
                Ok(json!({"items":[{"track":t},null],"next":"https://other.invalid"}))
            }
            "me/tracks?limit=50&offset=2" => Ok(json!({"items":[{"item":t}],"total":3})),
            _ => panic!("unexpected request"),
        }
    }, None, |_,_| {})
    .unwrap();
    assert_eq!(songs.len(), 2);
    assert!(songs[1].title.ends_with("offset=2"));
}

#[test]
fn liked_export_preserves_metadata_and_counts_unavailable_slots() {
    use serde_json::json;
    let mut csv = String::new();
    let mut pages = Vec::new();
    spotify_pages("collection", "tracks", |path| match path {
        "me/tracks?limit=50&offset=0" => Ok(json!({"total":3,"items":[null,{"track":{
            "uri":"spotify:track:abc","name":"One \"X\"\nTwo","album":{"name":"A,B"},
            "duration_ms":123000,"artists":[{"name":"A, B"},{"name":"C"}]}}]})),
        "me/tracks?limit=50&offset=2" => Ok(json!({"total":3,"items":[{"item":{"type":"episode","id":"x"}}]})),
        _ => panic!("unexpected page"),
    }, Some(&mut |items, done, total| {
        append_likes(&mut csv, items);
        pages.push((done, total));
        Ok(())
    }), |_,_| {}).unwrap();
    assert_eq!(pages, [(2, 3), (3, 3)]);
    assert_eq!(csv, "spotify:track:abc,\"One \"\"X\"\"\nTwo\",\"A\\, B,C\",\"A,B\",123000\r\n");
}
