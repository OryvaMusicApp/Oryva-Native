//! My tracks: device-local media and collection actions.
use std::{cell::RefCell, collections::{HashMap, VecDeque}, path::{Path, PathBuf}, rc::Rc, sync::mpsc::{self, Receiver, TryRecvError}, time::{Duration, Instant}};
use oryva_core::{client_track::Track, player_state::PlayerState};
use oryva_platform::local_media::{self, LocalRecord};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use crate::{App, Auth, MainWindow, State, publish_player, track_search::Query};
mod importer;
use importer::{Batch, Progress};

struct ResultSet {
    records: Vec<LocalRecord>,
    message: String,
    removed: Option<Removal>,
}

struct Removal {
    id: String,
    owner: Option<String>,
}

struct DropBatch {
    files: Batch,
    last_event: Instant,
}

#[derive(Default)]
pub struct View {
    pending: Option<Receiver<ResultSet>>,
    progress: Option<Progress>,
    unlikes: VecDeque<Removal>,
    dropped: Option<DropBatch>,
    picking: bool,
    loaded: bool,
    failed: bool,
    was_visible: bool,
    pub indices: Vec<usize>,
}
impl View {
    pub fn invalidate(&mut self) {
        // Imports and removals are device-local even if the account changes.
        self.unlikes.clear();
        self.loaded = false;
        self.failed = false;
        self.was_visible = false;
        self.indices.clear();
    }

    pub(crate) fn start(&mut self, root: PathBuf, paths: Vec<PathBuf>) {
        self.start_import(root, paths.into_iter().collect());
    }

    fn start_import(&mut self, root: PathBuf, files: Batch) {
        if self.pending.is_some() { return; }
        let progress = files.progress();
        self.progress = progress.clone();
        self.start_worker(root, move |root| files.run(root, progress));
    }

    fn start_worker(&mut self, root: PathBuf, work: impl FnOnce(&Path) -> ResultSet + Send + 'static) {
        if self.pending.is_some() { return; }
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = sender.send(work(&root));
        });
        self.pending = Some(receiver);
    }
}
pub fn root() -> Option<PathBuf> { crate::desktop::profile_dir().ok().map(|directory| directory.join("local-media")) }

#[cfg(not(target_os = "android"))]
pub(crate) fn drop_event(ui: &MainWindow, state: &mut State, event: &slint::winit_030::winit::event::WindowEvent) -> bool {
    use slint::winit_030::winit::event::WindowEvent;

    let app = ui.global::<App>();
    let shell = ui.global::<crate::Shell>();
    let available = app.get_page() == 10 && !ui.global::<Auth>().get_locked()
        && !shell.get_settings_open() && !shell.get_search_open() && !app.get_fullscreen_player()
        && !app.get_lyrics_editor_open() && app.get_playlist_picker_track() < 0
        && app.get_local_remove_index() < 0 && !state.local_media.picking;
    match event {
        WindowEvent::HoveredFile(_) if available => {
            app.set_local_dragging(true);
            true
        }
        WindowEvent::HoveredFileCancelled => {
            let hovering = app.get_local_dragging();
            app.set_local_dragging(false);
            hovering
        }
        WindowEvent::DroppedFile(path) if available => {
            app.set_local_dragging(false);
            let now = Instant::now();
            let batch = state.local_media.dropped.get_or_insert_with(|| DropBatch {
                files: Batch::default(), last_event: now,
            });
            batch.last_event = now;
            batch.files.push(path.clone());
            true
        }
        _ => false,
    }
}

pub(crate) fn discard_missing(player: &mut PlayerState) {
    let Some(root) = root() else { return };
    let mut missing = HashMap::new();
    let _ = player.edit_queue(0.0, |queue| queue.discard_unavailable(|track| {
        track.id.starts_with("local:") && *missing.entry(track.id.clone())
            .or_insert_with(|| local_media::audio_path(&root, &track.id).is_none())
    }));
}

pub fn tick(ui: &MainWindow, state: &mut State) {
    let app = ui.global::<App>();
    let visible = app.get_page() == 10;
    app.set_local_importing(state.local_media.progress.is_some());
    if visible && !state.local_media.was_visible && state.local_media.failed {
        state.local_media.loaded = false;
        state.local_media.failed = false;
    }
    if visible && !state.local_media.was_visible && state.local_media.loaded {
        refresh_rows(ui, state);
    }
    if visible && state.local_media.pending.is_some() {
        app.set_local_busy(true);
        if let Some(message) = state.local_media.progress.as_mut().and_then(Progress::update) {
            app.set_local_status(message.into());
        }
    }
    state.local_media.was_visible = visible;
    let result = state.local_media.pending.as_ref().and_then(|pending| match pending.try_recv() {
        Ok(result) => Some(Ok(result)), Err(TryRecvError::Disconnected) => Some(Err(())), Err(TryRecvError::Empty) => None,
    });
    if let Some(result) = result {
        state.local_media.pending = None;
        state.local_media.progress = None;
        app.set_local_busy(false);
        match result {
            Ok(result) => {
                if let Some(removal) = result.removed { finish_removal(ui, state, removal); }
                state.local_media.indices = state.register_tracks(result.records.into_iter().map(|record| record.track).collect());
                state.local_media.loaded = true;
                state.local_media.failed = false;
                app.set_local_count(state.local_media.indices.len() as i32);
                app.set_local_count_ready(true);
                if visible { refresh_rows(ui, state); }
                crate::refresh_search_library(ui, state, false);
                app.set_local_status(result.message.into());
            }
            Err(_) => {
                state.local_media.loaded = true;
                state.local_media.failed = true;
                app.set_local_status("Local media worker stopped. Reopen My tracks to retry.".into());
            }
        }
    }
    sync_unlike(ui, state);
    if state.local_media.pending.is_none() && !state.local_media.picking
        && state.local_media.dropped.as_ref().is_some_and(|batch| batch.last_event.elapsed() >= Duration::from_millis(100)) {
        let batch = state.local_media.dropped.take().expect("settled drop batch");
        if let Some(root) = root() {
            state.local_media.start_import(root, batch.files);
            app.set_local_busy(true);
            app.set_local_status("Importing audio on this device…".into());
        } else {
            app.set_local_status("Device storage is unavailable".into());
        }
    }
    // Reuse the same asynchronous scan for the Library tile and My tracks.
    // Do not register any device content before sign-in or for a hidden tile.
    if !state.local_media.loaded && state.local_media.pending.is_none() && state.local_media.dropped.is_none() && !state.local_media.picking
        && (visible || (!ui.global::<Auth>().get_locked() && state.desktop.player.preferences.show_local_collection
            && (app.get_page() == 3 || ui.global::<crate::Shell>().get_search_open()))) {
        if let Some(root) = root() {
            state.local_media.start(root, Vec::new());
            app.set_local_busy(visible);
            app.set_local_status("Loading this device…".into());
        } else {
            state.local_media.loaded = true;
            state.local_media.failed = true;
            app.set_local_busy(false);
            app.set_local_status("Device storage is unavailable".into());
        }
    }
}

pub(crate) fn refresh_rows(ui: &MainWindow, state: &State) {
    let app = ui.global::<App>();
    let query = Query::new(&app.get_local_query());
    let rows = state.local_media.indices.iter().copied()
        .filter(|&index| state.track(index).is_some_and(|track| query.matches(track)))
        .map(|index| state.track_row(index)).collect::<Vec<_>>();
    app.set_local_count(state.local_media.indices.len() as i32);
    app.set_local_tracks(ModelRc::new(VecModel::from(rows)));
}

fn finish_removal(ui: &MainWindow, state: &mut State, removal: Removal) {
    let app = ui.global::<App>();
    state.lyrics_view.forget_local(ui, &removal.id);
    state.desktop.player.preferences.remove_search_item(&format!("track:{}", removal.id));
    state.desktop.remove_local_from_queue(&removal.id);
    if let Some(index) = state.index_of(&removal.id) {
        let source_device = "the original device";
        if let Some(track) = state.remote_tracks.get_mut(&index) {
            track.only_on_device = Some(source_device.into());
        }
        if let Some(track) = state.local_likes.iter_mut().find(|track| track.id == removal.id) {
            track.only_on_device = Some(source_device.into());
        }
        for model in [app.get_detail_tracks(), ui.get_playlist_tracks()] {
            for (position, mut row) in model.iter().enumerate() {
                if row.index == index as i32 {
                    row.only_on_device = source_device.into();
                    model.set_row_data(position, row);
                }
            }
        }
        if let Some(likes) = &mut state.offline_likes {
            likes.retain(|&liked| liked != index);
            state.liked_ids.remove(&removal.id);
            app.set_track_count(likes.len() as i32);
        }
        crate::account::refresh_playlist_availability(ui, state);
        crate::refresh_likes(ui, state);
    }
    if removal.owner.is_some() && removal.owner.as_deref() == state.desktop.account_owner()
        && state.liked_ids.contains(&removal.id) {
        state.local_media.unlikes.push_back(removal);
    }
    publish_player(ui, state);
}

fn sync_unlike(ui: &MainWindow, state: &mut State) {
    let auth = ui.global::<Auth>();
    if auth.get_busy() || auth.get_locked() { return; }
    let Some(removal) = state.local_media.unlikes.pop_front() else { return };
    if removal.owner.as_deref() != state.desktop.account_owner() { return; }
    if let Some(commands) = &state.account_commands {
        let track = Track { id: removal.id, ..Track::default() };
        crate::account::begin(&auth, commands, crate::account::Command::SetLiked(Box::new(track), false), "Updating Liked Songs…");
    }
}
pub fn install(ui: &MainWindow, state: Rc<RefCell<State>>) {
    let app = ui.global::<App>();
    app.on_cancel_local_import({
        let state = state.clone();
        move || {
            if let Some(p) = &state.borrow().local_media.progress { p.cancel(); }
        }
    });
    app.on_import_local({
        let weak = ui.as_weak();
        let state = state.clone();
        move |folder| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
            {
                let Some(root) = root() else { app.set_local_status("Device storage is unavailable".into()); return; };
                {
                    let mut state = state.borrow_mut();
                    let view = &mut state.local_media;
                    if view.pending.is_some() || view.dropped.is_some() || view.picking { return; }
                    view.picking = true;
                }
                app.set_local_dragging(false);
                let paths = if folder { rfd::FileDialog::new().pick_folder().map(|p| vec![p]) }
                    else { rfd::FileDialog::new().add_filter("Audio", local_media::EXTENSIONS).pick_files() };
                let mut state = state.borrow_mut();
                state.local_media.picking = false;
                let Some(paths) = paths else { return };
                app.set_local_busy(true);
                app.set_local_status("Importing audio on this device…".into());
                state.local_media.start(root, paths);
            }
            #[cfg(target_os = "android")]
            {
                let _ = folder;
                let Some(root) = root() else { app.set_local_status("Device storage is unavailable".into()); return };
                let activity = crate::profile_media::PICKER_ACTIVITY.with_borrow(Clone::clone);
                let mut state = state.borrow_mut();
                if state.local_media.pending.is_some() { return; }
                app.set_local_busy(true);
                app.set_local_status("".into());
                state.local_media.start_worker(root, move |root| {
                    let picked = activity.ok_or("File picker unavailable")
                        .and_then(|a| crate::profile_media::pick_document(a, "pickAudio"));
                    match picked {
                        Ok(Some(bytes)) => {
                            let dir = PathBuf::from(String::from_utf8_lossy(&bytes).into_owned());
                            let batch: Batch = [dir.clone()].into_iter().collect();
                            let result = batch.run(root, None);
                            let _ = std::fs::remove_dir_all(dir);
                            result
                        }
                        other => ResultSet {
                            records: local_media::records(root), removed: None,
                            message: other.err().unwrap_or_default().into(),
                        },
                    }
                });
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
            app.set_local_status("File picker not implemented on this platform".into());
        }
    });
    app.on_play_local({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let indices = state.local_media.indices.clone();
            if indices.is_empty() { return; }
            state.play_catalog(&indices, 0, "local");
            publish_player(&ui, &mut state);
        }
    });
    app.on_shuffle_local({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let tracks = state.local_media.indices.iter().filter_map(|&index| state.track(index).cloned()).collect::<Vec<_>>();
            if tracks.is_empty() { return; }
            state.shuffle_selection(tracks, "local");
            publish_player(&ui, &mut state);
        }
    });
    app.on_queue_local({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let indices = state.local_media.indices.clone();
            if indices.is_empty() { return; }
            state.enqueue(&indices, false);
            publish_player(&ui, &mut state);
            ui.global::<App>().set_local_status(format!("Added {} tracks to the queue", indices.len()).into());
        }
    });
    app.on_filter_local({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            refresh_rows(&ui, &state.borrow());
        }
    });
    app.on_confirm_local_removal({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(row) = usize::try_from(index) else { return };
            let state = state.borrow();
            if state.local_media.pending.is_some() || !state.local_media.indices.contains(&row) { return; }
            let Some(track) = state.track(row) else { return };
            let app = ui.global::<App>();
            app.set_local_remove_title(track.title.as_str().into());
            app.set_local_remove_index(index);
        }
    });
    app.on_remove_local({
        let weak = ui.as_weak();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let Ok(row) = usize::try_from(index) else { return };
            let mut state = state.borrow_mut();
            if app.get_page() != 10 || app.get_local_remove_index() != index
                || state.local_media.pending.is_some() || !state.local_media.indices.contains(&row) { return; }
            app.set_local_remove_index(-1);
            let Some(root) = root() else { app.set_local_status("Device storage is unavailable".into()); return };
            let Some(track) = state.track(row) else { return };
            let removal = Removal { id: track.id.clone(), owner: state.desktop.account_owner().map(str::to_owned) };
            app.set_local_busy(true);
            app.set_local_status("Removing the imported copy…".into());
            state.local_media.start_worker(root, move |root| {
                let (message, removed) = match local_media::remove(root, &removal.id) {
                    Ok(cleaned) => {
                        let lyrics_cleared = removal.owner.as_deref().is_none_or(|owner| crate::lyrics::clear_local_track(owner, &removal.id).is_ok());
                        let message = match (cleaned, lyrics_cleared) {
                            (true, true) => "Removed from My tracks.",
                            (false, true) => "Removed from My tracks. Some imported files could not be deleted.",
                            (true, false) => "Removed from My tracks. Custom lyrics could not be cleared.",
                            (false, false) => "Removed from My tracks. Some imported files and custom lyrics could not be cleared.",
                        };
                        (message.into(), Some(removal))
                    }
                    Err(error) => (format!("Could not remove track: {error}"), None),
                };
                ResultSet { records: local_media::records(root), message, removed }
            });
        }
    });
}
