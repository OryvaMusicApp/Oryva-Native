//! Account-scoped Oryva integration grants. Never log or snapshot provider sessions.
pub mod yandex;
pub mod yandex_import;
pub mod playlist;
use oryva_core::client_track::Track;
use reqwest::{blocking::Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    time::Duration,
};
use zeroize::ZeroizeOnDrop;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Youtube,
    Yandex,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Youtube => "youtube",
            Self::Yandex => "yandex",
        }
    }
}

#[derive(Deserialize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
pub struct Access {
    #[serde(skip)]
    pub(crate) tv_revision: Option<u64>,
    #[serde(skip)]
    pub(crate) native: bool,
    #[serde(skip)]
    pub(crate) youtube_tv: bool,
    pub(crate) token_type: Option<String>,
    pub(crate) access_token: String,
    pub(crate) expires_at: Option<u64>,
    pub(crate) page_id: Option<String>,
}

#[derive(Deserialize)]
pub struct ProviderSession {
    pub revision: u64,
    pub session: Option<Access>,
}

pub enum ProviderRequest {
    Read(Provider, u64),
    SetYandex { revision: u64, session: Option<Access> },
    DisconnectYoutube(u64),
}

pub(crate) fn yandex_update(revision: u64, session: &Option<Access>) -> Value {
    json!({
        "revision": revision,
        "session": session.as_ref().map(|access| json!({"accessToken": access.access_token}))
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProviderProfile {
    pub name: String,
    pub subtitle: String,
    pub avatar: Option<String>,
}

fn profile_text(value: &Value) -> Option<String> {
    let text = value.as_str().or_else(|| tile_text(value))?.trim();
    (!text.is_empty()).then(|| text.chars().take(200).collect())
}

fn yandex_profile(data: &Value) -> Option<ProviderProfile> {
    let name = profile_text(&data["display_name"])
        .or_else(|| profile_text(&data["real_name"]))
        .or_else(|| profile_text(&data["login"]))?;
    let avatar = data["default_avatar_id"].as_str().filter(|id| {
        data["is_avatar_empty"] != true && id.len() <= 200 && id.split('/').all(|part|
            !part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'))
    }).map(|id| format!("https://avatars.yandex.net/get-yapic/{id}/islands-200"));
    Some(ProviderProfile { name, subtitle: profile_text(&data["login"]).unwrap_or_default(), avatar })
}

fn youtube_avatar(data: &Value) -> Option<String> {
    let raw = data.as_str()?;
    let raw = if raw.starts_with("//") { format!("https:{raw}") } else { raw.to_owned() };
    let url = reqwest::Url::parse(&raw).ok()?;
    let host = url.host_str()?;
    let trusted = ["googleusercontent.com", "ggpht.com", "ytimg.com"].iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
    (trusted && url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
        && url.port().is_none() && url.query().is_none() && url.fragment().is_none() && raw.len() <= 1024)
        .then_some(raw)
}

fn account_items<'a>(value: &'a Value, items: &mut Vec<&'a Value>) {
    match value {
        Value::Array(values) => values.iter().for_each(|v| account_items(v, items)),
        Value::Object(map) => for (key, v) in map {
            if key == "accountItem" { items.push(v); }
            else { account_items(v, items); }
        },
        _ => {}
    }
}

fn has_page(item: &Value, wanted: &str) -> bool {
    item.pointer("/serviceEndpoint/selectActiveIdentityEndpoint/supportedTokens")
        .and_then(Value::as_array).is_some_and(|tokens| tokens.iter().any(|token|
            token["pageIdToken"]["pageId"].as_str() == Some(wanted)))
}

fn youtube_profile(data: &Value, page_id: Option<&str>) -> Option<ProviderProfile> {
    let mut items = Vec::new();
    account_items(data, &mut items);
    let account = items.iter().copied().find(|item| page_id.is_some_and(|wanted| has_page(item, wanted)))
        .or_else(|| items.iter().copied().find(|item| item["isSelected"] == true))
        .or_else(|| items.first().copied())?;
    let name = profile_text(&account["accountName"])?;
    let subtitle = profile_text(&account["accountByline"])
        .or_else(|| profile_text(&account["channelHandle"])).unwrap_or_default();
    let avatar = account["accountPhoto"]["thumbnails"].as_array().and_then(|photos| photos.iter()
        .filter_map(|photo| youtube_avatar(&photo["url"]).map(|url| (photo["width"].as_u64().unwrap_or(0), url)))
        .max_by_key(|(width, _)| *width).map(|(_, url)| url));
    Some(ProviderProfile { name, subtitle, avatar })
}

fn client() -> Result<Client, &'static str> {
    Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| "Connection failed")
}

fn read(request: reqwest::blocking::RequestBuilder) -> Result<Value, &'static str> {
    let response = request
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|error| {
            if error.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS) {
                "Provider rate limited. Try again later."
            } else {
                "Could not load the linked account"
            }
        })?;
    serde_json::from_reader(response.take(16 * 1024 * 1024))
        .map_err(|_| "Invalid provider response")
}

fn numeric(value: &Value) -> Option<String> {
    let text = value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|n| n.to_string()))?;
    (!text.is_empty() && text.len() <= 24 && text.bytes().all(|c| c.is_ascii_digit()))
        .then_some(text)
}

impl Access {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    pub fn native_youtube(owner: &str) -> Result<Self, &'static str> {
        crate::provider_auth::Attempt::youtube_access(owner).ok().flatten()
            .ok_or("Session expired. Sign in again.")
    }

    pub fn is_native_youtube(&self) -> bool {
        self.native
    }

    pub fn tv_revision(&self) -> Option<u64> {
        self.tv_revision
    }

    pub fn same_youtube_session(&self, other: &Self) -> bool {
        self.active() && other.active() && self.native == other.native
            && self.youtube_tv == other.youtube_tv && self.page_id == other.page_id
            && self.access_token == other.access_token
    }

    fn youtube_accounts(&self) -> Result<Value, &'static str> {
        self.youtube("account/accounts_list", json!({
            "accountReadMask":{"returnOwner":true,"returnBrandAccounts":true,"returnPersonaAccounts":false},
            "callCircumstance":"SWITCHING_USERS_FULL"
        }))
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    pub fn native_youtube_profile(&mut self, owner: &str) -> Result<ProviderProfile, &'static str> {
        if !self.native || !self.youtube_tv || self.page_id.is_none() {
            return self.profile(Provider::Youtube);
        }
        let body = self.youtube_accounts()?;
        let profile = youtube_profile(&body, self.page_id.as_deref())
            .ok_or("Could not verify the linked provider account")?;
        let mut items = Vec::new();
        account_items(&body, &mut items);
        if let Some(page) = &self.page_id
            && !items.iter().any(|item| has_page(item, page))
            && crate::provider_auth::Attempt::clear_removed_page(owner, self)
        {
            self.page_id = None;
        }
        Ok(profile)
    }

    pub fn profile(&self, provider: Provider) -> Result<ProviderProfile, &'static str> {
        if !self.active() { return Err("Not signed in"); }
        let profile = match provider {
            Provider::Yandex => {
                let data = read(client()?.get("https://login.yandex.ru/info?format=json")
                    .header("Authorization", format!("OAuth {}", self.access_token.trim().trim_start_matches("OAuth "))))?;
                yandex_profile(&data)
            }
            Provider::Youtube if self.native && !self.youtube_tv => {
                let http = client()?;
                let channel = read(http.get("https://www.googleapis.com/youtube/v3/channels")
                    .query(&[("part", "snippet"), ("mine", "true"),
                        ("fields", "items(snippet(title,customUrl,thumbnails))")])
                    .bearer_auth(&self.access_token)).ok();
                if let Some(snippet) = channel.as_ref().and_then(|v| v.pointer("/items/0/snippet")) {
                    Some(ProviderProfile {
                        name: profile_text(&snippet["title"]).unwrap_or_default(),
                        subtitle: profile_text(&snippet["customUrl"]).unwrap_or_default(),
                        avatar: ["medium", "default", "high"].into_iter()
                            .find_map(|size| youtube_avatar(&snippet["thumbnails"][size]["url"])),
                    })
                } else {
                    let user = read(http.get("https://www.googleapis.com/oauth2/v2/userinfo")
                        .bearer_auth(&self.access_token))?;
                    Some(ProviderProfile {
                        name: profile_text(&user["name"]).unwrap_or_default(),
                        avatar: youtube_avatar(&user["picture"]),
                        ..Default::default()
                    })
                }
            }
            Provider::Youtube => {
                let data = self.youtube_accounts()?;
                youtube_profile(&data, self.page_id.as_deref())
            }
        };
        profile.ok_or("Could not verify the linked provider account")
    }

    pub fn active(&self) -> bool {
        !self.access_token.trim().is_empty()
            && self.expires_at.is_none_or(|at| at > crate::connect::now())
    }

    pub fn refresh_due(&self) -> bool {
        self.expires_at.is_some_and(|at| at <= crate::connect::now().saturating_add(60_000))
    }

    pub fn yandex_likes(
        &self,
        cancelled: impl Fn() -> bool,
    ) -> Result<(usize, Vec<yandex_import::Song>), &'static str> {
        let client = client()?;
        let auth = format!(
            "OAuth {}",
            self.access_token.trim().trim_start_matches("OAuth ")
        );
        let get = |path: &str| {
            yandex_import::request(
                client
                    .get(format!("https://api.music.yandex.net{path}"))
                    .header("Authorization", &auth),
                &cancelled,
            )
        };
        let account = get("/account/status")?;
        let uid = numeric(&account["result"]["account"]["uid"]).filter(|id| id != "0").ok_or(
            "Could not read the Yandex Music library. Check your connection and try again.",
        )?;
        if cancelled() {
            return Err("");
        }
        let data = get(&format!(
            "/users/{uid}/likes/tracks?if-modified-since-revision=0"
        ))?;
        let mut ids = Vec::new();
        for item in data["result"]["library"]["tracks"]
            .as_array()
            .ok_or("Invalid library")?
        {
            if let Some(id) = numeric(&item["id"]) {
                ids.push((id, numeric(&item["albumId"])));
            }
        }
        let mut tracks = Vec::new();
        for (page, batch) in ids.chunks(100).enumerate() {
            if cancelled() {
                return Err("");
            }
            let list = batch
                .iter()
                .map(|(id, album)| {
                    album
                        .as_ref()
                        .map_or_else(|| id.clone(), |a| format!("{id}:{a}"))
                })
                .collect::<Vec<_>>()
                .join(",");
            let body = yandex_import::request(
                client
                    .post("https://api.music.yandex.net/tracks")
                    .header("Authorization", &auth)
                    .form(&[("track-ids", list)]),
                &cancelled,
            )?;
            let mut songs = HashMap::new();
            for entry in body["result"].as_array().ok_or("Invalid tracks")? {
                if let Some((id, song)) = yandex_import::Song::parse(entry) {
                    songs.insert(id, song);
                }
            }
            tracks.extend(batch.iter().enumerate().filter_map(|(i,(id, _))| {
                let mut song = songs.get(id)?.clone();
                song.position = Some(page*100+i);
                Some(song)
            }));
        }
        Ok((ids.len(), tracks))
    }

    pub(crate) fn youtube_authorization(&self) -> Result<reqwest::header::HeaderValue, &'static str> {
        let scheme = self.token_type.as_deref().filter(|s| !s.is_empty()).unwrap_or("Bearer");
        if !scheme.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
            return Err("Invalid token type");
        }
        let value = zeroize::Zeroizing::new(format!("{scheme} {}", self.access_token));
        let mut header = reqwest::header::HeaderValue::from_str(&value).map_err(|_| "Invalid token")?;
        header.set_sensitive(true);
        Ok(header)
    }

    pub(crate) fn youtube_user(&self) -> Value {
        let mut user = json!({"lockedSafetyMode": false});
        if let Some(page) = self.page_id.as_deref().filter(|s| !s.is_empty()) {
            user["onBehalfOfUser"] = json!(page);
        }
        user
    }

    pub(crate) fn youtube(&self, endpoint: &str, mut body: Value) -> Result<Value, &'static str> {
        if !self.active() {
            return Err("Not signed in");
        }
        let version = "7.20260707.07.00";
        let user_agent = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";
        body["context"] =
            json!({"client":{"clientName":"TVHTML5","clientVersion":version,"hl":"ru","gl":"US","userAgent":user_agent}});
        body["context"]["user"] = self.youtube_user();
        let request = client()?
            .post(format!(
                "https://www.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false"
            ))
            .header("Authorization", self.youtube_authorization()?)
            .header("Accept", "application/json")
            .header("User-Agent", user_agent)
            .header("X-Origin", "https://www.youtube.com")
            .header("Origin", "https://www.youtube.com")
            .header("X-YouTube-Client-Name", "7")
            .header("X-YouTube-Client-Version", version)
            .json(&body);
        read(request)
    }

    pub fn playlists(&self) -> Result<Vec<(String, String)>, &'static str> {
        if self.native && !self.youtube_tv {
            let mut rows = self.native_playlists();
            // Data API lists owned playlists, not saved YouTube Music lists.
            if let Ok(music) = self.music_playlists() {
                let Ok(ref mut items) = rows else { return Ok(music) };
                let mut seen: HashSet<_> = items.iter().map(|(id, _)| id.clone()).collect();
                items.extend(music.into_iter().filter(|(id, _)| seen.insert(id.clone())));
            }
            return rows;
        }
        self.music_playlists()
    }

    pub fn youtube_library_complete(&self, rows: &[(String, String)]) -> bool {
        let has = |key| rows.iter().any(|(id, _)| id == key);
        has("LM") && (!self.native || self.youtube_tv || has("LL"))
    }

    fn music_playlists(&self) -> Result<Vec<(String, String)>, &'static str> {
        let mut result = vec![("LM".to_owned(), "Liked Songs · YouTube Music".to_owned())];
        let mut ids = HashSet::from(["LM".to_owned()]);
        browse_pages("FEmusic_liked_playlists", 20, |body| self.youtube("browse", body), |tile| {
            if tile["contentType"] != "TILE_CONTENT_TYPE_PLAYLIST" {
                return false;
            }
            if let Some(raw) = tile["onSelectCommand"]["browseEndpoint"]["browseId"]
                .as_str()
                .or_else(|| tile["contentId"].as_str())
                && let Some(title) = tile_title(tile)
            {
                let id = raw.strip_prefix("VL").unwrap_or(raw);
                if !id.is_empty() && ids.insert(id.to_owned()) {
                    result.push((id.into(), title.into()));
                    return true;
                }
            }
            false
        })?;
        Ok(result)
    }

    pub fn tracks(&self, id: &str) -> Result<Vec<Track>, &'static str> {
        self.tracks_until(id, || false)
    }

    pub fn tracks_until(&self, id: &str, cancelled: impl Fn() -> bool) -> Result<Vec<Track>, &'static str> {
        if self.native && !self.youtube_tv && id != "LM" {
            match self.native_tracks(id, &cancelled) {
                Ok(tracks) => return Ok(tracks),
                Err(error) if id == "LL" || cancelled() => return Err(error),
                Err(_) => {}
            }
        }
        account_tracks(id, |body| {
            if cancelled() { return Err("Cancelled"); }
            self.youtube("browse", body)
        })
    }
}

mod youtube_library;

fn account_tracks(id: &str, fetch: impl FnMut(Value) -> Result<Value, &'static str>) -> Result<Vec<Track>, &'static str> {
    let browse_id = format!("VL{}", id.strip_prefix("VL").unwrap_or(id));
    let mut ids = HashSet::new();
    let mut result = Vec::new();
    browse_pages(&browse_id, 500, fetch, |tile| {
        if tile["contentType"] != "TILE_CONTENT_TYPE_VIDEO" { return false; }
        let (Some(id), Some(title)) = (tile["contentId"].as_str(), tile_title(tile)) else {
            return false;
        };
        if crate::catalog::youtube_video_id(id).is_none() || !ids.insert(id.to_owned()) {
            return false;
        }
        let artist = tile.pointer("/metadata/tileMetadataRenderer/lines/0/lineRenderer/items/0/lineItemRenderer/text")
            .or_else(|| tile.pointer("/onLongPressCommand/showMenuCommand/subtitle"));
        let artists = artist.and_then(tile_text).unwrap_or("YouTube");
        let header = tile.pointer("/header/tileHeaderRenderer")
            .unwrap_or(&tile["header"]["trackTileHeaderRenderer"]);
        let cover = header.pointer("/thumbnail/thumbnails/0/url")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("https://i.ytimg.com/"))
            .unwrap_or("");
        let duration = find_field(header, "thumbnailOverlayTimeStatusRenderer")
            .and_then(|overlay| tile_text(&overlay["text"]))
            .or_else(|| tile_text(&header["duration"]));
        result.push(Track {
            id: id.into(),
            title: title.into(),
            artists: artists.strip_suffix(" - Topic").unwrap_or(artists).into(),
            artist_id: artist.and_then(|a| a.pointer("/runs/0/navigationEndpoint/browseEndpoint/browseId"))
                .and_then(Value::as_str).map(str::to_owned),
            duration_ms: duration.and_then(duration_ms).unwrap_or_default(),
            cover_url: cover.into(),
            ..Default::default()
        });
        true
    })?;
    Ok(result)
}

fn duration_ms(text: &str) -> Option<f64> {
    let parts: Vec<_> = text.trim().split(':').collect();
    if !(2..=3).contains(&parts.len()) { return None; }
    let mut seconds = 0u32;
    for (index, part) in parts.iter().enumerate() {
        let n = part.parse::<u32>().ok()?;
        if index > 0 && n >= 60 { return None; }
        seconds = seconds.checked_mul(60)?.checked_add(n)?;
    }
    Some(f64::from(seconds) * 1000.)
}

fn find_field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map.get(key).or_else(|| map.values().find_map(|v| find_field(v, key))),
        Value::Array(values) => values.iter().find_map(|v| find_field(v, key)),
        _ => None,
    }
}

fn continuation(page: &Value) -> Option<&str> {
    for key in ["continuationItemViewModel", "continuationItemRenderer", "continuationCommand",
        "continuationEndpoint", "nextContinuationData", "reloadContinuationData"] {
        if let Some(item) = find_field(page, key)
            && let Some(token) = find_field(item, "token").or_else(|| item.get("continuation"))
                .and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(token);
        }
    }
    None
}

// Keep only the current response. Electron tvBrowse.ts stops on a continuation
// page without new IDs; also guard against repeating cursors.
fn browse_pages(
    id: &str,
    limit: usize,
    mut fetch: impl FnMut(Value) -> Result<Value, &'static str>,
    mut insert: impl FnMut(&Value) -> bool,
) -> Result<(), &'static str> {
    let mut request = json!({"browseId":id});
    let mut seen = HashSet::new();
    for page in 0..limit {
        let data = fetch(request)?;
        let mut added = false;
        tiles(&data, &mut |tile| added |= insert(tile));
        if page > 0 && !added { break; }
        let Some(token) = continuation(&data) else { break };
        if !seen.insert(token.to_owned()) { break; }
        request = json!({"continuation":token});
    }
    Ok(())
}

fn tile_title(tile: &Value) -> Option<&str> {
    tile_text(&tile["metadata"]["tileMetadataRenderer"]["title"])
        .or_else(|| tile_text(&tile["header"]["trackTileHeaderRenderer"]["title"]))
}

fn tile_text(value: &Value) -> Option<&str> {
    value["simpleText"]
        .as_str()
        .or_else(|| value["runs"][0]["text"].as_str())
}

fn tiles(value: &Value, visit: &mut impl FnMut(&Value)) {
    match value {
        Value::Array(values) => {
            for v in values {
                tiles(v, visit);
            }
        }
        Value::Object(map) => {
            for (key, v) in map {
                if key == "tileRenderer" {
                    visit(v);
                } else {
                    tiles(v, visit);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;
    #[test]
    fn youtube_refresh_respects_account_and_partial_library() {
        let access = || serde_json::from_value::<Access>(json!({"accessToken":"fixture", "pageId":"123"})).unwrap();
        let mut a = access();
        let mut b = access();
        assert!(a.same_youtube_session(&b));
        b.page_id = Some("456".into());
        assert!(!a.same_youtube_session(&b));
        b = access();
        b.access_token = "other".into();
        assert!(!a.same_youtube_session(&b));
        let music = [("LM".into(), "Music".into())];
        assert!(a.youtube_library_complete(&music));
        a.native = true;
        assert!(!a.youtube_library_complete(&music));
        a.youtube_tv = true;
        assert!(a.youtube_library_complete(&music));
    }
    #[test]
    fn youtube_auth_headers_and_brand_context() {
        let mut access: Access = serde_json::from_value(json!({
            "accessToken":"fixture", "pageId":"123"
        })).unwrap();
        let auth = access.youtube_authorization().unwrap();
        assert!(auth.is_sensitive());
        assert_eq!(auth, "Bearer fixture");
        assert_eq!(access.youtube_user(), json!({"lockedSafetyMode":false,"onBehalfOfUser":"123"}));
        access.page_id = None;
        access.token_type = Some("bearer".into());
        assert_eq!(access.youtube_authorization().unwrap(), "bearer fixture");
        assert!(access.youtube_user().get("onBehalfOfUser").is_none());
        access.token_type = Some("Bearer\r\nInjected".into());
        assert!(access.youtube_authorization().is_err());
    }

    #[test]
    fn account_tracks_follow_appended_pages_in_order_without_replaying_duplicates() {
        let tile = |id: &str| json!({"tileRenderer":{
            "contentType":"TILE_CONTENT_TYPE_VIDEO", "contentId":id,
            "header":{"trackTileHeaderRenderer":{
                "title":{"simpleText":"Synthetic"}, "duration":{"simpleText":"1:02:03"}}},
            "onLongPressCommand":{"showMenuCommand":{"subtitle":{"simpleText":"Fixture - Topic"}}}
        }});
        let mut requests = Vec::new();
        let tracks = account_tracks("VLLM", |request| {
            requests.push(request);
            Ok(match requests.len() {
                1 => json!({"contents":[tile("fixture0001"),
                    {"continuationItemViewModel":{"continuationCommand":{"token":"page2"}}}]}),
                2 => json!({"onResponseReceivedActions":[{"appendContinuationItemsAction":{
                    "continuationItems":[tile("fixture0001"),tile("fixture0002"),
                    {"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"page3"}}}}]}}]}),
                3 => json!({"items":[tile("fixture0002")],"nextContinuationData":{"continuation":"page4"}}),
                _ => panic!("a duplicate-only page must end the traversal"),
            })
        }).unwrap();
        assert_eq!(requests, [json!({"browseId":"VLLM"}), json!({"continuation":"page2"}), json!({"continuation":"page3"})]);
        assert_eq!(tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["fixture0001","fixture0002"]);
        assert_eq!(tracks[1].duration_ms, 3_723_000.);
        assert_eq!(tracks[1].artists, "Fixture");
    }

    #[test]
    fn continuation_error_is_not_a_successful_partial_library() {
        let result = account_tracks("LM", |request| {
            if request["browseId"] == "VLLM" {
                Ok(json!({"reloadContinuationData":{"continuation":"next"}}))
            } else {
                Err("Cancelled")
            }
        });
        assert_eq!(result.unwrap_err(), "Cancelled");
    }

    #[test]
    fn provider_profiles_keep_only_trusted_avatar_addresses() {
        let y = yandex_profile(&json!({"display_name":"Listener","login":"test","default_avatar_id":"abc/123"})).unwrap();
        assert_eq!(y.avatar.as_deref(), Some("https://avatars.yandex.net/get-yapic/abc/123/islands-200"));
        assert!(yandex_profile(&json!({"login":"test","default_avatar_id":"../bad"})).unwrap().avatar.is_none());
        let body = json!({"items":[{"accountItem":{"accountName":{"simpleText":"Unselected"}}},
            {"accountItem":{"accountName":{"runs":[{"text":"Selected"}]},"isSelected":true,
                "accountPhoto":{"thumbnails":[{"url":"//yt3.ggpht.com/a","width":88},{"url":"https://ggpht.com.bad.invalid/p","width":500}]}}}]});
        let p = youtube_profile(&body, None).unwrap();
        assert_eq!(p.name, "Selected");
        assert_eq!(p.avatar.as_deref(), Some("https://yt3.ggpht.com/a"));
    }
}
