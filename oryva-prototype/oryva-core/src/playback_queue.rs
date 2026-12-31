//! Queue edits on normalized client tracks. The caller owns playback and IO.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::{client_track::Track, models::RepeatMode, queue_policy};

pub const LOOKAHEAD_LIMIT: usize = 15;

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum PlaybackAction {
    Unchanged,
    Play,
    Restart,
    RefillRadio,
    Stop,
}

/// `None` leaves an existing context field alone; `Some(None)` clears it.
#[derive(Default)]
pub struct ContextUpdate {
    pub context: Option<Option<String>>,
    pub cover: Option<Option<String>>,
}

#[derive(Default)]
pub struct PlayOptions {
    pub index: Option<i32>,
    pub preserve_queue: bool,
    pub context: ContextUpdate,
}

/// The queue fields stored by the TypeScript player. Private ordering backups
/// are not part of that format.
#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SavedQueue {
    pub queue: Vec<Track>,
    pub current_index: Option<i32>,
    pub current_track: Option<Track>,
    pub playback_context: Option<String>,
    pub playback_context_cover: Option<String>,
    pub repeat: RepeatMode,
    pub shuffle: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSnapshot<'a> {
    pub queue: &'a [Arc<Track>],
    pub current_index: i32,
    pub current_track: Option<&'a Track>,
    pub playback_context: Option<&'a str>,
    pub playback_context_cover: Option<&'a str>,
    pub repeat: RepeatMode,
    pub shuffle: bool,
}

/// Optional native session data. Keep the public queue snapshot compatible
/// with the TypeScript player. Only occurrences hidden by shuffle need a
/// second copy of their metadata; the rest refer to visible positions.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ShuffleOrder {
    indices: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hidden: Vec<Arc<Track>>,
}

#[derive(Debug)]
pub struct RefillRequest {
    session: u64,
    context: Option<String>,
    pub seed_id: String,
}

#[derive(Debug)]
pub struct PlaybackQueue {
    entries: Vec<Arc<Track>>,
    cursor: i32,
    current: Option<Arc<Track>>,
    context: Option<String>,
    context_cover: Option<String>,
    repeat: RepeatMode,
    shuffled: bool,
    // Unshuffled order for this run. Each occurrence shares its Arc with
    // the displayed order, even when several rows have the same track ID.
    master: Vec<Arc<Track>>,
    session: u64,
}

impl Default for PlaybackQueue {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            cursor: -1,
            current: None,
            context: None,
            context_cover: None,
            repeat: RepeatMode::Off,
            shuffled: false,
            master: Vec::new(),
            session: 0,
        }
    }
}

impl PlaybackQueue {
    /// Begin with an unshuffled, already normalized list and its selected occurrence.
    pub fn from_selection(entries: Vec<Track>, selected: usize) -> Option<Self> {
        entries.get(selected)?;
        i32::try_from(entries.len()).ok()?;
        let entries: Vec<_> = entries.into_iter().map(Arc::new).collect();
        Some(Self {
            current: Some(entries[selected].clone()),
            entries,
            cursor: selected as i32,
            ..Self::default()
        })
    }

    pub fn restore(saved: SavedQueue) -> Self {
        let entries: Vec<_> = saved.queue.into_iter().map(Arc::new).collect();
        let cursor = saved.current_index.unwrap_or(-1);
        let current = saved.current_track.map(|track| {
            entries
                .get(cursor as usize)
                .filter(|entry| ***entry == track)
                .cloned()
                .unwrap_or_else(|| Arc::new(track))
        });
        Self {
            entries,
            cursor,
            current,
            context: saved.playback_context,
            context_cover: saved.playback_context_cover,
            repeat: saved.repeat,
            shuffled: saved.shuffle,
            ..Self::default()
        }
    }

    pub fn entries(&self) -> &[Arc<Track>] {
        &self.entries
    }

    pub fn snapshot(&self) -> QueueSnapshot<'_> {
        QueueSnapshot {
            queue: self.entries(),
            current_index: self.cursor(),
            current_track: self.current(),
            playback_context: self.context(),
            playback_context_cover: self.context_cover(),
            repeat: self.repeat(),
            shuffle: self.is_shuffled(),
        }
    }

    pub fn shuffle_order(&self) -> Option<ShuffleOrder> {
        if !self.shuffled || self.master.is_empty() {
            return None;
        }
        let positions: HashMap<_, _> = self.entries.iter().enumerate()
            .map(|(i, track)| (Arc::as_ptr(track), i)).collect();
        let mut hidden = Vec::new();
        let indices = self.master.iter().map(|track| {
            positions.get(&Arc::as_ptr(track)).copied().unwrap_or_else(|| {
                let index = self.entries.len() + hidden.len();
                hidden.push(track.clone());
                index
            })
        }).collect();
        Some(ShuffleOrder { indices, hidden })
    }

    pub fn restore_shuffle_order(&mut self, order: ShuffleOrder) {
        if !self.shuffled || order.indices.len() != self.entries.len() + order.hidden.len() {
            return;
        }
        // Require a permutation. Never apply a partial order or alias two
        // occurrences if a saved index is stale or appears twice.
        let mut slots: Vec<_> = self.entries.iter().cloned().chain(order.hidden).map(Some).collect();
        if let Some(master) = order.indices.into_iter()
            .map(|i| slots.get_mut(i)?.take()).collect::<Option<Vec<_>>>()
        {
            self.master = master;
        }
    }

    pub fn cursor(&self) -> i32 {
        self.cursor
    }

    fn master_cursor(&self) -> Option<usize> {
        let current = self.entries.get(self.cursor as usize)?;
        self.master.iter().position(|item| Arc::ptr_eq(item, current))
    }

    pub fn current(&self) -> Option<&Track> {
        self.current.as_deref()
    }

    /// Retain the current recording for session feedback without duplicating
    /// the queue's strings and artist credits on each advance.
    pub fn current_shared(&self) -> Option<Arc<Track>> {
        self.current.clone()
    }

    /// Keep queue order, playback session and user-specific flags intact.
    pub fn enrich_metadata(&mut self, metadata: &Track) {
        // Copy on write once per occurrence. Editing each copy independently
        // would break the identity used by remove, play_next and unshuffle.
        let mut updated = HashMap::<_, Arc<Track>>::new();
        for item in self.current.iter_mut().chain(&mut self.entries).chain(&mut self.master)
            .filter(|item| item.id == metadata.id)
        {
            let old = Arc::as_ptr(item);
            if let Some(replacement) = updated.get(&old) {
                *item = replacement.clone();
                continue;
            }
            let track = Arc::make_mut(item);
            if metadata.duration_ms > 0. { track.duration_ms = metadata.duration_ms; }
            if !metadata.cover_url.is_empty() { track.cover_url.clone_from(&metadata.cover_url); }
            if !metadata.artists.is_empty() { track.artists.clone_from(&metadata.artists); }
            if (track.title.is_empty() || track.title == track.id) && !metadata.title.is_empty() {
                track.title.clone_from(&metadata.title);
            }
            if metadata.album.is_some() { track.album.clone_from(&metadata.album); }
            if metadata.release_date.is_some() { track.release_date.clone_from(&metadata.release_date); }
            updated.insert(old, item.clone());
        }
    }

    pub fn context(&self) -> Option<&str> {
        self.context.as_deref()
    }

    pub fn context_cover(&self) -> Option<&str> {
        self.context_cover.as_deref()
    }

    pub fn session(&self) -> u64 {
        self.session
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.repeat = repeat;
    }

    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat = queue_policy::next_repeat_mode(self.repeat, self.is_radio());
        self.repeat
    }

    pub fn is_radio(&self) -> bool {
        self.context()
            .is_some_and(|context| context.starts_with("radio:") || context == "my-vibe")
    }

    pub fn is_shuffled(&self) -> bool {
        self.shuffled
    }

    pub fn select(&mut self, index: i32) -> bool {
        let Some(track) = self.entries.get(index as usize) else {
            return false;
        };
        self.current = Some(track.clone());
        self.cursor = index;
        self.session = self.session.wrapping_add(1);
        true
    }

    /// A user jump starts a new shuffled run. Transport navigation uses
    /// select() so Next and Previous follow the displayed order.
    pub fn select_manually(&mut self, index: i32, mut draw: impl FnMut(usize) -> usize) -> bool {
        if !self.shuffle_cycle() || self.entries.get(index as usize).is_none() {
            return self.select(index);
        }
        if self.master.is_empty() {
            self.master.clone_from(&self.entries);
        }
        self.entries.swap(0, index as usize);
        shuffle(&mut self.entries[1..], &mut draw);
        self.select(0)
    }

    fn shuffle_cycle(&self) -> bool {
        self.shuffled && self.entries.len() > 1 && !self.is_radio() && self.context() != Some("connect")
    }

    /// Titles are normalized by the catalog/client boundary. As in Oryva,
    /// switching to an explicitly selected occurrence can preserve shuffle order.
    pub fn play_track(
        &mut self,
        selected: Track,
        queue: Vec<Track>,
        options: PlayOptions,
        mut draw_index: impl FnMut(usize) -> usize,
    ) {
        let mut next: Vec<_> = queue
            .into_iter()
            .map(|mut track| {
                if track.cover_url.is_empty() {
                    track.cover_url.clone_from(&selected.cover_url);
                }
                Arc::new(track)
            })
            .collect();
        let selected = Arc::new(selected);
        if next.is_empty() {
            next.push(selected.clone());
        }
        let mut index = options.index.unwrap_or_else(|| {
            next.iter()
                .position(|track| track.id == selected.id)
                .unwrap_or(0) as i32
        });
        // A position in the library is not a history of tracks already heard.
        // Even when lengths and IDs coincide this is a fresh selection.
        let context = options.context.context.as_ref().map_or(self.context(), |value| value.as_deref());
        if self.shuffled && !options.preserve_queue && next.len() > 1
            && !context.is_some_and(|c| c.starts_with("radio:") || matches!(c, "my-vibe" | "connect"))
            && next.get(index as usize).is_some_and(|item| item.id == selected.id)
        {
            self.master.clone_from(&next);
            self.entries = next;
            self.update_context(options.context);
            self.select_manually(index, draw_index);
            return;
        }
        // A Connect handoff already carries the sender's exact playback order.
        let transferred = context == Some("connect");
        let mut preserved_order = None;
        if self.shuffled && options.preserve_queue {
            // The caller supplies fresh tracks even when selecting a row in
            // the current queue. Rebind the original order to those occurrences.
            if self.entries.len() == next.len() && self.entries.iter().zip(&next)
                .all(|(a, b)| a.id == b.id && a.playlist_item_id == b.playlist_item_id)
            {
                preserved_order = self.shuffle_order();
            }
            self.master.clear();
        } else if self.shuffled {
            self.master.clone_from(&next);
            if !transferred && next.len() > 1 {
                let at = slice_index(index, next.len());
                let after = slice_index(index.saturating_add(1), next.len());
                if next.get(index as usize).is_some() {
                    shuffle(&mut next[after..], &mut draw_index);
                } else {
                    next.truncate(at);
                    next.push(selected.clone());
                    let mut upcoming = self.master[after..].to_vec();
                    shuffle(&mut upcoming, &mut draw_index);
                    next.extend(upcoming);
                }
                index = at as i32;
            }
        }
        self.update_context(options.context);
        self.current = Some(next.get(index as usize).cloned().unwrap_or(selected));
        self.entries = next;
        if let Some(order) = preserved_order {
            self.restore_shuffle_order(order);
        }
        self.cursor = index;
        self.session = self.session.wrapping_add(1);
    }

    pub fn play_shuffled(
        &mut self,
        tracks: Vec<Track>,
        start: Option<usize>,
        context: ContextUpdate,
        mut draw_index: impl FnMut(usize) -> usize,
    ) -> bool {
        if tracks.is_empty() {
            return false;
        }
        self.master = tracks.into_iter().map(Arc::new).collect();
        let seed = start
            .filter(|&index| index < self.master.len())
            .unwrap_or_else(|| draw_index(self.master.len()));
        self.entries.clone_from(&self.master);
        let first = self.entries.remove(seed);
        shuffle(&mut self.entries, &mut draw_index);
        self.entries.insert(0, first);
        self.shuffled = true;
        self.update_context(context);
        self.select(0)
    }

    pub fn start_radio(&mut self, track: Track) {
        self.context = Some(format!("radio:{}", track.id));
        self.context_cover = Some(track.cover_url.clone());
        if self.repeat == RepeatMode::All {
            self.repeat = RepeatMode::Off;
        }
        self.entries.clear();
        self.entries.push(Arc::new(track));
        self.master.clear();
        self.select(0);
    }

    /// Apply the initial response for a station. `allowed` is the current
    /// recommendation policy, evaluated after the response arrives.
    pub fn finish_radio(
        &mut self,
        session: u64,
        seed: Track,
        tracks: Vec<Track>,
        mut allowed: impl FnMut(&Track) -> bool,
        mut draw_index: impl FnMut(usize) -> usize,
    ) -> bool {
        if session != self.session {
            return false;
        }
        let additions: Vec<_> = tracks
            .into_iter()
            .filter(|track| track.id != seed.id && allowed(track))
            .map(recommendation)
            .collect();
        if additions.is_empty() {
            return false;
        }
        let seed = self
            .current
            .clone()
            .filter(|track| **track == seed)
            .unwrap_or_else(|| Arc::new(seed));
        self.entries.clear();
        self.entries.push(seed);
        self.entries.extend(additions);
        if self.shuffled {
            // The user may have enabled shuffle while the request was pending.
            self.master.clone_from(&self.entries);
            shuffle(&mut self.entries[1..], &mut draw_index);
        }
        true
    }

    pub fn refill_request(&self, autoplay_similar: bool) -> Option<RefillRequest> {
        if !self.is_radio() && !autoplay_similar {
            return None;
        }
        Some(RefillRequest {
            session: self.session,
            context: self.context.clone(),
            seed_id: self.current()?.id.clone(),
        })
    }

    /// Keep refills when restoring the unshuffled order. Radio may advance within the same
    /// context while a request is pending; normal autoplay is session-bound.
    /// Duplicates within one response are preserved, as in TypeScript.
    pub fn finish_refill(
        &mut self,
        request: RefillRequest,
        tracks: Vec<Track>,
        autoplay_similar: bool,
        mut allowed: impl FnMut(&Track) -> bool,
    ) -> usize {
        let was_radio = request
            .context
            .as_deref()
            .is_some_and(|context| context.starts_with("radio:") || context == "my-vibe");
        let valid = if was_radio {
            request.context == self.context
        } else {
            autoplay_similar && request.session == self.session
        };
        if !valid {
            return 0;
        }
        let existing: HashSet<_> = self.entries.iter().map(|track| track.id.as_str()).collect();
        let additions: Vec<_> = tracks
            .into_iter()
            .filter(|track| !existing.contains(track.id.as_str()) && allowed(track))
            .map(recommendation)
            .collect();
        let added = additions.len();
        if !self.master.is_empty() {
            self.master.extend_from_slice(&additions);
        }
        self.entries.extend(additions);
        added
    }

    /// Queue lookup for Android/native playback acknowledgements.
    pub fn acknowledge_advance(&mut self, track_id: &str) -> bool {
        if self.current().is_some_and(|track| track.id == track_id) {
            return false;
        }
        let found = self
            .next_index(true)
            .map(|index| index as usize)
            .filter(|&index| {
                self.entries
                    .get(index)
                    .is_some_and(|track| track.id == track_id)
            })
            .or_else(|| {
                self.entries
                    .iter()
                    .enumerate()
                    .find(|(index, track)| *index as i32 > self.cursor && track.id == track_id)
                    .map(|(index, _)| index)
            })
            .or_else(|| self.entries.iter().position(|track| track.id == track_id));
        found.is_some_and(|index| self.select(index as i32))
    }

    pub fn upcoming(&self, count: usize) -> impl Iterator<Item = &Track> {
        let length = self.entries.len();
        let start = slice_index(self.cursor.saturating_add(1), length);
        let wrap = (self.repeat == RepeatMode::All && !self.is_radio())
            || (self.repeat == RepeatMode::Off && self.shuffle_cycle());
        self.entries[start..]
            .iter()
            .chain(self.entries[..if wrap { start } else { 0 }].iter())
            .take(count)
            .filter(|track| self.current().is_none_or(|current| current.id != track.id))
            .map(Arc::as_ref)
    }

    pub fn refill_due(&self, autoplay_similar: bool) -> bool {
        if self.is_radio() {
            queue_policy::needs_radio_refill(
                self.entries.len() as i32,
                self.cursor,
                LOOKAHEAD_LIMIT as i32,
            )
        } else {
            autoplay_similar && !self.shuffle_cycle()
                && self.current.is_some()
                && self.cursor == self.entries.len() as i32 - 1
        }
    }

    /// While a radio refill is pending the caller retains the active track.
    /// Apply the response, then retry with `allow_refill = false` if exhausted.
    pub fn skip_next(&mut self, auto_end: bool, allow_refill: bool) -> PlaybackAction {
        if let Some(index) = self.next_index(auto_end) {
            return if self.select(index) {
                PlaybackAction::Play
            } else {
                PlaybackAction::Unchanged
            };
        }
        if allow_refill && self.is_radio() && self.current.is_some() {
            return PlaybackAction::RefillRadio;
        }
        self.clear_selection();
        PlaybackAction::Stop
    }

    pub fn skip_previous(&mut self, position_ms: f64, force: bool) -> PlaybackAction {
        match queue_policy::previous_index(
            self.entries.len() as i32,
            self.cursor,
            self.repeat,
            self.is_radio(),
            position_ms,
            force,
        ) {
            queue_policy::Previous::Restart => PlaybackAction::Restart,
            queue_policy::Previous::Track(index) if self.select(index) => PlaybackAction::Play,
            _ => PlaybackAction::Unchanged,
        }
    }

    pub fn add_to_queue(&mut self, mut track: Track) {
        track.queued_by_user = Some(true);
        let track = Arc::new(track);
        let next = self.cursor.saturating_add(1).max(0) as usize;
        let next = next.min(self.entries.len());
        if !self.master.is_empty() {
            let insert_at = if self.is_radio() {
                // Radio uses this order only to rank unplayed picks.
                0
            } else {
                self.master_cursor().map_or(next.min(self.master.len()), |index| index + 1)
            };
            self.master.insert(insert_at, track.clone());
        }
        self.entries.insert(next, track);
    }

    pub fn play_next(&mut self, track: Track) -> PlaybackAction {
        // Reaching the end clears the selection but leaves the queue visible.
        if self.current.is_none() || self.entries.is_empty() {
            self.cursor = -1;
            self.add_to_queue(track);
            self.select(0);
            PlaybackAction::Play
        } else {
            self.add_to_queue(track);
            PlaybackAction::Unchanged
        }
    }

    /// Oryva's Clear Queue keeps the current track and clears its source.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.master.clear();
        self.context = None;
        self.context_cover = None;
        if let Some(current) = &self.current {
            self.entries.push(current.clone());
            self.cursor = 0;
        } else {
            self.cursor = -1;
        }
    }

    pub fn reset(&mut self) {
        self.clear_selection();
        self.clear();
        self.session = self.session.wrapping_add(1);
    }

    /// Rust-only operation: remove one occurrence. When it is current, use
    /// its successor, or stop at the tail. This never wraps or refills.
    pub fn remove(&mut self, index: i32) -> Option<PlaybackAction> {
        self.entries.get(index as usize)?;
        let removed = self.entries.remove(index as usize);
        self.master.retain(|entry| !Arc::ptr_eq(entry, &removed));
        if index == self.cursor {
            if self.select(index) {
                return Some(PlaybackAction::Play);
            }
            self.clear_selection();
            self.session = self.session.wrapping_add(1);
            return Some(PlaybackAction::Stop);
        }
        if index < self.cursor {
            self.cursor -= 1;
        }
        Some(PlaybackAction::Unchanged)
    }

    /// Purge sources that are no longer playable from both queue orders.
    /// Stop a discarded selection without starting another track implicitly.
    pub fn discard_unavailable(&mut self, mut unavailable: impl FnMut(&Track) -> bool) -> PlaybackAction {
        let stop = self.current().is_some_and(&mut unavailable);
        let mut position = 0;
        let cursor = self.cursor;
        let mut removed_before = 0;
        self.entries.retain(|track| {
            let remove = unavailable(track);
            if remove && position < cursor { removed_before += 1; }
            position += 1;
            !remove
        });
        self.master.retain(|track| !unavailable(track));
        if stop {
            self.clear_selection();
            self.session = self.session.wrapping_add(1);
            PlaybackAction::Stop
        } else {
            self.cursor -= removed_before;
            PlaybackAction::Unchanged
        }
    }

    pub fn prune_recommendations(
        &mut self,
        restoring: bool,
        mut allowed: impl FnMut(&Track) -> bool,
    ) -> usize {
        let legacy = restoring && self.is_radio();
        let start = slice_index(self.cursor.saturating_add(1), self.entries.len());
        let mut removed = HashSet::new();
        // Shuffle hides other occurrences of the selected recording. Check
        // future picks in that hidden set too, without touching its history.
        if self.master.len() > self.entries.len() {
            let visible: HashSet<_> = self.entries.iter().map(Arc::as_ptr).collect();
            let after = self.master_cursor().map_or(0, |index| index + 1);
            for track in &self.master[after..] {
                if track.recommended == Some(true) && track.queued_by_user != Some(true)
                    && !visible.contains(&Arc::as_ptr(track)) && !allowed(track)
                {
                    removed.insert(Arc::as_ptr(track));
                }
            }
        }
        let mut promoted = HashMap::new();
        let mut index = 0;
        self.entries.retain_mut(|track| {
            let upcoming = index >= start;
            index += 1;
            if !upcoming || track.queued_by_user == Some(true) {
                return true;
            }
            if (legacy || track.recommended == Some(true)) && !allowed(track) {
                removed.insert(Arc::as_ptr(track));
                return false;
            }
            if legacy && track.recommended != Some(true) {
                let old = Arc::as_ptr(track);
                Arc::make_mut(track).recommended = Some(true);
                promoted.insert(old, track.clone());
            }
            true
        });
        self.master.retain_mut(|entry| {
            let old = Arc::as_ptr(entry);
            if let Some(replacement) = promoted.get(&old) {
                *entry = replacement.clone();
            }
            !removed.contains(&old)
        });
        removed.len()
    }

    /// Positions address occurrences; repeated track IDs are kept distinct.
    pub fn reorder(&mut self, from: i32, to: i32) -> bool {
        let Ok(size) = i32::try_from(self.entries.len()) else {
            return false;
        };
        let Some(cursor) = queue_policy::cursor_after_move(size, self.cursor, from, to) else {
            return false;
        };
        let track = self.entries.remove(from as usize);
        self.entries.insert(to as usize, track);
        self.cursor = cursor;
        if self.shuffled && self.is_radio() {
            self.master.clone_from(&self.entries);
        }
        true
    }

    /// Mirror `PlayerEngine.setShuffle`. Supply a uniformly random draw from
    /// `0..upper_bound` for each step of the Fisher–Yates permutation.
    pub fn set_shuffle(&mut self, enabled: bool, mut draw_index: impl FnMut(usize) -> usize) {
        if self.shuffled == enabled {
            return;
        }
        self.shuffled = enabled;
        let cursor = self.cursor as usize;
        if self.is_radio() {
            // A station never wraps. Moving the cursor back into the original
            // order would skip unheard picks and replay previously heard ones.
            if cursor < self.entries.len() {
                if enabled {
                    self.master.clone_from(&self.entries);
                    shuffle(&mut self.entries[cursor + 1..], &mut draw_index);
                } else if !self.master.is_empty() {
                    let ranks: HashMap<_, _> = self.master.iter().enumerate()
                        .map(|(index, item)| (Arc::as_ptr(item), index)).collect();
                    self.entries[cursor + 1..].sort_by_key(|item| {
                        ranks.get(&Arc::as_ptr(item)).copied().unwrap_or(usize::MAX)
                    });
                }
            }
            if !enabled { self.master.clear(); }
            return;
        }
        let Some(current) = self.entries.get(cursor) else {
            if !enabled && !self.master.is_empty() {
                self.entries = std::mem::take(&mut self.master);
            }
            return;
        };
        if enabled {
            // The visible list is authoritative here, including after resume,
            // manual edits, refills or switching to a similar playlist.
            let mut upcoming: Vec<_> = self.entries
                .iter()
                .filter(|item| item.id != current.id)
                .cloned()
                .collect();
            shuffle(&mut upcoming, &mut draw_index);
            let shuffled = std::iter::once(current.clone()).chain(upcoming).collect();
            self.master = std::mem::replace(&mut self.entries, shuffled);
            self.cursor = 0;
        } else {
            if let Some(index) = self.master_cursor()
                .or_else(|| self.master.iter().position(|item| item.id == current.id)) {
                self.entries = std::mem::take(&mut self.master);
                self.cursor = index as i32;
            }
            self.master.clear();
        }
    }

    pub fn next_index(&self, auto_end: bool) -> Option<i32> {
        let repeat = if self.shuffle_cycle() && self.repeat == RepeatMode::Off {
            RepeatMode::All
        } else {
            self.repeat
        };
        queue_policy::next_index(
            self.entries.len() as i32,
            self.cursor,
            repeat,
            self.is_radio(),
            auto_end,
        )
    }

    fn clear_selection(&mut self) {
        self.cursor = -1;
        self.current = None;
    }

    fn update_context(&mut self, update: ContextUpdate) {
        if let Some(context) = update.context {
            self.context = context;
        }
        if let Some(cover) = update.cover {
            self.context_cover = cover;
        }
    }
}

fn slice_index(index: i32, length: usize) -> usize {
    if index < 0 {
        length.saturating_sub(index.unsigned_abs() as usize)
    } else {
        (index as usize).min(length)
    }
}

pub(crate) fn shuffle<T>(entries: &mut [T], draw_index: &mut impl FnMut(usize) -> usize) {
    for index in (1..entries.len()).rev() {
        entries.swap(index, draw_index(index + 1));
    }
}

fn recommendation(mut track: Track) -> Arc<Track> {
    track.recommended = Some(true);
    Arc::new(track)
}
