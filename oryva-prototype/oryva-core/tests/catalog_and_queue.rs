use oryva_core::{catalog, client_track, playback_queue::PlaybackQueue};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn round_trip<T: DeserializeOwned + Serialize>(json: Value) -> T {
    // Compare using JS-style number parsing: `10` and `10.0` are the same.
    fn normalize_numbers(value: Value) -> Value {
        match value {
            Value::Number(number) => json!(number.as_f64().unwrap()),
            Value::Array(values) => {
                Value::Array(values.into_iter().map(normalize_numbers).collect())
            }
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| (key, normalize_numbers(value)))
                    .collect(),
            ),
            other => other,
        }
    }
    let decoded: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(
        normalize_numbers(serde_json::to_value(&decoded).unwrap()),
        normalize_numbers(json),
    );
    decoded
}

fn api_track() -> Value {
    json!({
        "id": "test:track", "type": "track", "title": "Песня",
        "artists": [{"id": "", "name": "A & B"}, {"id": "b", "name": "Гость"}],
        "album": {"id": "a", "title": "Album"}, "durationMs": 3000.5,
        "plays": 5_000_000_000_u64, "explicit": false, "catalogUnavailable": true,
        "musicVideoType": "MUSIC_VIDEO_TYPE_OMV",
        "cover": {"url": "cover", "width": 480, "height": 480, "fallbackUrl": "fallback"},
        "viewer": {"liked": false}
    })
}

#[test]
fn catalog_results_keep_discriminants_and_track_metadata() {
    round_trip::<catalog::ApiTrack>(api_track());
    for entry in [
        api_track(),
        json!({"type": "artist", "id": "b", "name": "Гость"}),
        json!({"type": "album", "id": "a", "title": "Album", "artists": [], "year": 2026}),
        json!({"type": "playlist", "id": "p", "title": "Playlist", "author": "Oryva"}),
    ] {
        round_trip::<catalog::SearchResult>(entry);
    }
}

#[test]
fn library_wire_models_keep_item_identity_and_nullable_fields() {
    let track = api_track();
    round_trip::<catalog::UserPlaylist>(json!({
        "id": "p", "title": "Playlist", "isPublic": false, "revision": 3,
        "createdAt": "2026-01-01", "updatedAt": "2026-01-02", "ownerId": "o",
        "owner": {"id": "o", "username": null, "displayName": "Owner"}
    }));
    let items = round_trip::<Vec<catalog::UserPlaylistItem>>(json!([
        {"id": "entry-1", "track": track, "position": 0, "addedAt": "2026-01-01"},
        {"id": "entry-2", "track": track, "position": 7, "addedAt": "2026-01-02"}
    ]));
    assert_eq!(items[0].track.track.id, items[1].track.track.id);
    assert_ne!(items[0].id, items[1].id);
    round_trip::<catalog::LikedTracksPage>(json!({
        "nextCursor": null, "items": [{"track": track, "likedAt": "2026-01-03"}]
    }));
}

#[test]
fn client_track_keeps_legacy_keys_and_date_representations() {
    let legacy: client_track::Track = serde_json::from_value(json!({
        "id": "t", "title": "Track", "artists": "Artist", "cover_url": "",
        "duration_ms": 1500.5, "play_count": 0, "playlist_item_id": "entry",
        "liked_at": 1767225600000_i64, "playlist_added_at": "2026-01-02",
        "artist_list": [{"name": "Artist"}], "queued_by_user": false
    }))
    .unwrap();
    let serialized = serde_json::to_value(&legacy).unwrap();
    let client = round_trip::<client_track::Track>(serialized);
    assert_eq!(client, legacy);
    let normalized = serde_json::to_value(client).unwrap();
    assert_eq!(normalized["durationMs"], json!(1500.5));
    assert_eq!(normalized["playlistItemId"], json!("entry"));
    assert_eq!(normalized["likedAt"], json!(1767225600000.0));
    assert_eq!(normalized["playlistAddedAt"], json!("2026-01-02"));
    assert_eq!(normalized["queuedByUser"], json!(false));
    assert!(normalized.get("cover_url").is_none());
    assert!(normalized.get("explicit").is_none());
}

fn entry(id: &str, item: &str) -> client_track::Track {
    serde_json::from_value(json!({
        "id": id, "playlistItemId": item, "title": id, "artists": "",
        "coverUrl": "", "durationMs": 0, "playCount": 0
    }))
    .unwrap()
}

fn order(queue: &PlaybackQueue) -> Vec<&str> {
    queue
        .entries()
        .iter()
        .map(|track| track.playlist_item_id.as_deref().unwrap())
        .collect()
}

#[test]
fn manual_add_and_move_preserve_unselected_cursor_and_playing_occurrence() {
    let mut queue = PlaybackQueue::default();
    queue.add_to_queue(entry("duplicate", "first"));
    queue.add_to_queue(entry("duplicate", "second"));
    assert_eq!(order(&queue), ["second", "first"]);
    assert_eq!(queue.cursor(), -1);
    assert!(
        queue
            .entries()
            .iter()
            .all(|track| track.queued_by_user == Some(true))
    );
    assert!(queue.reorder(0, 1));
    assert_eq!(queue.cursor(), -1);
    assert!(queue.select(1));
    assert!(queue.reorder(1, 0));
    assert_eq!(queue.cursor(), 0);
    assert_eq!(order(&queue), ["second", "first"]);
    assert!(!queue.reorder(0, -1));
    assert!(!queue.reorder(0, 0));
    assert_eq!(order(&queue), ["second", "first"]);
}

#[test]
fn connect_keeps_transferred_order_even_with_shuffle_and_same_first_track() {
    use oryva_core::playback_queue::{ContextUpdate, PlayOptions};
    let mut queue = PlaybackQueue::default();
    queue.set_shuffle(true, |_| 0);
    for next in ["second", "replacement"] {
        let tracks = vec![entry("a", "first"), entry("b", next), entry("a", "duplicate")];
        queue.play_track(tracks[0].clone(), tracks, PlayOptions {
            index: Some(0), context: ContextUpdate { context: Some(Some("connect".into())), cover: None },
            ..Default::default()
        }, |_| panic!("already shuffled"));
        assert_eq!(order(&queue), ["first", next, "duplicate"]);
        assert!(queue.is_shuffled());
    }
}

#[test]
fn shuffle_restores_master_order_with_manual_insertions() {
    let mut queue = PlaybackQueue::from_selection(
        vec![
            entry("a", "before"),
            entry("b", "current"),
            entry("b", "duplicate"),
            entry("c", "after"),
        ],
        1,
    )
    .unwrap();
    queue.set_shuffle(true, |_| 0);
    assert!(queue.is_shuffled());
    assert_eq!(queue.cursor(), 0);
    assert_eq!(order(&queue), ["current", "after", "before"]);
    queue.add_to_queue(entry("d", "manual"));
    queue.set_shuffle(true, |_| panic!("same mode must not consume randomness"));
    assert_eq!(order(&queue), ["current", "manual", "after", "before"]);
    queue.set_shuffle(false, |_| panic!("restoration must not consume randomness"));
    assert!(!queue.is_shuffled());
    assert_eq!(queue.cursor(), 1);
    assert_eq!(
        order(&queue),
        ["before", "current", "manual", "duplicate", "after"]
    );
}
