//! JSON models for `src/shared/contracts/{cover,track,catalog,playlists}.ts`.
//! Client playback records live separately in `client_track`.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cover {
    pub url: String,
    pub width: f64,
    pub height: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistCredit {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumCredit {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artists: Vec<ArtistCredit>,
    pub duration_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<AlbumCredit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plays: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<Cover>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_video_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_unavailable: Option<bool>,
    #[serde(default, alias = "release_date", skip_serializing)]
    pub release_date: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackKind {
    Track,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackViewer {
    pub liked: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApiTrack {
    #[serde(flatten)]
    pub track: Track,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<TrackKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewer: Option<TrackViewer>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackDetails {
    #[serde(flatten)]
    pub track: Track,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewer: Option<TrackViewer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related_tracks: Option<Vec<Track>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Artist {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<Cover>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artists: Vec<ArtistCredit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<Cover>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<Cover>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumDetails {
    #[serde(flatten)]
    pub album: Album,
    pub release_date: Option<String>,
    pub track_count: Option<f64>,
    pub duration_ms: Option<f64>,
    pub tracks: Vec<ApiTrack>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistRelease {
    pub id: String,
    pub title: String,
    pub year: Option<f64>,
    pub release_date: Option<String>,
    pub cover: Option<Cover>,
    pub explicit: Option<bool>,
    pub total_tracks: Option<f64>,
    pub track_count: Option<f64>,
    pub release_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistDetails {
    #[serde(flatten)]
    pub artist: Artist,
    pub bio: Option<String>,
    pub monthly_listeners: Option<String>,
    #[serde(default)]
    pub verified: bool,
    pub genius_image_url: Option<String>,
    pub genius_aka: Option<Vec<String>>,
    pub genius_username: Option<String>,
    pub tracks: Vec<ApiTrack>,
    pub albums: Vec<ArtistRelease>,
    pub singles: Vec<ArtistRelease>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogPlaylistDetails {
    #[serde(flatten)]
    pub playlist: Playlist,
    pub description: Option<String>,
    pub year: Option<f64>,
    pub track_count: Option<f64>,
    pub duration_ms: Option<f64>,
    pub tracks: Vec<ApiTrack>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailKind {
    Album,
    Artist,
    Playlist,
}

impl DetailKind {
    pub fn endpoint(self) -> &'static str {
        match self {
            Self::Album => "albums",
            Self::Artist => "artists",
            Self::Playlist => "playlists",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Details {
    Album(AlbumDetails),
    Artist(ArtistDetails),
    Playlist(CatalogPlaylistDetails),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SearchResult {
    Track {
        #[serde(flatten)]
        track: Track,
        #[serde(skip_serializing_if = "Option::is_none")]
        viewer: Option<TrackViewer>,
    },
    Artist(Artist),
    Album(Album),
    Playlist(Playlist),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSummary {
    pub id: String,
    pub title: String,
    pub revision: f64,
    pub track_count: f64,
    pub duration_ms: f64,
    // Both Date and string arrive as JSON strings.
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<Cover>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlaylistDetails {
    #[serde(flatten)]
    pub summary: PlaylistSummary,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPlaylist {
    pub id: String,
    pub title: String,
    pub is_public: bool,
    pub created_at: String,
    pub updated_at: String,
    pub revision: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<PlaylistOwner>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistOwner {
    pub id: String,
    #[serde(
        default,
        deserialize_with = "nullable_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub username: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "nullable_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "nullable_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub avatar_url: Option<Option<String>>,
}

fn nullable_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPlaylistItem {
    pub id: String,
    pub track: ApiTrack,
    pub position: f64,
    pub added_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LikedTrack {
    pub track: ApiTrack,
    pub liked_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LikedTracksPage {
    pub items: Vec<LikedTrack>,
    pub next_cursor: Option<String>,
}
