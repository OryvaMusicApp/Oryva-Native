//! Opt-in, metadata-only checks. Build two artificial listeners from public
//! search results; never open a real profile, its history, vault or audio.
use super::*;
use oryva_platform::catalog::Catalog;

fn show(label: &str, profile: &Profile, started: Instant, batch: &[Track], known: &[Track]) {
    let ms = started.elapsed().as_millis();
    let familiar = batch.iter().filter(|t| known.iter().any(|s| track_key(&s.id) == track_key(&t.id))).count();
    let longest = batch.iter().map(|t| t.duration_ms as u64 / 1000).max().unwrap_or(0);
    eprintln!("VIBE_SAMPLE {label} elapsed_ms={ms} size={} familiar={familiar} longest_s={longest} partial_errors={}",
        batch.len(), profile.unavailable());
    let mut ids = HashSet::new();
    let mut recordings = HashSet::new();
    for (i, t) in batch.iter().enumerate() {
        let s = t.duration_ms as u64 / 1000;
        eprintln!("{:02} {} — {} ({}:{:02})", i + 1, t.artists, t.title, s / 60, s % 60);
        assert!(is_vibe_track(t) && t.recommended == Some(true));
        assert!(ids.insert(track_key(&t.id)));
        assert!(recordings.insert(vibe_taste::recording_key(t)));
    }
    assert!(!batch.is_empty() && batch.len() <= BATCH);
}

#[test]
#[ignore = "public Music metadata only; synthetic likes, history, skips and refills"]
fn public_vibe_profiles() {
    for (label, artists) in [
        ("rock", ["Кино", "Сплин"]),
        ("electronic", ["Daft Punk", "Kavinsky"]),
    ] {
        let source = Catalog::new().unwrap();
        let mut likes = Vec::new();
        for artist in artists {
            let key = name_key(artist);
            let songs = source.try_vibe_song_search(artist).unwrap();
            likes.extend(songs.into_iter().filter(|t| vibe_taste::artist_key(t) == key).take(3));
        }
        eprintln!("VIBE_SIGNALS {label} {:?}", likes.iter().map(|t| (&t.artists, &t.title)).collect::<Vec<_>>());
        assert!(likes.len() >= 2, "insufficient public metadata for {label}");
        let history = vec![likes[0].clone(), likes[1].clone(), likes[0].clone()];
        let profile = Profile::new(likes.clone(), history, vec![], Character::Default, Mood::Any, Language::default());
        // The metadata describing the simulated library is already loaded at
        // launch. Use a new HTTP client for the first click, then reuse it.
        let catalog = Catalog::new().unwrap();
        let start = Instant::now();
        let initial = profile.initial_batch(&catalog, &HashSet::new());
        show(&format!("{label}/start"), &profile, start, &initial, &likes);
        assert!(initial.len() >= 2 && initial.iter().any(|t| !likes.iter().any(|s| s.id == t.id)));
        let exclude = initial.iter().map(|t| t.id.clone()).collect::<HashSet<_>>();
        profile.record_departure(Arc::new(initial[0].clone()), 5_000., initial[0].duration_ms, false);
        likes.push(initial[1].clone());
        profile.update_likes(&likes.iter().map(|t| t.id.clone()).collect(), likes.clone());
        profile.record_departure(Arc::new(initial[1].clone()), 60_000., initial[1].duration_ms, false);
        let start = Instant::now();
        let refill = profile.batch(&catalog, &exclude, false);
        show(&format!("{label}/refill"), &profile, start, &refill, &likes);
        assert!(refill.iter().all(|t| !exclude.contains(&t.id)));
    }
}

#[test]
#[ignore = "public Music and LRCLIB metadata only; no account or audio"]
fn public_vibe_tags() {
    let catalog = Catalog::new().unwrap();
    let memory = Arc::new(Memory::default());
    for (label, character, mood, language) in [
        ("cold", Character::Default, Mood::Any, "-"),
        ("popular/cached", Character::Popular, Mood::Any, "-"),
        ("calm/ru", Character::Default, Mood::Calm, "russian"),
        ("instrumental", Character::Default, Mood::Any, "instrumental"),
        ("calm/instrumental", Character::Default, Mood::Calm, "instrumental"),
    ] {
        let profile = Profile::new(vec![], vec![], vec![], character, mood, Language::from_key(language))
            .with_account(memory.clone(), None);
        let start = Instant::now();
        let batch = profile.initial_batch(&catalog, &HashSet::new());
        show(label, &profile, start, &batch, &[]);
    }
}
