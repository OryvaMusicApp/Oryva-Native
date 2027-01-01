//! Account-owned My Vibe batch generation. Never block the UI thread.
use std::{collections::{HashSet, HashMap}, sync::{Arc, Mutex, mpsc}, time::{Duration, Instant}};
use oryva_core::client_track::Track;
use oryva_platform::catalog::playback_debug;
use std::sync::atomic::{AtomicBool, Ordering};
use crate::{vibe_taste::{self, Character, Mood, Taste, is_vibe_track, track_key}, vibe_language::Language, vibe_language_filter::Cache};

mod memory;
mod sources;
#[cfg(test)]
mod diagnostics;
pub(crate) use memory::{Memory, SavedMemory, Signals};
use sources::Sources;

const BATCH: usize = 20;

fn pool_queries(character: Character, mood: Mood, language: Language) -> Vec<String> {
    let popular = mood == Mood::Any && (character == Character::Popular || !language.any());
    let en: &[&str] = match mood {
        Mood::Energetic => &["workout hits", "upbeat songs"],
        Mood::Happy => &["feel good hits", "happy songs"],
        Mood::Calm => &["chill vibes", "relaxing songs"],
        Mood::Sad => &["sad songs", "melancholic"],
        Mood::Any => &["English language hits", "popular songs in English"],
    };
    if language.instrumental() {
        if mood != Mood::Any { return mood.queries().iter().map(|q| (*q).into()).collect(); }
        return vec!["музыка без слов".into(), "instrumental music".into()];
    }
    if language.any() {
        if mood != Mood::Any { return mood.queries().iter().map(|q| (*q).into()).collect(); }
        if popular { return vec!["хиты".into(), "top hits".into()]; }
        return Vec::new();
    }
    let terms: &[&str] = match (language.key(), mood) {
        ("russian", Mood::Energetic) => &["энергичная русская музыка", "русский рэп качает"],
        ("russian", Mood::Happy) => &["весёлые русские песни", "русские хиты для настроения"],
        ("russian", Mood::Calm) => &["спокойная русская музыка", "русский чилл"],
        ("russian", Mood::Sad) => &["грустные русские песни", "русский грустный рэп"],
        ("russian", Mood::Any) => &["русские хиты", "топ русских песен"],
        ("ukrainian", Mood::Energetic) => &["енергійна українська музика", "український реп"],
        ("ukrainian", Mood::Happy) => &["веселі українські пісні", "українські хіти для настрою"],
        ("ukrainian", Mood::Calm) => &["спокійна українська музика", "український чіл"],
        ("ukrainian", Mood::Sad) => &["сумні українські пісні", "український сумний реп"],
        ("ukrainian", Mood::Any) => &["українські хіти", "топ українських пісень"],
        ("english", _) => en,
        _ => &[],
    };
    if !terms.is_empty() { return terms.iter().map(|q| (*q).into()).collect(); }
    let mut regional = vec![language.query()];
    match language.key() {
        "hi" => regional.extend(["ગુજરાતી ગીતો", "मराठी गाणी", "ಕನ್ನಡ ಹಾಡುಗಳು", "മലയാളം പാട്ടുകൾ", "తెలుగు పాటలు", "ਪੰਜਾਬੀ ਗੀਤ"]),
        "id" => regional.extend(["tembang basa Jawa", "lagu basa Sunda"]),
        _ => {}
    }
    if regional.len() > 1 {
        return regional.into_iter().map(|q| if popular { q.to_owned() } else { format!("{q} {}", en[0]) }).collect();
    }
    if popular { vec![language.query().into(), format!("{} top hits", language.query())] }
    else { en.iter().map(|q| format!("{} {q}", language.query())).collect() }
}

/// Separate sets keep the native snapshot format without Electron's id:/name: prefixes.
#[derive(Clone, Default)]
pub struct Exclusions {
    less_tracks: HashSet<String>,
    less_artists: HashSet<String>,
    tracks: HashSet<String>,
    artists: HashSet<String>,
}

pub(super) fn name_key(name: &str) -> String {
    let normalized = icu_normalizer::ComposingNormalizer::new_nfc().normalize(name);
    oryva_core::player_state::Preferences::recommendation_artist_key(&normalized)
}

pub fn primary(track: &Track) -> &str {
    track.artist_list.as_ref().and_then(|list| list.first())
        .map(|credit| credit.name.trim()).filter(|name| !name.is_empty())
        .unwrap_or_else(|| track.artists.split(',').next().unwrap_or_default().trim())
}

impl Exclusions {
    pub fn from_preferences(prefs: &oryva_core::player_state::Preferences) -> Self {
        Self {
            tracks: prefs.hidden_recommendation_tracks.clone(),
            artists: prefs.hidden_recommendation_artists.iter().map(|name| name_key(name)).collect(),
            less_tracks: prefs.less_recommendation_tracks.iter().map(|id| track_key(id).to_owned()).collect(),
            less_artists: prefs.less_recommendation_artists.iter().map(|name| name_key(name)).collect(),
        }
    }

    pub fn save_hidden(&self, prefs: &mut oryva_core::player_state::Preferences) {
        prefs.hidden_recommendation_tracks.clone_from(&self.tracks);
        prefs.hidden_recommendation_artists.clone_from(&self.artists);
    }

    pub fn track_hidden(&self, track: &Track) -> bool {
        self.tracks.contains(&track.id) || (!self.tracks.is_empty()
            && oryva_platform::catalog::youtube_video_id(&track.id).is_some_and(|id|
                self.tracks.contains(id) || self.tracks.contains(&format!("yt:{id}"))
                    || self.tracks.contains(&format!("youtube:{id}"))))
    }

    pub fn artist_hidden(&self, track: &Track) -> bool {
        !self.artists.is_empty() && self.artists.contains(&name_key(primary(track)))
    }

    /// Returns the new hidden state.
    pub fn toggle_track(&mut self, track: &Track) -> bool {
        if track.id.trim().is_empty() { return false; }
        if self.track_hidden(track) {
            self.tracks.retain(|id| track_key(id) != track_key(&track.id));
            false
        } else { self.tracks.insert(track.id.clone()) }
    }

    pub fn toggle_artist(&mut self, track: &Track) -> bool {
        let name = primary(track);
        if name.is_empty() { return false; }
        let key = name_key(name);
        !self.artists.remove(&key) && self.artists.insert(key)
    }

    pub fn allows(&self, track: &Track) -> bool {
        if self.track_hidden(track) { return false; }
        if self.artists.is_empty() { return true; }
        if let Some(list) = &track.artist_list && !list.is_empty() {
            return !list.iter().any(|credit| self.artists.contains(&name_key(&credit.name)));
        }
        !track.artists.split(',').any(|name| self.artists.contains(&name_key(name)))
    }
}

#[derive(Clone, Default)]
struct Feedback {
    exclusions: Exclusions,
    played: HashMap<String, Arc<Track>>,
    skipped: HashSet<String>,
    liked: Arc<HashSet<String>>,
    liked_tracks: Arc<Vec<Track>>,
    likes_synced: bool,
}

impl Feedback {
    fn record(&mut self, track: Arc<Track>, position_ms: f64, duration_ms: f64, backwards: bool) {
        if !vibe_taste::is_vibe_track(&track) { return; }
        let id = track_key(&track.id);
        // Original Oryva: leaving within 25 seconds, but not within the
        // last 5 seconds, is a negative vote; going backwards isn't.
        if !backwards && position_ms < 25_000.0
            && (duration_ms <= 0.0 || position_ms < duration_ms - 5_000.0) {
            self.skipped.insert(id.into());
        }
        self.played.insert(id.into(), track);
    }

    fn signals(&self) -> (Vec<Track>, Vec<Track>) {
        let liked = self.played.values().filter(|track| self.liked.contains(track_key(&track.id)))
            .map(|t| (**t).clone()).collect();
        let skipped = self.skipped.iter().filter(|id| !self.liked.contains(*id))
            .filter_map(|id| self.played.get(id).map(|t| (**t).clone())).collect();
        (liked, skipped)
    }

    fn allows(&self, track: &Track) -> bool {
        self.exclusions.allows(track) && !self.skipped.contains(track_key(&track.id))
    }

    fn taste(&self, history: &[Track]) -> Taste {
        let liked: Vec<_> = self.liked_tracks.iter().filter(|t| self.exclusions.allows(t)).cloned().collect();
        let history: Vec<_> = history.iter().filter(|t| self.exclusions.allows(t)).cloned().collect();
        let (mut positive, negative) = self.signals();
        positive.retain(|t| self.exclusions.allows(t));
        let mut taste = Taste::build(&liked, &history, &positive, &negative);
        taste.include_library(&self.liked);
        taste.downrank(&self.exclusions.less_tracks, &self.exclusions.less_artists);
        taste
    }
}

#[derive(Clone)]
pub struct Profile {
    pub artist: Option<String>,
    feedback: Arc<Mutex<Feedback>>,
    history: Arc<Vec<Track>>,
    popular: Arc<Vec<Track>>,
    pub character: Character,
    pub mood: Mood,
    pub language: Language,
    language_cache: Arc<Cache>,
    memory: Arc<Memory>,
    account: Option<(String, mpsc::Sender<crate::account::Command>)>,
}

impl Profile {
    pub fn set_exclusions(&self, exclusions: Exclusions) {
        if let Ok(mut feedback) = self.feedback.lock() {
            feedback.exclusions = exclusions;
        }
    }

    pub fn cancellation(&self) -> Arc<AtomicBool> { self.language_cache.cancelled.clone() }
    pub fn unavailable(&self) -> bool { self.language_cache.unavailable.load(Ordering::Relaxed) }

    pub fn initial_batch(&self, catalog: &impl Sources, exclude: &HashSet<String>) -> Vec<Track> {
        self.batch(catalog, exclude, true)
    }

    pub fn new(liked: Vec<Track>, history: Vec<Track>, popular: Vec<Track>, character: Character, mood: Mood, language: Language) -> Self {
        let liked: Vec<_> = liked.into_iter().filter(vibe_taste::is_signal).take(300).collect();
        let history = Arc::new(history.into_iter().filter(vibe_taste::is_signal).take(200).collect());
        let popular = Arc::new(popular.into_iter().filter(is_vibe_track).take(40).collect());
        let feedback = Feedback { liked: Arc::new(liked.iter().map(|track| track_key(&track.id).into()).collect()),
            liked_tracks: Arc::new(liked), ..Default::default() };
        let memory = Arc::new(Memory::default());
        let language_cache = Arc::new(Cache { store: memory.languages.clone(), ..Default::default() });
        Self { feedback: Arc::new(Mutex::new(feedback)), history, popular, character, mood, language, language_cache, memory, account: None, artist: None }
    }

    pub fn with_account(mut self, memory: Arc<Memory>, account: Option<(String, mpsc::Sender<crate::account::Command>)>) -> Self {
        self.language_cache = Arc::new(Cache { store: memory.languages.clone(), ..Default::default() });
        self.memory = memory;
        self.account = account;
        self
    }

    fn cancelled(&self) -> bool { self.language_cache.cancelled.load(Ordering::Relaxed) }

    pub fn belongs_to(&self, memory: &Arc<Memory>) -> bool { Arc::ptr_eq(&self.memory, memory) }

    pub fn cancel(&self) {
        self.language_cache.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn record_departure(&self, track: Arc<Track>, position_ms: f64, duration_ms: f64, backwards: bool) {
        if let Ok(mut feedback) = self.feedback.lock() {
            feedback.record(track, position_ms, duration_ms, backwards);
        }
    }

    pub fn update_likes(&self, ids: &HashSet<String>, tracks: Vec<Track>) {
        if let Ok(mut feedback) = self.feedback.lock() {
            feedback.liked = Arc::new(ids.iter().map(|id| track_key(id).to_owned()).collect());
            feedback.liked_tracks = Arc::new(tracks.into_iter().filter(vibe_taste::is_signal).take(300).collect());
            feedback.likes_synced = true;
        }
    }

    fn signals(&self, first: bool, fallback: bool) -> Option<Arc<Signals>> {
        let (owner, commands) = self.account.as_ref()?;
        // The authenticated player resolver uses this same worker. Never put
        // history requests in front of it when Home can start the station.
        if first && fallback { return None; }
        let budget = if first { 1500 } else { 5000 };
        self.memory.signals(owner, commands, Duration::from_millis(budget), &self.language_cache.cancelled)
    }

    pub fn playback_started(&self) {
        if !self.cancelled() && let Some((owner, commands)) = &self.account {
            self.memory.prefetch(owner, commands);
        }
    }

    fn pools(&self, catalog: &impl Sources, cold: bool, first: bool) -> (Vec<Track>, Vec<Track>) {
        if self.mood == Mood::Any && self.language.any() && self.character != Character::Popular && !cold {
            return (Vec::new(), Vec::new());
        }
        let deadline = Instant::now() + Duration::from_millis(4500);
        // Mood takes precedence. Keep the instrumental pool independent: a
        // mood search alone often returns nothing but vocal recordings.
        let instrumental = self.language.instrumental();
        let supplement = !first && self.character == Character::Popular
            && (self.mood != Mood::Any || instrumental);
        std::thread::scope(|scope| {
            let extra = supplement.then(|| scope.spawn(|| {
                let language = if instrumental { Language::default() } else { self.language };
                self.mood_pool(catalog, Mood::Any, language, deadline)
            }));
            let mut main = self.mood_pool(catalog, self.mood, self.language, deadline);
            if instrumental && self.mood != Mood::Any && !self.cancelled()
                && main.iter().filter(|t| crate::vibe_language::title_fallback(&t.title, &t.artists, self.language))
                    .take(3).count() < 3 {
                main.extend(self.mood_pool(catalog, Mood::Any, self.language, deadline));
            }
            (main, extra.and_then(|worker| worker.join().ok()).unwrap_or_default())
        })
    }

    /// Fetch on the worker. Only public seed IDs reach the catalog; account
    /// history and feedback remain in the local taste and exclusion sets.
    pub fn batch(&self, catalog: &impl Sources, exclude: &HashSet<String>, first: bool) -> Vec<Track> {
        if self.cancelled() { return Vec::new(); }
        let started = Instant::now();
        let fallback = !self.history.is_empty() || self.feedback.lock().is_ok_and(|f| !f.liked_tracks.is_empty());
        let signals = self.signals(first, fallback);
        if self.cancelled() { return Vec::new(); }
        let Ok(mut feedback) = self.feedback.lock().map(|f| f.clone()) else { return Vec::new() };
        if !feedback.likes_synced && feedback.liked_tracks.is_empty() && let Some(snapshot) = &signals {
            feedback.liked_tracks = Arc::new(snapshot.liked.clone());
            feedback.liked = Arc::new(snapshot.liked.iter().map(|t| track_key(&t.id).to_owned()).collect());
        }
        let history = signals.as_ref().map(|s| &s.history).filter(|v| !v.is_empty()).unwrap_or(&self.history);
        let taste = feedback.taste(history);
        let mut excluded: HashSet<_> = exclude.iter().map(|id| track_key(id).to_owned()).collect();
        excluded.extend(feedback.played.keys().cloned());
        let popular: Vec<_> = self.popular.iter().filter(|t| feedback.allows(t)).cloned().collect();
        let pools_at = Instant::now();
        let (mut pool, extra) = if let Some(artist) = &self.artist {
            let key = name_key(artist);
            if key.is_empty() { return Vec::new(); }
            let Ok(mut songs) = catalog.pool(artist, false, Instant::now() + Duration::from_secs(4)) else {
                self.language_cache.unavailable.store(true, Ordering::Relaxed);
                return Vec::new();
            };
            songs.retain(|t| is_vibe_track(t) && if let Some(list) = &t.artist_list && !list.is_empty() {
                list.iter().any(|credit| name_key(&credit.name) == key)
            } else {
                t.artists.split(',').any(|name| name_key(name) == key)
            });
            (songs, Vec::new())
        } else {
            self.pools(catalog, !taste.has_seeds() && popular.is_empty(), first)
        };
        if self.cancelled() { return Vec::new(); }
        pool.retain(|t| feedback.allows(t));
        let pool_ids: HashSet<_> = pool.iter().map(|track| track_key(&track.id).to_owned()).collect();
        let radio_at = Instant::now();
        let mut rng = fastrand::Rng::new();
        let mut avoid = self.memory.recent();
        let seeds = if self.artist.is_some() {
            rng.shuffle(&mut pool);
            pool.iter().take(4).cloned().collect()
        } else {
            taste.seeds(if pool.is_empty() { &popular } else { &pool }, !pool.is_empty(),
                !self.language.any(), &avoid, &mut rng)
        };
        let fits = |t: &Track| feedback.allows(t) && !excluded.contains(track_key(&t.id))
            && (self.character != Character::Unfamiliar || taste.unfamiliar(t));
        let mut candidates = Vec::new();
        if self.artist.is_some() || !first || pool.is_empty() {
            candidates = self.radio(catalog, &seeds, Duration::from_secs(if first { 3 } else { 7 }), fits, &taste);
            candidates.extend(extra.into_iter().filter(&fits).take(30));
        }
        if self.cancelled() { return Vec::new(); }
        self.memory.remember(&seeds);
        candidates.extend(pool.iter().filter(|t| fits(t)).cloned());
        if self.artist.is_none() && candidates.is_empty() && self.mood == Mood::Any && self.language.any()
            && self.character != Character::Unfamiliar {
            // A failed radio must not replace personal music with random charts.
            candidates.extend(feedback.liked_tracks.iter().chain(history)
                .filter(|t| is_vibe_track(t) && fits(t)).cloned());
            if !taste.has_seeds() { candidates.extend(popular.into_iter().filter(&fits)); }
        }
        if self.artist.is_none() && self.character == Character::Favorite {
            let mut favorites: Vec<_> = feedback.liked_tracks.iter()
                .filter(|t| is_vibe_track(t) && fits(t) && !pool_ids.contains(track_key(&t.id))).collect();
            rng.shuffle(&mut favorites);
            candidates.extend(favorites.into_iter().take(30).cloned());
        }
        let filter_at = Instant::now();
        let mut seen = HashSet::new();
        candidates.retain(|t| is_vibe_track(t) && seen.insert(track_key(&t.id).to_owned()));
        let before_filter = candidates.len();
        if !self.language.any() {
            let deadline = filter_at + Duration::from_millis(if first { 1500 } else { 16_000 });
            let budget = |seconds| deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(seconds));
            let cache = &self.language_cache;
            let liked: Vec<_> = feedback.liked_tracks.iter().filter(|t| feedback.allows(t) && is_vibe_track(t)).cloned().collect();
            cache.lookup(&candidates, self.language, budget(7), first);
            let matches = cache.matching(&candidates, self.language, &liked, &pool_ids, &excluded, false);
            if self.artist.is_none() && !first && matches.len() < 12 && !self.cancelled() && Instant::now() < deadline {
                // Grow a sparse refill from songs known to match the language.
                // All lyric lookups and the second radio share the same 16 s.
                let mut sample: Vec<_> = liked.iter().chain(&pool).cloned().collect();
                rng.shuffle(&mut sample);
                sample.truncate(160);
                cache.lookup(&sample, self.language, budget(4), false);
                let matching = cache.matching(&sample, self.language, &liked, &pool_ids, &HashSet::new(), false);
                let weighted = matching.iter().map(|t|
                    (t, if pool_ids.contains(track_key(&t.id)) { 2. } else { 1. })).collect();
                avoid.extend(seeds.iter().map(|t| track_key(&t.id).to_owned()));
                let more_seeds = vibe_taste::pick_weighted(weighted, 4, &avoid, &mut rng);
                let more = self.radio(catalog, &more_seeds, budget(4), fits, &taste);
                cache.lookup(&more, self.language, budget(5), false);
                candidates.extend(more_seeds.into_iter().filter(&fits));
                candidates.extend(more);
            }
            candidates = cache.matching(&candidates, self.language, &liked, &pool_ids, &excluded, true);
        }
        if self.cancelled() { return Vec::new(); }
        // Recheck the latest likes, skips and hidden credits after network I/O.
        let Ok(latest) = self.feedback.lock().map(|f| f.clone()) else { return Vec::new() };
        candidates.retain(|t| latest.allows(t) && !latest.played.contains_key(track_key(&t.id)));
        let taste = if first && !latest.likes_synced { taste } else { latest.taste(history) };
        let eligible = candidates.len();
        let share = self.character.familiar_share(self.mood, !self.language.any());
        let mut selected = taste.select(candidates, self.character, BATCH, &excluded, &pool_ids, share, &mut rng);
        if first && self.character == Character::Default { taste.personalize_start(&mut selected); }
        playback_debug(format_args!(
            "stage=vibe_batch run={} signals_ms={} pools_ms={} radio_ms={} filter_pick_ms={} seeds={} candidates={} eligible={} selected={} partial_errors={} elapsed_ms={}",
            if first { "start" } else { "refill" }, (pools_at - started).as_millis(),
            (radio_at - pools_at).as_millis(), (filter_at - radio_at).as_millis(), filter_at.elapsed().as_millis(),
            seeds.len(), before_filter, eligible, selected.len(), self.unavailable(), started.elapsed().as_millis()));
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oryva_platform::catalog::Catalog;

    pub(super) fn synthetic(id: &str, artists: &str) -> Track {
        Track { id: id.into(), title: id.into(), artists: artists.into(), duration_ms: 180_000.0,
            music_video_type: Some("MUSIC_VIDEO_TYPE_ATV".into()), ..Default::default() }
    }

    #[test]
    fn artist_vote_matches_normalized_secondary_credits_and_can_be_reversed() {
        let mut hidden = Exclusions::default();
        let artist = synthetic("a", "Café   Club, Guest");
        let mut duet = synthetic("duet", "Guest, Cafe\u{301} CLUB");
        assert!(hidden.toggle_artist(&artist));
        assert!(hidden.artist_hidden(&artist));
        assert!(!hidden.artist_hidden(&duet));
        assert!(!hidden.allows(&duet));
        duet.artists = "Guest".into();
        duet.artist_list = Some(["Guest", "CAFÉ Club"].map(|name|
            oryva_core::client_track::ArtistCredit { id: None, name: name.into() }).to_vec());
        assert!(!hidden.allows(&duet));
        assert!(!hidden.toggle_artist(&artist));
        assert!(hidden.allows(&duet));
    }

    #[test]
    fn cold_favorite_and_unfamiliar_can_start_from_the_popular_pool() {
        let catalog = Catalog::new().unwrap();
        for character in [Character::Favorite, Character::Unfamiliar] {
            let profile = Profile::new(vec![], vec![], vec![], character, Mood::Any, Language::default());
            profile.memory.cache_pool(profile.mood, profile.language, &[synthetic("hit", "A")]);
            let batch = profile.initial_batch(&catalog, &HashSet::new());
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].id, "hit");
        }
    }

    #[test]
    fn favorite_mood_blends_each_profiles_own_likes_with_the_same_fresh_pool() {
        let catalog = Catalog::new().unwrap();
        let pool: Vec<_> = (0..20).map(|i| synthetic(&format!("fresh{i}"), &format!("New {i}"))).collect();
        for owner in ["alpha", "beta"] {
            let likes: Vec<_> = (0..14).map(|i| synthetic(&format!("{owner}{i}"), &format!("Liked {i}"))).collect();
            let profile = Profile::new(likes.clone(), vec![], vec![], Character::Favorite, Mood::Happy, Language::default());
            profile.memory.cache_pool(profile.mood, profile.language, &pool);
            let mut hidden = Exclusions::default();
            hidden.toggle_track(&likes[0]);
            profile.set_exclusions(hidden);
            let batch = profile.initial_batch(&catalog, &HashSet::from([likes[1].id.clone()]));
            assert_eq!(batch.len(), 20);
            assert_eq!(batch.iter().filter(|t| t.id.starts_with(owner)).count(), 12);
            assert!(batch.iter().all(|t| t.id != likes[0].id && t.id != likes[1].id));
        }
    }

    #[test]
    fn cached_mood_and_favorite_refills_share_votes_only_with_their_own_profile() {
        let songs = vec![synthetic("one", "A"), synthetic("two", "B"), synthetic("three", "C")];
        let profile = || {
            let p = Profile::new(songs.clone(), vec![], vec![], Character::Favorite, Mood::Happy, Language::default());
            p.memory.cache_pool(p.mood, p.language, &songs);
            p
        };
        let a = profile();
        let worker = a.clone();
        let b = profile();
        let mut hidden = Exclusions::default();
        assert!(hidden.toggle_track(&songs[0]));
        assert!(hidden.toggle_artist(&songs[1]));
        a.set_exclusions(hidden.clone());
        let catalog = Catalog::new().unwrap();
        let batch = |p: &Profile| p.initial_batch(&catalog, &HashSet::new());
        let filtered = batch(&worker);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "three");
        assert_eq!(batch(&b).len(), 3);
        assert!(!hidden.toggle_track(&songs[0]));
        a.set_exclusions(hidden);
        assert_eq!(batch(&worker).len(), 2);
    }

    #[test]
    #[ignore = "read-only public catalog and LRCLIB metadata; no audio or account"]
    fn public_instrumental_cold_start() {
        let catalog = Catalog::new().unwrap();
        let profile = Profile::new(vec![], vec![], vec![], Character::Default, Mood::Any, Language::from_key("instrumental"));
        let start = Instant::now();
        let tracks = profile.initial_batch(&catalog, &HashSet::new());
        eprintln!("instrumental cold start: tracks={} elapsed_ms={} partial_errors={}",
            tracks.len(), start.elapsed().as_millis(), profile.unavailable());
        assert!(!tracks.is_empty());
        assert!(tracks.iter().all(vibe_taste::is_vibe_track));
        assert_eq!(tracks.iter().map(|t| &t.id).collect::<HashSet<_>>().len(), tracks.len());
    }

    #[test]
    fn original_early_skip_and_confirmed_like_feedback() {
        let song = |id: &str| Track { id: id.into(), title: id.into(), artists: "Artist".into(),
            duration_ms: 180_000.0, music_video_type: Some("MUSIC_VIDEO_TYPE_ATV".into()), ..Default::default() };
        let mut feedback = Feedback::default();
        feedback.record(Arc::new(song("early")), 12_000.0, 180_000.0, false);
        feedback.record(Arc::new(song("back")), 1_000.0, 180_000.0, true);
        feedback.record(Arc::new(song("done")), 19_000.0, 20_000.0, false);
        feedback.record(Arc::new(song("liked")), 10_000.0, 180_000.0, false);
        Arc::make_mut(&mut feedback.liked).insert("liked".into());
        let (liked, skipped) = feedback.signals();
        assert_eq!(feedback.played.len(), 4);
        assert_eq!(liked.iter().map(|track| track.id.as_str()).collect::<Vec<_>>(), ["liked"]);
        assert_eq!(skipped.iter().map(|track| track.id.as_str()).collect::<Vec<_>>(), ["early"]);
    }
    #[test]
    fn language_and_mood_queries_preserve_original_pools() {
        assert_eq!(pool_queries(Character::Default, Mood::Calm, Language::from_key("russian"))[0], "спокойная русская музыка");
        assert_eq!(pool_queries(Character::Default, Mood::Any, Language::from_key("hi")).len(), 7);
        assert!(pool_queries(Character::Default, Mood::Any, Language::from_key("instrumental")).contains(&"instrumental music".into()));
        assert!(pool_queries(Character::Default, Mood::Any, Language::default()).is_empty());
    }
}
