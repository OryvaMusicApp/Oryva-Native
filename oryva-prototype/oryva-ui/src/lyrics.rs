//! Lazy lyric requests and stale-response protection for the native UI.
mod custom;

use std::{cell::RefCell, collections::VecDeque, rc::Rc,
    sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc::{self, Receiver, TryRecvError}}};
use oryva_core::client_track::Track;
use oryva_platform::lyrics::{Lyrics, LyricsClient, genius};
use oryva_storage::SqliteStorage;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use unicode_segmentation::UnicodeSegmentation;
use crate::{App, Auth, FlowFrame, FlowWord, LyricRow, MainWindow, Shell, State};
use custom::{MAX_OFFSET_MS, SavedLyrics};

// The line and its word sweep must cross the cue on the same frame.
const LINE_LEAD_MS: f32 = 115.;
// Compensation for playback presentation, independent of the saved track offset.
const PRESENTATION_DELAY_MS: f32 = 450.;

struct Pending {
    id: String,
    cancelled: Arc<AtomicBool>,
    result: Receiver<Result<Option<Lyrics>, String>>,
}

struct ExtraSources {
    cancel: Arc<AtomicBool>,
    result: Receiver<(&'static str, Lyrics)>,
}

struct EditorTarget {
    owner: String,
    track_id: String,
}

fn timed_words(line: &oryva_platform::lyrics::LyricLine, window: f64) -> Option<Vec<FlowWord>> {
    let mut words = Vec::new();
    for (i, &(byte, start)) in line.word_cues.iter().enumerate() {
        let next = line.word_cues.get(i + 1);
        let end_byte = next.map_or(line.text.len(), |&(b, _)| b);
        let part = &line.text[byte..end_byte];
        let token = part.trim();
        if token.is_empty() { continue; }
        let end = next.map_or(if window.is_finite() { window } else { start as f64 + 650. },
            |&(_, time)| time as f64).min(window);
        if end <= start as f64 || next.is_some_and(|&(_, time)| time as f64 > window) {
            return None;
        }
        words.push(FlowWord {
            byte: (byte + part.len() - part.trim_start().len()) as i32,
            length: token.len() as i32, start: start as f32, end: end as f32,
        });
    }
    (!words.is_empty()).then_some(words)
}

// Keep estimates local to the fullscreen renderer: seeking and source mode
// must retain the original cues.
pub(crate) fn flow_rows(lyrics: &Lyrics, track_ms: f64) -> Vec<LyricRow> {
    let gaps: Vec<_> = lyrics.lines.iter().enumerate().map(|(i, line)| {
        let next = lyrics.lines.get(i + 1)?;
        if !line.text.contains(char::is_alphanumeric) || !next.text.contains(char::is_alphanumeric) {
            return None;
        }
        let gap = next.at_ms?.checked_sub(line.at_ms?)?;
        (250..=9000).contains(&gap).then_some(gap)
    }).collect();
    let mut phrases: Vec<_> = gaps.iter().flatten().copied().collect();
    phrases.sort_unstable();
    let typical = phrases.get(phrases.len() / 2).copied().unwrap_or(3000) as f64;
    let limit = (typical * 1.85).clamp(6000., 9000.);
    lyrics.lines.iter().enumerate().map(|(i, line)| {
        let mut row = LyricRow {
            text: line.text.as_str().into(),
            timestamp_ms: line.at_ms.map_or(-1., |time| time as f32),
            ..Default::default()
        };
        if !lyrics.synced || !line.text.contains(char::is_alphanumeric) { return row; }
        let start = row.timestamp_ms as f64;
        let next = lyrics.lines.get(i + 1).and_then(|l| l.at_ms).map_or(f64::INFINITY, |t| t as f64);
        let window = next.min(if track_ms > 0. { track_ms } else { f64::INFINITY }) - start;
        if window <= 0. { return row; }
        if let Some(words) = timed_words(line, window) {
            row.words = ModelRc::new(VecModel::from(words));
            return row;
        }
        let anchored = gaps[i].is_some_and(|gap| window <= limit ||
            gaps[..i].iter().rev().take(3).map_while(|x| *x)
                .chain(gaps[i + 1..].iter().take(3).map_while(|x| *x))
                .any(|other| other.abs_diff(gap) <= 1000));
        let tokens: Vec<_> = line.text.split_whitespace().collect();
        let count = tokens.len() as f64;
        let tail = if window >= 7000. && window / count >= 1500. {
            (window * 0.18).min(1500.)
        } else { (window * 0.1).min(350.) };
        let duration = if anchored { window - tail }
            else { (window * 0.82).min((count * 450.).max(650.)) }.round();
        if duration < count { return row; }
        // fullscreenKaraoke.ts weights Unicode code points, but letterAnimation.ts
        // lights whole graphemes. Round cumulative boundaries to avoid drift.
        let mut weights: Vec<_> = tokens.iter().map(|t| 2. + (t.chars().count() as f64).sqrt()).collect();
        if anchored && window / count >= 750. { *weights.last_mut().unwrap() *= 1.18; }
        let total: f64 = weights.iter().sum();
        let mut elapsed = 0.;
        let words = tokens.into_iter().zip(weights).map(|(token, weight)| {
            let start = (duration * elapsed / total).round() as f32;
            elapsed += weight;
            FlowWord {
                start, end: (duration * elapsed / total).round() as f32,
                byte: (token.as_ptr() as usize - line.text.as_ptr() as usize) as i32,
                length: token.len() as i32,
            }
        }).collect::<Vec<_>>();
        row.words = ModelRc::new(VecModel::from(words));
        row
    }).collect()
}

pub(crate) fn flow_frame(row: LyricRow, elapsed: f32) -> FlowFrame {
    let text = row.text.as_str();
    let Some(word) = row.words.iter().find(|word| elapsed < word.end) else {
        return FlowFrame { before: row.text, ..Default::default() };
    };
    let from = word.byte as usize;
    let token = &text[from..from + word.length as usize];
    let step = (word.end - word.start) / token.graphemes(true).count() as f32;
    let progress = (elapsed - word.start).max(0.) / step;
    let index = (progress.ceil() as usize).saturating_sub(1);
    let (offset, letter) = token.grapheme_indices(true).nth(index).unwrap_or((token.len(), ""));
    let fade = ((progress - index as f32) * step / step.min(260.)).clamp(0., 1.);
    FlowFrame {
        before: text[..from].into(), sung: token[..offset].into(), letter: letter.into(),
        rest: text[from + offset + letter.len()..].into(), alpha: fade * (2. - fade),
    }
}

pub(crate) fn active_line_at(lines: ModelRc<LyricRow>, progress_ms: f32, offset_ms: f32) -> i32 {
    let time = progress_ms - offset_ms + LINE_LEAD_MS - PRESENTATION_DELAY_MS;
    let mut active = -1;
    for (index, line) in lines.iter().enumerate() {
        if line.timestamp_ms < 0. { continue; }
        if line.timestamp_ms <= time {
            active = index as i32;
        } else {
            break;
        }
    }
    active
}

#[derive(Default)]
pub(crate) struct View {
    client: Option<LyricsClient>,
    pending: Option<Pending>,
    extra: Option<ExtraSources>,
    extra_needed: bool,
    owner: Option<String>,
    target: Option<String>,
    sources: Vec<(&'static str, Lyrics)>,
    selected: usize,
    manual_source: bool,
    cache: VecDeque<(String, Lyrics)>,
    storage: Option<SqliteStorage>,
    editor: Option<Rc<EditorTarget>>,
    offset_ms: i32,
    attempted: bool,
    needs_provider: bool,
}

impl View {
    fn clear(&mut self, ui: &MainWindow, target: Option<String>) {
        if let Some(extra) = &self.extra { extra.cancel.store(true, Ordering::Release); }
        self.extra_needed = target.is_some();
        if let Some(request) = &self.pending { request.cancelled.store(true, Ordering::Relaxed); }
        let app = ui.global::<App>();
        app.set_lyrics_can_edit(target.is_some() && self.owner.is_some());
        app.set_lyrics_status(if target.is_some() { "Loading lyrics…" } else { "Select a track" }.into());
        self.target = target;
        self.sources.clear();
        self.selected = 0;
        self.manual_source = false;
        app.set_lyrics_flow(true);
        app.set_lyrics_providers(Default::default());
        app.set_lyrics_flow_index(-1);
        app.set_lyrics_provider_index(0);
        self.attempted = false;
        self.needs_provider = false;
        self.set_offset(ui, 0);
        app.set_lyrics_lines(ModelRc::new(VecModel::<LyricRow>::default()));
        app.set_lyrics_current(-1);
        app.set_lyrics_synced(false);
        app.set_lyrics_picker(false);
        app.set_lyrics_source("".into());
        app.set_lyrics_provider("".into());
        app.set_lyrics_timing_error("".into());
    }

    fn set_owner(&mut self, ui: &MainWindow, owner: Option<&str>) {
        if self.owner.as_deref() == owner { return; }
        self.owner = owner.map(str::to_owned);
        self.clear(ui, None);
        self.close_editor(ui);
        self.cache.clear();
        self.storage = None;
    }

    pub(crate) fn reset(&mut self, ui: &MainWindow) {
        self.set_owner(ui, None);
        self.clear(ui, None);
        self.cache.clear();
        let app = ui.global::<App>();
        app.set_lyrics_open(false);
        app.set_lyrics_tab(false);
    }

    fn store(&mut self) -> Result<&mut SqliteStorage, &'static str> {
        if self.storage.is_none() {
            self.storage = Some(custom::open_store()?);
        }
        self.storage.as_mut().ok_or("Lyrics storage is unavailable")
    }

    fn set_offset(&mut self, ui: &MainWindow, offset_ms: i32) {
        self.offset_ms = offset_ms;
        ui.global::<App>().set_lyrics_offset(offset_ms as f32);
    }

    fn offer(&mut self, ui: &MainWindow, lyrics: Lyrics, source: &'static str) {
        if lyrics.lines.is_empty() || self.sources.iter().any(|(name, _)| *name == source) { return; }
        self.sources.push((source, lyrics));
        let word_timed = |lyrics: &Lyrics| lyrics.lines.iter().any(|line| line.word_cues.len() > 1);
        let flow = ui.global::<App>().get_lyrics_flow_index();
        let better_timing = self.sources.last().is_some_and(|(_, lyrics)| lyrics.synced && word_timed(lyrics))
            && self.sources.get(flow as usize).is_some_and(|(_, lyrics)| !word_timed(lyrics));
        if self.sources.last().is_some_and(|(_, lyrics)| lyrics.synced) && (flow < 0 || better_timing) {
            ui.global::<App>().set_lyrics_flow_index((self.sources.len() - 1) as i32);
        }
        ui.global::<App>().set_lyrics_providers(ModelRc::new(VecModel::from(
            self.sources.iter().map(|(name, _)| slint::SharedString::from(*name)).collect::<Vec<_>>()
        )));
        // Providers race. Prefer timed lines once available, unless the
        // listener has chosen a source or supplied their own text.
        if self.sources.len() == 1 || (!self.manual_source
            && self.sources[self.selected].0 != "My lyrics"
            && (!self.sources[self.selected].1.synced || (better_timing && ui.global::<App>().get_lyrics_flow()))
            && self.sources.last().is_some_and(|(_, lyrics)| lyrics.synced)) {
            self.select(ui, self.sources.len() - 1);
        }
    }

    fn select(&mut self, ui: &MainWindow, index: usize) {
        let Some((source, lyrics)) = self.sources.get(index) else { return };
        self.selected = index;
        let app = ui.global::<App>();
        let rows = flow_rows(lyrics, f64::from(app.get_duration_seconds()) * 1000.);
        let timing = if lyrics.synced { "Synced lyrics" } else { "Plain lyrics" };
        app.set_lyrics_source(format!("{source} · {timing}").into());
        app.set_lyrics_provider((*source).into());
        app.set_lyrics_provider_index(index as i32);
        app.set_lyrics_lines(ModelRc::new(VecModel::from(rows)));
        app.set_lyrics_synced(lyrics.synced);
        app.set_lyrics_status("".into());
    }

    fn update(&mut self, ui: &MainWindow, track: Option<&Track>, position: f64, catalog: Option<&oryva_platform::catalog::Catalog>, owner: Option<&str>) {
        self.set_owner(ui, owner);
        let app = ui.global::<App>();
        let queue_open = if app.get_fullscreen_player() { app.get_fullscreen_queue_open() }
            else { ui.global::<Shell>().get_queue_open() };
        if !queue_open { app.set_lyrics_tab(false); }
        let visible = app.get_fullscreen_player() || app.get_lyrics_open() || (queue_open && app.get_lyrics_tab());
        let target = visible.then(|| track.map(|track| track.id.clone())).flatten();
        if self.target != target {
            self.clear(ui, target);
        }

        // At most one background request; rapid skipping does not spawn an
        // unbounded number of sockets. Old results never reach another track.
        let result = self.pending.as_ref().and_then(|pending| match pending.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Disconnected) => Some(Err("Lyrics request stopped".into())),
            Err(TryRecvError::Empty) => None,
        });
        if let Some(result) = result {
            let pending = self.pending.take().unwrap();
            if !pending.cancelled.load(Ordering::Relaxed) && self.target.as_deref() == Some(pending.id.as_str()) {
                match result {
                    Ok(Some(lyrics)) => {
                        self.cache.retain(|(id, _)| id != &pending.id);
                        self.cache.push_back((pending.id, lyrics.clone()));
                        while self.cache.len() > 24 { self.cache.pop_front(); }
                        self.offer(ui, lyrics, "LRCLIB");
                    }
                    _ if !self.sources.is_empty() => {}
                    Ok(None) => app.set_lyrics_status("No results found".into()),
                    Err(error) => app.set_lyrics_status(error.into()),
                }
            }
        }

        if let Some(extra) = &self.extra {
            match extra.result.try_recv() {
                Err(TryRecvError::Disconnected) => self.extra = None,
                Ok((name, lyrics)) if !extra.cancel.load(Ordering::Acquire) => self.offer(ui, lyrics, name),
                _ => {}
            }
        }
        if let Some(track) = track.filter(|_| visible) {
            if !self.attempted {
                self.attempted = true;
                self.needs_provider = self.show_immediate(ui, track, catalog.is_some());
            }
            if self.extra_needed && self.extra.is_none() && !track.id.starts_with("local:")
                && let Some(catalog) = catalog {
                self.extra_needed = false;
                let cancel = Arc::new(AtomicBool::new(false));
                let (send, result) = mpsc::sync_channel(3);
                for source in ["Element", "YouTube Music", "Genius"] {
                    if source == "Element" && !catalog.element.connected() { continue; }
                    let (send, flag, track, catalog) = (send.clone(), cancel.clone(), track.clone(), catalog.clone());
                    let _ = std::thread::Builder::new().name("lyrics-source".into()).spawn(move || {
                        let lyrics = match source {
                            "Element" => catalog.element.lyrics(&track, &flag),
                            "Genius" => genius::find(&track, &flag),
                            _ => catalog.youtube_music_lyrics(&track, &flag),
                        };
                        if let Some(lyrics) = lyrics && !flag.load(Ordering::Acquire) { let _ = send.send((source, lyrics)); }
                    });
                }
                self.extra = Some(ExtraSources { cancel, result });
            }
            if self.needs_provider && self.pending.is_none() {
                self.needs_provider = false;
                self.start_provider_request(ui, track);
            }
        }
        app.set_lyrics_pending(self.sources.is_empty() && self.target.is_some() && (self.needs_provider || self.extra.is_some() || self.pending.as_ref()
            .is_some_and(|request| !request.cancelled.load(Ordering::Relaxed))));
        let active = self.sources.get(self.selected).filter(|(_, lyrics)| lyrics.synced).map_or(-1, |(_, lyrics)| {
            let time = position - f64::from(self.offset_ms) + f64::from(LINE_LEAD_MS - PRESENTATION_DELAY_MS);
            lyrics.lines.partition_point(|line| line.at_ms.is_some_and(|at| at as f64 <= time)) as i32 - 1
        });
        if app.get_lyrics_current() != active { app.set_lyrics_current(active); }
    }

    /// Remote results may supplement custom text, but never send local tracks.
    fn show_immediate(&mut self, ui: &MainWindow, track: &Track, online: bool) -> bool {
        let app = ui.global::<App>();
        if let Some(owner) = self.owner.clone() {
            match self.store().and_then(|store| custom::load(store, &owner, &track.id)) {
                Ok(saved) => {
                    self.set_offset(ui, saved.offset_ms);
                    if !saved.content.is_empty() {
                        self.offer(ui, Lyrics::from_text(&saved.content), "My lyrics");
                    }
                }
                Err(error) => {
                    app.set_lyrics_timing_error(error.into());
                }
            }
        }
        if let Some(lyrics) = self.cache.iter().find(|(id, _)| id == &track.id).map(|(_, lyrics)| lyrics.clone()) {
            self.offer(ui, lyrics, "LRCLIB");
            return false;
        }
        if track.id.starts_with("local:") {
            let embedded = crate::local_media::root()
                .and_then(|root| oryva_platform::local_media::read_record(&root, &track.id))
                .and_then(|record| record.lyrics)
                .map(|text| Lyrics::from_text(&text))
                .filter(|lyrics| !lyrics.lines.is_empty());
            if let Some(lyrics) = embedded {
                self.offer(ui, lyrics, "Local file");
            } else if self.sources.is_empty() {
                app.set_lyrics_status("No embedded lyrics in this local file".into());
            }
            return false;
        }
        if !online && self.sources.is_empty() {
            app.set_lyrics_status("Lyrics unavailable in offline mode".into());
        }
        online
    }

    fn start_provider_request(&mut self, ui: &MainWindow, track: &Track) {
        let app = ui.global::<App>();
        if self.client.is_none() { self.client = LyricsClient::new().ok(); }
        let Some(client) = self.client.clone() else {
            app.set_lyrics_status("Lyrics service unavailable".into());
            return;
        };
        let track = track.clone();
        let id = track.id.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let (sender, result) = mpsc::sync_channel(1);
        let spawn = std::thread::Builder::new().name("oryva-lyrics".into()).spawn(move || {
            let _ = sender.send(client.find(&track, &flag));
        });
        if spawn.is_ok() {
            self.pending = Some(Pending { id, cancelled, result });
        } else {
            app.set_lyrics_status("Could not start lyrics request".into());
        }
    }

    fn adjust(&mut self, ui: &MainWindow, amount: f32, relative: bool) {
        if !amount.is_finite() || !self.sources.get(self.selected).is_some_and(|(_, lyrics)| lyrics.synced) { return; }
        let adjusted = |offset: i32| {
            let base = if relative { offset } else { 0 };
            base.saturating_add(amount.round() as i32).clamp(-MAX_OFFSET_MS, MAX_OFFSET_MS)
        };
        let app = ui.global::<App>();
        let offset = if let (Some(owner), Some(track_id)) = (self.owner.clone(), self.target.clone()) {
            match self.store().and_then(|store| custom::update(store, &owner, &track_id, |lyrics| {
                lyrics.offset_ms = adjusted(lyrics.offset_ms);
            })) {
                Ok(saved) => saved.offset_ms,
                Err(error) => { app.set_lyrics_timing_error(error.into()); return; }
            }
        } else {
            adjusted(self.offset_ms)
        };
        app.set_lyrics_timing_error("".into());
        self.set_offset(ui, offset);
    }

    fn close_editor(&mut self, ui: &MainWindow) {
        self.editor = None;
        let app = ui.global::<App>();
        app.set_lyrics_editor_open(false);
        app.set_lyrics_editor_text("".into());
        app.set_lyrics_editor_title("".into());
        app.set_lyrics_editor_existing(false);
        app.set_lyrics_editor_ready(false);
        app.set_lyrics_editor_error("".into());
    }

    fn open_editor(&mut self, ui: &MainWindow, owner: &str, track_id: String, title: String) {
        self.set_owner(ui, Some(owner));
        self.close_editor(ui);
        let app = ui.global::<App>();
        match self.store().and_then(|store| custom::load(store, owner, &track_id)) {
            Ok(saved) => {
                app.set_lyrics_editor_existing(!saved.content.is_empty());
                app.set_lyrics_editor_text(saved.content.into());
                app.set_lyrics_editor_ready(true);
            }
            Err(error) => app.set_lyrics_editor_error(error.into()),
        }
        self.editor = Some(Rc::new(EditorTarget { owner: owner.into(), track_id }));
        app.set_lyrics_editor_title(title.into());
        app.set_lyrics_editor_open(true);
    }

    fn save_editor(&mut self, ui: &MainWindow, owner: Option<&str>, remove: bool) {
        let Some(editor) = self.editor.clone().filter(|editor| Some(editor.owner.as_str()) == owner) else { return; };
        let app = ui.global::<App>();
        if !app.get_lyrics_editor_ready() { return; }
        let text = if remove { "".into() } else { app.get_lyrics_editor_text() };
        let result = custom::normalize(text.as_str()).and_then(|text| {
            self.store().and_then(|store| custom::update(store, &editor.owner, &editor.track_id, |lyrics| {
                lyrics.content.clone_from(&text);
            }))
        });
        match result {
            Ok(_) => {
                self.close_editor(ui);
                if self.target.as_deref() == Some(editor.track_id.as_str()) {
                    self.clear(ui, None);
                }
            }
            Err(error) => app.set_lyrics_editor_error(error.into()),
        }
    }

    pub(crate) fn forget_local(&mut self, ui: &MainWindow, track_id: &str) {
        if self.editor.as_ref().is_some_and(|editor| editor.track_id == track_id) {
            self.close_editor(ui);
        }
        if self.target.as_deref() == Some(track_id) {
            self.clear(ui, None);
        }
    }
}

pub(crate) fn clear_local_track(owner: &str, track_id: &str) -> Result<(), &'static str> {
    let mut store = custom::open_store()?;
    custom::update(&mut store, owner, track_id, |lyrics| *lyrics = SavedLyrics::default())?;
    Ok(())
}

pub(crate) fn publish(ui: &MainWindow, state: &mut State) {
    let player = &state.desktop.player;
    let (track, position) = state.mirror.as_ref().map(|r| (Some(&r.queue[0]), r.position()))
        .unwrap_or_else(|| (player.queue().current(), player.position_ms));
    state.lyrics_view.update(ui, track, position, state.catalog.as_ref(), state.desktop.account_owner());
}

fn change_offset(ui: &MainWindow, state: &mut State, offset: f32, relative: bool) {
    let owner = state.desktop.account_owner();
    let current = state.mirror.as_ref().map(|r| &r.queue[0]).or_else(|| state.desktop.player.queue().current()).map(|track| track.id.as_str());
    let view = &mut state.lyrics_view;
    if current == view.target.as_deref() && owner == view.owner.as_deref() {
        view.adjust(ui, offset, relative);
    }
    publish(ui, state);
}

pub(crate) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) {
    let app = ui.global::<App>();
    app.on_flow_frame(flow_frame);
    app.set_lyrics_delay(PRESENTATION_DELAY_MS);
    app.on_lyrics_active_line(active_line_at);
    app.set_lyrics_editor_font("SF Pro Display".into());
    let weak = ui.as_weak();
    let with_state = move |action: &dyn Fn(&MainWindow, &mut State)| {
        if let Some(ui) = weak.upgrade() && let Ok(mut state) = state.try_borrow_mut() {
            action(&ui, &mut state);
        }
    };
    app.on_request_lyrics({
        let with_state = with_state.clone();
        move || with_state(&publish)
    });
    app.on_select_lyrics_provider({
        let with_state = with_state.clone();
        move |index| with_state(&|ui, state| {
            let current = state.mirror.as_ref().map(|r| &r.queue[0]).or_else(|| state.desktop.player.queue().current());
            if current.map(|t| t.id.as_str()) != state.lyrics_view.target.as_deref()
                || state.desktop.account_owner() != state.lyrics_view.owner.as_deref() { return; }
            if (index as usize) >= state.lyrics_view.sources.len() { return; }
            state.lyrics_view.manual_source = true;
            state.lyrics_view.select(ui, index as usize);
            publish(ui, state);
        })
    });
    app.on_adjust_lyrics_offset({
        let with_state = with_state.clone();
        move |delta| with_state(&|ui, state| change_offset(ui, state, delta, true))
    });
    app.on_set_lyrics_offset_value({
        let with_state = with_state.clone();
        move |offset| with_state(&|ui, state| change_offset(ui, state, offset, false))
    });
    app.on_edit_track_lyrics({
        let with_state = with_state.clone();
        move |index| with_state(&|ui, state| {
            if ui.global::<Auth>().get_locked() { return; }
            let Some(owner) = state.desktop.account_owner() else { return; };
            let track = if index == -1 { state.mirror.as_ref().map(|r| &r.queue[0]).or_else(|| state.desktop.player.queue().current()) }
                else { usize::try_from(index).ok().and_then(|index| state.track(index)) };
            if let Some((id, title)) = track.map(|track| (track.id.clone(), track.title.clone())) {
                state.lyrics_view.open_editor(ui, owner, id, title);
            }
        })
    });
    app.on_close_lyrics_editor({
        let with_state = with_state.clone();
        move || with_state(&|ui, state| state.lyrics_view.close_editor(ui))
    });
    app.on_save_lyrics_editor({
        let with_state = with_state.clone();
        move |remove| with_state(&|ui, state| {
            if ui.global::<Auth>().get_locked() { return; }
            state.lyrics_view.save_editor(ui, state.desktop.account_owner(), remove);
            publish(ui, state);
        })
    });
    app.on_lyrics_text_format(|text| {
        if text.len() > custom::MAX_TEXT_BYTES || text.trim().is_empty() { return "".into(); }
        if oryva_platform::lyrics::looks_like_lrc(text.as_str()) { "Synced (LRC)" } else { "Plain text" }.into()
    });
    app.on_load_lyrics_file(move || {
        let editor = RefCell::new(None);
        with_state(&|ui, state| {
            if ui.global::<App>().get_lyrics_editor_ready() {
                // The callback can re-enter Oryva while the native file picker runs.
                editor.replace(state.lyrics_view.editor.clone());
            }
        });
        let Some(editor) = editor.into_inner() else { return; };
        let Some(result) = pick_lyrics_file() else { return; };
        with_state(&|ui, state| {
            if ui.global::<Auth>().get_locked() || state.desktop.account_owner() != Some(editor.owner.as_str())
                || !state.lyrics_view.editor.as_ref().is_some_and(|current| Rc::ptr_eq(current, &editor)) { return; }
            let app = ui.global::<App>();
            match &result {
                Ok(text) => {
                    app.set_lyrics_editor_text(text.as_str().into());
                    app.set_lyrics_editor_error("".into());
                }
                Err(error) => app.set_lyrics_editor_error((*error).into()),
            }
        });
    });
}

fn pick_lyrics_file() -> Option<Result<String, &'static str>> {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        let path = rfd::FileDialog::new().add_filter("Lyrics text", &["lrc", "txt"]).pick_file()?;
        Some(custom::read_file(&path))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    Some(Err("File picker not implemented on this platform"))
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use oryva_core::storage::{SnapshotKey, SnapshotStorage};
    use slint::platform::{Platform, PlatformError, WindowAdapter, software_renderer::MinimalSoftwareWindow};

    #[test]
    fn flow_respects_cue_spacing_without_singing_through_breaks() {
        let lyrics = Lyrics::from_text("[00:00]One two\n[00:04]Three four\n[00:25]Five\n[00:32]Six");
        let rows = flow_rows(&lyrics, 0.);
        let spans: Vec<_> = rows.iter().map(|r| r.words.iter().last().unwrap().end).collect();
        assert!(spans[0] > 3500. && spans[0] < 4000.);
        assert!(spans[1] < 1000., "long instrumental gap");
        assert!(spans[2] > 5000. && spans[2] < 6500., "sparse phrase");
        assert!(spans[3] < 1000., "unanchored ending");
        assert_eq!(flow_rows(&Lyrics::from_text("No timestamps"), 0.)[0].words.row_count(), 0);
    }

    #[test]
    fn enhanced_lrc_keeps_word_times_across_repeated_lines_and_offsets() {
        let lyrics = Lyrics::from_text("[offset:100]\n[00:02][00:12]Да <00:02.30>нет<00:03.50>");
        let rows = flow_rows(&lyrics, 20000.);
        assert_eq!(rows[1].timestamp_ms, 12100.);
        for row in rows {
            assert_eq!(row.text.as_str(), "Да нет");
            let last = row.words.row_data(1).unwrap();
            assert_eq!((last.start, last.end), (300., 1500.));
            let frame = flow_frame(row, 350.);
            assert_eq!(frame.before.as_str(), "Да ");
            assert_eq!(frame.letter.as_str(), "н");
        }
    }

    #[test]
    fn active_line_is_delayed_450ms_and_honors_offset() {
        let lines = ModelRc::new(VecModel::from(vec![
            LyricRow { timestamp_ms: 0., ..Default::default() },
            LyricRow { timestamp_ms: 2000., ..Default::default() },
            LyricRow { timestamp_ms: 5000., ..Default::default() },
        ]));
        assert_eq!(active_line_at(lines.clone(), 334., 0.), -1);
        assert_eq!(active_line_at(lines.clone(), 335., 0.), 0);
        assert_eq!(active_line_at(lines.clone(), 2334., 0.), 0);
        assert_eq!(active_line_at(lines.clone(), 2335., 0.), 1);
        assert_eq!(active_line_at(lines.clone(), 3335., 1000.), 1);
        assert_eq!(active_line_at(lines.clone(), 1885., -450.), 1);
        assert_eq!(active_line_at(lines.clone(), 5335., 0.), 2);
        let plain = ModelRc::new(VecModel::from(vec![
            LyricRow { timestamp_ms: -1., ..Default::default() },
        ]));
        assert_eq!(active_line_at(plain, 9000., 0.), -1);
    }

    #[test]
    fn fast_syllables_finish_before_the_next_grapheme() {
        let rows = flow_rows(&Lyrics::from_text("[00:00]быстро<00:00.24>"), 2000.);
        let frame = flow_frame(rows[0].clone(), 40.);
        assert_eq!(frame.letter.as_str(), "б");
        assert_eq!(frame.alpha, 1.);
    }

    #[test]
    fn flow_weights_words_and_rewinds_without_splitting_graphemes() {
        let lyrics = Lyrics::from_text("[00:00]Я  ма\u{301}ма\n[00:04]Конец");
        let rows = flow_rows(&lyrics, 4500.);
        let first = rows[0].words.row_data(0).unwrap();
        assert_eq!(first.end, (3650_f64 * 3. / (3. + (2. + 5_f64.sqrt()) * 1.18)).round() as f32);
        let frame = flow_frame(rows[0].clone(), first.end + 600.);
        assert_eq!(frame.before.as_str(), "Я  ");
        assert_eq!(frame.sung.as_str(), "м");
        assert_eq!(frame.letter.as_str(), "а\u{301}");
        assert_eq!(frame.rest.as_str(), "ма");
        assert_eq!(flow_frame(rows[0].clone(), 100.).letter.as_str(), "Я");
        assert_eq!(rows[1].words.row_data(0).unwrap().end, 410.);
    }

    struct Headless(Rc<MinimalSoftwareWindow>);
    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn custom_text_survives_discovery_and_chooser_resets_on_track_change() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        let app = ui.global::<App>();
        let track = Track { id: "fixture".into(), ..Track::default() };
        let owner = "fixture:listener";
        let mut store = SqliteStorage::open(":memory:").unwrap();
        custom::update(&mut store, owner, &track.id, |saved| saved.content = "Fixture".into()).unwrap();
        let mut view = View {
            owner: Some(owner.into()), storage: Some(store),
            cache: VecDeque::from([(track.id.clone(), Lyrics::from_text("[00:01] Fixture"))]),
            ..View::default()
        };
        assert!(!view.show_immediate(&ui, &track, false));
        assert_eq!(app.get_lyrics_providers().row_count(), 2);
        assert_eq!(app.get_lyrics_provider(), "My lyrics");
        assert!(!app.get_lyrics_synced());
        assert_eq!(app.get_lyrics_flow_index(), 1);
        assert_eq!(app.get_lyrics_provider_index(), 0);
        view.select(&ui, 1);
        assert_eq!(app.get_lyrics_provider_index(), 1);
        assert_eq!(app.get_lyrics_provider(), "LRCLIB");
        assert!(app.get_lyrics_synced());
        view.clear(&ui, Some("other".into()));
        view.select(&ui, 1);
        assert_eq!(app.get_lyrics_providers().row_count(), 0);
        assert_eq!(app.get_lyrics_flow_index(), -1);
        assert!(app.get_lyrics_provider().is_empty());
        view.offer(&ui, Lyrics::from_text("Plain"), "YouTube Music");
        view.offer(&ui, Lyrics::from_text("[00:01] Timed"), "LRCLIB");
        assert_eq!(app.get_lyrics_provider(), "LRCLIB");
        assert!(app.get_lyrics_flow() && app.get_lyrics_synced());
        view.offer(&ui, Lyrics::from_text("[00:01]One <00:01.40>two<00:02.30>"), "Element");
        assert_eq!(app.get_lyrics_provider(), "Element");
        assert_eq!(app.get_lyrics_flow_index(), 2);
        view.clear(&ui, Some("third".into()));
        view.offer(&ui, Lyrics::from_text("Plain"), "YouTube Music");
        view.manual_source = true;
        view.offer(&ui, Lyrics::from_text("[00:01] Timed"), "LRCLIB");
        assert_eq!(app.get_lyrics_provider(), "YouTube Music");
    }

    #[test]
    fn unreadable_custom_lyrics_leave_cached_and_provider_fallback_available() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        let app = ui.global::<App>();
        let track = Track { id: "synthetic-remote".into(), ..Track::default() };
        let owner = "fixture:listener";
        let mut store = SqliteStorage::open(":memory:").unwrap();
        store.save(SnapshotKey::TrackLyrics { owner, track_id: &track.id }, None, b"invalid JSON").unwrap();
        let mut view = View {
            owner: Some(owner.into()),
            storage: Some(store),
            cache: VecDeque::from([(track.id.clone(), Lyrics::from_text("[00:01] cached fixture"))]),
            ..View::default()
        };

        assert!(!view.show_immediate(&ui, &track, true));
        assert_eq!(app.get_lyrics_source(), "LRCLIB · Synced lyrics");
        assert_eq!(app.get_lyrics_timing_error(), "Could not read your lyrics");

        view.clear(&ui, Some(track.id.clone()));
        view.cache.clear();
        assert!(view.show_immediate(&ui, &track, true));
        assert_eq!(app.get_lyrics_timing_error(), "Could not read your lyrics");
    }
}
