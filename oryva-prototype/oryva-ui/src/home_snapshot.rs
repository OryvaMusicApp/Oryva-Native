//! Read-only Home fixtures. No catalog requests are made from this module.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use slint::{ModelRc, VecModel};

use crate::{ShelfRow, TrendRow};
use crate::library::Library;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    title: String,
    artist: String,
    cover_url: String,
    release_date: String,
    #[serde(default)]
    explicit: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChartSong {
    id: String,
    name: String,
    artist_name: String,
    artwork_url100: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Match {
    id: String,
    duration_ms: f64,
}

#[derive(Deserialize)]
struct Credit {
    name: String,
}

#[derive(Deserialize)]
struct Artwork {
    url: String,
}

#[derive(Deserialize)]
struct PopularTrack {
    id: String,
    title: String,
    artists: Vec<Credit>,
    cover: Option<Artwork>,
    #[serde(default)]
    explicit: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PopularItem {
    track: PopularTrack,
    play_count: u64,
    played_duration_ms: Option<f64>,
}

#[derive(Deserialize)]
struct PopularFeed {
    items: Vec<PopularItem>,
}

#[derive(Deserialize)]
struct Snapshot {
    covers: HashMap<String, PathBuf>,
    charts: HashMap<String, Vec<ChartSong>>,
    previous: HashMap<String, Vec<String>>,
    matches: HashMap<String, Match>,
    releases: Vec<Release>,
    #[serde(default)]
    popular: HashMap<String, PopularFeed>,
}

#[derive(Default)]
pub struct HomeSnapshot {
    pub russia: ModelRc<TrendRow>,
    pub world: ModelRc<TrendRow>,
    pub releases: ModelRc<ShelfRow>,
    pub weekly: ModelRc<ShelfRow>,
    pub all_time: ModelRc<ShelfRow>,
}

impl HomeSnapshot {
    pub fn load(directory: &Path, library: &mut Library) -> Result<Self, Box<dyn std::error::Error>> {
        let contents = std::fs::read(directory.join("catalog.json"))?;
        let snapshot: Snapshot = serde_json::from_slice(&contents)?;
        let cover_dir = directory.join("covers");
        let slots: HashMap<_, _> = snapshot.covers.iter().filter_map(|(url, file)| {
            // Snapshot manifests contain bare filenames, like the library cover manifest.
            if file.file_name() != Some(file.as_os_str()) {
                return None;
            }
            Some((url.as_str(), library.add_local_cover(cover_dir.join(file))))
        }).collect();
        let tracks: HashMap<_, _> = library.tracks.iter().enumerate()
            .map(|(index, track)| (track.id.as_str(), index as i32))
            .collect();
        let chart = |region: &str| {
            let previous: HashMap<_, _> = snapshot.previous.get(region).into_iter().flatten()
                .enumerate().map(|(position, id)| (id.as_str(), position)).collect();
            let rows = snapshot.charts.get(region).into_iter().flatten().enumerate()
                .map(|(position, song)| {
                    let recording = snapshot.matches.get(&song.id);
                    let index = recording.and_then(|track| tracks.get(track.id.as_str()))
                        .copied().unwrap_or(-1);
                    let movement = if previous.is_empty() { 0 } else {
                        match previous.get(song.id.as_str()) {
                            Some(&previous_position) => (previous_position as i32 - position as i32).signum(),
                            None => 2,
                        }
                    };
                    let url = song.artwork_url100.rsplit_once('/').and_then(|(base, file)| {
                        let (_, extension) = file.rsplit_once('.')?;
                        Some(format!("{base}/300x300bb.{extension}"))
                    }).unwrap_or_else(|| song.artwork_url100.clone());
                    TrendRow {
                        origin: recording.map(|r| crate::track_origin(&r.id)).unwrap_or_default(),
                        rank: position as i32 + 1,
                        title: song.name.as_str().into(),
                        artist: song.artist_name.as_str().into(),
                        cover_slot: slots.get(url.as_str()).copied().unwrap_or(0),
                        duration: recording.filter(|r| r.duration_ms > 0.0).map_or_else(
                            || "—".into(), |r| crate::time_text((r.duration_ms / 1000.0).round() * 1000.0).into(),
                        ),
                        index,
                        movement,
                        liked: false,
                    }
                }).collect::<Vec<_>>();
            ModelRc::new(VecModel::from(rows))
        };
        let releases = snapshot.releases.iter().map(|release| ShelfRow {
            credits: Default::default(),
            origin: Default::default(),
            title: release.title.as_str().into(),
            subtitle: release.artist.as_str().into(),
            metadata: release.release_date.as_str().into(),
            play_count: Default::default(),
            cover_slot: slots.get(release.cover_url.as_str()).copied().unwrap_or(0),
            explicit: release.explicit,
            index: -1,
        }).collect::<Vec<_>>();
        let popular = |period: &str| {
            let mut items: Vec<_> = snapshot.popular.get(period).into_iter()
                .flat_map(|feed| &feed.items).collect();
            items.sort_by_key(|item| std::cmp::Reverse(item.play_count));
            let rows = items.into_iter().map(|item| ShelfRow {
                credits: if item.track.artists.len() > 1 {
                    ModelRc::new(VecModel::from(item.track.artists.iter().map(|artist|
                        crate::collections::row(crate::collections::ARTIST, "", &artist.name, "", "")
                    ).collect::<Vec<_>>()))
                } else { Default::default() },
                origin: crate::track_origin(&item.track.id),
                title: item.track.title.as_str().into(),
                subtitle: item.track.artists.iter().map(|artist| artist.name.as_str())
                    .collect::<Vec<_>>().join(", ").into(),
                cover_slot: item.track.cover.as_ref()
                    .and_then(|cover| slots.get(cover.url.as_str())).copied().unwrap_or(0),
                explicit: item.track.explicit,
                play_count: item.play_count.to_string().into(),
                metadata: play_duration_suffix(item.played_duration_ms).into(),
                index: tracks.get(item.track.id.as_str()).copied().unwrap_or(-1),
            }).collect::<Vec<_>>();
            ModelRc::new(VecModel::from(rows))
        };
        Ok(Self {
            russia: chart("russia"),
            world: chart("world"),
            releases: ModelRc::new(VecModel::from(releases)),
            weekly: popular("7d"),
            all_time: popular("all"),
        })
    }
}

pub fn play_duration_suffix(played_duration_ms: Option<f64>) -> String {
    let mut formatted = String::new();
    if let Some(milliseconds) = played_duration_ms.filter(|ms| ms.is_finite() && *ms >= 0.0) {
        let seconds = (milliseconds / 1000.0) as u64;
        if seconds >= 3600 {
            formatted.push_str(&format!(" · {}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60));
        } else {
            formatted.push_str(&format!(" · {}:{:02}", seconds / 60, seconds % 60));
        }
    }
    formatted
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chart_stats_keep_server_duration_separate() {
        assert_eq!(play_duration_suffix(None), "");
        assert_eq!(play_duration_suffix(Some(3_661_000.0)), " · 1:01:01");
        assert_eq!(play_duration_suffix(Some(f64::NAN)), "");
    }
}
