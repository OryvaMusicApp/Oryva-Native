//! Public Music release shelves and distributor dates, independent of login.
use super::{cover, explicit, linked_artist, search_item, text, values};
use crate::catalog::{ArtistStat, Catalog, ORYVA_API, read_json, send, valid_id};
use oryva_core::catalog::{
    Album, AlbumCredit, AlbumDetails, ApiTrack, Artist, ArtistCredit, ArtistDetails, ArtistRelease,
    DetailKind, Details, SearchResult,
};
use serde_json::{Value, json};
use std::time::Duration;

type Shelves = [Vec<ArtistRelease>; 2];

// Same regional omissions as Electron's verifiedArtistAlbumIds.
const MUR_ALBUMS: [&str; 4] = [
    "MPREb_EcjgDBnP6g2", "MPREb_2LjSNdCBqcd", "MPREb_s2NHbPlCMzt", "MPREb_8SljicktkFd",
];

#[test]
#[ignore = "public YouTube Music playlist metadata only"]
fn live_youtube_playlist_tracks() {
    let id = std::env::var("ORYVA_TEST_PLAYLIST")
        .unwrap_or_else(|_| "PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI".into());
    let tracks = Catalog::new().unwrap().youtube_playlist_tracks(&id).unwrap();
    eprintln!("Public playlist: {} tracks", tracks.len());
    assert!(!tracks.is_empty());
}

#[test]
fn youtube_playlist_keeps_videos_and_order() {
    let item = json!({"musicResponsiveListItemRenderer":{
        "playlistItemData":{"videoId":"abcdefghijk"},
        "flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Song"}]}}}],
        "navigationEndpoint":{"watchEndpoint":{"videoId":"abcdefghijk",
            "watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_UGC"}}}}
    }});
    let mut hidden = item.clone();
    hidden["musicResponsiveListItemRenderer"]["isPlayable"] = false.into();
    let body = json!({"contents":{"twoColumnBrowseResultsRenderer":{"secondaryContents":{
        "sectionListRenderer":{"contents":[{"musicPlaylistShelfRenderer":{"contents":[item, hidden],
            "continuations":[{"nextContinuationData":{"continuation":"next"}}]}},
            {"musicShelfRenderer":{"contents":[item]}}]}}}}});
    let mut tracks = Vec::new();
    assert_eq!(playlist_page(&body, &mut tracks), Some(Some("next".into())));
    assert_eq!(tracks.len(), 1);
    let more = json!({"onResponseReceivedActions":[{"appendContinuationItemsAction":{"continuationItems":[item]}}]});
    assert_eq!(playlist_page(&more, &mut tracks), Some(None));
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[1].id, "abcdefghijk");
}

#[test]
fn artist_alias_and_continuation() {
    use crate::catalog::{canonical_artist_id, MUR_ARTIST};
    assert_eq!(canonical_artist_id("UCj9c2ZnE4zVSjV3HfGIszgQ"), MUR_ARTIST);
    assert_eq!(canonical_artist_id("sc_user_42"), "sc_user_42");
    let shelf = json!({"continuations":[{"nextContinuationData":{"continuation":"page2"}}]});
    assert_eq!(continuation(&shelf).as_deref(), Some("page2"));
}

fn continuation(shelf: &Value) -> Option<String> {
    let mut next = None;
    walk(shelf, &mut |node| {
        if next.is_none() {
            next = node.pointer("/nextContinuationData/continuation")
                .or_else(|| node.pointer("/continuationEndpoint/continuationCommand/token"))
                .and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        }
    });
    next
}

fn sc_release(raw: &Value) -> Option<ArtistRelease> {
    let id = raw["id"].as_u64()?;
    let title = raw["title"].as_str()?.trim();
    if title.is_empty() || raw["sharing"] == "private" {
        return None;
    }
    let date = ["release_date", "display_date", "created_at"]
        .into_iter()
        .find_map(|key| raw[key].as_str().filter(|s| !s.is_empty()))
        .and_then(|s| s.get(..10))
        .map(|s| s.replace('/', "-"));
    let kind = match raw["set_type"].as_str() {
        Some("single") => "single",
        Some("ep") => "ep",
        _ => "album",
    };
    let artwork = [
        &raw["artwork_url"],
        &raw["tracks"][0]["artwork_url"],
        &raw["user"]["avatar_url"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|url| {
        url.starts_with("https://i1.sndcdn.com/") || url.starts_with("https://i2.sndcdn.com/")
    });
    Some(ArtistRelease {
        id: format!("sc_playlist_{id}"),
        title: title.into(),
        year: date.as_ref().and_then(|s| s.get(..4)?.parse().ok()),
        release_date: date,
        release_type: Some(kind.into()),
        track_count: raw["track_count"].as_f64(),
        total_tracks: None,
        explicit: None,
        cover: artwork.map(|url| oryva_core::catalog::Cover {
            url: url.into(),
            width: 100.,
            height: 100.,
            fallback_url: None,
        }),
    })
}

fn sc_album(id: u64, raw: &Value) -> Option<AlbumDetails> {
    if raw["id"].as_u64()? != id {
        return None;
    }
    let item = sc_release(raw)?;
    let artist = oryva_core::catalog::ArtistCredit {
        id: format!("sc_user_{}", raw["user"]["id"].as_u64()?),
        name: raw["user"]["username"].as_str()?.into(),
    };
    let tracks = values(&raw["tracks"])
        .iter()
        .filter_map(|row| {
            if row["streamable"] == false || row["sharing"] == "private" || row["policy"] == "BLOCK"
            {
                return None;
            }
            let duration_ms = row["duration"].as_f64().filter(|ms| *ms > 0.)?;
            Some(ApiTrack {
                track: oryva_core::catalog::Track {
                    id: format!("sc:{}", row["id"].as_u64()?),
                    title: row["title"].as_str()?.into(),
                    artists: vec![artist.clone()],
                    duration_ms,
                    album: Some(AlbumCredit {
                        id: item.id.clone(),
                        title: item.title.clone(),
                    }),
                    cover: item.cover.clone(),
                    plays: row["playback_count"].as_f64(),
                    explicit: None,
                    music_video_type: None,
                    catalog_unavailable: None,
                    release_date: row["release_date"].as_str().map(str::to_owned),
                },
                viewer: None,
                kind: None,
            })
        })
        .collect();
    Some(AlbumDetails {
        album: Album {
            id: item.id,
            title: item.title,
            artists: vec![artist],
            cover: item.cover,
            year: item.year,
        },
        release_date: item.release_date,
        track_count: item.track_count,
        duration_ms: raw["duration"].as_f64(),
        tracks,
    })
}

fn walk(value: &Value, visit: &mut impl FnMut(&Value)) {
    match value {
        Value::Object(map) => {
            visit(value);
            for child in map.values() {
                walk(child, visit);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk(child, visit);
            }
        }
        _ => {}
    }
}

fn shelves(body: &Value) -> Option<Shelves> {
    let mut result = Shelves::default();
    walk(body, &mut |node| {
        let shelf = &node["musicCarouselShelfRenderer"];
        let Some(label) = text(&shelf["header"]["musicCarouselShelfBasicHeaderRenderer"]["title"])
        else {
            return;
        };
        let Some(index) = shelf_index(&label) else { return };
        result[index].extend(release_cards(&shelf["contents"], index));
    });
    result
        .iter()
        .any(|items| !items.is_empty())
        .then_some(result)
}

fn shelf_index(label: &str) -> Option<usize> {
    match label.to_lowercase().as_str() {
        "albums" | "album" | "альбомы" | "альбом" => Some(0),
        "singles" | "singles & eps" | "singles and eps" | "синглы" | "синглы и ep"
        | "синглы и выпуски" | "eps" => Some(1),
        _ => None,
    }
}

fn release_cards(items: &Value, index: usize) -> Vec<ArtistRelease> {
    let mut releases = Vec::new();
    for card in values(items) {
        let item = &card["musicTwoRowItemRenderer"];
        let Some(title) = text(&item["title"]) else {
            continue;
        };
        let Some(id) = item
            .pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId")
            .or_else(|| item.pointer("/navigationEndpoint/browseEndpoint/browseId"))
            .and_then(Value::as_str)
            .filter(|id| {
                valid_id(id)
                    && ["MPRE", "MPL", "OLAK"]
                        .iter()
                        .any(|prefix| id.starts_with(prefix))
            })
        else {
            continue;
        };
        let parts = || {
            values(&item["subtitle"]["runs"])
                .iter()
                .filter_map(|run| run["text"].as_str())
        };
        let year = parts()
            .find_map(|s| (s.len() == 4).then(|| s.parse::<u16>().ok()).flatten())
            .map(f64::from);
        let release_date = item["releaseDate"]
            .as_str()
            .into_iter()
            .chain(parts())
            .find(|s| s.as_bytes().get(4) == Some(&b'-') && s.len() >= 10)
            .map(str::to_owned);
        let kind = if index == 0 {
            "album"
        } else if parts().any(|s| s.eq_ignore_ascii_case("ep")) {
            "ep"
        } else {
            "single"
        };
        releases.push(ArtistRelease {
            id: id.into(),
            title,
            year,
            release_date,
            cover: cover(&item["thumbnailRenderer"]),
            explicit: Some(explicit(item)),
            total_tracks: None,
            track_count: None,
            release_type: Some(kind.into()),
        });
    }
    releases
}

fn catalog_count(label: &str) -> String {
    // The artist header uses the same catalog locale as search. Expanded
    // shelves can still return English counts.
    let label = label.replace('\u{a0}', " ");
    let Some((number, unit)) = label.split_once(" слушател").map(|(n, _)| (n, "monthly audience"))
        .or_else(|| label.split_once(" прослуш").map(|(n, _)| (n, "plays")))
    else { return label };
    let number = number.replace(',', ".").replace("тыс.", "K").replace("млн", "M")
        .replace("млрд", "B").replace(' ', "");
    format!("{number} {unit}")
}

fn compact_count(label: &str) -> Option<f64> {
    let label = label.trim();
    let end = label
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .unwrap_or(label.len());
    let number = label[..end].replace(',', "").parse::<f64>().ok()?;
    let multiplier = match label[end..]
        .split_whitespace()
        .next()?
        .to_ascii_lowercase()
        .as_str()
    {
        "k" | "thousand" => 1e3,
        "m" | "million" => 1e6,
        "b" | "billion" => 1e9,
        _ => 1.,
    };
    Some(number * multiplier)
}

fn artist_tracks(shelf: &Value, artist: &Artist) -> Vec<ApiTrack> {
    let mut seen = std::collections::HashSet::new();
    values(shelf.get("contents").unwrap_or(&shelf["continuationItems"]))
        .iter()
        .filter_map(|item| {
            let row = item.get("musicResponsiveListItemRenderer")?;
            let SearchResult::Track { mut track, .. } = search_item(row, false)? else {
                return None;
            };
            if !seen.insert(track.id.clone()) {
                return None;
            }
            track.plays = values(&row["flexColumns"])
                .iter()
                .skip(2)
                .find_map(|column| {
                    let label = text(&column["musicResponsiveListItemFlexColumnRenderer"]["text"])?;
                    if label.ends_with(" plays") { compact_count(&label) }
                    else if label.contains("прослуш") { compact_count(&catalog_count(&label)) }
                    else { None }
                });
            if track.artists.is_empty() {
                track.artists.push(ArtistCredit {
                    id: artist.id.clone(),
                    name: artist.name.clone(),
                });
            }
            // Artist shelves put the album in its own column, unlike search.
            if track.album.is_none() {
                track.album = values(&row["flexColumns"])
                    .iter()
                    .skip(2)
                    .find_map(|column| {
                        let run = column
                            .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs/0")?;
                        let id = run
                            .pointer("/navigationEndpoint/browseEndpoint/browseId")?
                            .as_str()?;
                        if !valid_id(id) || !id.starts_with("MPRE") {
                            return None;
                        }
                        Some(AlbumCredit {
                            id: id.into(),
                            title: run["text"].as_str()?.into(),
                        })
                    });
            }
            Some(ApiTrack {
                track,
                kind: None,
                viewer: None,
            })
        })
        .collect()
}

fn artist_header(body: &Value) -> Option<&Value> {
    [
        "musicImmersiveHeaderRenderer",
        "musicVisualHeaderRenderer",
        "musicHeaderRenderer",
        "musicResponsiveHeaderRenderer",
    ]
    .iter()
    .find_map(|key| body["header"].get(key))
}

impl ArtistStat {
    pub fn monthly(label: &str) -> Option<Self> {
        let label = catalog_count(label);
        label.parse::<f64>().ok().or_else(|| compact_count(&label))
            .filter(|n| n.is_finite() && *n >= 0.).map(Self::MonthlyListeners)
    }
}

fn artist_stat(header: &Value) -> Option<ArtistStat> {
    let count = |field: &Value| {
        field.as_f64().or_else(|| {
            let raw = field.as_str().map(str::to_owned).or_else(|| text(field))?;
            let label = catalog_count(&raw);
            label.parse().ok().or_else(|| compact_count(&label))
        }).filter(|v| v.is_finite() && *v >= 0.)
    };
    ["totalPlayCount", "playCount"].iter().find_map(|key| count(&header[*key]))
        .map(ArtistStat::Plays)
        .or_else(|| count(&header["monthlyListenerCount"]).map(ArtistStat::MonthlyListeners))
        .or_else(|| text(&header["subtitle"]).filter(|s| s.contains("monthly listeners") || s.contains("monthly audience"))
            .and_then(|s| ArtistStat::monthly(&s)))
}

#[test]
fn artist_card_distinguishes_plays_from_listeners() {
    let mut header = json!({"monthlyListenerCount":{"simpleText":"1,2 млн слушателей в месяц"}});
    assert_eq!(artist_stat(&header), Some(ArtistStat::MonthlyListeners(1_200_000.)));
    header["playCount"] = json!(98765);
    assert_eq!(artist_stat(&header), Some(ArtistStat::Plays(98765.)));
    assert_eq!(artist_stat(&json!({"viewCount":123})), None);
}

fn artist_description(description: &Value) -> Option<String> {
    // YouTube shortens visible URLs in runs, but keeps the destination in the endpoint.
    let mut description = description.clone();
    if let Some(runs) = description["runs"].as_array_mut() {
        for run in runs {
            let Some(label) = run["text"].as_str() else { continue };
            if !["https://", "http://", "www."].iter().any(|prefix| label.starts_with(prefix)) {
                continue;
            }
            if let Some(url) = run.pointer("/navigationEndpoint/urlEndpoint/url").and_then(Value::as_str)
                .filter(|s| s.starts_with("https://") || s.starts_with("http://")) {
                run["text"] = Value::String(url.to_owned());
            }
        }
    }
    text(&description)
}

fn artist_page(id: &str, body: &Value) -> Option<(ArtistDetails, Option<Value>)> {
    let header = artist_header(body)?;
    let artist = Artist {
        id: id.into(),
        name: text(&header["title"])?,
        cover: cover(&header["thumbnail"]).or_else(|| cover(&header["foregroundThumbnail"])),
    };
    let mut tracks = Vec::new();
    let mut more = None;
    walk(&body["contents"], &mut |node| {
        let Some(shelf) = node.get("musicShelfRenderer") else {
            return;
        };
        if !tracks.is_empty() {
            return;
        }
        tracks = artist_tracks(shelf, &artist);
        let endpoint = &shelf["bottomEndpoint"]["browseEndpoint"];
        if !tracks.is_empty()
            && endpoint["browseId"]
                .as_str()
                .is_some_and(|s| s.starts_with("VL") && valid_id(s))
        {
            more = Some(endpoint.clone());
        }
    });
    let [albums, singles] = shelves(body).unwrap_or_default();
    let monthly = text(&header["monthlyListenerCount"])
        .or_else(|| text(&header["subtitle"]).filter(|s| s.contains("monthly")))
        .map(|s| catalog_count(&s));
    // Oryva 1.8.21 marks Music artists with a monthly audience of at least 50k.
    let popular = monthly
        .as_deref()
        .and_then(compact_count)
        .is_some_and(|n| n >= 50_000.);
    Some((
        ArtistDetails {
            artist,
            tracks,
            albums,
            singles,
            bio: artist_description(&header["description"]),
            monthly_listeners: monthly,
            verified: popular
                || values(&header["badges"]).iter().any(|b| {
                    matches!(
                        b.pointer("/musicInlineBadgeRenderer/icon/iconType")
                            .and_then(Value::as_str),
                        Some("CHECK_CIRCLE_THICK" | "VERIFIED" | "OFFICIAL_ARTIST_BADGE")
                    )
                }),
            genius_image_url: None,
            genius_aka: None,
            genius_username: None,
        },
        more,
    ))
}

fn description_day(description: &str) -> Option<String> {
    description.lines().find_map(|line| {
        let (label, day) = line.split_once(':')?;
        (label.trim().eq_ignore_ascii_case("Released on") && day.trim().len() == 10)
            .then(|| day.trim().to_owned())
    })
}

fn album(id: &str, body: &Value) -> Option<AlbumDetails> {
    let mut header = None;
    let mut microformat = None;
    let mut tracks = Vec::new();
    let mut count = 0;
    walk(body, &mut |node| {
        if let Some(value) = node.get("musicResponsiveHeaderRenderer") {
            header.get_or_insert_with(|| value.clone());
        }
        if let Some(value) = node.get("microformatDataRenderer") {
            microformat.get_or_insert_with(|| value.clone());
        }
        for item in values(&node["musicShelfRenderer"]["contents"]) {
            let Some(row) = item.get("musicResponsiveListItemRenderer") else {
                continue;
            };
            count += 1;
            if let Some(SearchResult::Track { track, .. }) = super::music_item(row, false, true) {
                tracks.push(ApiTrack {
                    track,
                    kind: None,
                    viewer: None,
                });
            }
        }
    });
    let header = header?;
    let title = text(&header["title"])?;
    let artists: Vec<_> = values(&header["straplineTextOne"]["runs"])
        .iter()
        .filter_map(linked_artist)
        .collect();
    if artists.is_empty() || tracks.is_empty() {
        return None;
    }
    let cover = cover(&header["thumbnail"]);
    for api in &mut tracks {
        let track = &mut api.track;
        if track.artists.is_empty() {
            track.artists.clone_from(&artists);
        }
        if track.cover.is_none() {
            track.cover.clone_from(&cover);
        }
        track.album = Some(AlbumCredit {
            id: id.into(),
            title: title.clone(),
        });
    }
    let meta = microformat.unwrap_or_default();
    let release_date = [&meta["releaseDate"], &header["releaseDate"]]
        .into_iter()
        .chain(
            values(&header["subtitle"]["runs"])
                .iter()
                .map(|run| &run["text"]),
        )
        .filter_map(Value::as_str)
        .find(|s| s.len() >= 10 && s.as_bytes()[4] == b'-')
        .map(str::to_owned)
        .or_else(|| description_day(meta["description"].as_str()?));
    Some(AlbumDetails {
        album: Album {
            id: id.into(),
            title,
            artists,
            cover,
            year: None,
        },
        release_date,
        track_count: Some(count as f64),
        duration_ms: None,
        tracks,
    })
}

fn distributor_date(body: &Value) -> Option<String> {
    let mut date = None;
    walk(body, &mut |node| {
        if date.is_some() {
            return;
        }
        let description = if let Some(renderer) = node.get("expandableVideoDescriptionBodyRenderer")
        {
            text(&renderer["descriptionBodyText"]).or_else(|| {
                renderer["attributedDescriptionBodyText"]["content"]
                    .as_str()
                    .map(str::to_owned)
            })
        } else if let Some(renderer) = node.get("videoSecondaryInfoRenderer") {
            text(&renderer["description"]).or_else(|| {
                renderer["attributedDescription"]["content"]
                    .as_str()
                    .map(str::to_owned)
            })
        } else {
            return;
        };
        let Some(description) = description else {
            return;
        };
        date = description_day(&description);
    });
    date
}

fn playlist_page(body: &Value, tracks: &mut Vec<oryva_core::catalog::Track>) -> Option<Option<String>> {
    let contents = &body["contents"];
    let two = &contents["twoColumnBrowseResultsRenderer"]["secondaryContents"];
    let single = &contents["singleColumnBrowseResultsRenderer"]["tabs"][0]["tabRenderer"]["content"];
    let shelf = [two, single].into_iter()
        .flat_map(|column| values(&column["sectionListRenderer"]["contents"]))
        .find_map(|section| section.get("musicPlaylistShelfRenderer"))
        .or_else(|| body.pointer("/continuationContents/musicPlaylistShelfContinuation"))
        .or_else(|| body.pointer("/continuationContents/musicShelfContinuation"))
        .or_else(|| values(&body["onResponseReceivedActions"]).iter()
            .find_map(|action| action.get("appendContinuationItemsAction")))?;
    let rows = shelf.get("contents").or_else(|| shelf.get("continuationItems"))?.as_array()?;
    for item in rows {
        let row = &item["musicResponsiveListItemRenderer"];
        if row["musicItemRendererDisplayPolicy"] == "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT"
            || row["isPlayable"] == false { continue; }
        // A user playlist may deliberately include videos and repeated tracks.
        if let Some(SearchResult::Track { track, .. }) = super::parse_music_item(row, false, false, true) {
            tracks.push(track);
        }
    }
    Some(continuation(shelf))
}

impl Catalog {
    pub fn youtube_playlist_tracks(&self, id: &str) -> Option<Vec<oryva_core::client_track::Track>> {
        if self.oryva.as_str().trim_end_matches('/') != ORYVA_API || !valid_id(id) || id.len() > 200
            || !["VL", "PL", "RD", "OLAK5uy_"].iter().any(|prefix| id.starts_with(prefix)) {
            return None;
        }
        let browse = if id.starts_with("VL") { id.to_owned() } else { format!("VL{id}") };
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut body = self.public_browse(&browse).or_else(|_| self.vibe_music("browse",
            json!({"browseId": browse, "context": super::music_context()}), deadline)).ok()?;
        let mut tracks = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while let Some(token) = playlist_page(&body, &mut tracks)? {
            if seen.len() >= 100 || !seen.insert(token.clone()) { return None; }
            body = self.vibe_music("browse", json!({
                "continuation": token, "context": super::music_context()
            }), deadline).ok()?;
        }
        (!tracks.is_empty()).then(|| tracks.into_iter().map(|track| self.oryva_track(track)).collect())
    }

    pub(in crate::catalog) fn soundcloud_album(&self, id: u64) -> Result<Details, String> {
        sc_album(id, &self.soundcloud.album(id)?)
            .map(Details::Album)
            .ok_or_else(|| "Invalid SoundCloud album".into())
    }

    fn release_request(&self, endpoint: &str, body: Value) -> Result<Value, String> {
        let url = self
            .oryva
            .join(&format!("/v1/public/youtube/innertube/{endpoint}"))
            .expect("catalog URL");
        // These are read-only lookups. Retry a broken body once within the
        // original deadline, never a rejected request or malformed JSON.
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        let mut retried = false;
        loop {
            let request = self
                .client
                .post(url.clone())
                .header(reqwest::header::ACCEPT, "application/json")
                .timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .json(&body);
            // A proxy can return a clean HTTP 200 with an empty or truncated
            // JSON body. Avoid reusing that response on the single retry.
            let request = if retried {
                request.header(reqwest::header::CACHE_CONTROL, "no-cache")
                    .header(reqwest::header::ACCEPT_ENCODING, "identity")
            } else { request };
            let response = send(request, "Music release")?;
            match read_json(response) {
                Ok(value) => return Ok(value),
                Err(error)
                    if (error.is_io() || error.is_eof())
                        && !retried
                        && deadline.saturating_duration_since(std::time::Instant::now())
                            > Duration::from_millis(500) =>
                {
                    retried = true;
                }
                Err(error) => {
                    eprintln!("Music release response: {error}");
                    return Err("Music release: invalid catalog response".into());
                }
            }
        }
    }

    fn browse_release(&self, id: &str) -> Result<Value, String> {
        self.browse_music(id, None)
    }

    fn browse_music(&self, id: &str, params: Option<&str>) -> Result<Value, String> {
        if self.oryva.as_str().trim_end_matches('/') == ORYVA_API
            && !id.starts_with("MPAD") {
            match self.public_browse(id) {
                Ok(body) => return Ok(body),
                Err(e) if crate::catalog::is_rate_limited(&e) => return Err(e),
                Err(_) => {}
            }
        }
        let mut request = json!({
            "browseId": id, "context": {"client": {"clientName":"WEB_REMIX",
                "clientVersion":"1.20260911.08.00", "hl": if id.starts_with("UC") { "ru" } else { "en" }, "gl":"US"}}
        });
        if let Some(params) = params {
            request["params"] = params.into();
        }
        self.release_request("browse", request)
    }

    /// Fetch only the artist header, without expanding songs or release shelves.
    pub fn artist_image(&self, id: &str) -> Option<String> {
        self.artist_preview(id).0
    }

    pub fn artist_preview(&self, id: &str) -> (Option<String>, Option<ArtistStat>) {
        if let Some(user) = id.strip_prefix("sc_user_") {
            return (user.parse().ok().and_then(|id| self.soundcloud.artist_image(id)), None);
        }
        if !id.starts_with("UC") || !valid_id(id) || id.len() > 64 { return (None, None); }
        let Ok(body) = self.browse_release(id) else { return (None, None) };
        let Some(header) = artist_header(&body) else { return (None, None) };
        let avatar = cover(&header["thumbnail"]).or_else(|| cover(&header["foregroundThumbnail"]));
        (avatar.map(|c| self.media_url(&c.url)), artist_stat(header))
    }

    fn next_music_page(&self, token: &str) -> Result<Value, String> {
        self.release_request("browse", json!({
            "continuation": token, "context":{"client":{"clientName":"WEB_REMIX",
            "clientVersion":"1.20260911.08.00","hl":"en","gl":"US"}}
        }))
    }

    fn release_grid(&self, id: &str, params: Option<&str>, index: usize) -> Vec<ArtistRelease> {
        let mut cards = Vec::new();
        let mut tokens = std::collections::HashSet::new();
        let Ok(mut body) = self.browse_music(id, params) else { return cards };
        for page in 0..8 {
            let mut next = None;
            walk(&body, &mut |node| {
                if let Some(grid) = node.get("gridRenderer").or_else(|| node.get("gridContinuation"))
                    .or_else(|| node.get("appendContinuationItemsAction")) {
                    let items = grid.get("items").unwrap_or(&grid["continuationItems"]);
                    cards.extend(release_cards(items, index));
                    next = continuation(grid);
                }
            });
            let Some(token) = next.filter(|s| page < 7 && tokens.insert(s.clone())) else { break };
            let Ok(more) = self.next_music_page(&token) else { break };
            body = more;
        }
        cards
    }

    pub(in crate::catalog) fn music_artist(&self, id: &str) -> Result<Details, String> {
        let body = self.browse_release(id)?;
        let (mut page, more) = artist_page(id, &body).ok_or("Music: artist unavailable")?;
        let mut endpoints = [None, None];
        walk(&body["contents"], &mut |node| {
            let title = &node["musicCarouselShelfRenderer"]["header"]["musicCarouselShelfBasicHeaderRenderer"]
                ["title"];
            let Some(endpoint) = title.pointer("/runs/0/navigationEndpoint/browseEndpoint") else {
                return;
            };
            let Some(index) = text(title).as_deref().and_then(shelf_index) else { return };
            let Some(id) = endpoint["browseId"]
                .as_str()
                .filter(|s| valid_id(s) && s.starts_with("MPAD"))
            else {
                return;
            };
            endpoints[index] = Some((
                id.to_owned(),
                endpoint["params"].as_str().map(str::to_owned),
            ));
        });
        std::thread::scope(|scope| {
            let discs = endpoints.into_iter().enumerate().filter_map(|(index, endpoint)| {
                let (id, params) = endpoint?;
                Some((index, scope.spawn(move || self.release_grid(&id, params.as_deref(), index))))
            }).collect::<Vec<_>>();
            let search = scope.spawn(|| self.search_catalog(&page.artist.name, "track"));
            let apple = scope.spawn(|| self.supplemental_albums(&page.artist.name));
            let verified = MUR_ALBUMS.into_iter().filter(|_| id == crate::catalog::MUR_ARTIST)
                .map(|album| scope.spawn(move || self.album_with_editions(album, false)))
                .collect::<Vec<_>>();
            // The linked playlist has durations and the full playback order. A
            // broken playlist must not discard the artist or the original songs.
            if let Some(endpoint) = more
                && let Some(list) = endpoint["browseId"].as_str()
                && let Ok(body) = self.browse_music(list, endpoint["params"].as_str())
            {
                let mut next = None;
                walk(&body["contents"], &mut |node| {
                    if let Some(shelf) = node.get("musicPlaylistShelfRenderer") {
                        next = continuation(shelf);
                        let mut tracks = artist_tracks(shelf, &page.artist);
                        if !tracks.is_empty() {
                            // The expanded playlist supplies durations, but its
                            // English titles can differ from the artist shelf.
                            for item in &mut tracks {
                                if let Some(original) = page.tracks.iter().find(|t| t.track.id == item.track.id) {
                                    item.track.title.clone_from(&original.track.title);
                                    item.track.plays = item.track.plays.or(original.track.plays);
                                }
                            }
                            tracks.append(&mut page.tracks);
                            page.tracks = tracks;
                        }
                    }
                });
                let mut tokens = std::collections::HashSet::new();
                for _ in 1..12 {
                    let Some(token) = next.take().filter(|s| tokens.insert(s.clone())) else { break };
                    let Ok(body) = self.next_music_page(&token) else { break };
                    let Some(shelf) = body.pointer("/continuationContents/musicPlaylistShelfContinuation")
                        .or_else(|| body.pointer("/continuationContents/musicShelfContinuation"))
                        .or_else(|| body.pointer("/onResponseReceivedActions/0/appendContinuationItemsAction")) else { break };
                    page.tracks.extend(artist_tracks(shelf, &page.artist));
                    next = continuation(shelf);
                }
            }
            for (index, task) in discs {
                let shelf = if index == 0 {
                    &mut page.albums
                } else {
                    &mut page.singles
                };
                if let Ok(items) = task.join() {
                    let mut seen: std::collections::HashSet<_> = shelf.iter().map(|r| r.id.clone()).collect();
                    shelf.extend(items.into_iter().filter(|r| seen.insert(r.id.clone())));
                }
            }
            let credited = |a: &ArtistCredit| crate::catalog::canonical_artist_id(&a.id) == id
                || crate::catalog::artist_name_matches(&page.artist.name, &a.name);
            for job in verified {
                let Ok(Some((details, _))) = job.join() else { continue };
                let album = details.album;
                if !album.artists.iter().any(credited) { continue; }
                let card = ArtistRelease {
                    id: album.id, title: album.title, cover: album.cover, year: album.year,
                    release_date: details.release_date, track_count: details.track_count,
                    total_tracks: None, explicit: Some(details.tracks.iter().any(|t| t.track.explicit == Some(true))),
                    release_type: Some("album".into()),
                };
                if let Some(old) = page.albums.iter_mut().find(|r| r.id == card.id) {
                    old.track_count = card.track_count;
                } else { page.albums.push(card); }
                page.tracks.extend(details.tracks);
            }
            if let Ok(albums) = apple.join() {
                let mut titles: std::collections::HashSet<_> = page.albums.iter()
                    .map(|r| crate::chart_match::normalize(&r.title)).collect();
                if page.verified || albums.iter().any(|r| titles.contains(&crate::chart_match::normalize(&r.title))) {
                    page.albums.extend(albums.into_iter().filter(|r| titles.insert(crate::chart_match::normalize(&r.title))));
                }
            }
            if let Ok(Ok(items)) = search.join() {
                for item in items {
                    if let SearchResult::Track { track, .. } = item
                        && track.artists.iter().any(|a| {
                            if a.id.is_empty() || a.id == "unknown" {
                                page.artist.name.chars().count() >= (if page.verified { 3 } else { 4 }) && credited(a)
                            } else { crate::catalog::canonical_artist_id(&a.id) == id }
                        }) {
                        page.tracks.push(ApiTrack { track, kind: None, viewer: None });
                    }
                }
            }
            let mut ids = std::collections::HashSet::new();
            page.tracks.retain(|t| t.track.catalog_unavailable != Some(true) && ids.insert(t.track.id.clone()));
        });
        Ok(Details::Artist(page))
    }

    pub(in crate::catalog) fn music_album(&self, id: &str) -> Option<Details> {
        self.album_with_editions(id, false).map(|(album, _)| Details::Album(album))
    }

    pub fn album_with_editions(&self, id: &str, include_editions: bool) -> Option<(AlbumDetails, Vec<ArtistRelease>)> {
        if self.oryva.as_str().trim_end_matches('/') != ORYVA_API
            || !valid_id(id)
            || !["MPRE", "MPL", "OLAK"]
                .iter()
                .any(|prefix| id.starts_with(prefix))
        {
            return None;
        }
        let body = self.browse_release(id).ok()?;
        let details = album(id, &body)?;
        let mut editions = Vec::new();
        if include_editions {
            walk(&body["contents"], &mut |node| {
                let shelf = &node["musicCarouselShelfRenderer"];
                let label = &shelf["header"]["musicCarouselShelfBasicHeaderRenderer"]["title"];
                if matches!(text(label).as_deref(), Some("Другие версии" | "Other versions" | "Other Versions")) {
                    editions.extend(release_cards(&shelf["contents"], 0));
                }
            });
        }
        Some((details, editions))
    }

    pub fn release_shelves(&self, id: &str, name: &str) -> Result<(String, Shelves), String> {
        if self.oryva.as_str().trim_end_matches('/') == ORYVA_API
            && let Some(user) = id
                .strip_prefix("sc_user_")
                .and_then(|s| s.parse::<u64>().ok())
        {
            let mut shelves = Shelves::default();
            let mut artist = name.to_owned();
            for raw in self.soundcloud.releases(user)? {
                if raw["user"]["id"].as_u64() != Some(user) {
                    continue;
                }
                if let Some(item) = sc_release(&raw) {
                    if let Some(username) = raw["user"]["username"].as_str() {
                        artist = username.into();
                    }
                    shelves[usize::from(item.release_type.as_deref() != Some("album"))].push(item);
                }
            }
            return Ok((artist, shelves));
        }
        if self.oryva.as_str().trim_end_matches('/') == ORYVA_API
            && id.starts_with("UC")
            && valid_id(id)
        {
            let body = self.browse_release(id)?;
            return Ok((name.into(), shelves(&body).unwrap_or_default()));
        }
        let Details::Artist(artist) = self.details(DetailKind::Artist, id)? else {
            return Err("Unexpected artist catalog response".into());
        };
        Ok((artist.artist.name, [artist.albums, artist.singles]))
    }

    pub fn track_release_date(&self, id: &str) -> Result<Option<String>, String> {
        let id = id.strip_prefix("yt:").unwrap_or(id);
        if self.oryva.as_str().trim_end_matches('/') != ORYVA_API || id.len() != 11 || !valid_id(id) {
            return Ok(None);
        }
        let body = self.release_request(
            "next",
            json!({
                "videoId": id, "context": {"client": {"clientName":"WEB",
                    "clientVersion":"2.20260911.00.00", "hl":"en", "gl":"US"}}
            }),
        )?;
        Ok(distributor_date(&body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_release_body_is_retried_but_rate_limit_is_terminal() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut catalog = Catalog::new().unwrap();
        catalog.client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        catalog.oryva = format!("http://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let server = std::thread::spawn(move || {
            let truncated = format!("{{\"data\":\"{}", "x".repeat(131_063));
            for (status, body, len) in [
                (200, "{", 2), (200, "{}", 2),
                (200, "", 0), (200, "{}", 2),
                (200, truncated.as_str(), truncated.len()), (200, "{}", 2),
                (200, "!!", 2), (429, "{}", 2),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&socket);
                for line in reader.by_ref().lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                reader.read_exact(&mut [0; 2]).unwrap();
                write!(socket, "HTTP/1.1 {status} Fixture\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}").unwrap();
            }
        });
        for _ in 0..3 {
            assert_eq!(catalog.release_request("browse", json!({})).unwrap(), json!({}));
        }
        assert_eq!(catalog.release_request("browse", json!({})).unwrap_err(), "Music release: invalid catalog response");
        assert_eq!(
            catalog.release_request("browse", json!({})).unwrap_err(),
            "Music release: HTTP 429"
        );
        server.join().unwrap();
    }

    #[test]
    fn soundcloud_single_preserves_provider_identity_and_release_day() {
        let data = json!({"id":23,"title":"Fixture","user":{"id":8,"username":"Example"},
            "release_date":"2026/12/14 00:00:00","created_at":"2020-01-01","set_type":"single",
            "tracks":[{"id":99,"title":"Fixture","duration":123000},{"id":42,"streamable":false}]});
        let album = sc_album(23, &data).unwrap();
        assert_eq!(album.album.id, "sc_playlist_23");
        assert_eq!(album.release_date.as_deref(), Some("2026-12-14"));
        assert_eq!(album.tracks.len(), 1);
        assert_eq!(album.tracks[0].track.id, "sc:99");
        assert!(sc_album(24, &data).is_none());
    }

    #[test]
    fn uses_distributor_day_not_upload_or_description_mentions() {
        let data = json!({"publishDate":"2025-03-01", "videoSecondaryInfoRenderer":{
            "attributedDescription":{"content":"Song Released on: 2025-02-01\nReleased on: 2025-02-20\r\n"}}});
        assert_eq!(distributor_date(&data).as_deref(), Some("2025-02-20"));
        assert_eq!(distributor_date(&json!({"publishDate":"2025-03-01"})), None);
    }

    #[test]
    fn artist_localized_shelves_and_counts() {
        assert_eq!(catalog_count("137\u{a0}млн слушателей в месяц"), "137M monthly audience");
        assert_eq!(compact_count(&catalog_count("4,6\u{a0}млрд прослушиваний")), Some(4.6e9));
        assert_eq!(shelf_index("Синглы и выпуски"), Some(1));
        assert!(explicit(&json!({"subtitleBadges":[{"musicInlineBadgeRenderer":{
            "icon":{"iconType":"MUSIC_EXPLICIT_BADGE"}}}]})));
    }

    #[test]
    fn artist_credit_uses_complete_link_destination() {
        let bio = json!({"runs":[{"text":"Wikipedia ("},{"text":"https://ru.wikipedia.org/wiki/Big_Bab...",
            "navigationEndpoint":{"urlEndpoint":{"url":"https://ru.wikipedia.org/wiki/Big_Baby_Tape"}}},{"text":")"}]});
        assert_eq!(artist_description(&bio).as_deref(), Some("Wikipedia (https://ru.wikipedia.org/wiki/Big_Baby_Tape)"));
    }

    #[test]
    fn artist_header_does_not_invent_audience_or_verification() {
        let body = json!({"header":{"musicImmersiveHeaderRenderer":{
            "title":{"runs":[{"text":"Group"}]},
            "description":{"runs":[{"text":"Bio"}]},
            "monthlyListenerCount":{"runs":[{"text":"12K monthly audience"}]}
        }}});
        let (page, more) = artist_page("UC123", &body).unwrap();
        assert_eq!(
            page.monthly_listeners.as_deref(),
            Some("12K monthly audience")
        );
        assert_eq!(page.bio.as_deref(), Some("Bio"));
        assert!(!page.verified);
        assert!(more.is_none() && page.tracks.is_empty());
        assert!(artist_page("UC123", &json!({"error":{}})).is_none());
    }

    #[test]
    #[ignore = "public Music metadata; requires network"]
    fn live_general_artist_discographies() {
        let catalog = Catalog::new().unwrap();
        for id in ["UCOmHUn--16B90oW2L6FRR3A", "UChTBSId6VeDfiIEuRvqTO6A"] {
            let Details::Artist(page) = catalog.details(DetailKind::Artist, id).unwrap() else { panic!() };
            println!("{}: {} songs, {} albums, {} singles", page.artist.name,
                page.tracks.len(), page.albums.len(), page.singles.len());
            assert!(page.tracks.len() > 5 && !page.albums.is_empty());
            let unique: std::collections::HashSet<_> = page.tracks.iter().map(|t| &t.track.id).collect();
            assert_eq!(unique.len(), page.tracks.len());
        }
    }

    #[test]
    #[ignore = "public Music metadata; requires network"]
    fn live_mur_discography() {
        let catalog = Catalog::new().unwrap();
        let Details::Artist(page) = catalog.details(DetailKind::Artist, "UCj9c2ZnE4zVSjV3HfGIszgQ").unwrap()
            else { panic!() };
        println!("{}: {} songs, {} albums, {} singles", page.artist.name,
            page.tracks.len(), page.albums.len(), page.singles.len());
        for album in &page.albums { println!("{} {:?}", album.title, album.track_count); }
        assert_eq!(page.artist.id, crate::catalog::MUR_ARTIST);
        assert!(page.tracks.len() > 5);
        assert!(MUR_ALBUMS.iter().all(|id| page.albums.iter().any(|a| a.id == *id)));
    }

    #[test]
    #[ignore = "public Music metadata and artwork; requires network"]
    fn live_artist_page() {
        let catalog = Catalog::new().unwrap();
        let Details::Artist(page) = catalog
            .details(DetailKind::Artist, "UCOmHUn--16B90oW2L6FRR3A")
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(page.artist.name, "BLACKPINK");
        assert!(page.artist.cover.as_ref().is_some_and(|c| (1024.0..=2048.0).contains(&c.width)));
        assert!(page.verified && page.tracks[0].track.plays.is_some());
        println!(
            "songs={} albums={} singles={}",
            page.tracks.len(),
            page.albums.len(),
            page.singles.len()
        );
        assert!(page.tracks.len() > 5 && page.tracks[0].track.duration_ms > 0.);
        assert!(!page.albums.is_empty() && !page.singles.is_empty());
        let release = page.albums.iter().find(|r| r.title == "BORN PINK").unwrap();
        let Details::Album(album) = catalog.details(DetailKind::Album, &release.id).unwrap() else { panic!() };
        assert_eq!(album.tracks.len(), 8);
        for cover in [
            page.artist.cover,
            page.albums[0].cover.clone(),
            page.tracks[0].track.cover.clone(),
        ] {
            assert!(!catalog.cover(&cover.unwrap().url).unwrap().is_empty());
        }
    }

    #[test]
    fn only_artist_release_carousels_supply_cards() {
        let mut data = json!({"musicCarouselShelfRenderer":{
            "header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"simpleText":"Singles & EPs"}}},
            "contents":[{"musicTwoRowItemRenderer":{"title":{"simpleText":"Fixture"},
                "navigationEndpoint":{"browseEndpoint":{"browseId":"MPREfixture"}},
                "subtitle":{"runs":[{"text":"2026-02-03"}]}}}]
        }});
        let result = shelves(&data).unwrap();
        assert_eq!(result[1][0].release_date.as_deref(), Some("2026-02-03"));
        data["musicCarouselShelfRenderer"]["header"]["musicCarouselShelfBasicHeaderRenderer"]["title"]
            ["simpleText"] = "Related".into();
        assert!(shelves(&data).is_none());
    }
}
