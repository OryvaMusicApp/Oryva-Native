//! Public discographies provide evidence for attribution, never playback URLs.
use super::{Catalog, Track, json, release_key};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ArtistCatalog {
    name: String,
    #[serde(default)]
    apple: bool,
    songs: Vec<(String, f64)>,
    index: HashMap<String, Vec<usize>>,
    pub mixed: bool,
}

impl ArtistCatalog {
    fn add(&mut self, title: &str, duration: f64) {
        let key = release_key(title);
        if key.is_empty() || duration <= 0. {
            return;
        }
        let positions = self.index.entry(key).or_default();
        if positions
            .iter()
            .any(|&i| (self.songs[i].1 - duration).abs() <= 4000.)
        {
            return;
        }
        positions.push(self.songs.len());
        self.songs.push((title.to_owned(), duration));
    }

    pub fn rank(&self, track: &Track) -> Option<usize> {
        self.index
            .get(&release_key(&track.title))?
            .iter()
            .copied()
            .find(|&i| {
                self.songs.get(i).is_some_and(|(_, ms)| {
                    track.duration_ms > 0. && (track.duration_ms - ms).abs() <= 4000.
                })
            })
    }

    pub fn select(name: &str, tracks: &[Track], candidates: Vec<Self>) -> Option<Self> {
        Self::select_for_track(name, tracks, candidates, None)
    }

    pub fn select_for_track(
        name: &str,
        tracks: &[Track],
        candidates: Vec<Self>,
        origin: Option<&Track>,
    ) -> Option<Self> {
        // A shared channel may be dominated by a namesake. The recording the
        // listener opened is independent evidence, even if absent on the page.
        let credit = |t: &Track| {
            t.artist_list
                .iter()
                .flatten()
                .next()
                .map(|c| c.name.as_str())
                .unwrap_or_else(|| t.artists.split(',').next().unwrap_or_default())
                .trim()
                == name.trim()
        };
        let distinct_spellings = candidates.iter().any(|c| c.name != name.trim());
        // A shared channel can represent several artists. Never select by
        // spelling alone, even for an exact case match.
        let mut matches: Vec<_> = candidates
            .into_iter()
            .filter_map(|catalog| {
                let hits: HashSet<_> = tracks
                    .iter()
                    .filter(|t| catalog.rank(t).is_some())
                    .map(|t| release_key(&t.title))
                    .collect();
                let selected = origin.is_some_and(|song| catalog.rank(song).is_some());
                let exact_credit = distinct_spellings
                    && catalog.name == name.trim()
                    && hits.len() == 1
                    && tracks
                        .iter()
                        .any(|t| credit(t) && catalog.rank(t).is_some());
                (selected || hits.len() >= 2 || exact_credit).then_some((catalog, hits, selected))
            })
            .collect();
        matches.sort_by_key(|(c, hits, selected)| {
            std::cmp::Reverse((*selected, c.name == name.trim(), hits.len(), !c.apple))
        });
        let mut iter = matches.into_iter();
        let (mut best, hits, anchored) = iter.next()?;
        for (other, found, selected) in iter {
            if anchored && selected && found.is_empty() {
                continue;
            }
            if anchored
                && !selected
                && found.difference(&hits).count() >= 2
                && found.intersection(&hits).count() < 2
            {
                best.mixed = true;
                continue;
            }
            if found.is_disjoint(&hits) {
                if !selected && other.name == best.name && found.len() == hits.len() {
                    return None;
                }
                best.mixed = true;
            } else if found.intersection(&hits).count() >= 2 {
                for (title, duration) in other.songs {
                    best.add(&title, duration);
                }
            }
        }
        // A provider can be temporarily unavailable. When another catalog
        // identifies the requested spelling, also check whether the channel
        // contains a separate set of credits absent from that catalog.
        if !best.mixed && (best.name == name.trim() || anchored) {
            let folded = best.name.to_lowercase();
            let mut other = HashMap::<&str, HashSet<String>>::new();
            for t in tracks {
                let label = t
                    .artist_list
                    .iter()
                    .flatten()
                    .next()
                    .map(|c| c.name.as_str())
                    .unwrap_or_else(|| t.artists.split(',').next().unwrap_or_default())
                    .trim();
                if label != best.name && label.to_lowercase() == folded && best.rank(t).is_none() {
                    other
                        .entry(label)
                        .or_default()
                        .insert(release_key(&t.title));
                }
            }
            best.mixed = other.values().any(|titles| titles.len() >= 2);
        }
        Some(best)
    }

    pub fn missing(&self, tracks: &[Track]) -> Vec<String> {
        let present: HashSet<_> = tracks.iter().map(|t| release_key(&t.title)).collect();
        self.songs
            .iter()
            .take(10)
            .filter(|(title, _)| !present.contains(&release_key(title)))
            .take(2)
            .map(|(title, _)| title.clone())
            .collect()
    }
}

impl Catalog {
    fn artist_json(&self, url: &str, query: &[(&str, &str)]) -> Option<Value> {
        let req = self
            .client
            .get(url)
            .query(query)
            .timeout(Duration::from_secs(4));
        json(req, "Artist metadata").ok()
    }

    fn artist_ids(&self, name: &str, apple: bool) -> Vec<(String, u64)> {
        let response = if apple {
            self.artist_json(
                "https://itunes.apple.com/search",
                &[
                    ("term", name),
                    ("entity", "musicArtist"),
                    ("country", "ru"),
                    ("limit", "15"),
                ],
            )
        } else {
            self.artist_json(
                "https://api.music.yandex.net/search",
                &[("text", name), ("type", "artist"), ("page", "0")],
            )
        };
        let Some(data) = response else {
            return Vec::new();
        };
        let (rows, label, key) = if apple {
            (&data["results"], "artistName", "artistId")
        } else {
            (&data["result"]["artists"]["results"], "name", "id")
        };
        let mut ids: Vec<_> = rows
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let artist = row[label].as_str()?.trim();
                let id = row[key].as_u64()?;
                (artist.to_lowercase() == name.to_lowercase()).then(|| (artist.to_owned(), id))
            })
            .collect();
        ids.sort_by_key(|(artist, _)| artist != name);
        ids.truncate(3);
        ids
    }

    fn apple_artists(&self, name: &str) -> Vec<ArtistCatalog> {
        let ids = self.artist_ids(name, true);
        if ids.is_empty() {
            return Vec::new();
        }
        let keys = ids
            .iter()
            .map(|(_, id)| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let Some(data) = self.artist_json(
            "https://itunes.apple.com/lookup",
            &[
                ("id", &keys),
                ("entity", "song"),
                ("country", "ru"),
                ("limit", "100"),
            ],
        ) else {
            return Vec::new();
        };
        ids.into_iter()
            .map(|(name, id)| {
                let mut catalog = ArtistCatalog {
                    name,
                    apple: true,
                    ..Default::default()
                };
                for row in data["results"].as_array().into_iter().flatten() {
                    if row["artistId"].as_u64() == Some(id) && row["kind"] == "song" {
                        catalog.add(
                            row["trackName"].as_str().unwrap_or_default(),
                            row["trackTimeMillis"].as_f64().unwrap_or_default(),
                        );
                    }
                }
                catalog
            })
            .collect()
    }

    pub fn request_artist_catalogs(
        &self,
        name: &str,
    ) -> std::sync::mpsc::Receiver<Vec<ArtistCatalog>> {
        let (send, receive) = std::sync::mpsc::sync_channel(2);
        let name = name.trim();
        if name.is_empty()
            || name.len() > 200
            || self.oryva.as_str().trim_end_matches('/') != super::ORYVA_API
        {
            return receive;
        }
        for apple in [false, true] {
            let client = self.clone();
            let name = name.to_owned();
            let send = send.clone();
            std::thread::spawn(move || {
                let catalogs = if apple {
                    client.apple_artists(&name)
                } else {
                    client.yandex_artists(&name)
                };
                let _ = send.send(catalogs);
            });
        }
        receive
    }

    fn yandex_artists(&self, name: &str) -> Vec<ArtistCatalog> {
        std::thread::scope(|scope| {
            let jobs: Vec<_> = self
                .artist_ids(name, false)
                .into_iter()
                .map(|(name, id)| {
                    scope.spawn(move || {
                        let mut catalog = ArtistCatalog {
                            name,
                            ..Default::default()
                        };
                        let url = format!("https://api.music.yandex.net/artists/{id}/tracks");
                        if let Some(data) =
                            self.artist_json(&url, &[("page", "0"), ("page-size", "150")])
                        {
                            for row in data["result"]["tracks"].as_array().into_iter().flatten() {
                                if let (Some(title), Some(ms)) =
                                    (row["title"].as_str(), row["durationMs"].as_f64())
                                {
                                    let title =
                                        match row["version"].as_str().filter(|v| !v.is_empty()) {
                                            Some(version) => format!("{title} ({version})"),
                                            None => title.to_owned(),
                                        };
                                    catalog.add(&title, ms);
                                }
                            }
                        }
                        catalog
                    })
                })
                .collect();
            jobs.into_iter().filter_map(|job| job.join().ok()).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "read-only public Apple Music and Yandex Music catalog check"]
    fn live_mixed_channel() {
        let client = Catalog::new().unwrap();
        let tracks: Vec<_> = [
            ("Двигай задом (feat. Амира & Варчун)", 248000.),
            ("Она опасна", 179000.),
            ("МЕТЕЛИЦА", 136000.),
            ("ПРОЩАЙ, МОЯ ЛЮБОВЬ", 185000.),
            ("Kaderim", 256000.),
        ]
        .into_iter()
        .map(|(title, duration_ms)| Track {
            title: title.into(),
            duration_ms,
            ..Default::default()
        })
        .collect();
        for (name, expected) in [("shaMan", vec![0, 1]), ("SHAMAN", vec![2, 3])] {
            let start = std::time::Instant::now();
            let candidates: Vec<_> = client
                .request_artist_catalogs(name)
                .into_iter()
                .flatten()
                .collect();
            eprintln!(
                "{name}: {} catalog(s) in {:?}",
                candidates.len(),
                start.elapsed()
            );
            let selected = ArtistCatalog::select(name, &tracks, candidates).unwrap();
            assert!(selected.mixed);
            let kept: Vec<_> = tracks
                .iter()
                .enumerate()
                .filter_map(|(i, t)| selected.rank(t).map(|_| i))
                .collect();
            assert_eq!(kept, expected);
        }
    }

    #[test]
    fn origin_recording_separates_shaman_even_when_band_dominates() {
        let mut singer = ArtistCatalog {
            name: "SHAMAN".into(),
            ..Default::default()
        };
        singer.add("ВСТАНЕМ", 244000.);
        singer.add("А ЛЮБОВЬ", 180000.);
        let mut band = ArtistCatalog {
            name: "Shaman".into(),
            ..Default::default()
        };
        band.add("Born To Be", 356000.);
        band.add("Trail Of Tears", 229000.);
        let song = |title: &str, duration_ms| Track {
            title: title.into(),
            duration_ms,
            ..Default::default()
        };
        let mut page = [
            song("Born To Be", 356000.),
            song("Trail Of Tears", 229000.),
            song("А ЛЮБОВЬ", 180000.),
        ];
        page[2].artists = "SHAMAN, Ирина Круг".into();
        let origin = song("ВСТАНЕМ", 244000.);
        let catalogs = vec![band, singer];
        let search = ArtistCatalog::select("SHAMAN", &page, catalogs.clone()).unwrap();
        assert!(search.mixed);
        assert_eq!(search.rank(&page[0]), None);
        let selected =
            ArtistCatalog::select_for_track("SHAMAN", &page, catalogs.clone(), Some(&origin))
                .unwrap();
        assert!(selected.mixed);
        assert_eq!(selected.rank(&page[2]), Some(1));
        assert_eq!(selected.rank(&page[0]), None);
        let reverse =
            ArtistCatalog::select_for_track("Shaman", &page, catalogs, Some(&page[0])).unwrap();
        assert_eq!(reverse.rank(&page[0]), Some(0));
        assert_eq!(reverse.rank(&origin), None);
    }

    #[test]
    fn separates_two_discographies_on_one_channel() {
        let mut first = ArtistCatalog {
            name: "Singer".into(),
            ..Default::default()
        };
        let mut second = ArtistCatalog {
            name: "SINGER".into(),
            ..Default::default()
        };
        first.add("One", 180000.);
        first.add("Two", 210000.);
        second.add("Three", 170000.);
        second.add("Four", 200000.);
        second.add("Five", 230000.);
        let tracks: Vec<_> = [
            ("One", 180000.),
            ("Two", 211000.),
            ("Three", 169000.),
            ("Four", 200000.),
            ("Five", 140000.),
        ]
        .into_iter()
        .map(|(title, duration_ms)| Track {
            title: title.into(),
            duration_ms,
            ..Default::default()
        })
        .collect();
        assert!(ArtistCatalog::select("Singer", &tracks[..1], vec![first.clone()]).is_none());
        let selected = ArtistCatalog::select("SINGER", &tracks, vec![first, second]).unwrap();
        assert!(selected.mixed);
        assert_eq!(
            tracks
                .iter()
                .filter_map(|t| selected.rank(t))
                .collect::<Vec<_>>(),
            [0, 1]
        );
    }
}
