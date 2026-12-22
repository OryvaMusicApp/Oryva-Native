use oryva_core::{
    client_track::Track,
    models::RepeatMode,
    playback_queue::{ContextUpdate, PlayOptions, PlaybackAction, PlaybackQueue, SavedQueue},
};
use serde_json::{from_value, json, to_value};

fn track(id: &str, item: &str) -> Track {
    from_value(json!({
        "id": id, "playlistItemId": item, "title": id, "artists": "",
        "coverUrl": "", "durationMs": 1000, "playCount": 0
    }))
    .unwrap()
}

#[test]
fn shuffle_from_penultimate_like_uses_the_whole_library_and_wraps() {
    let tracks = (0..1834).map(|i| track(&format!("song-{i}"), "fixture")).collect::<Vec<_>>();
    for auto_end in [false, true] {
        let mut queue = PlaybackQueue::default();
        queue.set_shuffle(true, |_| unreachable!());
        queue.play_track(tracks[1832].clone(), tracks.clone(), PlayOptions {
            index: Some(1832),
            context: ContextUpdate { context: Some(Some("likes".into())), cover: None },
            ..Default::default()
        }, |_| 0);
        assert_eq!(queue.cursor(), 0);
        assert_eq!(queue.current().unwrap().id, "song-1832");
        assert_ne!(queue.upcoming(1).next().unwrap().id, "song-1833");
        let mut seen = std::collections::HashSet::new();
        for _ in 0..tracks.len() {
            assert!(seen.insert(queue.current().unwrap().id.clone()));
            assert_eq!(queue.skip_next(auto_end, false), PlaybackAction::Play);
        }
        assert_eq!(queue.repeat(), RepeatMode::Off);
        assert_eq!(queue.cursor(), 0);
        queue.set_shuffle(false, |_| unreachable!());
        assert_eq!(queue.cursor(), 1832);
        assert_eq!(queue.skip_next(false, false), PlaybackAction::Play);
        assert_eq!(queue.current().unwrap().id, "song-1833");
        assert_eq!(queue.skip_next(false, false), PlaybackAction::Stop);
    }
}

#[test]
fn shuffled_drawer_jump_preserves_selected_occurrence_and_radio_refill() {
    let tracks = vec![track("same", "one"), track("b", "b"), track("same", "two"), track("c", "c")];
    let mut queue = PlaybackQueue::default();
    assert!(queue.play_shuffled(tracks, Some(0), Default::default(), |n| n - 1));
    assert!(queue.select_manually(2, |_| 0));
    assert_eq!(queue.cursor(), 0);
    assert_eq!(queue.current(), Some(&track("same", "two")));
    queue.set_repeat(RepeatMode::One);
    assert_eq!(queue.next_index(true), Some(0));
    assert_eq!(queue.next_index(false), Some(1));
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.cursor(), 2);
    queue.set_repeat(RepeatMode::Off);
    queue.set_shuffle(true, |_| 0);
    queue.start_radio(track("seed", "radio"));
    queue.add_to_queue(track("end", "radio"));
    assert!(queue.select_manually(1, |_| unreachable!()));
    assert_eq!(queue.skip_next(true, true), PlaybackAction::RefillRadio);
}

#[test]
fn removing_current_occurrence_plays_successor_and_never_resurrects_it() {
    let first = track("same", "first");
    let second = track("same", "second");
    let next = track("next", "third");
    let mut queue =
        PlaybackQueue::from_selection(vec![first.clone(), second, next.clone()], 1).unwrap();
    queue.set_shuffle(true, |_| 0);
    assert_eq!(queue.remove(0), Some(PlaybackAction::Play));
    assert_eq!(queue.current(), Some(&next));
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.entries().len(), 2);
    assert_eq!(queue.entries()[0].as_ref(), &first);
    assert_eq!(queue.cursor(), 1);
    assert_eq!(queue.remove(0), Some(PlaybackAction::Unchanged));
    assert_eq!(queue.cursor(), 0);
    assert_eq!(queue.remove(-1), None);
    queue.set_repeat(RepeatMode::All);
    assert_eq!(queue.remove(0), Some(PlaybackAction::Stop));
    assert_eq!(queue.cursor(), -1);
    assert!(queue.current().is_none());
}

#[test]
fn discarding_a_source_purges_duplicates_without_restarting_surviving_audio() {
    let removed = "local:removed";
    let current = track("local:current", "selected");
    let remote = track("remote", "keep");
    let mut queue = PlaybackQueue::from_selection(
        vec![track(removed, "first"), current.clone(), track(removed, "second"), remote.clone()],
        1,
    ).unwrap();
    let session = queue.session();
    assert_eq!(queue.discard_unavailable(|track| track.id == removed), PlaybackAction::Unchanged);
    assert_eq!(queue.current(), Some(&current));
    assert_eq!(queue.cursor(), 0);
    assert_eq!(queue.session(), session);

    queue.set_shuffle(true, |_| 0);
    queue.add_to_queue(track(removed, "manual"));
    assert_eq!(queue.discard_unavailable(|track| track.id == removed), PlaybackAction::Unchanged);
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.entries().len(), 2);
    assert_eq!(queue.entries()[1].as_ref(), &remote);
    assert_eq!(queue.discard_unavailable(|track| track.id == current.id), PlaybackAction::Stop);
    assert!(queue.current().is_none());
    assert_eq!(queue.entries().len(), 1);
    assert_eq!(queue.entries()[0].as_ref(), &remote);
}

#[test]
fn restored_cursor_is_positional_and_snapshot_keeps_current_track_separate() {
    let first = track("same", "first");
    let second = track("same", "second");
    let mut queue = PlaybackQueue::restore(SavedQueue {
        queue: vec![first, second.clone()],
        current_index: Some(1),
        current_track: Some(second),
        ..SavedQueue::default()
    });
    assert!(queue.reorder(1, 0));
    let saved: SavedQueue = from_value(to_value(queue.snapshot()).unwrap()).unwrap();
    assert_eq!(saved.current_index, Some(0));
    assert_eq!(saved.current_track.as_ref(), saved.queue.first());
}

#[test]
fn recommendations_respect_playback_session_and_manual_occurrences() {
    let seed = track("seed", "seed");
    let blocked = track("blocked", "auto");
    let manual = track("blocked", "manual");
    let mut queue =
        PlaybackQueue::from_selection(vec![seed.clone(), track("next", "next")], 0).unwrap();
    let request = queue.refill_request(true).unwrap();
    assert!(queue.select(1));
    assert_eq!(
        queue.finish_refill(request, vec![blocked.clone()], true, |_| true),
        0
    );

    queue.start_radio(seed.clone());
    let request = queue.refill_request(false).unwrap();
    queue.add_to_queue(manual);
    assert!(queue.select(1));
    assert_eq!(
        queue.finish_refill(
            request,
            vec![seed, blocked, track("fresh", "auto")],
            false,
            |_| true
        ),
        1
    );
    assert_eq!(queue.prune_recommendations(true, |_| false), 1);
    assert_eq!(queue.entries().len(), 2);
    assert_eq!(queue.entries()[1].queued_by_user, Some(true));
    let request = queue.refill_request(false).unwrap();
    queue.clear();
    assert_eq!(
        queue.finish_refill(request, vec![track("stale", "stale")], true, |_| true),
        0
    );
}
