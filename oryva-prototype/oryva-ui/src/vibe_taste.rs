//! Pure My Vibe taste and selection, derived from the Electron vibeTaste contract.
use std::collections::{HashMap, HashSet};
use oryva_core::client_track::Track;
pub use oryva_core::vibe::is_vibe_track;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Character {
    #[default]
    Default,
    Favorite,
    Unfamiliar,
    Popular,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Mood {
    #[default]
    Any,
    Energetic,
    Happy,
    Calm,
    Sad,
}
impl Mood {
    pub fn from_index(index: i32) -> Self {
        match index { 1 => Self::Energetic, 2 => Self::Happy, 3 => Self::Calm, 4 => Self::Sad, _ => Self::Any }
    }
    pub fn index(self) -> i32 { match self { Self::Any => 0, Self::Energetic => 1, Self::Happy => 2, Self::Calm => 3, Self::Sad => 4 } }
    fn key(self) -> &'static str { match self { Self::Any => "-", Self::Energetic => "energetic", Self::Happy => "happy", Self::Calm => "calm", Self::Sad => "sad" } }
    pub fn from_context(context: Option<&str>) -> Self {
        match context.and_then(|ctx| ctx.strip_prefix("radio:vibe:")).and_then(|ctx| ctx.split(':').nth(1)) {
            Some("energetic") => Self::Energetic, Some("happy") => Self::Happy, Some("calm") => Self::Calm, Some("sad") => Self::Sad, _ => Self::Any,
        }
    }
    pub fn queries(self) -> &'static [&'static str] {
        match self {
            Self::Any => &[],
            Self::Energetic => &["энергичная музыка", "workout hits"],
            Self::Happy => &["весёлые песни", "feel good hits"],
            Self::Calm => &["спокойная музыка", "chill vibes"],
            Self::Sad => &["грустные песни", "sad songs"],
        }
    }
}
impl Character {
    pub fn from_index(index: i32) -> Self {
        match index { 1 => Self::Favorite, 2 => Self::Unfamiliar, 3 => Self::Popular, _ => Self::Default }
    }
    pub fn index(self) -> i32 { match self { Self::Default => 0, Self::Favorite => 1, Self::Unfamiliar => 2, Self::Popular => 3 } }
    pub fn context(self, mood: Mood, language: crate::vibe_language::Language) -> String {
        let key = match self { Self::Default => "-", Self::Favorite => "favorite", Self::Unfamiliar => "unfamiliar", Self::Popular => "popular" };
        // A restart with identical settings is still a different radio wave.
        format!("radio:vibe:{key}:{}:{}:{:x}", mood.key(), language.key(), fastrand::u64(..))
    }
    pub fn from_context(context: Option<&str>) -> Option<Self> {
        let context = context?;
        if context == "my-vibe" { return Some(Self::Default); }
        match context.strip_prefix("radio:vibe:")?.split(':').next()? {
            "-" => Some(Self::Default), "favorite" => Some(Self::Favorite),
            "unfamiliar" => Some(Self::Unfamiliar), "popular" => Some(Self::Popular), _ => None,
        }
    }
    pub fn familiar_share(self, mood: Mood, language_filtered: bool) -> f64 {
        match self {
            Self::Favorite => 0.6,
            Self::Unfamiliar => 0.0,
            _ if language_filtered => 0.2,
            _ if mood != Mood::Any => 0.1,
            _ => 0.15,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Taste {
    less_tracks: HashSet<String>,
    artists: HashMap<String, f64>,
    known: HashSet<String>,
    recordings: HashSet<(String, String)>,
    seeds: Vec<(Track, f64)>,
}

pub fn artist_key(track: &Track) -> String {
    if let Some(name) = track.artist_list.as_ref().and_then(|list| list.first()).map(|credit| credit.name.trim()).filter(|name| !name.is_empty()) {
        return crate::vibe_session::name_key(name);
    }
    let lower = track.artists.trim().to_lowercase();
    let mut end = lower.len();
    for separator in [", ", " & ", " feat. ", " feat ", " ft. ", " ft ", " x "] {
        if let Some(index) = lower.find(separator) { end = end.min(index); }
    }
    crate::vibe_session::name_key(&lower[..end])
}

pub fn track_key(id: &str) -> &str {
    oryva_platform::catalog::youtube_video_id(id).unwrap_or(id)
}

/// A library snapshot may predate musicVideoType. Only use such a record
/// to find a typed Music queue; never return it as a recommended song.
pub fn is_signal(track: &Track) -> bool {
    is_vibe_track(track) || (track.music_video_type.is_none()
        && oryva_platform::catalog::youtube_video_id(&track.id).is_some()
        && oryva_core::vibe::usable_metadata(track))
}

pub fn recording_key(track: &Track) -> (String, String) {
    (artist_key(track), crate::vibe_session::name_key(&track.title))
}

/// The same draw is used for personal seeds, the three mood seeds, and the
/// supplementary language round. Recently used seeds carry a tenth of the weight.
pub fn pick_weighted(
    mut pool: Vec<(&Track, f64)>, count: usize, avoid: &HashSet<String>, rng: &mut fastrand::Rng,
) -> Vec<Track> {
    let mut seen = HashSet::new();
    pool.retain(|(track, _)| seen.insert(track_key(&track.id)));
    for (track, weight) in &mut pool {
        if avoid.contains(track_key(&track.id)) { *weight *= 0.1; }
    }
    let mut out = Vec::new();
    let mut artists = HashSet::new();
    while out.len() < count && !pool.is_empty() {
        let total: f64 = pool.iter().map(|(_, weight)| weight.max(0.0001)).sum();
        let mut r = rng.f64() * total;
        let index = pool.iter().position(|(_, weight)| {
            r -= weight.max(0.0001);
            r <= 0.0
        }).unwrap_or(pool.len() - 1);
        let (track, _) = pool.remove(index);
        let key = artist_key(track);
        if artists.contains(&key) && pool.iter().any(|(t, _)| !artists.contains(&artist_key(t))) { continue; }
        artists.insert(key);
        out.push(track.clone());
    }
    out
}

impl Taste {
    pub fn build(liked: &[Track], history: &[Track], session_liked: &[Track], session_skipped: &[Track]) -> Self {
        let mut taste = Self::default();
        let mut positions = HashMap::<String, usize>::new();
        let mut bump = |taste: &mut Self, track: &Track, weight: f64| {
            if track.id.is_empty() { return; }
            let id = track_key(&track.id);
            taste.known.insert(id.into());
            taste.recordings.insert(recording_key(track));
            let artist = artist_key(track);
            if !artist.is_empty() && artist != "unknown" { *taste.artists.entry(artist).or_default() += weight; }
            if let Some(&index) = positions.get(id) {
                let (seed, total) = &mut taste.seeds[index];
                *total += weight;
                if seed.music_video_type.is_none() && track.music_video_type.is_some() { seed.clone_from(track); }
            }
            else {
                positions.insert(id.into(), taste.seeds.len());
                taste.seeds.push((track.clone(), weight));
            }
        };
        for (i, track) in liked.iter().take(300).enumerate() { bump(&mut taste, track, 3.0 * (1.0 - i as f64 / 600.0)); }
        for (i, track) in history.iter().take(200).enumerate() { bump(&mut taste, track, 3.0 * (-(i as f64) / 60.0).exp()); }
        for track in session_liked { bump(&mut taste, track, 6.0); }
        for track in session_skipped {
            let id = track_key(&track.id);
            taste.known.insert(id.into());
            let artist = artist_key(track);
            if !artist.is_empty() { *taste.artists.entry(artist).or_default() -= 2.0; }
            if let Some(&index) = positions.get(id) { taste.seeds[index].1 = 0.0; }
        }
        taste.seeds.retain(|(_, weight)| *weight > 0.0);
        taste.seeds.sort_by(|a, b| b.1.total_cmp(&a.1));
        // Electron's affinity() uses the same denominator for likes and skips.
        let top = taste.artists.values().copied().fold(1.0, f64::max);
        for weight in taste.artists.values_mut() {
            *weight = (*weight / top).clamp(-1., 1.);
        }
        taste
    }

    pub fn downrank(&mut self, tracks: &HashSet<String>, artists: &HashSet<String>) {
        self.less_tracks.clone_from(tracks);
        for artist in artists { self.artists.insert(artist.clone(), -1.0); }
        self.seeds.retain(|(t, _)| !tracks.contains(track_key(&t.id)));
        for (track, weight) in &mut self.seeds {
            if artists.contains(&artist_key(track)) { *weight *= 0.1; }
        }
    }

    pub fn affinity(&self, track: &Track) -> f64 {
        self.artists.get(&artist_key(track)).copied().unwrap_or_default()
    }

    pub fn has_seeds(&self) -> bool { !self.seeds.is_empty() }

    pub fn personalize_start(&self, tracks: &mut [Track]) {
        // Keep discovery and exclusions intact, but open with three distinct familiar artists.
        let mut used = HashSet::new();
        for i in 0..tracks.len().min(3) {
            let Some((offset, artist, _)) = tracks[i..].iter().enumerate().filter_map(|(j, t)| {
                let artist = artist_key(t);
                let score = *self.artists.get(&artist)?;
                (score > 0. && !used.contains(&artist) && !self.less_tracks.contains(track_key(&t.id)))
                    .then_some((j, artist, score))
            }).max_by(|a, b| a.2.total_cmp(&b.2)) else { break };
            used.insert(artist);
            tracks[i..=i + offset].rotate_right(1);
        }
    }

    pub fn include_library(&mut self, ids: &HashSet<String>) {
        self.known.extend(ids.iter().cloned());
    }

    pub fn familiar(&self, track: &Track) -> bool {
        self.known.contains(track_key(&track.id)) || self.recordings.contains(&recording_key(track))
    }

    pub fn unfamiliar(&self, track: &Track) -> bool {
        !self.familiar(track) && self.affinity(track) <= 0.0
    }

    pub fn seeds(&self, source: &[Track], from_pool: bool, language: bool, avoid: &HashSet<String>, rng: &mut fastrand::Rng) -> Vec<Track> {
        let pool: Vec<_> = if from_pool || self.seeds.is_empty() {
            source.iter().filter(|t| is_vibe_track(t) && !self.less_tracks.contains(track_key(&t.id)))
                .map(|track| (track, if from_pool { 0.25 + 4.0 * self.affinity(track).max(0.0) } else { 1.0 }))
                .collect()
        } else {
            self.seeds.iter().take(250).map(|(t, w)| (t, *w)).collect()
        };
        let mut out = if from_pool {
            let personal: HashSet<_> = self.seeds.iter().map(|(track, _)| track_key(&track.id)).collect();
            let matches: Vec<_> = pool.iter().filter(|(t, _)| personal.contains(track_key(&t.id))
                && !avoid.contains(track_key(&t.id)) && self.affinity(t) > 0.0).map(|(t, _)| (*t, 1.)).collect();
            let mut reserved = pick_weighted(matches, 1, avoid, rng);
            let remaining = pool.iter().copied().filter(|(t, _)| reserved.first().is_none_or(|s| s.id != t.id)).collect();
            let mut three = pick_weighted(remaining, 3, avoid, rng);
            three.append(&mut reserved);
            three
        } else {
            pick_weighted(pool.clone(), 4, avoid, rng)
        };
        if language && out.len() < 6 {
            let more = pool.into_iter().filter(|(t, _)| !out.iter().any(|seed| seed.id == t.id))
                .map(|(t, _)| (t, 1.)).collect();
            out.extend(pick_weighted(more, 6 - out.len(), avoid, rng));
        }
        out
    }

    pub fn select(&self, candidates: Vec<Track>, character: Character, count: usize, exclude: &HashSet<String>, mood_ids: &HashSet<String>, familiar_share: f64, rng: &mut fastrand::Rng) -> Vec<Track> {
        let mut seen = HashSet::new();
        let mut recordings = HashSet::new();
        let mut fresh = Vec::new();
        let mut familiar = Vec::new();
        for track in candidates {
            let id = track_key(&track.id);
            if !is_vibe_track(&track) || exclude.contains(id) || !seen.insert(id.to_owned())
                || !recordings.insert(recording_key(&track)) { continue; }
            let artist = artist_key(&track);
            let affinity = self.artists.get(&artist).copied().unwrap_or_default();
            let known = self.familiar(&track);
            if character == Character::Unfamiliar && (known || affinity > 0.0) { continue; }
            let score = affinity * 0.6 - (if self.less_tracks.contains(id) { 2.0 } else { 0.0 }) + (if mood_ids.contains(id) { 0.8 } else { 0.0 }) + rng.f64() * 0.7;
            let pool = if known { &mut familiar } else { &mut fresh };
            pool.push((track, score, artist));
        }
        fresh.sort_by(|a, b| b.1.total_cmp(&a.1));
        familiar.sort_by(|a, b| b.1.total_cmp(&a.1));
        let slots = ((count as f64 * familiar_share).round() as usize).min(familiar.len());
        // selectFresh fixes the membership before spreading artists. A lower
        // ranked song cannot displace a pick just to break a run.
        fresh.truncate(count - slots);
        // Keep a short personal fallback if radio is offline. A sparse response
        // must not silently turn the default mix into an entire page of likes.
        let limit = if character == Character::Default {
            if fresh.is_empty() { slots.min(1) } else { slots.min(fresh.len() / 4) }
        } else { count - fresh.len() };
        fresh.extend(familiar.into_iter().take(limit));
        let mut out = Vec::with_capacity(fresh.len());
        let mut last = String::new();
        while !fresh.is_empty() {
            let index = fresh.iter().position(|t| t.2 != last).unwrap_or(0);
            let (mut track, _, artist) = fresh.remove(index);
            last = artist;
            track.queued_by_user = None;
            track.recommended = Some(true);
            out.push(track);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn song(id: &str, artist: &str) -> Track {
        Track { id: id.into(), title: id.into(), artists: artist.into(), duration_ms: 180_000.0,
            music_video_type: Some("MUSIC_VIDEO_TYPE_ATV".into()), ..Default::default() }
    }

    #[test]
    fn opening_uses_distinct_artists_from_likes_and_history() {
        let taste = Taste::build(&[song("like", "One")], &[song("recent", "Two")], &[], &[]);
        let mut songs = [song("a", "New"), song("b", "One"), song("c", "One"), song("d", "Two")];
        taste.personalize_start(&mut songs);
        assert_ne!(songs[0].artists, songs[1].artists);
        assert_eq!(songs[2].id, "a");
    }

    #[test]
    fn explicit_votes_demote_without_hiding_and_preserve_unrelated_seeds() {
        let a = song("a", "One");
        let b = song("b", "Two");
        let c = song("c", "Three");
        let mut taste = Taste::build(&[a.clone(), b.clone(), c.clone()], &[], &[], &[]);
        taste.downrank(&HashSet::from([a.id.clone()]), &HashSet::from([artist_key(&b)]));
        assert_eq!(taste.affinity(&b), -1.0);
        assert!(!taste.seeds.iter().any(|(t, _)| t.id == a.id));
        assert!(taste.seeds.iter().any(|(t, _)| t.id == c.id));
        // Check the ordering of all three known recordings in the favorites mix.
        let ranked = taste.select(vec![a,b,c], Character::Favorite, 3, &HashSet::new(), &HashSet::new(), 0.6, &mut fastrand::Rng::with_seed(19));
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].id, "c");
        assert_eq!(ranked[2].id, "a");
    }

    #[test]
    fn history_repeats_and_session_votes_change_taste() {
        let a = song("a", "One");
        let b = song("b", "Two");
        let taste = Taste::build(&[a.clone()], &[b.clone(), b.clone()], &[], &[a.clone()]);
        assert!(taste.affinity(&b) > taste.affinity(&a));
        assert!(taste.known.contains("a"));
        assert!(!taste.seeds.iter().any(|(t, _)| t.id == "a"));
    }

    #[test]
    fn sparse_radio_caps_library_tracks_including_other_uploads_and_old_likes() {
        let liked = song("original", "Artist");
        let mut taste = Taste::build(&[liked.clone()], &[], &[], &[]);
        let mut copy = liked;
        copy.id = "reupload".into();
        let mut songs = vec![copy];
        songs.extend((0..20).map(|i| song(&format!("old{i}"), "Artist")));
        taste.include_library(&songs[1..].iter().map(|t| t.id.clone()).collect());
        let select = |songs| taste.select(songs, Character::Default, 20, &HashSet::new(),
            &HashSet::new(), 0.15, &mut fastrand::Rng::with_seed(5));
        assert_eq!(select(songs.clone()).len(), 1);
        songs.extend((0..5).map(|i| song(&format!("new{i}"), "Artist")));
        let batch = select(songs);
        assert_eq!(batch.len(), 6);
        assert_eq!(batch.iter().filter(|t| t.id.starts_with("new")).count(), 5);
    }

    #[test]
    fn fresh_selection_dedupes_rejects_videos_and_limits_familiar() {
        let liked: Vec<_> = (0..10).map(|i| song(&format!("old{i}"), "Known")).collect();
        let taste = Taste::build(&liked, &[], &[], &[]);
        let mut candidates = liked.clone();
        candidates.extend((0..30).map(|i| song(&format!("new{i}"), "Other")));
        candidates.push(song("new0", "Other"));
        let mut video = song("video", "Unknown");
        video.music_video_type = Some("MUSIC_VIDEO_TYPE_OMV".into());
        candidates.push(video);
        let excluded = HashSet::from(["new1".into()]);
        let mut rng = fastrand::Rng::with_seed(42);
        let batch = taste.select(candidates.clone(), Character::Default, 20, &excluded, &HashSet::new(), 0.15, &mut rng);
        assert_eq!(batch.len(), 20);
        assert_eq!(batch.iter().filter(|track| taste.known.contains(&track.id)).count(), 3);
        assert_eq!(batch.iter().map(|track| &track.id).collect::<HashSet<_>>().len(), 20);
        assert!(batch.iter().all(|track| track.id != "video" && track.id != "new1" && track.recommended == Some(true)));
        let unseen = taste.select(candidates, Character::Unfamiliar, 20, &excluded, &HashSet::new(), 0., &mut rng);
        assert!(unseen.iter().all(|track| taste.affinity(track) <= 0.0 && !taste.known.contains(&track.id)));
    }

    #[test]
    fn skips_use_the_same_artist_scale_as_likes_in_electron() {
        let likes = vec![song("favorite", "Favorite"); 200];
        let taste = Taste::build(&likes, &[], &[], &[song("skip", "Skipped")]);
        let affinity = taste.affinity(&song("other", "Skipped"));
        assert!(affinity < taste.affinity(&song("new", "Neutral")));
        assert!((affinity - (-2.0 / 500.5)).abs() < 1e-10);
    }

    #[test]
    fn spread_only_reorders_the_selected_tracks_like_electron() {
        let taste = Taste::build(&[song("like", "A")], &[], &[], &[]);
        let candidates = vec![song("a1", "A"), song("a2", "A"), song("a3", "A"), song("b", "B")];
        let mood = HashSet::from(["a1".into(), "a2".into(), "a3".into()]);
        let batch = taste.select(candidates.clone(), Character::Default, 3, &HashSet::new(), &mood,
            0.1, &mut fastrand::Rng::with_seed(33));
        assert!(batch.iter().all(|track| track.artists == "A"));
        let batch = taste.select(candidates, Character::Default, 4, &HashSet::new(), &mood,
            0.1, &mut fastrand::Rng::with_seed(33));
        assert_eq!(batch[1].id, "b");
    }

    #[test]
    fn mood_pool_is_preferred_over_equal_affinity_candidates() {
        let taste = Taste::default();
        let candidates = vec![song("plain", "A"), song("mood", "B")];
        let batch = taste.select(candidates, Character::Default, 1, &HashSet::new(),
            &HashSet::from(["mood".into()]), 0.1, &mut fastrand::Rng::with_seed(11));
        assert_eq!(batch[0].id, "mood");
    }

    #[test]
    fn mood_context_round_trip() {
        let context = Character::Favorite.context(Mood::Calm, crate::vibe_language::Language::from_key("english"));
        assert_eq!(Character::from_context(Some(&context)), Some(Character::Favorite));
        assert_eq!(Mood::from_context(Some(&context)), Mood::Calm);
        assert_eq!(Mood::from_context(Some("my-vibe")), Mood::Any);
    }

    #[test]
    fn pooled_seeds_keep_a_personal_match_without_reusing_a_recent_or_demoted_like() {
        let likes = vec![song("recent", "A"), song("less", "B"), song("match", "C")];
        let mut taste = Taste::build(&likes, &[], &[], &[]);
        taste.downrank(&HashSet::from(["less".into()]), &HashSet::new());
        let mut pool = likes;
        pool.extend((0..50).map(|i| song(&format!("new{i}"), &format!("Artist {i}"))));
        let avoid = HashSet::from(["recent".into()]);
        let mut rng = fastrand::Rng::with_seed(73);
        for _ in 0..20 {
            let seeds = taste.seeds(&pool, true, false, &avoid, &mut rng);
            assert!(seeds.iter().any(|t| t.id == "match"));
            assert!(seeds.iter().all(|t| t.id != "less"));
            assert_eq!(seeds.iter().map(|t| &t.id).collect::<HashSet<_>>().len(), 4);
        }
    }

    #[test]
    fn seeds_prefer_distinct_artists() {
        let songs = vec![song("a", "A"), song("b", "A"), song("c", "B"), song("d", "C"), song("e", "D")];
        let taste = Taste::build(&songs, &[], &[], &[]);
        let seeds = taste.seeds(&[], false, false, &HashSet::new(), &mut fastrand::Rng::with_seed(7));
        assert_eq!(seeds.len(), 4);
        assert_eq!(seeds.iter().map(artist_key).collect::<HashSet<_>>().len(), 4);
    }

    #[test]
    fn familiar_limits_match_electron_for_every_combination() {
        for (mood, language, ordinary) in [
            (Mood::Any, false, 0.15), (Mood::Calm, false, 0.1),
            (Mood::Any, true, 0.2), (Mood::Sad, true, 0.2),
        ] {
            assert_eq!(Character::Favorite.familiar_share(mood, language), 0.6);
            assert_eq!(Character::Unfamiliar.familiar_share(mood, language), 0.0);
            assert_eq!(Character::Popular.familiar_share(mood, language), ordinary);
            assert_eq!(Character::Default.familiar_share(mood, language), ordinary);
        }
    }

    #[test]
    fn language_samples_six_distinct_seeds_and_context_restarts_are_distinct() {
        let songs: Vec<_> = (0..20).map(|i| song(&format!("t{i}"), &format!("A{i}"))).collect();
        let mut rng = fastrand::Rng::with_seed(73);
        for (pool, size) in [(true, 3), (false, 4)] {
            let taste = if pool { Taste::default() } else { Taste::build(&songs, &[], &[], &[]) };
            assert_eq!(taste.seeds(&songs, pool, false, &HashSet::new(), &mut rng).len(), size);
            let seeds = taste.seeds(&songs, pool, true, &HashSet::new(), &mut rng);
            assert_eq!(seeds.iter().map(|t| &t.id).collect::<HashSet<_>>().len(), 6);
        }
        let start = || Character::Default.context(Mood::Calm, Default::default());
        assert_ne!(start(), start());
        assert_eq!(Character::from_context(Some("radio:vibe:-:-:-:native")), Some(Character::Default));
    }

    #[test]
    fn duplicate_releases_and_provider_aliases_do_not_repeat() {
        let mut a = song("fixture0001", "Café");
        a.queued_by_user = Some(true);
        let mut b = a.clone();
        b.id = "fixture0002".into();
        b.artists = " CAFE\u{301}".into();
        let mut alias = a.clone();
        alias.id = "yt:fixture0001".into();
        alias.title = "Translated name".into();
        let batch = Taste::default().select(vec![a, b, alias], Character::Default, 20,
            &HashSet::new(), &HashSet::new(), 0.15, &mut fastrand::Rng::with_seed(14));
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].queued_by_user, None);
    }
}
