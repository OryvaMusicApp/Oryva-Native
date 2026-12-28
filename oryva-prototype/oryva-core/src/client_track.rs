//! Playback/library record matching `src/shared/types/track.ts`.
//! Separate from raw provider data passed into TypeScript's `toClientTrack`.

use crate::catalog::AlbumCredit;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TrackDate {
    Text(String),
    Number(f64),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistCredit {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artists: String,
    #[serde(alias = "cover_url")]
    pub cover_url: String,
    #[serde(alias = "duration_ms")]
    pub duration_ms: f64,
    #[serde(alias = "play_count")]
    pub play_count: f64,
    #[serde(alias = "playlist_item_id", skip_serializing_if = "Option::is_none")]
    pub playlist_item_id: Option<String>,
    #[serde(alias = "playlist_added_at", skip_serializing_if = "Option::is_none")]
    pub playlist_added_at: Option<TrackDate>,
    #[serde(alias = "artist_id", skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<String>,
    #[serde(alias = "artist_list", skip_serializing_if = "Option::is_none")]
    pub artist_list: Option<Vec<ArtistCredit>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plays: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
    #[serde(alias = "music_video_type", skip_serializing_if = "Option::is_none")]
    pub music_video_type: Option<String>,
    #[serde(alias = "catalog_unavailable", skip_serializing_if = "Option::is_none")]
    pub catalog_unavailable: Option<bool>,
    #[serde(alias = "release_date", skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(alias = "liked_at", skip_serializing_if = "Option::is_none")]
    pub liked_at: Option<TrackDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<AlbumCredit>,
    #[serde(alias = "only_on_device", skip_serializing_if = "Option::is_none")]
    pub only_on_device: Option<String>,
    #[serde(alias = "queued_by_user", skip_serializing_if = "Option::is_none")]
    pub queued_by_user: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended: Option<bool>,
}

impl Track {
    /// Some providers send one joined credit, or only the first artist in
    /// the structured list. Never assign that artist's ID to a collaborator.
    pub fn separate_artists(&mut self) {
        let list = self.artist_list.as_deref().unwrap_or_default();
        if list.len() > 1 { return; }
        let first = list.first();
        let name = first.map(|a| a.name.trim()).unwrap_or_default();
        let label = if name.contains(',') { name } else { self.artists.trim() };
        if !label.contains(',') { return; }
        let mut credits = Vec::new();
        for part in label.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let primary = credits.is_empty();
            let id = if !name.is_empty() && !name.contains(',') {
                (name.to_lowercase() == part.to_lowercase()).then(|| first.and_then(|a| a.id.clone())
                    .or_else(|| if primary { self.artist_id.clone() } else { None })).flatten()
            } else if primary && !name.contains(',') { self.artist_id.clone() } else { None };
            credits.push(ArtistCredit { id, name: part.into() });
        }
        if credits.len() < 2 { return; }
        if !name.is_empty() && !name.contains(',') && !credits.iter().any(|c| c.name.to_lowercase() == name.to_lowercase()) {
            // A remix can list the original performers in the byline and only the remixer by ID.
            credits.push(ArtistCredit {
                name: name.into(),
                id: first.and_then(|a| a.id.clone()).or_else(|| self.artist_id.clone()),
            });
        }
        self.artist_id.clone_from(&credits[0].id);
        self.artists = credits.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ");
        self.artist_list = Some(credits);
    }
}

impl From<crate::catalog::Track> for Track {
    fn from(track: crate::catalog::Track) -> Self {
        let artist_list: Vec<_> = track.artists.into_iter().map(|artist| ArtistCredit {
            id: (!artist.id.is_empty()).then_some(artist.id),
            name: artist.name,
        }).collect();
        let artists = artist_list.iter().map(|artist| artist.name.as_str())
            .filter(|name| !name.is_empty()).collect::<Vec<_>>().join(", ");
        Self {
            id: track.id,
            title: track.title,
            artists,
            artist_id: artist_list.first().and_then(|artist| artist.id.clone()),
            artist_list: (!artist_list.is_empty()).then_some(artist_list),
            cover_url: track.cover.map_or_else(String::new, |cover| cover.url),
            duration_ms: track.duration_ms,
            album: track.album,
            plays: track.plays,
            explicit: track.explicit,
            music_video_type: track.music_video_type,
            catalog_unavailable: track.catalog_unavailable,
            release_date: track.release_date,
            ..Self::default()
        }
    }
}
