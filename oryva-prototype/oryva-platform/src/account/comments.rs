use super::{AccountClient, Backend, Error, LEGACY_API, endpoint};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;

pub fn supported(id: &str) -> bool {
    let slug = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    };
    let id = match id.strip_prefix("yt:") {
        Some(video) if video.contains(':') => return false,
        Some(video) => video,
        None => id,
    };
    match id.split_once(':') {
        Some(("el", _)) => crate::element::track_link(id).is_some(),
        Some(("sc", n)) => (1..=20).contains(&n.len()) && n.bytes().all(|c| c.is_ascii_digit()),
        Some(("au", key)) => (1..=64).contains(&key.len()) && slug(key),
        None => {
            id.len() == 11 && slug(id) && !id.starts_with("daily-mix") && !id.starts_with("mix-")
        }
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: u64,
    pub author: String,
    pub text: String,
    pub mine: bool,
    #[serde(alias = "avatarUrl")]
    pub avatar: Option<String>,
    #[serde(default)]
    pub created_at: serde_json::Value,
    #[serde(default)]
    pub has_photo: bool,
}

#[derive(Deserialize)]
pub struct Feed {
    pub items: Vec<Comment>,
    pub next: Option<u64>,
}

pub enum Action {
    Read(Option<u64>),
    Post(String, Option<Vec<u8>>),
    Photo(u64),
    Profile(u64),
    Delete(u64),
}

pub enum Update {
    Page(Feed),
    Posted(Comment),
    Deleted(u64),
    Photo(Vec<u8>),
    Profile(String, String),
}

impl AccountClient {
    pub fn comments(&mut self, track: &str, action: Action) -> Result<Update, Error> {
        if !supported(track) {
            return Err(Error::InvalidResponse);
        }
        let track = track.strip_prefix("yt:").unwrap_or(track);
        let mut url = endpoint(LEGACY_API, &["v1", "track-comments", track]);
        if matches!(
            self.session.as_ref().ok_or(Error::Expired)?.backend,
            Backend::Hyprr
        ) {
            url.query_pairs_mut().append_pair("backend", "hyprr");
        }
        match action {
            Action::Read(before) => {
                if let Some(cursor) = before {
                    url.query_pairs_mut()
                        .append_pair("before", &cursor.to_string());
                }
                self.get(url).map(Update::Page)
            }
            Action::Post(text, photo)
                if (!text.trim().is_empty() || photo.is_some())
                    && text.encode_utf16().count() <= 500 =>
            {
                let mut body = json!({"text": text.trim()});
                if let Some(bytes) = photo {
                    if bytes.is_empty() || bytes.len() > 164_982 {
                        return Err(Error::InvalidResponse);
                    }
                    body["photo"] = STANDARD.encode(bytes).into();
                }
                self.request(Method::POST, url, Some(body))
                    .map(Update::Posted)
            }
            Action::Profile(id) if id > 0 => {
                #[derive(Deserialize)]
                struct Share {
                    #[serde(rename = "type")]
                    kind: String,
                    profile: crate::catalog::PublicProfile,
                }
                url.path_segments_mut()
                    .map_err(|_| Error::InvalidResponse)?
                    .extend([&id.to_string(), "profile"]);
                let share: Share = self.get(url)?;
                let profile = share.profile;
                if share.kind != "profile"
                    || !matches!(profile.backend.as_str(), "liner" | "hyprr")
                    || profile.social.id.is_empty()
                    || !crate::catalog::valid_profile_query(&profile.social.username, true)
                    || profile.social.is_public == Some(false)
                    || profile.social.privacy.as_ref().and_then(|p| p.is_public) == Some(false)
                {
                    return Err(Error::InvalidResponse);
                }
                Ok(Update::Profile(profile.backend, profile.social.username))
            }
            Action::Photo(id) if id > 0 => {
                #[derive(Deserialize)]
                struct Attachment {
                    photo: String,
                }
                url.path_segments_mut()
                    .map_err(|_| Error::InvalidResponse)?
                    .extend([&id.to_string(), "photo"]);
                let attachment: Attachment = self.get(url)?;
                if attachment.photo.len() > 220_000 {
                    return Err(Error::InvalidResponse);
                }
                STANDARD
                    .decode(attachment.photo)
                    .map(Update::Photo)
                    .map_err(|_| Error::InvalidResponse)
            }
            Action::Delete(id) if id > 0 => {
                url.path_segments_mut()
                    .map_err(|_| Error::InvalidResponse)?
                    .push(&id.to_string());
                self.request::<serde_json::Value>(Method::DELETE, url, None)?;
                Ok(Update::Deleted(id))
            }
            _ => Err(Error::InvalidResponse),
        }
    }
}

#[test]
#[ignore = "read-only check against Oryva with a linked local session"]
fn live_comment_routes() {
    let mut account = AccountClient::new().ok().unwrap();
    assert!(account.restore().ok().flatten().is_some());
    let mut failed = false;
    for (source, id) in [("Element", "el:42"), ("SoundCloud", "sc:1"), ("Audius", "au:abc"), ("YouTube", "ABCDEFGHI_1")] {
        match account.comments(id, Action::Read(None)) {
            Ok(_) => eprintln!("{source}: read OK"),
            Err(Error::Http { status, .. }) => { eprintln!("{source}: HTTP {status}"); failed = true; }
            Err(_) => { eprintln!("{source}: read unavailable"); failed = true; }
        }
    }
    assert!(!failed);
}

#[test]
fn comment_routes_match_supported_track_ids_only() {
    for id in ["ABCDEFGHI_1", "yt:ABCDEFGHI_1", "sc:1", "au:abc-123", "el:42"] {
        assert!(supported(id));
    }
    for id in [
        "",
        "mix-abcdefg",
        "daily-mix01",
        "sc:",
        "sc:123456789012345678901",
        "au:x/y",
        "el:0", "el:01", "el:1/2", "el_artist:7",
        "local:abc",
        "yt:sc:1",
        "yt:yt:ABCDEFGHI_1",
    ] {
        assert!(!supported(id));
    }
}
