//! Oryva account contracts shared by the native UI and HTTP adapter.
use crate::{catalog, client_track};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub email: Option<String>,
    #[serde(alias = "created_at", alias = "registeredAt", alias = "registered_at", alias = "joinedAt")]
    pub created_at: Option<serde_json::Value>,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub bio: Option<String>,
    #[serde(flatten)]
    pub privacy: Privacy,
}

impl User {
    pub fn name(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or(self.username.as_deref())
            .or(self.email.as_deref())
            .unwrap_or("Oryva")
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Privacy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_public: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_activity: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_history: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_liked_tracks: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub participate_leaderboards: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    #[serde(alias = "created_at", alias = "registeredAt", alias = "registered_at", alias = "joinedAt")]
    pub created_at: Option<serde_json::Value>,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub username: String,
    pub is_public: Option<bool>,
    pub is_following: Option<bool>,
    pub followers_count: Option<u64>,
    pub following_count: Option<u64>,
    pub listened_duration_ms: Option<f64>,
    pub liked_tracks_count: Option<u64>,
    pub privacy: Option<Privacy>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    pub id: String,
    pub track: AccountTrack,
    pub listened_at: String,
    #[serde(default)]
    pub played_duration_ms: f64,
    #[serde(default)]
    pub context: Option<HistoryContext>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryContext {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyMix {
    pub id: String,
    pub title: String,
    pub cluster_artists: Vec<String>,
    pub tracks: Vec<AccountTrack>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LikedSong {
    pub track: AccountTrack,
    pub liked_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistItem {
    pub id: String,
    pub track: AccountTrack,
    pub position: f64,
    pub added_at: String,
}

#[derive(Debug, Deserialize)]
pub struct UserPlaylistDetails {
    pub playlist: catalog::UserPlaylist,
    pub items: Vec<PlaylistItem>,
}

/// Older library snapshots may contain client-shaped tracks. The current wire
/// contract is tried first; the fallback mirrors the original client's accepted
/// artist and cover shapes.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AccountTrack {
    Catalog(#[serde(deserialize_with = "catalog_with_artwork")] catalog::Track),
    Snapshot(TrackSnapshot),
}

// Imported snapshots can have catalog-shaped credits but a flat coverUrl.
// Without reading both fields the first untagged variant silently drops it.
fn catalog_with_artwork<'de, D: serde::Deserializer<'de>>(input: D) -> Result<catalog::Track, D::Error> {
    #[derive(Deserialize)]
    struct Record {
        #[serde(flatten)]
        track: catalog::Track,
        #[serde(rename = "coverUrl", alias = "cover_url")]
        flat: Option<String>,
    }
    let Record { mut track, flat } = Record::deserialize(input)?;
    if let Some(cover) = &mut track.cover {
        if cover.url.is_empty() {
            cover.url = cover.fallback_url.clone().filter(|url| !url.is_empty()).or(flat).unwrap_or_default();
        }
    } else if let Some(url) = flat {
        track.cover = Some(catalog::Cover { url, width: 0.0, height: 0.0, fallback_url: None });
    }
    Ok(track)
}

impl AccountTrack {
    pub fn map_cover_url(&mut self, map: impl Fn(&str) -> String) {
        match self {
            Self::Catalog(track) => {
                if let Some(cover) = &mut track.cover {
                    cover.url = map(&cover.url);
                }
            }
            Self::Snapshot(track) => match &mut track.cover {
                Some(TrackCover::Record { url } | TrackCover::Url(url)) => *url = map(url),
                None => {
                    if let Some(url) = &mut track.cover_url {
                        *url = map(url);
                    }
                }
            },
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackSnapshot {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artists: Option<Artists>,
    #[serde(default)]
    artist_list: Vec<ArtistName>,
    artist: Option<ArtistName>,
    #[serde(alias = "artist_id")]
    artist_id: Option<String>,
    #[serde(default, alias = "duration_ms")]
    duration_ms: f64,
    #[serde(default)]
    play_count: f64,
    cover: Option<TrackCover>,
    #[serde(alias = "cover_url")]
    cover_url: Option<String>,
    catalog_unavailable: Option<bool>,
    #[serde(alias = "release_date")]
    release_date: Option<String>,
    album: Option<catalog::AlbumCredit>,
    explicit: Option<bool>,
    music_video_type: Option<String>,
    plays: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum TrackCover {
    Record { url: String },
    Url(String),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Artists {
    List(Vec<ArtistName>),
    Joined(String),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ArtistName {
    Credit(client_track::ArtistCredit),
    Name(String),
}

impl From<ArtistName> for client_track::ArtistCredit {
    fn from(artist: ArtistName) -> Self {
        match artist {
            ArtistName::Credit(credit) => credit,
            ArtistName::Name(name) => Self { id: None, name },
        }
    }
}

impl From<AccountTrack> for client_track::Track {
    fn from(track: AccountTrack) -> Self {
        let track = match track {
            AccountTrack::Catalog(track) => return track.into(),
            AccountTrack::Snapshot(track) => track,
        };
        let credits: Vec<ArtistName> = if !track.artist_list.is_empty() {
            track.artist_list
        } else {
            match track.artists {
                Some(Artists::List(credits)) if !credits.is_empty() => credits,
                Some(Artists::Joined(names)) => names
                    .split(',')
                    .map(|name| ArtistName::Name(name.trim().into()))
                    .collect(),
                _ => track.artist.into_iter().collect(),
            }
        };
        let mut credits: Vec<client_track::ArtistCredit> =
            credits.into_iter().map(Into::into).collect();
        let artist_id = credits
            .iter()
            .filter_map(|credit| credit.id.as_ref())
            .find(|id| !id.is_empty() && *id != "unknown")
            .cloned()
            .or(track.artist_id);
        if let Some(first) = credits.first_mut() {
            if first.id.is_none() {
                first.id.clone_from(&artist_id);
            }
        }
        let cover_url = match track.cover {
            Some(TrackCover::Record { url } | TrackCover::Url(url)) => url,
            None => track.cover_url.unwrap_or_default(),
        };
        Self {
            id: track.id,
            title: track.title,
            artists: credits
                .iter()
                .map(|credit| credit.name.as_str())
                .filter(|name| !name.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            artist_list: (!credits.is_empty()).then_some(credits),
            artist_id,
            cover_url,
            duration_ms: track.duration_ms,
            play_count: track.play_count,
            album: track.album,
            catalog_unavailable: track.catalog_unavailable,
            release_date: track.release_date,
            explicit: track.explicit,
            music_video_type: track.music_video_type,
            plays: track.plays,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pin {
    pub kind: PinKind,
    pub id: String,
    pub title: String,
    pub image_url: Option<String>,
    #[serde(default)]
    pub href: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PinKind {
    Playlist,
    Album,
    Artist,
    User,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_artwork_survives_catalog_shaped_imports() {
        let mut item: AccountTrack = serde_json::from_value(serde_json::json!({
            "id": "test", "title": "Title", "artists": [{"id":"a", "name":"Artist"}],
            "durationMs": 120000, "cover": null, "coverUrl": "/art.jpg"
        })).unwrap();
        item.map_cover_url(|path| format!("https://example.invalid{path}"));
        assert_eq!(client_track::Track::from(item).cover_url, "https://example.invalid/art.jpg");
    }

    #[test]
    fn older_account_snapshots_keep_the_track_and_artwork() {
        let mut track: AccountTrack = serde_json::from_value(serde_json::json!({
            "id": "yt:test", "title": "Title", "artists": "First, Second",
            "artistId": "first", "duration_ms": 40_000, "cover": "/test.jpg",
            "release_date": "2021-07-12",
        }))
        .unwrap();
        track.map_cover_url(|path| format!("https://example.invalid{path}"));
        let track = client_track::Track::from(track);
        assert_eq!(track.artists, "First, Second");
        assert_eq!(track.artist_id.as_deref(), Some("first"));
        assert_eq!(track.duration_ms, 40_000.0);
        assert_eq!(track.cover_url, "https://example.invalid/test.jpg");
        assert_eq!(track.release_date.as_deref(), Some("2021-07-12"));
    }

    #[test]
    fn privacy_patch_omits_fields_not_selected_by_the_user() {
        let patch = Privacy {
            show_history: Some(false),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(patch).unwrap(),
            serde_json::json!({ "showHistory": false })
        );
    }
}
