use super::*;

#[test]
#[ignore = "read-only metadata check with a linked Element account and an explicit test recording"]
fn live_recording_metadata() {
    let source: Track = serde_json::from_str(&std::env::var("ORYVA_TEST_RECORDING").unwrap()).unwrap();
    let provider = Element::default();
    provider.state.lock().unwrap().client = Some(linked_client());
    let rows = provider.search(&source.title, provider.revision()).unwrap();
    let matched = matching_recording(&source, rows).expect("no verified match");
    let song = provider.song(&provider.client().unwrap(), matched.id[3..].parse().unwrap(),
        &AtomicBool::new(false)).unwrap();
    assert!(matching_recording(&source, [song.track]).is_some());
}

#[test]
fn linked_recording_requires_artist_version_duration_and_compatible_explicit_flag() {
    let source = Track { id: "sc:1".into(), title: "Test".into(), artists: "Singer".into(),
        duration_ms: 144582., explicit: Some(false), ..Default::default() };
    let good = Track { id: "el:2".into(), duration_ms: 144576., ..source.clone() };
    assert!(matching_recording(&source, [good.clone()]).is_some());
    assert!(matching_recording(&source, [
        Track { artists: "Other".into(), ..good.clone() },
        Track { title: "Test (Live)".into(), ..good.clone() },
        Track { explicit: Some(true), ..good.clone() },
        Track { duration_ms: 147000., ..good },
    ]).is_none());
}

#[test]
fn joined_and_partial_element_credits_are_independent() {
    for (name, primary) in [("BRANYA, MACAN", None), ("BRANYA", Some("el_artist:42"))] {
        let song = track(&packed(json!({"id":8,"title":"Пополам","artist":"BRANYA, MACAN",
            "artists":[{"id":42,"name":name}]}))).unwrap();
        let credits = song.artist_list.unwrap();
        assert_eq!(credits.len(), 2);
        assert_eq!(credits[0].name, "BRANYA");
        assert_eq!(credits[0].id.as_deref(), primary);
        assert_eq!(credits[1].name, "MACAN");
        assert!(credits[1].id.is_none());
    }
}

#[test]
#[ignore = "read-only check of Oryva liked track artwork with linked Element"]
fn live_oryva_liked_art() {
    let mut account = crate::account::AccountClient::new().ok().unwrap();
    let user = account.restore().ok().flatten().unwrap();
    let mut library = oryva_core::library::LikedLibrary::default();
    account.update_likes(&user.id, &mut library).unwrap();
    let provider = Element::default();
    provider.state.lock().unwrap().client = Some(linked_client());
    let mut counts = [0; 3];
    let mut loaded = 0;
    for t in library.snapshot().unwrap().tracks().iter().filter(|t| t.id.starts_with("el:")).take(10) {
        counts[if t.cover_url.is_empty() {0} else if t.cover_url.starts_with("element:") {1} else {2}] += 1;
        if loaded < 3 && provider.cover(&t.cover_url).is_ok() { loaded += 1; }
    }
    eprintln!("Oryva likes artwork [empty, Element, other]: {counts:?}; fetched={loaded}");
    assert!(loaded > 0);
}

#[test]
#[ignore = "requires linked Element session with account artwork"]
fn live_account_avatar() {
    let provider = Element::default();
    provider.state.lock().unwrap().client = Some(linked_client());
    let url = provider.account_avatar(provider.epoch()).unwrap();
    assert!(!url.is_empty(), "No profile avatar reference");
    if url.starts_with("element:") {
        assert!(!provider.cover(&url).unwrap().is_empty());
    } else { assert!(url.starts_with("https://")); }
}

#[test]
fn lyrics_accept_timed_json_and_plain_alternatives() {
    let value = |s: &str| serde_json::from_str::<Value>(s).unwrap();
    let timed = Element::parse_lyrics(&value(r#"[{"type":"original","lines":"[{\"start_time_ms\":100,\"words\":\"a\"}]"}]"#)).unwrap();
    assert_eq!(timed.lines[0].at_ms, Some(100));
    let plain = Element::parse_lyrics(&value(r#"[{"type":"original","lines":[]},{"lines":[{"words":"b"}]}]"#)).unwrap();
    assert_eq!(plain.lines[0].text, "b");
    let single = Element::parse_lyrics(&value(r#"{"lines":"One\nTwo"}"#)).unwrap();
    assert_eq!(single.lines.len(), 2);
}

#[test]
#[ignore = "requires linked Element session"]
fn live_element_lyrics() {
    let provider = Element::default();
    provider.state.lock().unwrap().client = Some(linked_client());
    let query = std::env::var("ORYVA_ELEMENT_TEST_QUERY").unwrap();
    let tracks = provider.search(&query, provider.revision()).unwrap();
    let cancel = AtomicBool::new(false);
    for track in tracks.iter().take(3) {
        if let Some(text) = provider.lyrics(track, &cancel) {
            eprintln!("Element lyrics: {} lines, synced={}", text.lines.len(), text.synced);
            return;
        }
    }
    panic!("no lyrics for the first three results");
}

fn linked_client() -> Arc<Client> {
    let mut account = crate::account::AccountClient::new().ok().unwrap();
    let user = account
        .restore()
        .ok()
        .flatten()
        .expect("Oryva session unavailable");
    let owner = account.account_key(&user).unwrap();
    let key = KeyringImpl
        .get_password(SERVICE, &format!("{:x}", Sha256::digest(owner.as_bytes())))
        .ok()
        .flatten()
        .expect("Element session unavailable");
    Arc::new(Client::new(Some(Zeroizing::new(key))).unwrap())
}

#[test]
#[ignore = "requires a linked local Element account and a matching artist query"]
fn live_artist_search() {
    let provider = Element::default();
    provider.state.lock().unwrap().client = Some(linked_client());
    let query = std::env::var("ORYVA_ELEMENT_TEST_QUERY").unwrap();
    let songs = provider.search(&query, provider.revision()).unwrap();
    let credit = &songs[0].artist_list.as_ref().unwrap()[0];
    let rows = provider
        .search_artists(&credit.name, provider.revision())
        .unwrap();
    let artist = rows
        .iter()
        .find_map(|r| match r {
            SearchResult::Artist(a) if Some(&a.id) == credit.id.as_ref() => Some(a),
            _ => None,
        })
        .expect("linked artist not found");
    let tracks = provider
        .artist_tracks(&artist.name, &artist.id, provider.epoch())
        .unwrap();
    assert!(!tracks.is_empty());
}

#[test]
#[ignore = "requires linked account and exact artist name"]
fn live_artist_page() {
    let provider = Element::default();
    provider.state.lock().unwrap().client = Some(linked_client());
    let query = std::env::var("ORYVA_ELEMENT_TEST_QUERY").unwrap();
    let rows = provider
        .search_artists(&query, provider.revision())
        .unwrap();
    let artist = rows
        .iter()
        .find_map(|r| match r {
            SearchResult::Artist(a) if a.name.to_lowercase() == query.to_lowercase() => Some(a),
            _ => None,
        })
        .expect("artist not found");
    let now = Instant::now();
    let (portrait, songs) = provider
        .artist_page(&artist.name, &artist.id, provider.epoch())
        .unwrap();
    eprintln!("page time={:?} tracks={}", now.elapsed(), songs.len());
    eprintln!("artist portrait: {}", !portrait.is_empty());
    if portrait.starts_with("element:") {
        assert!(!provider.cover(&portrait).unwrap().is_empty());
    }
    assert!(!songs.is_empty());
}

#[test]
#[ignore = "read-only check of linked favorites artwork"]
fn live_favorite_artwork() {
    let client = linked_client();
    let reply = client
        .request(
            json!({"type":"social","action":"music/get_tracks","payload":{"type":"favorites"}}),
            || false,
        )
        .unwrap();
    let rows = reply["songs"].as_array().unwrap();
    eprintln!(
        "missing covers: {}",
        rows.iter()
            .filter(|r| artwork(&r["cover"]).is_empty())
            .count()
    );
    for row in rows.iter().skip(13).take(4) {
        let file = id(&row["cover"]["file_id"]);
        eprintln!(
            "dimensions {:?}x{:?}",
            number(&row["cover"]["width"]),
            number(&row["cover"]["height"])
        );
        if let Some(file) = file {
            assert!(!stream::cover(client.clone(), file).unwrap().is_empty());
        }
    }
}

#[test]
fn standalone_artists_use_element_ids_and_avatars() {
    let rows = artists(&packed(json!({"results":[
        {"type":"artist","id":9,"name":"Solo","avatar":{"file_id":17}},
        {"type":"artist","id":9,"name":"Solo"},
        {"type":"song","id":11,"name":"Solo"}
    ]})))
    .unwrap();
    assert_eq!(rows.len(), 1);
    let SearchResult::Artist(a) = &rows[0] else {
        panic!()
    };
    assert_eq!(a.id, "el_artist:9");
    assert_eq!(a.cover.as_ref().unwrap().url, "element:17");
}

#[test]
#[ignore = "requires a linked local Element account and muted audio device"]
fn live_linked_playback() {
    let catalog = crate::catalog::Catalog::new().unwrap();
    let provider = catalog.element.clone();
    let client = linked_client();
    provider.state.lock().unwrap().client = Some(client.clone());
    let query =
        std::env::var("ORYVA_ELEMENT_TEST_QUERY").expect("supply an authorized test search");
    let start = Instant::now();
    let reply = client
        .request(
            json!({"type":"social","action":"search","category":"music","value":query}),
            || false,
        )
        .unwrap();
    fn fields(v: &Value) -> Vec<&str> {
        v.as_map()
            .into_iter()
            .flatten()
            .filter_map(|(k, _)| k.as_str())
            .collect()
    }
    let row = &reply["results"][0];
    eprintln!(
        "search time={:?} keys={:?} duration={:?}",
        start.elapsed(),
        fields(row),
        decimal(&row["duration"])
    );
    let song_id = id(&row["id"]).expect("no search results");
    let reply=client.request(json!({"type":"social","action":"music/get_track","payload":{"song_id":song_id,"includes":["album","genre","track_number","release_year","composer","bitrate"]}}),||false).unwrap();
    eprintln!(
        "get_track keys={:?} song={:?} duration={:?}",
        fields(&reply),
        fields(&reply["song"]),
        decimal(&reply["song"]["duration"])
    );
    let song = parse_song(&reply["song"], song_id).unwrap();
    eprintln!("bitrate={:?} kbps", song.bitrate_kbps);
    let file = song.file_id;
    let reply=client.request(json!({"type":"storage","action":"get_file_data","payload":{"file_id":file,"variant":"original"}}),||false).unwrap();
    let data = &reply["file_data"];
    eprintln!(
        "file keys={:?} fields={:?} size={:?} mime={:?} hash_len={:?}",
        fields(&reply),
        fields(data),
        number(&data["size"]),
        data["mime"].as_str(),
        data["hash_sha256"].as_str().map(str::len)
    );
    let started = Instant::now();
    let rows = provider.search(&query, provider.revision()).unwrap();
    eprintln!("warm search={:?}", started.elapsed());
    assert!(rows[0].duration_ms > 0.);
    let start = Instant::now();
    let (audio, _) = catalog
        .playable_track_audio_with_quality(
            &rows[0],
            oryva_core::player_state::AudioQuality::Standard,
            &AtomicBool::new(false),
        )
        .unwrap();
    let mut player = crate::streaming::StreamingPlayer::new().unwrap();
    player.set_volume(0.);
    player.prepare_audio_file_at(&audio, 0).unwrap();
    player.play();
    let deadline = Instant::now() + Duration::from_secs(8);
    while player.submitted_ms() < 500 && Instant::now() < deadline && !player.failed() {
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
        "first device output {:?}, submitted={}ms duration={:?} failed={}",
        player.first_output_at().map(|t| t.duration_since(start)),
        player.submitted_ms(),
        player.duration(),
        player.failed()
    );
    assert!(player.submitted_ms() >= 500);
    assert!(player.first_output_at().is_some());
    player.pause();
    if let Some(crate::catalog::AudioStream::Element(stream)) = &audio.1 {
        let ext = audio.path().extension().unwrap().to_str().unwrap();
        crate::streaming::validate_element_reader(stream.reader(Default::default()), ext, 0)
            .unwrap();
        crate::streaming::validate_element_reader(stream.reader(Default::default()), ext, 12000)
            .unwrap();
    } else {
        crate::streaming::validate_audio_file(audio.path()).unwrap();
    }
    assert!(provider.favorites(|| false).is_ok());
}
use oryva_core::playback_queue::{PlaybackAction, PlaybackQueue};

fn packed(json: serde_json::Value) -> Value {
    rmp_serde::from_slice(&rmp_serde::to_vec_named(&json).unwrap()).unwrap()
}

#[test]
fn search_both_api_versions_filters_and_deduplicates() {
    let response = packed(json!({"results":[
        {"type":"channel","id":9},
        {"type":"song","id":"1234","title":"One","artist":"Alpha","cover":{"path":"music/covers","file":"a.jpg"}},
        {"type":"song","id":1234,"title":"Duplicate"},
        {"type":"song","id":5678,"title":"Two","artists":[{"name":"A"},{"name":"B"}],"duration":10,"cover":{"file_id":99}},
        {"type":"song","id":0,"title":"Bad"}
    ]}));
    let rows = results(&response).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "el:1234");
    assert_eq!(rows[0].artists, "Alpha");
    assert_eq!(rows[0].cover_url, "element:cover/a.jpg");
    assert_eq!(rows[1].artists, "A, B");
    assert_eq!(rows[1].duration_ms, 10.);
    for ms in [50_000, 91_611, 240_000] {
        let current =
            packed(json!({"id":8,"title":"Test","artists":[],"duration":ms,"original_file_id":42}));
        assert_eq!(
            parse_song(&current, 8).unwrap().track.duration_ms,
            ms as f64
        );
    }
    assert_eq!(rows[1].cover_url, "element:99");
    assert!(results(&packed(json!({"results":[]}))).unwrap().is_empty());
    assert!(results(&packed(json!({"status":"error"}))).is_err());
}

#[test]
fn metadata_seconds_bits_and_independent_likes() {
    let row = packed(
        json!({"id":123,"title":"Test","artist":"Band","duration":"23.75","original_file":999,
        "genre":"Rock","track_number":7,"album":"Studio","release_year":2026,"composer":"Writer","audio_format":"FLAC",
        "date_added":"2026-01-02","liked":true,"bitrate":800000}),
    );
    let song = parse_song(&row, 123).unwrap();
    assert_eq!(song.file_id, 999);
    assert_eq!(song.bitrate_kbps, Some(800.));
    assert_eq!(song.track.duration_ms, 23750.);
    assert_eq!(song.track.album.unwrap().title, "Studio");
    assert_eq!(song.liked, Some(true));
    assert!(song.track.liked_at.is_none());
    assert!(parse_song(&row, 321).is_err());
    assert_eq!(
        parse_song(
            &packed(json!({"id":5,"title":"Current","original_file_id":6})),
            5
        )
        .unwrap()
        .file_id,
        6
    );
}

#[test]
fn mixed_queue_roundtrip_enrichment_and_navigation() {
    let tracks = ["abcdefghijk", "sc:42", "el:123", "au:xyz"].map(|id| Track {
        id: id.into(),
        ..Default::default()
    });
    let mut tracks = tracks.to_vec();
    tracks[2].title = "Плачь, детка!".into();
    let mut queue = PlaybackQueue::from_selection(tracks, 2).unwrap();
    queue.enrich_metadata(&Track {
        id: "el:123".into(),
        title: "Plach`, Detka!".into(),
        duration_ms: 32000.,
        ..Default::default()
    });
    let bytes = serde_json::to_vec(&queue.snapshot()).unwrap();
    let mut queue = PlaybackQueue::restore(serde_json::from_slice(&bytes).unwrap());
    assert_eq!(queue.current().unwrap().duration_ms, 32000.);
    assert_eq!(queue.current().unwrap().title, "Плачь, детка!");
    assert_eq!(queue.skip_next(false, false), PlaybackAction::Play);
    assert_eq!(queue.current().unwrap().id, "au:xyz");
    assert_eq!(queue.skip_previous(0., true), PlaybackAction::Play);
    assert_eq!(queue.current().unwrap().id, "el:123");
    queue.set_shuffle(true, |_| 0);
    queue.set_shuffle(false, |_| 0);
    assert_eq!(queue.entries().len(), 4);
}

#[test]
fn disconnected_provider_is_lazy() {
    let provider = Element::default();
    assert!(!provider.connected());
    assert_eq!(provider.search("Song", 0).unwrap_err(), AUTH);
    provider.cancel_search();
    assert_ne!(provider.revision(), 0);
}
#[test]
fn public_links_accept_only_canonical_element_ids() {
    assert_eq!(
        track_link("el:42").as_deref(),
        Some("https://elemsocial.com/music/t/42")
    );
    for id in [
        "el:0",
        "el:042",
        "el:42?x",
        "el:42/3",
        "yt:42",
        "el:9007199254740992",
    ] {
        assert!(track_link(id).is_none());
    }
}
#[test]
#[ignore = "read-only check of a public track using the linked Element account"]
fn live_shared_track_artwork() {
    let provider = Element::default();
    provider.state.lock().unwrap().client = Some(linked_client());
    let id = std::env::var("ORYVA_ELEMENT_TEST_TRACK").unwrap();
    let epoch = provider.epoch();
    assert!(provider.share_cover(&id, epoch).is_some_and(|bytes| !bytes.is_empty()));
    provider.reset();
    assert!(provider.share_cover(&id, epoch).is_none());
}
