//! Collect the first usable catalog responses within a shared time budget.
//! Independent requests may fail. A stale selection never starts another job.
use super::{BATCH, Language, Mood, Profile, Track, is_vibe_track, pool_queries, track_key};
use crate::vibe_taste::Character;
use oryva_platform::catalog::Catalog;
use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}, mpsc},
    time::{Duration, Instant},
};

pub(crate) trait Sources: Clone + Send + Sync + 'static {
    fn pool(&self, query: &str, playlists: bool, deadline: Instant) -> Result<Vec<Track>, String>;
    fn radio(&self, id: &str, deadline: Instant) -> Result<Vec<Track>, String>;
}

impl Sources for Catalog {
    fn pool(&self, query: &str, playlists: bool, deadline: Instant) -> Result<Vec<Track>, String> {
        self.vibe_pool(query, playlists, deadline)
    }

    fn radio(&self, id: &str, deadline: Instant) -> Result<Vec<Track>, String> {
        self.vibe_radio(id, deadline)
    }
}

impl Profile {
    pub(super) fn mood_pool(&self, catalog: &impl Sources, mood: Mood, language: Language,
        deadline: Instant) -> Vec<Track> {
        if let Some(pool) = self.memory.pool(mood, language) { return pool; }
        let queries = pool_queries(Character::Popular, mood, language);
        let jobs = queries.into_iter().flat_map(|q| [(q.clone(), false), (q, true)]).collect::<VecDeque<_>>();
        let workers = jobs.len().min(4);
        let jobs = Arc::new(Mutex::new(jobs));
        let done = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        for _ in 0..workers {
            let catalog = catalog.clone();
            let sender = sender.clone();
            let jobs = jobs.clone();
            let done = done.clone();
            let cancelled = self.cancellation();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed) && Instant::now() < deadline {
                    let Some((query, playlists)) = jobs.lock().ok().and_then(|mut jobs| jobs.pop_front()) else { break };
                    if sender.send(catalog.pool(&query, playlists, deadline)).is_err() { break; }
                }
            });
        }
        drop(sender);
        let cyrillic = matches!(language.key(), "russian" | "ukrainian");
        let mut pool = self.collect(receiver, deadline, |_| true, |tracks| {
            if cyrillic {
                return tracks.iter().filter(|t| crate::vibe_language::title_fallback(&t.title, &t.artists, language))
                    .take(BATCH).count() >= BATCH;
            }
            tracks.len() >= BATCH && (!language.instrumental() || tracks.len() >= 60
                || tracks.iter().filter(|t| crate::vibe_language::title_fallback(&t.title, &t.artists, language))
                    .take(3).count() >= 3)
        });
        done.store(true, Ordering::Relaxed);
        pool.truncate(60);
        if cyrillic {
            pool.sort_by_cached_key(|t| !crate::vibe_language::title_fallback(&t.title, &t.artists, language));
        }
        if !self.cancelled() { self.memory.cache_pool(mood, language, &pool); }
        pool
    }

    pub(super) fn radio(&self, catalog: &impl Sources, seeds: &[Track], budget: Duration,
        accept: impl Fn(&Track) -> bool, taste: &super::Taste) -> Vec<Track> {
        if self.cancelled() || seeds.is_empty() || budget.is_zero() { return Vec::new(); }
        let deadline = Instant::now() + budget;
        let (send, receive) = mpsc::channel();
        for seed in seeds.iter().take(6) {
            let catalog = catalog.clone();
            let id = seed.id.clone();
            let untyped = seed.music_video_type.is_none();
            let send = send.clone();
            let cancelled = self.cancellation();
            std::thread::spawn(move || {
                if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline { return; }
                let result = catalog.radio(&id, deadline).map(|mut songs| {
                    // Legacy likes may not carry a musicVideoType. Require a
                    // positive match for that exact ID before using its radio.
                    if untyped && !songs.iter().any(|t| track_key(&t.id) == track_key(&id) && is_vibe_track(t)) {
                        songs.clear();
                    }
                    songs
                });
                let _ = send.send(result);
            });
        }
        drop(send);
        // A fast reply full of likes should not preempt the other in-flight seeds.
        let discovery = self.character == super::Character::Default;
        let mut tracks = self.collect(receive, deadline, accept, |tracks| tracks.len() >= BATCH
            && (!discovery || tracks.iter().filter(|t| !taste.familiar(t)).take(BATCH).count() == BATCH));
        if discovery && tracks.len() > 60 {
            tracks.sort_by_cached_key(|t| taste.familiar(t));
        }
        tracks.truncate(60);
        tracks
    }

    fn collect(&self, receive: mpsc::Receiver<Result<Vec<Track>, String>>, deadline: Instant,
        accept: impl Fn(&Track) -> bool, enough: impl Fn(&[Track]) -> bool) -> Vec<Track> {
        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        while !self.cancelled() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                self.language_cache.unavailable.store(true, Ordering::Relaxed);
                break;
            };
            match receive.recv_timeout(left.min(Duration::from_millis(50))) {
                Ok(Ok(batch)) => {
                    tracks.extend(batch.into_iter().filter(|t| is_vibe_track(t) && accept(t)
                        && seen.insert(track_key(&t.id).to_owned())));
                    if enough(&tracks) { break; }
                }
                Ok(Err(_)) => self.language_cache.unavailable.store(true, Ordering::Relaxed),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
        if self.cancelled() { return Vec::new(); }
        tracks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vibe_session::tests::synthetic;
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone, Default)]
    struct Fixture {
        pools: Arc<AtomicUsize>,
        seeds: Arc<Mutex<Vec<String>>>,
        legacy_match: bool,
        offline: bool,
    }

    impl Sources for Fixture {
        fn pool(&self, _: &str, _: bool, _: Instant) -> Result<Vec<Track>, String> {
            self.pools.fetch_add(1, Ordering::Relaxed);
            Ok((0..20).map(|i| synthetic(&format!("pool-{i}"), &format!("Pool {i}"))).collect())
        }

        fn radio(&self, id: &str, _: Instant) -> Result<Vec<Track>, String> {
            self.seeds.lock().unwrap().push(id.into());
            if self.offline { return Err("unavailable".into()); }
            let mut tracks = vec![
                synthetic("Подкаст", "Artist"), synthetic("AI cover", "Artist"),
                synthetic("Плейлист", "Artist"), synthetic("Unwanted", "Hidden"),
                Track { duration_ms: 1_800_000., ..synthetic("Thirty", "Artist") },
                Track { music_video_type: None, ..synthetic("Untyped", "Artist") },
            ];
            if self.legacy_match { tracks.push(synthetic(super::track_key(id), "Original")); }
            tracks.extend((0..25).map(|i| synthetic(&format!("{id}-pick{i}"), &format!("New {i}"))));
            Ok(tracks)
        }
    }

    #[test]
    fn artist_radio_only_seeds_matching_songs_and_never_falls_back_to_likes() {
        let catalog = Fixture::default();
        let mut profile = Profile::new(vec![synthetic("liked", "Other")], vec![], vec![],
            Character::Default, Mood::Any, Language::default());
        profile.artist = Some("pool 4".into());
        let exclude = HashSet::from(["pool-4".to_string(), "Unwanted".to_string()]);
        let batch = profile.initial_batch(&catalog, &exclude);
        assert!(!batch.is_empty());
        assert!(batch.iter().all(|t| t.id.starts_with("pool-4-pick")));
        assert_eq!(*catalog.seeds.lock().unwrap(), ["pool-4"]);
        profile.artist = Some("Missing".into());
        assert!(profile.batch(&catalog, &exclude, false).is_empty());
    }

    #[test]
    fn radio_is_personal_and_refills_follow_new_signals_without_repeating_the_queue() {
        let catalog = Fixture::default();
        let profile = Profile::new(vec![synthetic("first", "Artist")], vec![], vec![],
            Character::Default, Mood::Any, Language::default());
        let mut hidden = crate::vibe_session::Exclusions::default();
        hidden.toggle_artist(&synthetic("test", "Hidden"));
        profile.set_exclusions(hidden);
        let initial = profile.initial_batch(&catalog, &HashSet::new());
        assert_eq!(initial.len(), 20);
        assert!(initial.iter().all(|t| t.id.starts_with("first-pick")));
        let exclude = initial.iter().map(|t| t.id.clone()).collect::<HashSet<_>>();
        profile.record_departure(Arc::new(initial[0].clone()), 24_999., 180_000., false);
        profile.record_departure(Arc::new(initial[1].clone()), 12_000., 180_000., false);
        profile.update_likes(&HashSet::from([initial[1].id.clone()]), vec![initial[1].clone()]);
        let refill = profile.batch(&catalog, &exclude, false);
        assert_eq!(refill.len(), 20);
        assert!(refill.iter().all(|t| !exclude.contains(&t.id) && t.id.starts_with(&initial[1].id)));
        assert_eq!(*catalog.seeds.lock().unwrap(), ["first", initial[1].id.as_str()]);
        assert_eq!(catalog.pools.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn failed_radio_uses_personal_fallback_and_never_relaxes_unfamiliar_or_hidden() {
        let catalog = Fixture { offline: true, ..Default::default() };
        let likes = vec![synthetic("liked", "One"), synthetic("blocked", "Guest"),
            synthetic("current", "Two")];
        let mut hidden = crate::vibe_session::Exclusions::default();
        hidden.toggle_artist(&likes[1]);
        for character in [Character::Default, Character::Unfamiliar] {
            let profile = Profile::new(likes.clone(), vec![], vec![synthetic("chart", "Random")],
                character, Mood::Any, Language::default());
            profile.set_exclusions(hidden.clone());
            let batch = profile.initial_batch(&catalog, &HashSet::from(["current".into()]));
            assert!(profile.unavailable());
            if character == Character::Default {
                assert_eq!(batch.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["liked"]);
            } else {
                assert!(batch.is_empty());
            }
        }
        assert_eq!(catalog.pools.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn chart_cannot_preempt_likes_arriving_during_initial_sync() {
        let catalog = Fixture::default();
        let (commands, requests) = mpsc::channel();
        let profile = Profile::new(vec![], vec![], vec![synthetic("chart", "Random")],
            Character::Default, Mood::Any, Language::default())
            .with_account(Arc::default(), Some(("fixture:one".into(), commands)));
        std::thread::scope(|scope| {
            let start = scope.spawn(|| profile.initial_batch(&catalog, &HashSet::new()));
            let crate::account::Command::VibeSignals { result, .. } =
                requests.recv_timeout(Duration::from_secs(1)).unwrap() else { panic!("missing refresh") };
            profile.update_likes(&HashSet::from(["fresh".into()]), vec![synthetic("fresh", "New")]);
            result.send(crate::vibe_session::Signals {
                history: vec![], liked: vec![synthetic("old", "Old")],
            }).unwrap();
            assert_eq!(start.join().unwrap().len(), 20);
        });
        assert_eq!(*catalog.seeds.lock().unwrap(), ["fresh"]);
    }

    #[test]
    fn home_starts_before_history_and_a_late_snapshot_cannot_undo_an_unlike() {
        let catalog = Fixture::default();
        let (commands, requests) = mpsc::channel();
        let old = synthetic("old-like", "Artist");
        let profile = Profile::new(vec![old.clone()], vec![], vec![],
            Character::Default, Mood::Any, Language::default())
            .with_account(Arc::default(), Some(("fixture:one".into(), commands)));
        // The fixture also returns an unrelated, otherwise eligible song.
        let mut hidden = crate::vibe_session::Exclusions::default();
        hidden.toggle_artist(&synthetic("test", "Hidden"));
        profile.set_exclusions(hidden);
        let initial = profile.initial_batch(&catalog, &HashSet::new());
        assert_eq!(initial.len(), 20);
        assert!(requests.try_recv().is_err());
        profile.playback_started();
        profile.playback_started();
        let crate::account::Command::VibeSignals { owner, result, .. } = requests.try_recv().unwrap()
            else { panic!("missing refresh") };
        assert_eq!(owner, "fixture:one");
        assert!(requests.try_recv().is_err());
        profile.update_likes(&HashSet::new(), vec![]);
        let recent = synthetic("recent", "Another artist");
        result.send(crate::vibe_session::Signals {
            history: vec![recent.clone(), recent], liked: vec![old],
        }).unwrap();
        let exclude = initial.into_iter().map(|t| t.id).collect();
        let refill = profile.batch(&catalog, &exclude, false);
        assert_eq!(refill.len(), 20);
        assert!(refill.iter().all(|t| t.id.starts_with("recent-pick")));
        assert_eq!(*catalog.seeds.lock().unwrap(), ["old-like", "recent"]);
    }

    #[test]
    fn untyped_legacy_seed_requires_matching_official_recording_and_cannot_enter_unchanged() {
        let profile = Profile::new(vec![Track {
            music_video_type: None, ..synthetic("yt:fixture0001", "Original")
        }], vec![], vec![], Character::Default, Mood::Any, Language::default());
        let catalog = Fixture::default();
        assert!(profile.initial_batch(&catalog, &HashSet::new()).is_empty());
        let catalog = Fixture { legacy_match: true, ..Default::default() };
        let batch = profile.initial_batch(&catalog, &HashSet::from(["youtube:fixture0001".into()]));
        assert_eq!(batch.len(), 20);
        assert!(batch.iter().all(|t| is_vibe_track(t) && track_key(&t.id) != "fixture0001"));
    }

    #[test]
    fn tag_start_skips_radio_and_cached_pool_survives_tag_changes_but_not_account_changes() {
        let catalog = Fixture::default();
        let memory = Arc::default();
        let station = |memory| Profile::new(vec![], vec![], vec![],
            Character::Default, Mood::Calm, Language::default()).with_account(memory, None);
        let first = station(Arc::clone(&memory));
        let batch = first.initial_batch(&catalog, &HashSet::new());
        assert_eq!(batch.len(), 20);
        assert!(catalog.seeds.lock().unwrap().is_empty());
        first.cancel();
        let next = station(memory);
        let cached = Fixture::default();
        assert_eq!(next.initial_batch(&cached, &HashSet::new()).len(), 20);
        assert_eq!(cached.pools.load(Ordering::Relaxed), 0);
        let exclude = batch.into_iter().map(|t| t.id).collect();
        let refill = next.batch(&cached, &exclude, false);
        assert!(refill.iter().all(|t| !exclude.contains(&t.id)));
        assert!(!cached.seeds.lock().unwrap().is_empty());
        let other = station(Arc::default());
        assert_eq!(other.initial_batch(&cached, &HashSet::new()).len(), 20);
        assert!(cached.pools.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn cancelled_wave_does_not_wait_for_slow_responses_or_start_another_round() {
        let profile = Profile::new(vec![], vec![], vec![], Character::Default, Mood::Any, Language::default());
        let (send, receive) = mpsc::channel();
        send.send(Ok(vec![synthetic("ignored", "Test")])).unwrap();
        profile.cancel();
        let catalog = Fixture::default();
        assert!(profile.collect(receive, Instant::now() + Duration::from_secs(3), |_| true, |_| false).is_empty());
        assert!(profile.batch(&catalog, &HashSet::new(), false).is_empty());
        assert!(catalog.seeds.lock().unwrap().is_empty());
        assert_eq!(catalog.pools.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn returns_available_tracks_without_waiting_for_a_stalled_source() {
        let profile = Profile::new(vec![], vec![], vec![], Character::Default, Mood::Any, Language::default());
        let (send, receive) = mpsc::channel();
        send.send(Ok(vec![synthetic("first", "Artist")])).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let batch = profile.collect(receive, deadline, |_| true, |tracks| !tracks.is_empty());
        drop(send);
        assert_eq!(batch[0].id, "first");
        assert!(!profile.unavailable());
        assert!(Instant::now() < deadline);
    }

    #[test]
    fn radio_ignores_duplicates_unavailable_and_excluded_tracks() {
        let profile = Profile::new(vec![], vec![], vec![], Character::Default, Mood::Any, Language::default());
        let (send, receive) = mpsc::channel();
        let song = |id| synthetic(id, "Artist");
        send.send(Ok(vec![song("old"), song("a"), song("a"), Track::default()])).unwrap();
        send.send(Err("source unavailable".into())).unwrap();
        send.send(Ok(vec![song("b")])).unwrap();
        drop(send);
        let tracks = profile.collect(receive, Instant::now() + Duration::from_secs(3),
            |t| t.id != "old", |tracks| tracks.len() >= BATCH);
        assert_eq!(tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(profile.unavailable());
    }
}
