use super::{Reply, SPOTIFY};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::mpsc};

pub(super) fn valid_spotify_page(page: &str) -> bool {
    let Some(path) = page.strip_prefix(SPOTIFY) else {
        return false;
    };
    if path == "collection/tracks" {
        return true;
    }
    let Some((kind, id)) = path.split_once('/') else {
        return false;
    };
    matches!(kind, "album" | "playlist")
        && !id.is_empty()
        && id.len() <= 160
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

#[derive(Deserialize)]
struct Batch {
    path: String,
    title: String,
    rows: Vec<(usize, String, String)>,
    bottom: bool,
    count: usize,
}

#[derive(Default)]
pub(super) struct SpotifyCollection {
    pending: Option<mpsc::Receiver<Option<Batch>>>,
    tracks: BTreeMap<usize, (String, String)>,
    idle: usize,
}

impl SpotifyCollection {
    fn accept(&mut self, page: &str, batch: Batch) -> Option<Reply> {
        let path = page.strip_prefix(SPOTIFY)?;
        let mut parts = batch.path.trim_matches('/').splitn(2, '/');
        let actual = if parts.next()?.starts_with("intl-") {
            parts.next()?
        } else {
            batch.path.trim_matches('/')
        };
        if actual != path {
            return None;
        }
        let old = self.tracks.len();
        for (index, name, artist) in batch.rows {
            if !name.trim().is_empty() && !artist.trim().is_empty() {
                self.tracks.insert(index, (name, artist));
            }
        }
        if old != self.tracks.len() {
            self.idle = 0;
        }
        if !batch.bottom || self.idle < 5 || self.tracks.is_empty() {
            return None;
        }
        // A virtualized grid may temporarily report the end before the next page renders.
        if batch.count > self.tracks.len() + 1 {
            return None;
        }
        let title = if path == "collection/tracks" {
            "Spotify — Liked Songs"
        } else if batch.title.trim().is_empty() {
            "Spotify"
        } else {
            batch.title.trim()
        };
        Some(Reply::Tracks(
            title.chars().take(200).collect(),
            std::mem::take(&mut self.tracks).into_values().collect(),
        ))
    }

    pub(super) fn step(&mut self, view: &wry::WebView, page: &str) -> wry::Result<Option<Reply>> {
        self.idle += 1;
        if self.idle > 80 {
            return Ok(Some(Reply::Cancelled));
        }
        if let Some(rx) = self.pending.take() {
            match rx.try_recv() {
                Ok(Some(batch)) => {
                    if let Some(reply) = self.accept(page, batch) {
                        return Ok(Some(reply));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.pending = Some(rx);
                    return Ok(None);
                }
                _ => {}
            }
        }
        if !view.url()?.starts_with(SPOTIFY) {
            return Ok(None);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending = Some(rx);
        view.evaluate_script_with_callback(include_str!("collection.js"), move |json| {
            let _ = tx.send(serde_json::from_str(&json).ok());
        })?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spotify_rejects_foreign_pages_and_orders_overlapping_windows() {
        let url = "https://open.spotify.com/playlist/test";
        assert!(valid_spotify_page(url));
        assert!(!valid_spotify_page(
            "https://open.spotify.com/playlist/../login"
        ));
        assert!(!valid_spotify_page(
            "https://open.spotify.com.fake/collection/tracks"
        ));
        let mut collection = SpotifyCollection::default();
        let batch = |path: &str, indices: &[usize]| Batch {
            path: path.into(),
            title: "List".into(),
            bottom: true,
            count: 4,
            rows: indices
                .iter()
                .map(|&i| (i, i.to_string(), "Artist".into()))
                .collect(),
        };
        collection.accept(url, batch("/playlist/other", &[9]));
        collection.accept(url, batch("/intl-de/playlist/test", &[2, 3]));
        collection.accept(url, batch("/playlist/test", &[3, 4]));
        collection.idle = 5;
        let Some(Reply::Tracks(_, tracks)) = collection.accept(url, batch("/playlist/test", &[4]))
        else {
            panic!()
        };
        assert_eq!(
            tracks.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(),
            ["2", "3", "4"]
        );
    }
}
