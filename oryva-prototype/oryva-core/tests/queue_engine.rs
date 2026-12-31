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

#[test]
fn shuffle_uses_the_latest_selection_even_when_length_and_position_match() {
    let mut queue = PlaybackQueue::default();
    for next in ["old", "new"] {
        let first = track("a", "first");
        queue.play_track(first.clone(), vec![first, track(next, next)], PlayOptions {
            index: Some(0),
            context: ContextUpdate { context: Some(Some(format!("playlist:{next}"))), cover: None },
            ..Default::default()
        }, |_| unreachable!());
    }
    queue.set_shuffle(true, |_| unreachable!());
    assert_eq!(queue.context(), Some("playlist:new"));
    assert_eq!(queue.entries()[1].id, "new");
    assert_eq!(queue.skip_next(false, false), PlaybackAction::Play);
    assert_eq!(queue.current().unwrap().id, "new");
}

#[test]
fn selecting_in_a_preserved_queue_keeps_edits_bound_to_the_same_rows() {
    let mut queue = PlaybackQueue::from_selection(vec![
        track("a", "past"), track("a", "now"), track("b", "tail"),
    ], 1).unwrap();
    queue.set_shuffle(true, |_| unreachable!());
    let visible = vec![track("a", "now"), track("b", "tail")];
    queue.play_track(visible[1].clone(), visible, PlayOptions {
        index: Some(1), preserve_queue: true, ..Default::default()
    }, |_| unreachable!());
    assert_eq!(queue.remove(1), Some(PlaybackAction::Stop));
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.cursor(), -1);
    assert_eq!(queue.entries().iter().map(|t| t.playlist_item_id.as_deref().unwrap()).collect::<Vec<_>>(),
        ["past", "now"]);
}

#[test]
fn shuffle_after_resume_restores_the_saved_position_and_order() {
    let tracks = vec![track("a", "a"), track("b", "b"), track("c", "c")];
    let original = PlaybackQueue::from_selection(tracks, 1).unwrap();
    let saved = to_value(original.snapshot()).unwrap();
    let mut queue = PlaybackQueue::restore(from_value(saved.clone()).unwrap());
    queue.set_shuffle(true, |_| 0);
    assert_eq!(queue.cursor(), 0);
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(to_value(queue.snapshot()).unwrap(), saved);
}

#[test]
fn play_next_follows_the_selected_duplicate_in_both_orders() {
    let tracks = vec![track("a", "first"), track("b", "b"), track("a", "second")];
    let mut queue = PlaybackQueue::from_selection(tracks, 2).unwrap();
    queue.set_shuffle(true, |_| 0);
    assert_eq!(queue.play_next(track("x", "manual")), PlaybackAction::Unchanged);
    assert_eq!(queue.entries()[1].id, "x");
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.cursor(), 2);
    assert_eq!(queue.current(), Some(&track("a", "second")));
    assert_eq!(queue.skip_next(true, false), PlaybackAction::Play);
    assert_eq!(queue.current().unwrap().id, "x");
}

#[test]
fn enrichment_keeps_removals_and_the_selected_occurrence_in_sync() {
    let mut queue = PlaybackQueue::default();
    let tracks = vec![track("el:1", "first"), track("el:1", "second"), track("b", "b")];
    assert!(queue.play_shuffled(tracks, Some(1), Default::default(), |n| n - 1));
    let before = queue.current_shared().unwrap();
    queue.enrich_metadata(&Track { id: "el:1".into(), duration_ms: 2000., ..Default::default() });
    assert_eq!(before.duration_ms, 1000.);
    assert_eq!(queue.remove(1), Some(PlaybackAction::Unchanged));
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.entries().len(), 2);
    assert_eq!(queue.cursor(), 0);
    assert_eq!(queue.entries()[0].playlist_item_id.as_deref(), Some("second"));
    assert_eq!(queue.current().unwrap().duration_ms, 2000.);
    assert_eq!(queue.current(), Some(queue.entries()[0].as_ref()));
}

#[test]
fn radio_replaces_the_previous_order_and_keeps_refills_across_shuffle() {
    let seed = track("a", "seed");
    let mut queue = PlaybackQueue::from_selection(vec![seed.clone(), track("old", "old")], 0).unwrap();
    queue.set_shuffle(true, |_| 0);
    queue.start_radio(seed.clone());
    assert!(queue.finish_radio(queue.session(), seed, vec![track("b", "b"), track("c", "c")], |_| true, |_| 0));
    let request = queue.refill_request(false).unwrap();
    assert_eq!(queue.finish_refill(request, vec![track("d", "d")], false, |_| true), 1);
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.entries().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c", "d"]);
    assert_eq!(queue.entries()[3].recommended, Some(true));
    queue.set_shuffle(true, |_| 0);
    let request = queue.refill_request(false).unwrap();
    assert_eq!(queue.finish_refill(request, vec![track("e", "e")], false, |_| true), 1);
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.entries().last().unwrap().id, "e");
}

#[test]
fn switching_shuffle_during_a_station_request_never_skips_unheard_picks() {
    let mut queue = PlaybackQueue::default();
    let seed = track("a", "seed");
    queue.start_radio(seed.clone());
    let session = queue.session();
    queue.set_shuffle(true, |_| unreachable!());
    let picks = vec![track("b", "first"), track("c", "c"), track("b", "second")];
    assert!(queue.finish_radio(session, seed, picks, |_| true, |_| 0));
    assert_eq!(queue.skip_next(true, false), PlaybackAction::Play);
    assert_eq!(queue.current().unwrap().id, "c");
    let _ = queue.play_next(track("x", "manual"));
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.cursor(), 1);
    assert_eq!(queue.entries().iter().map(|t| t.playlist_item_id.as_deref().unwrap()).collect::<Vec<_>>(),
        ["seed", "c", "manual", "first", "second"]);
    queue.set_shuffle(true, |_| 0);
    assert_eq!(queue.cursor(), 1);
    assert_eq!(queue.entries()[0].id, "a");
}

#[test]
fn unshuffle_after_stopping_restores_unselected_occurrences() {
    let tracks = vec![track("a", "first"), track("a", "second"), track("b", "b")];
    let mut queue = PlaybackQueue::from_selection(tracks, 0).unwrap();
    queue.set_shuffle(true, |_| 0);
    assert!(queue.select(1));
    assert_eq!(queue.remove(1), Some(PlaybackAction::Stop));
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.cursor(), -1);
    assert!(queue.current().is_none());
    assert_eq!(queue.entries().len(), 2);
    assert_eq!(queue.entries()[1].playlist_item_id.as_deref(), Some("second"));
}

#[test]
fn native_shuffle_order_is_positional_and_ignores_incomplete_permutations() {
    let tracks = vec![track("a", "first"), track("b", "second"), track("c", "third")];
    let mut queue = PlaybackQueue::from_selection(tracks, 1).unwrap();
    queue.set_shuffle(true, |n| n - 1);
    let order = to_value(queue.shuffle_order()).unwrap();
    assert_eq!(order, json!({"indices":[1,0,2]}));
    let snapshot = to_value(queue.snapshot()).unwrap();
    assert!(snapshot.get("shuffleOrder").is_none());
    for indices in [json!([0,0,1]), json!([0,1]), json!([1,0,3])] {
        let mut resumed = PlaybackQueue::restore(from_value(snapshot.clone()).unwrap());
        resumed.restore_shuffle_order(from_value(json!({"indices":indices})).unwrap());
        assert!(resumed.shuffle_order().is_none());
        assert_eq!(to_value(resumed.snapshot()).unwrap(), snapshot);
    }
    let mut resumed = PlaybackQueue::restore(from_value(snapshot).unwrap());
    resumed.restore_shuffle_order(from_value(order).unwrap());
    let _ = resumed.play_next(track("x", "manual"));
    resumed.set_shuffle(false, |_| unreachable!());
    assert_eq!(resumed.cursor(), 1);
    assert_eq!(resumed.entries()[2].id, "x");
}

#[test]
fn pruning_a_recommendation_keeps_the_same_recording_in_history_or_now_playing() {
    for current in [0, 1] {
        let mut queue = PlaybackQueue::default();
        let mut pick = track("a", "future");
        pick.recommended = Some(true);
        let tracks = vec![track("a", "played"), track("b", "b"), pick];
        assert!(queue.play_shuffled(tracks, Some(0), Default::default(), |n| n - 1));
        assert!(queue.select(current));
        assert_eq!(queue.prune_recommendations(false, |_| false), 1);
        queue.set_shuffle(false, |_| unreachable!());
        assert_eq!(queue.entries().len(), 2);
        assert_eq!(queue.entries()[0].playlist_item_id.as_deref(), Some("played"));
        assert_eq!(queue.cursor(), current);
    }

    let mut picks = vec![track("a", "past"), track("a", "now"), track("a", "next"), track("a", "manual")];
    for pick in &mut picks { pick.recommended = Some(true); }
    picks[3].queued_by_user = Some(true);
    let mut queue = PlaybackQueue::from_selection(picks, 1).unwrap();
    queue.set_shuffle(true, |_| unreachable!());
    assert_eq!(queue.entries().len(), 1);
    assert_eq!(queue.prune_recommendations(false, |_| false), 1);
    queue.set_shuffle(false, |_| unreachable!());
    assert_eq!(queue.cursor(), 1);
    assert_eq!(queue.entries().iter().map(|t| t.playlist_item_id.as_deref().unwrap()).collect::<Vec<_>>(),
        ["past", "now", "manual"]);
}

#[test]
fn play_next_starts_after_end_and_keeps_pending_entries() {
    let mut queue = PlaybackQueue::from_selection(vec![track("end", "end")], 0).unwrap();
    assert_eq!(queue.skip_next(true, false), PlaybackAction::Stop);
    queue.add_to_queue(track("queued", "queued"));
    assert_eq!(queue.play_next(track("x", "x")), PlaybackAction::Play);
    assert_eq!(queue.current().unwrap().id, "x");
    assert_eq!(queue.current().unwrap().queued_by_user, Some(true));
    assert_eq!(queue.skip_next(false, false), PlaybackAction::Play);
    assert_eq!(queue.current().unwrap().id, "queued");
}
