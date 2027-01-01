use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use oryva_core::{catalog::SearchResult, client_track::Track};
use oryva_platform::catalog::{Catalog, ChartEntry, ChartWindow, PublicProfile};

#[derive(Clone, Copy)]
pub enum Feed {
    Popular,
    AllTime,
    Trending,
}

pub const HOME_FEED_COUNT: usize = 3;
const MAX_STALE_SEARCHES: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SearchFilter { All, Users, Library, Songs, Youtube, SoundCloud, Artists, Albums, Playlists, Audius, Element }
impl SearchFilter {
    pub fn from_index(index: i32, query: &str) -> Self {
        if query.trim_start().starts_with('@') { return Self::Users; }
        match index {
            1 => Self::Users, 2 => Self::Library, 3 => Self::Songs, 4 => Self::Youtube,
            5 => Self::SoundCloud, 6 => Self::Artists, 7 => Self::Albums, 8 => Self::Playlists,
            9 => Self::Audius,
            10 => Self::Element,
            _ => Self::All,
        }
    }
    pub fn index(self) -> i32 { self as i32 }
    pub fn local(self) -> bool { matches!(self, Self::All | Self::Library) }
}
#[derive(Default)]
pub struct Search {
    pub apple_artist: Option<(String, Track)>,
    pub tracks: Vec<Track>,
    pub collections: Vec<SearchResult>,
    pub people: Vec<PublicProfile>,
    pub complete: bool,
    pub error: Option<String>,
}

impl Search {
    fn catalog(result: Result<(Vec<Track>, Vec<SearchResult>), String>) -> Self {
        match result {
            Ok((tracks, collections)) => Self { tracks, collections, complete: true, ..Self::default() },
            Err(error) => Self { error: Some(error), complete: true, ..Self::default() },
        }
    }
}

struct SearchJob {
    revision: u64,
    results: Receiver<Search>,
    complete: bool,
}

fn poll_search_jobs(jobs: &mut Vec<SearchJob>, revision: u64) -> Option<Search> {
    let mut latest = None;
    jobs.retain_mut(|job| {
        if job.revision != revision {
            loop {
                match job.results.try_recv() {
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => return true,
                    Err(TryRecvError::Disconnected) => return false,
                }
            }
        }
        if latest.is_some() { return true; }
        match job.results.try_recv() {
            Ok(result) => {
                job.complete |= result.complete;
                latest = Some(result);
                true
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => {
                if !job.complete {
                    latest = Some(Search { complete: true, error: Some("Search stopped".into()), ..Search::default() });
                }
                false
            }
        }
    });
    latest
}

pub(super) fn profile_music_search(catalog: Catalog, query: String, artists: bool, mobile: bool) -> Receiver<Search> {
    let (send, results) = mpsc::channel();
    if !mobile {
        let filter = if artists { SearchFilter::Artists } else { SearchFilter::Songs };
        let revision = catalog.element.revision();
        std::thread::spawn(move || run_search(catalog, &query, "", filter, send, revision));
        return results;
    }
    std::thread::spawn(move || {
        let result = if artists {
            catalog.profile_artists(&query).map(|items| (Vec::new(), items))
        } else {
            catalog.profile_tracks(&query).map(|items| (items, Vec::new()))
        };
        let _ = send.send(Search::catalog(result));
    });
    results
}

fn run_search(catalog: Catalog, query: &str, backend: &str, filter: SearchFilter, send: mpsc::Sender<Search>, revision: u64) {
    if matches!(filter, SearchFilter::All | SearchFilter::Artists)
        && let Some(link) = oryva_platform::catalog::ArtistCatalog::apple_link(query) {
        let mut result = Search { complete: true, ..Default::default() };
        if let Some((artist, track)) = catalog.resolve_apple_artist(&link) {
            result.collections.push(SearchResult::Artist(artist));
            result.apple_artist = Some((link, track));
        }
        let _ = send.send(result);
        return;
    }
    let result = match filter {
        SearchFilter::Users => match catalog.search_people(query, backend) {
            Ok(people) => Search { people, complete: true, ..Search::default() },
            Err(error) => Search { error: Some(error), complete: true, ..Search::default() },
        },
        SearchFilter::Youtube => Search::catalog(catalog.search_youtube(query)),
        SearchFilter::SoundCloud => Search::catalog(catalog.search_soundcloud(query).map(|tracks| (tracks, Vec::new()))),
        SearchFilter::Audius => Search::catalog(catalog.search_audius(query).map(|tracks| (tracks, Vec::new()))),
        SearchFilter::Element => {
            let tracks = catalog.element.search(query, revision);
            let failed = tracks.is_err();
            if let Ok(tracks) = tracks && !tracks.is_empty() {
                let _ = send.send(Search { tracks, ..Default::default() });
            }
            let artists = catalog.element.search_artists(query, revision);
            if failed && artists.is_err() {
                Search::catalog(Err(if catalog.element.connected() { "Couldn’t complete this step. Try again." } else { "Not signed in" }.into()))
            } else {
                Search::catalog(Ok((Vec::new(), artists.unwrap_or_default())))
            }
        }
        SearchFilter::Artists if catalog.element.connected() => std::thread::scope(|scope| {
            let element = scope.spawn(|| {
                let rows = catalog.element.search_artists(query, revision).unwrap_or_default();
                if !rows.is_empty() { let _ = send.send(Search { collections: rows, ..Default::default() }); }
            });
            let primary = catalog.search_typed_collections(query, "artist");
            let error = primary.as_ref().err().cloned();
            if let Ok(collections) = primary {
                let _ = send.send(Search { collections, ..Default::default() });
            }
            let _ = element.join();
            Search { complete: true, error, ..Default::default() }
        }),
        SearchFilter::Artists | SearchFilter::Albums | SearchFilter::Playlists => {
            let kind = match filter { SearchFilter::Artists => "artist", SearchFilter::Albums => "album", _ => "playlist" };
            Search::catalog(catalog.search_typed_collections(query, kind).map(|collections| (Vec::new(), collections)))
        }
        SearchFilter::Library => Search { complete: true, ..Search::default() },
        SearchFilter::All | SearchFilter::Songs => {
            let mixed = filter == SearchFilter::All;
            std::thread::scope(|scope| {
                let people = mixed.then(|| scope.spawn(|| {
                    if let Ok(people) = catalog.search_people(query, backend) {
                        let _ = send.send(Search { people, ..Search::default() });
                    }
                }));
                let collections = mixed.then(|| scope.spawn(|| {
                    let collections = catalog.search_audius_collections(query);
                    let _ = send.send(Search { collections, ..Search::default() });
                }));
                let publish = |result: Result<Vec<Track>, String>, limit| {
                    let Ok(mut tracks) = result else { return false };
                    tracks.truncate(limit);
                    if !tracks.is_empty() { let _ = send.send(Search { tracks, ..Default::default() }); }
                    true
                };
                let catalog = &catalog;
                let send = &send;
                let soundcloud = scope.spawn(move || publish(catalog.search_soundcloud(query), if mixed { 10 } else { 15 }));
                let audius = scope.spawn(move || publish(catalog.search_audius(query), 5));
                let element = catalog.element.connected().then(||scope.spawn(move || {
                    let ok = publish(catalog.element.search(query, revision), if mixed { 5 } else { 15 });
                    if mixed && let Ok(collections) = catalog.element.search_artists(query, revision)
                        && !collections.is_empty() {
                        let _ = send.send(Search { collections, ..Search::default() });
                    }
                    ok
                }));
                let mut primary = Search::catalog(catalog.search_music(query, mixed));
                primary.complete = false;
                let primary_error = primary.error.take();
                let _ = send.send(primary);
                let sc = soundcloud.join().unwrap_or(false);
                let au = audius.join().unwrap_or(false);
                let el = element.is_some_and(|worker| worker.join().unwrap_or(false));
                if let Some(people) = people { let _ = people.join(); }
                if let Some(collections) = collections { let _ = collections.join(); }
                let succeeded = sc || au || el;
                let _ = send.send(Search { complete: true,
                    error: if succeeded { None } else { primary_error }, ..Search::default() });
            });
            return;
        }
    };
    let _ = send.send(result);
}

pub enum HomeUpdate {
    Chart(Feed, Result<Vec<ChartEntry>, String>),
    Artwork(Vec<(String, String)>),
}

pub struct Fetches {
    catalog: Catalog,
    home: Receiver<HomeUpdate>,
    search: Vec<SearchJob>,
    pending: Option<(String, String, SearchFilter, Instant)>,
    revision: u64,
}

impl Fetches {
    pub fn new(catalog: Catalog) -> Self {
        Self {
            home: Self::load_home(&catalog),
            catalog,
            search: Vec::new(),
            pending: None,
            revision: 0,
        }
    }

    pub fn retry_home(&mut self) {
        self.home = Self::load_home(&self.catalog);
    }

    fn load_home(catalog: &Catalog) -> Receiver<HomeUpdate> {
        let (sender, home) = mpsc::sync_channel(HOME_FEED_COUNT);
        for feed in [Feed::Popular, Feed::AllTime, Feed::Trending] {
            let sender = sender.clone();
            let client = catalog.clone();
            std::thread::spawn(move || {
                let result = match feed {
                    Feed::Popular => client.chart(ChartWindow::Week),
                    Feed::AllTime => client.chart(ChartWindow::AllTime),
                    Feed::Trending => client.trending().map(|tracks| tracks.into_iter()
                        .map(|track| ChartEntry { track, played_duration_ms: None }).collect()),
                };
                let missing: Vec<u64> = result.iter().flatten()
                    .filter(|entry| entry.track.cover_url.is_empty())
                    .filter_map(|entry| entry.track.id.strip_prefix("sc:")?.parse().ok())
                    .collect();
                // Publish the chart before the optional provider lookup.
                if sender.send(HomeUpdate::Chart(feed, result)).is_ok() && !missing.is_empty() {
                    let _ = sender.send(HomeUpdate::Artwork(client.soundcloud_chart_artwork(&missing)));
                }
            });
        }
        home
    }

    pub fn next_feed(&self) -> Option<HomeUpdate> {
        self.home.try_recv().ok()
    }

    pub fn query(&mut self, text: &str, backend: &str, filter: SearchFilter, immediate: bool) {
        self.revision += 1;
        self.catalog.element.cancel_search();
        let length = text.chars().count();
        let filter = if length == 1 && filter == SearchFilter::All { SearchFilter::Users } else { filter };
        let eligible = length >= if filter == SearchFilter::Users { 1 } else { 2 };
        self.pending = (eligible && filter != SearchFilter::Library).then(|| {
            (
                text.chars().take(200).collect(),
                backend.to_owned(),
                filter,
                Instant::now() + Duration::from_millis(if immediate { 0 } else { 320 }),
            )
        });
    }

    pub fn poll_search(&mut self) -> Option<Search> {
        let latest = poll_search_jobs(&mut self.search, self.revision);
        // Reserve one slot for the latest revision while superseded HTTP reads drain.
        if self.search.len() <= MAX_STALE_SEARCHES && self
            .pending
            .as_ref()
            .is_some_and(|(_, _, _, due)| Instant::now() >= *due)
        {
            let (query, backend, filter, _) = self.pending.take().expect("query is ready");
            let catalog = self.catalog.clone();
            let (sender, result) = mpsc::channel();
            let revision = catalog.element.revision();
            if std::thread::Builder::new().name("oryva-search".into())
                .spawn(move || run_search(catalog, &query, &backend, filter, sender, revision)).is_err() {
                return Some(Search { complete: true, error: Some("Search stopped".into()), ..Search::default() });
            }
            self.search.push(SearchJob { revision: self.revision, results: result, complete: false });
        }
        latest
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    #[test]
    fn username_overrides_selected_filter_and_library_never_needs_network() {
        assert!(SearchFilter::from_index(4, " @rick") == SearchFilter::Users);
        assert!(SearchFilter::from_index(2, "Song").local());
        assert!(!SearchFilter::from_index(5, "Song").local());
        assert_eq!(SearchFilter::from_index(8, "List").index(), 8);
        assert_eq!(SearchFilter::from_index(9, "Song").index(), 9);
        assert_eq!(SearchFilter::from_index(10, "Song").index(), 10);
    }
}


#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires public catalog services"]
    fn live_all_includes_youtube_music() {
        let catalog = super::Catalog::new().unwrap();
        let (send, results) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        super::run_search(catalog, "аристакрат", "", super::SearchFilter::All, send, 0);
        let results: Vec<_> = results.into_iter().collect();
        assert!(results.last().unwrap().complete);
        let tracks: Vec<_> = results.iter().flat_map(|batch| batch.tracks.iter()).collect();
        let youtube: Vec<_> = tracks.iter().filter(|t| oryva_platform::catalog::youtube_video_id(&t.id).is_some()).collect();
        eprintln!("All: {} tracks, {} YouTube Music, {:?}", tracks.len(), youtube.len(), started.elapsed());
        assert!(youtube.iter().any(|t| t.title.to_lowercase().contains("aristocrat") || t.title.to_lowercase().contains("аристократ")));
    }
    use super::*;
    #[test]
    fn fourth_search_starts_before_three_obsolete_responses() {
        let mut held = Vec::new();
        let mut fetches = Fetches {
            catalog: Catalog::new().unwrap(), home: mpsc::channel().1,
            search: (0..3).map(|revision| {
                let (tx, results) = mpsc::channel();
                held.push(tx);
                SearchJob { revision, results, complete: false }
            }).collect(),
            pending: None, revision: 3,
        };
        // Invalid username returns locally; no public network in this test.
        fetches.query("@/", "hyprr", SearchFilter::Users, true);
        assert!(fetches.poll_search().is_none());
        assert_eq!(fetches.search.len(), 4);
        assert!(fetches.search.last().unwrap().results.recv_timeout(Duration::from_secs(2)).unwrap().complete);
        drop(held);
    }

    #[test]
    fn slow_obsolete_search_does_not_block_new_result() {
        let (old_tx, old_rx) = std::sync::mpsc::channel();
        let (new_tx, new_rx) = std::sync::mpsc::channel();
        let mut jobs = vec![
            SearchJob { revision: 1, results: old_rx, complete: false },
            SearchJob { revision: 2, results: new_rx, complete: false },
        ];
        new_tx.send(Search { tracks: vec![Track { id: "music".into(), ..Track::default() }], ..Search::default() }).unwrap();
        assert!(matches!(poll_search_jobs(&mut jobs, 2), Some(result) if result.tracks[0].id == "music" && !result.complete));
        assert_eq!(jobs.len(), 2);
        new_tx.send(Search { complete: true, ..Search::default() }).unwrap();
        assert!(poll_search_jobs(&mut jobs, 2).is_some_and(|result| result.complete));
        drop(new_tx);
        old_tx.send(Search { error: Some("stale result".into()), ..Search::default() }).unwrap();
        drop(old_tx);
        assert!(poll_search_jobs(&mut jobs, 2).is_none());
        assert!(jobs.is_empty());
    }
}
