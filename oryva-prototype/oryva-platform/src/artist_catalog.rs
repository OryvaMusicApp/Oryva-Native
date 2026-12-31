//! Public discographies provide evidence for attribution, never playback URLs.
use super::{Catalog, Track, json, release_key};
use oryva_core::catalog::{ArtistRelease, Cover};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

fn match_album_video(row: &mut Track, videos: Vec<Track>) {
    let videos = videos.into_iter().filter_map(|mut video| {
        if let Some((title, suffix)) = video.title.rsplit_once(" (")
            && matches!(suffix.to_lowercase().as_str(), "traducida al español)" | "sub. español)") {
            video.title = title.into();
        }
        if [" - ", " – ", " — "].iter().any(|sep| video.title.split_once(sep)
            .is_some_and(|(title, artist)| crate::chart_match::normalize(title) == crate::chart_match::normalize(&row.title)
                && crate::chart_match::base_title(artist) == crate::chart_match::normalize(&row.artists))) {
            video.title = format!("{} - {}", row.artists, row.title);
        }
        ((row.duration_ms - video.duration_ms).abs() <= 2500.).then_some(video)
    });
    if let Some(video) = crate::chart_match::playback_candidates(row, videos).into_iter().next() {
        row.id = video.id;
        row.duration_ms = video.duration_ms;
        row.catalog_unavailable = None;
    }
}

#[test]
fn album_fallback_keeps_release_metadata_and_rejects_other_versions() {
    let mut row = Track { title: "Song".into(), artists: "Singer".into(), duration_ms: 180000.,
        catalog_unavailable: Some(true), ..Default::default() };
    let video = |title: &str, ms| Track { title: title.into(), artists: "Channel".into(),
        id: "video".into(), duration_ms: ms, ..Default::default() };
    match_album_video(&mut row, vec![video("Other - Song", 180000.), video("Singer - Song (Live)", 180000.),
        video("Singer - Song", 185000.)]);
    assert_eq!(row.catalog_unavailable, Some(true));
    match_album_video(&mut row, vec![video("Singer - Song (Lyrics)", 180100.)]);
    assert_eq!((&*row.id, &*row.artists, &*row.title), ("video", "Singer", "Song"));
    assert_eq!(row.catalog_unavailable, None);
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ArtistCatalog {
    name: String,
    #[serde(default)]
    apple: bool,
    #[serde(default)]
    pub apple_page: Option<String>,
    songs: Vec<(String, f64)>,
    index: HashMap<String, Vec<usize>>,
    pub mixed: bool,
}

impl ArtistCatalog {
    pub fn merge_releases(shelves: &mut [Vec<ArtistRelease>; 2], confirmed: Vec<ArtistRelease>) {
        if confirmed.is_empty() { return; }
        let mut titles = shelves.each_ref().map(|shelf| shelf.iter()
            .map(|r| crate::chart_match::normalize(&r.title)).collect::<HashSet<_>>());
        for release in confirmed {
            let i = usize::from(release.release_type.as_deref() != Some("album"));
            if titles[i].insert(crate::chart_match::normalize(&release.title)) {
                shelves[i].push(release);
            }
        }
    }

    pub fn apple_link(input: &str) -> Option<String> {
        let input = input.trim();
        let url = reqwest::Url::parse(input)
            .or_else(|_| reqwest::Url::parse(&format!("https://{input}")))
            .ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !matches!(url.host_str()?, "music.apple.com" | "geo.music.apple.com")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
        {
            return None;
        }
        let parts: Vec<_> = url.path().trim_matches('/').split('/').collect();
        let (country, id) = match parts.as_slice() {
            [country, "artist", _, id] | [country, "artist", id] => (*country, *id),
            ["artist", id] => ("us", *id),
            _ => return None,
        };
        let id = id.parse::<u64>().ok()?;
        (id > 0 && country.len() == 2 && country.bytes().all(|c| c.is_ascii_alphabetic()))
            .then(|| format!("https://music.apple.com/{country}/artist/{id}"))
    }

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
                if best.apple_page.is_none() {
                    best.apple_page = other.apple_page;
                }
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
        let present: HashSet<_> = tracks.iter().filter_map(|t| self.rank(t)).collect();
        self.songs
            .iter()
            .enumerate()
            .take(15)
            .filter(|(i, _)| !present.contains(i))
            .take(if self.mixed || tracks.len() < 5 {
                10
            } else {
                2
            })
            .map(|(_, (title, _))| title.clone())
            .collect()
    }
}

impl Catalog {
    pub fn apple_artist_reference(&self, link: &str) -> Option<ArtistCatalog> {
        let canonical = ArtistCatalog::apple_link(link)?;
        let (country, id) = canonical
            .strip_prefix("https://music.apple.com/")?
            .split_once("/artist/")?;
        let data = self.artist_json(
            "https://itunes.apple.com/lookup",
            &[
                ("id", id),
                ("entity", "song"),
                ("country", country),
                ("limit", "100"),
            ],
        )?;
        let id = id.parse::<u64>().ok()?;
        let rows = data["results"].as_array()?;
        let artist = rows
            .iter()
            .find(|r| r["artistId"] == id && r["wrapperType"] == "artist")?;
        let mut reference = ArtistCatalog {
            name: artist["artistName"].as_str()?.to_owned(),
            apple: true,
            apple_page: Some(canonical.clone()),
            mixed: true,
            ..Default::default()
        };
        for row in rows
            .iter()
            .filter(|r| r["artistId"] == id && r["kind"] == "song")
        {
            if let (Some(title), Some(ms)) =
                (row["trackName"].as_str(), row["trackTimeMillis"].as_f64())
            {
                reference.add(title, ms);
            }
        }
        if reference.songs.is_empty() {
            return None;
        }
        // Storefronts may omit recent singles. Only extend this exact Apple
        // artist with a discography corroborated by two distinct recordings.
        for other in self.yandex_artists(&reference.name) {
            let shared = other
                .songs
                .iter()
                .filter_map(|(title, ms)| {
                    let key = release_key(title);
                    reference
                        .index
                        .get(&key)?
                        .iter()
                        .any(|&i| (reference.songs[i].1 - ms).abs() <= 4000.)
                        .then_some(key)
                })
                .collect::<HashSet<_>>();
            if shared.len() >= 2 {
                for (title, ms) in other.songs {
                    reference.add(&title, ms);
                }
            }
        }
        Some(reference)
    }

    pub fn resolve_apple_artist(&self, link: &str) -> Option<(oryva_core::catalog::Artist, Track)> {
        let reference = self.apple_artist_reference(link)?;
        let mut checked = HashSet::new();
        for (title, _) in reference.songs.iter().take(3) {
            let Ok((mut tracks, collections)) =
                self.search_music(&format!("{} {title}", reference.name), true)
            else {
                continue;
            };
            // Search cards often omit the duration. A matching single's
            // numbered track list has the timing needed for verification.
            if !tracks.iter().any(|t| reference.rank(t).is_some()) {
                for album in collections
                    .into_iter()
                    .filter_map(|item| match item {
                        oryva_core::catalog::SearchResult::Album(a)
                            if release_key(&a.title) == release_key(title)
                                && a.artists.iter().any(|a| {
                                    super::artist_name_matches(&a.name, &reference.name)
                                }) =>
                        {
                            Some(a)
                        }
                        _ => None,
                    })
                    .take(2)
                {
                    if let Some(oryva_core::catalog::Details::Album(details)) =
                        self.music_album(&album.id)
                    {
                        tracks.extend(
                            details
                                .tracks
                                .into_iter()
                                .map(|t| self.oryva_track(t.track)),
                        );
                    }
                }
            }
            for mut track in tracks {
                let id = track
                    .artist_list
                    .iter()
                    .flatten()
                    .find(|a| super::artist_name_matches(&a.name, &reference.name))
                    .and_then(|a| a.id.clone())
                    .or_else(|| {
                        super::artist_name_matches(
                            track.artists.split(',').next()?,
                            &reference.name,
                        )
                        .then(|| track.artist_id.clone())
                        .flatten()
                    });
                if let Some(id) = id.filter(|id| !id.is_empty() && id != "unknown") {
                    if reference.rank(&track).is_none() {
                        if !id.starts_with("UC")
                            || checked.len() >= 3
                            || !checked.insert(id.clone())
                        {
                            continue;
                        }
                        let Ok(oryva_core::catalog::Details::Artist(page)) = self.music_artist(&id)
                        else {
                            continue;
                        };
                        let confirmed = page
                            .tracks
                            .into_iter()
                            .map(|t| self.oryva_track(t.track))
                            .find(|t| reference.rank(t).is_some())
                            .or_else(|| {
                                self.verified_singles(&reference, &page.singles, 2)
                                    .into_iter()
                                    .next()
                            });
                        let Some(song) = confirmed else { continue };
                        track = song;
                    }
                    return Some((
                        oryva_core::catalog::Artist {
                            name: reference.name,
                            id,
                            cover: None,
                        },
                        track,
                    ));
                }
            }
        }
        None
    }

    pub fn verified_singles(
        &self,
        reference: &ArtistCatalog,
        singles: &[oryva_core::catalog::ArtistRelease],
        limit: usize,
    ) -> Vec<Track> {
        let matching: Vec<_> = singles
            .iter()
            .filter(|s| reference.index.contains_key(&release_key(&s.title)))
            .take(limit.min(16))
            .collect();
        let mut tracks = Vec::new();
        for batch in matching.chunks(3) {
            std::thread::scope(|scope| {
                let jobs: Vec<_> = batch
                    .iter()
                    .map(|single| scope.spawn(move || self.music_album(&single.id)))
                    .collect();
                for job in jobs {
                    let Ok(Some(oryva_core::catalog::Details::Album(details))) = job.join() else {
                        continue;
                    };
                    tracks.extend(
                        details
                            .tracks
                            .into_iter()
                            .map(|t| self.oryva_track(t.track))
                            .filter(|t| {
                                t.catalog_unavailable != Some(true)
                                    && reference.rank(t).is_some()
                                    && t.artists
                                        .split(',')
                                        .any(|a| super::artist_name_matches(a, &reference.name))
                            }),
                    );
                }
            });
        }
        tracks
    }

    pub fn apple_artist_photo(&self, page: &str) -> Option<String> {
        use std::io::Read;
        let url = ArtistCatalog::apple_link(page)?;
        let response = self.client.get(url).timeout(Duration::from_secs(5))
            .send().ok()?.error_for_status().ok()?;
        let mut bytes = Vec::new();
        response.take(256 * 1024).read_to_end(&mut bytes).ok()?;
        apple_photo_url(&String::from_utf8_lossy(&bytes))
    }

    pub(super) fn supplemental_albums(&self, name: &str) -> Vec<ArtistRelease> {
        let aliases = crate::chart_match::artist_aliases(&crate::chart_match::normalize(name));
        let term = if name.is_ascii() { name } else {
            aliases.iter().copied().find(|alias| alias.is_ascii()).unwrap_or(name)
        };
        let Some(data) = self.artist_json("https://itunes.apple.com/search", &[
            ("term", term), ("entity", "album"), ("attribute", "artistTerm"),
            ("country", "US"), ("limit", "35"),
        ]) else { return Vec::new() };
        let matches = |row: &Value| row["artistName"].as_str().is_some_and(|s| super::artist_name_matches(name, s));
        let ids: HashSet<_> = data["results"].as_array().into_iter().flatten()
            .filter(|row| matches(row)).filter_map(|row| row["artistId"].as_u64()).collect();
        // Search is relevance-ranked, so even the first page can contain
        // just one release. Expand only an unambiguous provider identity.
        if ids.len() != 1 { return Vec::new(); }
        let id = ids.into_iter().next().unwrap();
        let lookup = self.apple_collections(id);
        Self::apple_releases(id, &[lookup, data], Some(name)).filter(|r| r.release_type.as_deref() == Some("album")).collect()
    }

    fn apple_collections(&self, id: u64) -> Value {
        self.artist_json("https://itunes.apple.com/lookup", &[
            ("id", &id.to_string()), ("entity", "album"), ("country", "US"), ("limit", "100"),
        ]).unwrap_or_default()
    }

    pub fn confirmed_releases(&self, reference: &ArtistCatalog) -> Vec<ArtistRelease> {
        let Some(id) = reference.apple_page.as_deref().and_then(|page| page.rsplit('/').next()?.parse().ok())
            else { return Vec::new() };
        Self::apple_releases(id, &[self.apple_collections(id)], None).collect()
    }

    fn apple_releases<'a>(id: u64, bodies: &'a [Value], name: Option<&'a str>) -> impl Iterator<Item = ArtistRelease> + 'a {
        bodies.iter().flat_map(|body| body["results"].as_array().into_iter().flatten())
            .filter(move |row| row["artistId"] == id && name.is_none_or(|name|
                row["artistName"].as_str().is_some_and(|s| super::artist_name_matches(name, s)))).filter_map(|row| {
            let title = row["collectionName"].as_str()?.trim();
            let count = row["trackCount"].as_u64()?;
            if row["wrapperType"] != "collection" || count == 0 || title.is_empty() { return None; }
            let (title, kind) = if let Some(title) = title.strip_suffix(" - EP") { (title, "ep") }
                else if let Some(title) = title.strip_suffix(" - Single") { (title, "single") }
                else if count == 1 { (title, "single") } else { (title, "album") };
            let cover = row["artworkUrl100"].as_str().and_then(|url| {
                let parsed = reqwest::Url::parse(url).ok()?;
                (parsed.scheme() == "https" && parsed.host_str()?.ends_with(".mzstatic.com")).then(|| Cover {
                    url: url.replace("/100x100bb.", "/600x600bb."), width: 600., height: 600., fallback_url: None,
                })
            });
            Some(ArtistRelease {
                id: format!("apple-release:{}", row["collectionId"].as_u64()?),
                title: title.into(), cover, track_count: Some(count as f64), total_tracks: None,
                release_date: row["releaseDate"].as_str().and_then(|s| s.get(..10)).map(str::to_owned),
                year: None, explicit: Some(row["collectionExplicitness"] == "explicit"),
                release_type: Some(kind.into()),
            })
        })
    }

    pub fn apple_release_tracks(&self, id: &str, resolve_missing: bool) -> Option<Vec<Track>> {
        use crate::integrations::{playlist, yandex_import};
        let number = id.strip_prefix("apple-release:")?.parse::<u64>().ok()?;
        let link = playlist::parse(&format!("https://music.apple.com/us/album/{number}"))?;
        let mut art = playlist::Artwork::default();
        let mut album = link.apple_album(self, || false, &mut art)?;
        if !resolve_missing { return Some(album.recordings.into_iter().flatten().collect()); }
        if album.recordings.iter().any(Option::is_none)
            && let Ok(tracks) = yandex_import::match_saved_album(self, &album, &Default::default(), |_, _| true, |_, _| {}) {
            album.match_release(tracks.into_iter().filter(|m| m.proposal.is_none()).map(|m| m.track).collect());
        }
        let mut rows = album.catalog_tracks(id, &art.cover);
        let mut missing = rows.iter_mut().filter(|t| t.catalog_unavailable == Some(true));
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        while std::time::Instant::now() < deadline {
            let batch: Vec<_> = missing.by_ref().take(4).collect();
            if batch.is_empty() { break; }
            std::thread::scope(|scope| {
                for row in batch {
                    scope.spawn(move || {
                        let title = row.title.replace('’', "'");
                        for query in [format!("{} {title} lyrics", row.artists), format!("{} {title}", row.artists),
                            format!("{title} {} audio", row.artists)] {
                            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                            if remaining.is_zero() { return; }
                            if let Ok(videos) = self.public_videos_with_timeout(&query, remaining) {
                                match_album_video(row, videos);
                                if row.catalog_unavailable != Some(true) { break; }
                            }
                        }
                    });
                }
            });
        }
        Some(rows)
    }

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

    pub fn profile_artists(&self, query: &str) -> Result<Vec<oryva_core::catalog::SearchResult>, String> {
        use oryva_core::catalog::{Artist, SearchResult};
        if let Some(row) = self.soundcloud.profile_link(query) {
            return Ok(crate::soundcloud::SoundCloud::profile_artist(row).map(SearchResult::Artist).into_iter().collect());
        }
        let link = ArtistCatalog::apple_link(query);
        let base = if link.is_some() { Vec::new() } else { self.search_typed_collections(query, "artist")? };
        let key = query.trim().to_lowercase();
        let short = key.strip_prefix(['a', 'а']).is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()));
        if self.oryva.as_str().trim_end_matches('/') != super::ORYVA_API ||
            (!short && base.iter().any(|r| matches!(r, SearchResult::Artist(a) if a.name.trim().to_lowercase() == key))) {
            return Ok(base);
        }
        let id = link.as_deref().and_then(|s| s.rsplit('/').next());
        let data = match id {
            Some(id) => self.artist_json("https://itunes.apple.com/lookup", &[("id", id)]),
            None => self.artist_json("https://itunes.apple.com/search",
                &[("term", query), ("entity", "musicArtist"), ("media", "music"), ("limit", "12")]),
        };
        let Some(data) = data else { return Ok(base) };
        let mut extra: Vec<_> = data["results"].as_array().into_iter().flatten().filter_map(|row| {
            let number = row["artistId"].as_u64()?;
            if row["wrapperType"] != "artist" || id.is_some_and(|s| s != number.to_string()) { return None; }
            Some(Artist { id: format!("apple-artist:{number}"), name: row["artistName"].as_str()?.into(), cover: None })
        }).collect();
        if short {
            extra.retain(|a| a.name.to_lowercase().replacen('а', "a", 1) == key.replacen('а', "a", 1));
            extra.sort_by_key(|a| !a.name.to_lowercase().starts_with('а'));
            extra.truncate(6);
        } else if id.is_none() && extra.len() > 1 {
            let exact = extra.iter().any(|a| a.name.to_lowercase() == key);
            extra.retain(|a| if exact { a.name.to_lowercase() == key }
                else { key.split_whitespace().any(|word| word == a.name.to_lowercase()) });
        }
        Ok(extra.into_iter().map(SearchResult::Artist).chain(base).collect())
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
                    apple_page: Some(format!("https://music.apple.com/ru/artist/{id}")),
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

fn apple_photo_url(html: &str) -> Option<String> {
    let (_, tag) = html.split_once("<meta property=\"og:image\" content=\"")?;
    let mut image = reqwest::Url::parse(tag.split('"').next()?).ok()?;
    if image.scheme() != "https" || !image.host_str()?.ends_with(".mzstatic.com")
        || !image.path().starts_with("/image/thumb/AMCArtistImages")
        || !image.username().is_empty() || image.password().is_some() || image.port().is_some() {
        return None;
    }
    image.set_query(None);
    image.set_fragment(None);
    image.path_segments_mut().ok()?.pop().push("1600x1600bb.jpg");
    Some(image.into())
}

#[test]
fn apple_photo_requires_artist_artwork_on_apple_cdn() {
    let tag = r#"<meta property="og:image" content="https://is1-ssl.mzstatic.com/image/thumb/AMCArtistImages116/v4/a.png/1200x630cw.png">"#;
    assert!(apple_photo_url(tag).unwrap().ends_with("/a.png/1600x1600bb.jpg"));
    assert!(apple_photo_url(&tag.replace("AMCArtistImages", "Music")).is_none());
    assert!(apple_photo_url(&tag.replace("mzstatic.com", "mzstatic.com.invalid")).is_none());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matched_artist_releases_keep_native_cards_and_exclude_namesakes() {
        let data = serde_json::json!({"results": [
            {"wrapperType":"collection","artistId":1,"collectionId":10,"collectionName":"First","trackCount":10},
            {"wrapperType":"collection","artistId":1,"collectionId":11,"collectionName":"Second","trackCount":11},
            {"wrapperType":"collection","artistId":1,"collectionId":12,"collectionName":"Second","trackCount":11},
            {"wrapperType":"collection","artistId":1,"collectionId":13,"collectionName":"First - Single","trackCount":1},
            {"wrapperType":"collection","artistId":1,"collectionId":14,"collectionName":"Live - EP","trackCount":4},
            {"wrapperType":"collection","artistId":2,"collectionId":15,"collectionName":"Other","trackCount":10}
        ]});
        let rows: Vec<_> = Catalog::apple_releases(1, &[data], None).collect();
        let mut native = rows[0].clone();
        native.id = "MPRE1".into();
        let mut shelves = [vec![native], vec![]];
        ArtistCatalog::merge_releases(&mut shelves, rows);
        assert_eq!(shelves[0].iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["MPRE1", "apple-release:11"]);
        assert_eq!(shelves[1].len(), 2);
        assert_eq!(shelves[1][0].title, "First");
        assert_eq!(shelves[1][1].release_type.as_deref(), Some("ep"));
    }

    #[test]
    #[ignore = "read-only public album metadata and recording matches"]
    fn live_apple_album_with_bonus_video() {
        let client = Catalog::new().unwrap();
        let tracks = client.apple_release_tracks("apple-release:1739659134", true).unwrap();
        for t in &tracks { eprintln!("{} available: {}", t.title, t.catalog_unavailable != Some(true)); }
        eprintln!("Matched audio: {}/{}", tracks.iter().filter(|t| t.catalog_unavailable != Some(true)).count(), tracks.len());
        assert_eq!(tracks.len(), 10);
        assert_eq!(release_key(&tracks[0].title), "skinny");
        assert_eq!(release_key(&tracks[9].title), "blue");
        assert!(tracks.iter().all(|t| t.catalog_unavailable != Some(true)));
    }

    #[test]
    #[ignore = "read-only public artist metadata"]
    fn live_face_discography() {
        let client = Catalog::new().unwrap();
        let rows: Vec<_> = client.search_soundcloud("FACE").unwrap().into_iter()
            .filter(|t| t.artists == "FACE").collect();
        let references = client.request_artist_catalogs("FACE").into_iter().flatten().collect();
        let reference = ArtistCatalog::select("FACE", &rows, references).unwrap();
        assert!(rows.iter().any(|t| reference.rank(t).is_some()));
    }

    #[test]
    #[ignore = "read-only public artist metadata"]
    fn live_artist_case_variants_share_channel() {
        let client = Catalog::new().unwrap();
        let id = client.artist_id_by_name("ЕГОР КРИД").unwrap().unwrap();
        assert_eq!(id, "UCOgp3uaMmy3uwNh78rtqHNA");
        assert_eq!(client.artist_id_by_name("Егор Крид").unwrap(), Some(id.clone()));
        let oryva_core::catalog::Details::Artist(page) = client.details(oryva_core::catalog::DetailKind::Artist, &id).unwrap() else { panic!() };
        eprintln!("{} {} tracks: {}", page.artist.name, id, page.tracks.len());
        assert!(page.verified && !page.tracks.is_empty());
    }

    #[test]
    #[ignore = "read-only public Apple Music release lookup"]
    fn live_apple_release_shelves() {
        let client = Catalog::new().unwrap();
        for (id, expected) in [("922917396", "Моя звезда"), ("1065981054", "HIT ME HARD AND SOFT")] {
            let reference = client.apple_artist_reference(&format!("https://music.apple.com/us/artist/{id}")).unwrap();
            let mut shelves = [vec![], vec![]];
            ArtistCatalog::merge_releases(&mut shelves, client.confirmed_releases(&reference));
            eprintln!("{id}: {} albums, {} singles/EPs", shelves[0].len(), shelves[1].len());
            assert!(shelves[0].iter().any(|r| r.title == expected));
        }
        assert!(client.supplemental_albums("Билли Эйлиш").iter().any(|r| r.title == "HIT ME HARD AND SOFT"));
    }

    #[test]
    fn apple_artist_link_keeps_store_and_id_only() {
        assert_eq!(
            ArtistCatalog::apple_link("https://music.apple.com/us/artist/shaman/1526683935?l=ru")
                .as_deref(),
            Some("https://music.apple.com/us/artist/1526683935")
        );
        assert!(
            ArtistCatalog::apple_link("https://music.apple.com.example/us/artist/a/42").is_none()
        );
        assert!(ArtistCatalog::apple_link("https://music.apple.com/us/album/a/42").is_none());
    }

    #[test]
    #[ignore = "read-only public Apple Music artist lookup"]
    fn live_apple_shaman() {
        let client = Catalog::new().unwrap();
        let link = "https://music.apple.com/us/artist/shaman/1526683935?l=ru";
        let (artist, song) = client.resolve_apple_artist(link).unwrap();
        assert_eq!(artist.name, "SHAMAN");
        eprintln!("{}: {} ({})", artist.name, song.title, artist.id);
        let reference = client.apple_artist_reference(link).unwrap();
        let oryva_core::catalog::Details::Artist(page) = client.music_artist(&artist.id).unwrap()
        else {
            panic!()
        };
        let tracks = client.verified_singles(&reference, &page.singles, 16);
        let titles: HashSet<_> = tracks.iter().map(|t| t.title.as_str()).collect();
        eprintln!("{} singles, verified: {titles:?}", page.singles.len());
        assert!(titles.len() >= 5);
        assert!(
            tracks
                .iter()
                .all(|t| reference.rank(t).is_some() && t.artist_id.as_deref() == Some(&artist.id))
        );
    }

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
