//! Sends Slint account intents to the platform worker and publishes typed results.
use std::{
    cell::RefCell,
    fs::{self, File, OpenOptions},
    rc::Rc,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

use oryva_core::{
    account::{DailyMix, HistoryItem, Pin, Privacy, Profile, User, UserPlaylistDetails},
    catalog::{DetailKind, Playlist, SearchResult, UserPlaylist},
    client_track::{Track, TrackDate},
    library::LikedLibrary,
};
use oryva_platform::account::{AccountClient, Error, LocalEntry, VaultCleanup, LOCAL_ITEM_PREFIX, is_local_likes, read_local_entries, playlist_cover, playlist_description};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use zeroize::Zeroizing;

mod mixed;
mod electron_art;
mod signup;
mod security;
mod library_cache;

use crate::{
    App, Auth, MainWindow, PrivacyOption, Shell, State, home::MixCard,
    collections, liked_thumbs, profile, publish_player, refresh_likes, track_search,
};

pub(crate) enum Command {
    #[cfg(target_os = "android")]
    ActivityDestroyed,
    Restore,
    Login(String, Zeroizing<String>),
    RestoreAccount(String, Zeroizing<String>),
    CheckSession(String),
    Signup(signup::Action),
    Security(String, security::Action),
    Password(String, Option<(Zeroizing<String>, oryva_platform::account::Verification)>),
    Sync,
    ElementSync(String, oryva_platform::element::Element, u64),
    HistoryMore(Option<String>),
    RefreshHistory,
    VibeSignals {
        owner: String,
        deadline: Instant,
        continuation: Option<(String, Vec<Track>)>,
        result: mpsc::SyncSender<crate::vibe_session::Signals>,
    },
    FlushPlayback,
    Logout {
        owner: String,
        downloads: Option<oryva_platform::audio_cache::AudioCache>,
        youtube: bool,
    },
    Playlist(String, String),
    Preview(String, String, String),
    SetLiked(Box<Track>, bool),
    CreatePlaylist { owner: String, title: String, description: String, cover: Option<Vec<u8>> },
    ProviderSession {
        owner: String,
        request: oryva_platform::integrations::ProviderRequest,
        result: mpsc::SyncSender<Result<oryva_platform::integrations::ProviderSession, &'static str>>,
    },
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    YoutubeSync {
        owner: String,
        disconnect: bool,
        result: mpsc::SyncSender<Result<Option<u64>, oryva_platform::provider_auth::Error>>,
    },
    FollowList {
        owner: String,
        following: bool,
        result: mpsc::SyncSender<Result<Vec<oryva_platform::catalog::PublicProfile>, &'static str>>,
    },
    Comments {
        owner: String,
        track: String,
        action: oryva_platform::account::comments::Action,
        result: mpsc::SyncSender<Result<oryva_platform::account::comments::Update, &'static str>>,
    },
    ImportStep {
        owner: String,
        step: crate::imports::Write,
        result: mpsc::SyncSender<Result<crate::imports::Checkpoint, &'static str>>,
    },
    EditPlaylist(String, String, String, bool),
    DeletePlaylist(String, String),
    CachePlaylist(String, String, mpsc::SyncSender<Vec<Track>>),
    PlaylistCover(String, String, Option<Vec<u8>>),
    SharePlaylist(String, String),
    ShareCatalog(String, String, String, String, String),
    ShareElementTrack(String, oryva_platform::element::Element, u64, String, String, String, String),
    SavePlaylist(Playlist, bool),
    SaveCollection(SearchResult, bool),
    AddPlaylistTrack(String, String, Box<Track>),
    RemovePlaylistItem(String, String, String),
    BulkLikes { owner: String, liked: bool, remaining: Vec<Track>, local: Option<Vec<Track>> },
    Selection { owner: String, id: String, remaining: Vec<PlaylistChange> },
    MovePlaylistItem(String, String, mixed::Move, f64),
    Privacy(Privacy),
    UpdateProfile(serde_json::Value),
    SaveMusic(String, serde_json::Value),
    ReadProfile(String, String, mpsc::SyncSender<Option<Profile>>),
    Follow(String, bool),
    ShareProfile(bool, String, String),
    ProfileMedia(String, crate::profile_media::Action),
    SavePins(Vec<Pin>),
    Catalog(oryva_core::catalog::DetailKind, String, mpsc::SyncSender<Result<oryva_core::catalog::Details, String>>),
    PlaybackUrl {
        owner: String, video_id: String, deadline: Instant,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
        result: mpsc::SyncSender<Result<Option<oryva_platform::account::LinerAudioStream>, String>>,
    },
}

pub(crate) enum PlaylistChange {
    Add(Track),
    Remove(String),
}

#[derive(Default)]
pub(crate) struct PrivacySave {
    pub in_flight: bool,
    pub queued: Option<Privacy>,
    pub rollback: Option<Vec<PrivacyOption>>,
}

enum Event {
    DeletionScheduled(VaultCleanup),
    PasswordUpdated(VaultCleanup),
    PendingDeletion(chrono::DateTime<chrono::FixedOffset>),
    SessionChecked,
    ConnectionFailed(bool),
    Signup(signup::Response),
    PasswordCode(String, oryva_platform::account::EmailReceipt),
    Security(String, security::Reply),
    User(User, String, bool, Option<Result<Box<crate::desktop::AccountPlayer>, String>>),
    Likes(Vec<Arc<Track>>, bool),
    LikesFailed(&'static str, bool),
    LikesCurrent,
    BulkLikes(Vec<Arc<Track>>, Option<Vec<Track>>, Option<&'static str>),
    LocalLikes(Vec<Track>),
    History(oryva_core::account::Page<HistoryItem>, crate::history::PageMode, bool),
    HistoryFailed(&'static str),
    Mixes(Vec<DailyMix>),
    Playlists(String, Vec<UserPlaylist>, electron_art::Artwork, Vec<library_cache::Preview>),
    PlaylistSaved(Playlist, bool),
    SavedCollections(DetailKind, Vec<(SearchResult, i64)>),
    CollectionSaved(SearchResult, bool),
    Playlist(String, UserPlaylistDetails, std::io::Result<Vec<mixed::Placement>>),
    Preview(String, String, String, Option<(usize, Vec<String>)>),
    PlaylistCreated(UserPlaylist, bool),
    PlaylistDeleted(String, Option<Vec<Pin>>, Option<&'static str>),
    PlaylistShared(String, String),
    CatalogShared(String),
    PlaylistStale(String, &'static str),
    Pins(Vec<Pin>),
    PinsSaved(Result<Vec<Pin>, &'static str>),
    Profile(Profile),
    Customization(oryva_platform::catalog::ProfileCustomization),
    MusicSaved(String, oryva_platform::catalog::ProfileCustomization),
    Followed(String, bool, Option<u64>),
    ProfileShared(bool, String, String),
    ProfileMedia(String, crate::profile_media::Response),
    Privacy(Privacy),
    ProfileUpdated(User),
    SignedOut(&'static str),
    Failed(&'static str, bool),
    SyncDone(String),
}

struct Events {
    sender: Sender<Event>,
    window: slint::Weak<MainWindow>,
    signing_out: Arc<std::sync::atomic::AtomicBool>,
}

impl Events {
    fn signing_out(&self) -> bool {
        self.signing_out.load(std::sync::atomic::Ordering::Acquire)
    }

    fn sync_read<T>(&self, read: impl FnOnce() -> T) -> Option<T> {
        if self.signing_out() { return None; }
        let value = read();
        (!self.signing_out()).then_some(value)
    }

    fn send(&self, event: Event) -> Result<(), mpsc::SendError<Event>> {
        self.sender.send(event)?;
        let _ = self
            .window
            .upgrade_in_event_loop(|ui| ui.invoke_account_ready());
        Ok(())
    }
}

#[test]
fn logout_discards_inflight_sync_and_stops_following_reads() {
    let events = Events {
        sender: mpsc::channel().0,
        window: slint::Weak::default(),
        signing_out: Arc::default(),
    };
    let result = events.sync_read(|| {
        events.signing_out.store(true, std::sync::atomic::Ordering::Release);
        "late playlists"
    });
    assert!(result.is_none());
    assert!(events.sync_read(|| panic!("read after logout")).is_none());
}

fn collection_now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

fn account_lock() -> Option<File> {
    // The OS credential is per desktop user, so all native instances use the
    // same lock even if one of them uses a custom fixture/profile directory.
    let dir = dirs_for_lock()?;
    fs::create_dir_all(&dir).ok()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("native-account.lock"))
        .ok()?;
    lock.try_lock().ok()?;
    Some(lock)
}

#[cfg(target_os = "android")]
fn dirs_for_lock() -> Option<std::path::PathBuf> {
    // NativeActivity has no writable desktop HOME. Match the scope of the
    // Android Keystore alias across activities and account/profile changes.
    crate::ANDROID_DATA.get().cloned()
}

#[cfg(not(target_os = "android"))]
fn dirs_for_lock() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    if let Some(data) = oryva_platform::portable_data() {
        return Some(data.join(".oryva-native"));
    }
    if cfg!(target_os = "windows") {
        std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
    } else {
        std::env::var_os("HOME").map(std::path::PathBuf::from)
    }
    .map(|home| home.join(".oryva-native"))
}

fn load_history_days(client: &mut AccountClient, events: &Events, mut cursor: Option<String>, cache: &library_cache::LibraryCache) -> Result<(), Error> {
    use crate::history::PageMode;
    use chrono::{DateTime, Local};
    use std::collections::HashSet;

    let mut mode = if cursor.is_none() { PageMode::Initial } else { PageMode::Older };
    let mut days = HashSet::new();
    let mut seen: HashSet<_> = cursor.iter().cloned().collect();
    // The fourth date marks the end of the first three complete days.
    for batch in 0..40 {
        if events.signing_out() { break; }
        let page = client.history_page_with_cache(cursor.as_deref(), if batch == 0 { 50 } else { 100 }, cache.disk.as_ref())?;
        if events.signing_out() { break; }
        for item in &page.items {
            if let Ok(date) = DateTime::parse_from_rfc3339(&item.listened_at) {
                days.insert(date.with_timezone(&Local).date_naive());
            }
        }
        cursor.clone_from(&page.next_cursor);
        if cursor.as_ref().is_some_and(|next| !seen.insert(next.clone())) {
            return Err(Error::InvalidResponse);
        }
        let filling = cursor.is_some() && days.len() <= 3 && batch < 39;
        if events.send(Event::History(page, mode, filling)).is_err() || !filling { break; }
        mode = PageMode::Older;
    }
    Ok(())
}

fn import_step(client: &mut AccountClient, owner: &str, step: crate::imports::Write)
    -> Result<crate::imports::Checkpoint, &'static str> {
    use crate::imports::{Checkpoint, Write};
    use crate::imports::write_guard::WriteGuard;
    use oryva_platform::account::playlist_source;
    let source = |p: &UserPlaylist| p.description.as_deref().and_then(playlist_source) == Some("yandex");
    let message = |error: Error| error.message();
    let ordered_ids = |mut page: UserPlaylistDetails| {
        page.items.sort_by(|a,b| a.position.total_cmp(&b.position));
        page.items.into_iter().map(|item| Track::from(item.track).id).collect::<Vec<_>>()
    };
    let write_error = |error: Error| match error {
        Error::Network | Error::Timeout | Error::InvalidResponse | Error::Http { status: 500..=599, .. } =>
            crate::imports::UNCONFIRMED,
        _ => error.message(),
    };
    match step {
        Write::ReadLikes => unreachable!("likes are handled by the account library"),
        Write::FindYandex(expected) => {
            let lists = client.playlists().map_err(message)?;
            if let Some(id) = expected {
                if !lists.iter().any(|p| p.id == id && source(p)) {
                    return Err("Imported playlist changed. Check your library.");
                }
                let page = client.playlist(&id).map_err(message)?;
                if page.playlist.id != id || !source(&page.playlist) {
                    return Err("Imported playlist changed. Check your library.");
                }
                return Ok(Checkpoint { id, finished: true, tracks: page.items.into_iter()
                    .map(|item| Track::from(item.track)).collect(), ..Default::default() });
            }
            if lists.iter().any(source) { return Err("Imported playlist changed. Check your library."); }
        }
        Write::Begin(plan) => {
            let pending = plan.pending_label();
            let lists = client.playlists().map_err(message)?;
            if plan.yandex_likes && lists.iter().any(source) {
                return Err("Imported playlist changed. Check your library.");
            }
            // Only reuse an exact, private import from the current account.
            // A title alone never identifies the destination.
            let eligible = |p: &&UserPlaylist| !p.is_public && p.title == plan.title;
            let mut unfinished = lists.iter().filter(eligible)
                .filter(|p| crate::imports::ImportPlan::matches_pending(&pending, p.description.as_deref().unwrap_or_default()));
            if let Some(p) = unfinished.next() {
                if unfinished.next().is_some() { return Err("Multiple unfinished imports. Check your library."); }
                let page = client.playlist(&p.id).map_err(message)?;
                if page.playlist.id != p.id || page.playlist.title != plan.title
                    || page.playlist.is_public || page.playlist.description != p.description {
                    return Err("Imported playlist changed. Check your library.");
                }
                let existing = ordered_ids(page);
                if !plan.ids.starts_with(&existing) { return Err("Imported playlist changed. Check your library."); }
                WriteGuard::for_playlist(owner, &p.id)?.reconcile(existing.len())?;
                return Ok(Checkpoint { id: p.id.clone(), added: existing.len(), ..Default::default() });
            }
            for p in lists.iter().filter(eligible)
                .filter(|p| p.description.as_deref().and_then(playlist_source) == Some(plan.source)) {
                if ordered_ids(client.playlist(&p.id).map_err(message)?) == plan.ids {
                    return Ok(Checkpoint { id: p.id.clone(), added: plan.ids.len(), finished: true, ..Default::default() });
                }
            }
            if plan.lookup_only { return Err("Playlist creation not confirmed. Check your library before restarting import."); }
            let playlist = client.create_playlist_with_description(&plan.title, &pending).map_err(message)?;
            return Ok(Checkpoint { id: playlist.id, ..Default::default() });
        }
        Write::Finish(id, plan) => {
            let page = client.playlist(&id).map_err(message)?;
            let description = page.playlist.description.as_deref().unwrap_or_default();
            let tag = plan.tag();
            let finalized = description == tag;
            if page.playlist.id != id || page.playlist.title != plan.title || page.playlist.is_public
                || (!finalized && !crate::imports::ImportPlan::matches_pending(&plan.pending_label(), description)) || ordered_ids(page) != plan.ids {
                return Err("Imported playlist changed. Check your library.");
            }
            if finalized { return Ok(Checkpoint::default()); }
            client.update_playlist(&id, serde_json::json!({"description":tag})).map_err(message)?;
        }
        Write::Batch(id, offset, tracks) => {
            let complete = WriteGuard::for_playlist(owner, &id)?.send(offset, ||
                client.add_playlist_snapshots(&id, &tracks).map_err(write_error))?;
            return Ok(Checkpoint { added: if complete { tracks.len() } else { 0 }, ..Default::default() });
        }
        Write::Add(id, offset, track) => {
            WriteGuard::for_playlist(owner, &id)?.send(offset, ||
                client.add_playlist_track(&id, &track).map_err(write_error))?;
        }
        Write::Like(track) => { client.set_liked(&track, true).map_err(message)?; }
    }
    Ok(Checkpoint::default())
}

fn request_reset_code(
    available: Result<oryva_platform::account::EmailCapabilities, Error>,
    send: impl FnOnce() -> Result<oryva_platform::account::EmailReceipt, Error>,
) -> Result<oryva_platform::account::EmailReceipt, &'static str> {
    if !available.map_err(|e| signup::auth_message(&e))?.password_reset {
        return Err("Password reset is unavailable.");
    }
    send().map_err(|e| signup::auth_message(&e))
}

#[test]
fn password_reset_checks_capability_before_requesting_mail() {
    use oryva_platform::account::{EmailCapabilities, EmailReceipt};
    let caps = |enabled| Ok(EmailCapabilities { registration_verification: true, password_reset: enabled });
    for unavailable in [caps(false), Err(Error::Network)] {
        assert!(request_reset_code(unavailable, || panic!("unexpected mail")).is_err());
    }
    let receipt = request_reset_code(caps(true), || Ok(EmailReceipt {
        challenge: "fixture".into(), retry_after: 30,
    })).unwrap();
    assert_eq!(receipt.retry_after, 30);
}

fn wait_for_restore(commands: &Receiver<Command>, mut notify: impl FnMut(&'static str) -> bool) -> bool {
    loop {
        match commands.recv() {
            Ok(Command::Restore) => return true,
            #[cfg(target_os = "android")]
            Ok(Command::ActivityDestroyed) => return false,
            Err(_) => return false,
            Ok(Command::Logout { .. }) => {
                if !notify(ACCOUNT_BUSY) { return false; }
            }
            _ => {}
        }
    }
}

const ACCOUNT_BUSY: &str = "Close the other Oryva window and retry.";

#[test]
fn retry_waits_for_restore_and_never_replays_logout() {
    let (tx, rx) = mpsc::channel();
    tx.send(Command::Restore).unwrap();
    tx.send(Command::Logout { owner: String::new(), downloads: None, youtube: false }).unwrap();
    tx.send(Command::Restore).unwrap();
    drop(tx);
    assert!(wait_for_restore(&rx, |_| panic!()));
    let mut messages = Vec::new();
    assert!(wait_for_restore(&rx, |message| { messages.push(message); true }));
    assert_eq!(messages, [ACCOUNT_BUSY]);
    assert!(!wait_for_restore(&rx, |_| panic!()));
}

fn run_worker(commands: Receiver<Command>, events: Events) {
    // Retry must reach a live receiver. Never replay a write or open the
    // credential store while another instance owns the account lock.
    let failed = |message| events.send(Event::Failed(message, true)).is_ok();
    let (_lock, mut client) = loop {
        if !wait_for_restore(&commands, failed) { return; }
        #[allow(unused_mut)]
        let mut acquired = account_lock();
        #[cfg(target_os = "android")]
        for _ in 0..20 {
            if acquired.is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(100));
            acquired = account_lock();
        }
        let Some(lock) = acquired else {
            if !failed(ACCOUNT_BUSY) { return; }
            continue;
        };
        match AccountClient::new() {
            Ok(client) => break (lock, client),
            Err(error) => if !failed(error.message()) { return; },
        }
    };
    let mut library = LikedLibrary::default();
    let mut account_email = String::new();
    let mut account_id = String::new();
    let mut account_owner = String::new();
    let mut player_loaded = false;
    // The confirmation ID is scoped to the most recent correct login. Do
    // not store credentials or a recovery grant in the profile or keyring.
    let mut pending_deletion: Option<(String, String)> = None;
    let mut cache = library_cache::LibraryCache::default();
    let mut playback_delivery = crate::playback_history::DeliveryState::default();
    let mut initial = Some(Command::Restore);
    let mut batch = None;
    let mut vibe_page = None;
    loop {
        // Yield between writes so playback lookups can still meet their deadline.
        let command = match initial.take().map(Ok).unwrap_or_else(|| commands.try_recv()) {
            Ok(command) => command,
            Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => match batch.take().or_else(|| vibe_page.take()).or_else(|| commands.recv().ok()) {
                Some(command) => command,
                None => break,
            },
        };
        let had_session = client.has_session();
        if matches!(command, Command::Login(..) | Command::Signup(..) | Command::Restore | Command::Logout { .. }) {
            pending_deletion = None;
            vibe_page = None;
        }
        // The reset endpoint belongs only to the new account service. Resolve the
        // destination from the worker's session, never from an editable field.
        if let Command::Password(owner, reset) = &command {
            if !had_session || owner != &account_owner || !owner.starts_with("hyprr:") || account_email.is_empty() {
                let _ = events.send(Event::Failed(Error::Expired.message(), false));
                continue;
            }
            let Some((password, verification)) = reset else {
                let event = match request_reset_code(client.email_capabilities(), || {
                    client.request_email_code(&account_email, true)
                }) {
                    Ok(receipt) => Event::PasswordCode(owner.clone(), receipt),
                    Err(message) => Event::Failed(message, false),
                };
                let _ = events.send(event);
                continue;
            };
            if let Err(error) = client.reset_password(&account_email, password, verification) {
                let _ = events.send(Event::Failed(signup::auth_message(&error), false));
                continue;
            }
            // Reset has already invalidated every session. Do not send history
            // or attempt a second logout with credentials the server just revoked.
            let cleanup = client.forget_revoked_session();
            batch = None;
            account_email.clear();
            account_id.clear();
            account_owner.clear();
            library = LikedLibrary::default();
            let _ = events.send(Event::PasswordUpdated(cleanup));
            continue;
        }
        let restoring = matches!(command, Command::Restore);
        let logging_in = matches!(command, Command::Login(..));
        if matches!(command, Command::ImportStep { step: crate::imports::Write::Begin(_)
            | crate::imports::Write::Finish(..)
            | crate::imports::Write::Batch(..) | crate::imports::Write::Add(..), .. } | Command::CreatePlaylist { .. }
            | Command::EditPlaylist(..) | Command::DeletePlaylist(..) | Command::PlaylistCover(..)
            | Command::AddPlaylistTrack(..) | Command::RemovePlaylistItem(..)
            | Command::MovePlaylistItem(..) | Command::Selection { .. } | Command::SetLiked(..)
            | Command::SaveCollection(..) | Command::SavePlaylist(..) | Command::BulkLikes { .. }) {
            cache.invalidate_index();
        }
        let user = match command {
            #[cfg(target_os = "android")]
            Command::ActivityDestroyed => break,
            Command::Restore => client.restore(),
            Command::Signup(action) => {
                if had_session { continue; }
                match signup::execute(&mut client, action) {
                    Ok(user) => Ok(Some(user)),
                    Err(response) => {
                        let _ = events.send(Event::Signup(response));
                        continue;
                    }
                }
            }
            Command::Login(email, password) => {
                if had_session { continue; }
                match client.login(&email, &password) {
                    Err(Error::PendingDeletion { deletion_id, delete_at }) => {
                        pending_deletion = Some((email, deletion_id));
                        let _ = events.send(Event::PendingDeletion(delete_at));
                        continue;
                    }
                    result => result.map(Some),
                }
            }
            Command::RestoreAccount(email, password) => {
                if had_session { continue; }
                match &pending_deletion {
                    Some((address, id)) if address == &email => {
                        let result = client.restore_account(&email, &password, id);
                        if result.is_ok() { pending_deletion = None; }
                        result.map(Some)
                    }
                    _ => Err(Error::InvalidResponse),
                }
            }
            Command::CheckSession(owner) => {
                if had_session && owner == account_owner && owner.starts_with("hyprr:") {
                    let _ = client.check_session();
                    if !client.has_session() {
                        batch = None;
                        account_email.clear();
                        account_owner.clear();
                        library = LikedLibrary::default();
                        let _ = events.send(Event::SignedOut(Error::Expired.message()));
                    }
                }
                let _ = events.send(Event::SessionChecked);
                continue;
            }
            Command::Sync => client.me().map(Some),
            Command::VibeSignals { owner, deadline, continuation, result } => {
                if owner.is_empty() || owner != account_owner || !client.has_session()
                    || Instant::now() >= deadline { continue; }
                // The normal library worker is authoritative for likes. Read
                // up to two history pages, preserving repeated plays and not
                // moving the cursor in the listener's History view.
                let (cursor, mut history) = continuation.map(|(cursor, items)| (Some(cursor), items)).unwrap_or_default();
                if let Ok(page) = client.history_page(cursor.as_deref(), 100) {
                    let has_items = !page.items.is_empty();
                    history.extend(page.items.into_iter().map(|item| Track::from(item.track))
                        .filter(crate::vibe_taste::is_signal).take(200 - history.len()));
                    // Yield to interactive commands (notably PlaybackUrl)
                    // between pages, then recheck the owner before continuing.
                    if cursor.is_none() && has_items && let Some(next) = page.next_cursor
                        && Instant::now() < deadline {
                        vibe_page = Some(Command::VibeSignals { owner, deadline, result,
                            continuation: Some((next, history)) });
                        continue;
                    }
                }
                if client.has_session() {
                    let liked = library.visible().iter().map(AsRef::as_ref)
                        .filter(|track| crate::vibe_taste::is_signal(track)).take(300).cloned().collect();
                    let _ = result.send(crate::vibe_session::Signals { liked, history });
                } else {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::RefreshHistory => {
                if client.has_session() && !account_owner.is_empty() {
                    playback_delivery.deliver(&mut client, &account_owner);
                    match client.history_page_with_cache(None, 50, cache.disk.as_ref()) {
                        Ok(page) => { let _ = events.send(Event::History(page, crate::history::PageMode::Refresh, false)); }
                        Err(error) => { let _ = events.send(Event::HistoryFailed(error.message())); }
                    }
                } else {
                    let _ = events.send(Event::HistoryFailed(Error::Expired.message()));
                }
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::HistoryMore(cursor) => {
                if let Err(error) = load_history_days(&mut client, &events, cursor, &cache) {
                    let _ = events.send(Event::HistoryFailed(error.message()));
                }
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::FlushPlayback => {
                if client.has_session() && !account_owner.is_empty() {
                    playback_delivery.deliver(&mut client, &account_owner);
                    if !client.has_session() {
                        library = LikedLibrary::default();
                        let _ = events.send(Event::SignedOut(Error::Expired.message()));
                    }
                }
                continue;
            }
            Command::PlaybackUrl { owner, video_id, deadline, cancelled, result } => {
                let current = || !cancelled.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < deadline;
                if !current() { continue; }
                if owner != account_owner || !client.has_session() {
                    let reason = if owner != account_owner { "owner mismatch" } else { "no session" };
                    let _ = result.send(Err(format!("Oryva server playback: {reason}")));
                    continue;
                }
                let response = client.resolve_liner_audio(&video_id).map_err(|error| {
                    match error {
                        Error::Http { status, .. } => format!("Oryva server playback: HTTP {status}"),
                        _ => error.message().to_owned(),
                    }
                });
                if current() && client.has_session() {
                    oryva_platform::catalog::playback_debug(format_args!("stage=server_result track={video_id} result={}",
                        match &response { Ok(Some(_)) => "stream", Ok(None) => "no_stream", Err(_) => "error" }));
                    let _ = result.send(response);
                } else if current() {
                    let _ = result.send(Err(response.err().unwrap_or_else(|| "Oryva server playback: session expired".into())));
                }
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::ReadProfile(viewer, id, result) => {
                if viewer != account_owner || viewer.is_empty() || id.is_empty() {
                    let _ = result.send(None);
                    continue;
                }
                let _ = result.send(client.profile(&id).ok());
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::Catalog(kind, id, result) => {
                let response = client.catalog_details(kind, &id).map_err(|error| error.message().to_owned());
                let _ = result.send(response);
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::SavePins(pins) => {
                let result = client.save_pins(&account_id, &pins);
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                } else {
                    if let Ok(saved) = &result { cache.save("sidebar-pins", saved); }
                    let _ = events.send(Event::PinsSaved(result.map_err(|error| error.message())));
                }
                continue;
            }
            Command::Privacy(patch) => {
                // The patch is cloned for the request; it is still
                // needed to confirm the requested values.
                match client.update_privacy(patch.clone()) {
                    Ok(user) => {
                        // The PATCH response confirms the requested
                        // fields. The profile re-read only fills fields
                        // the update response omitted, so a stale
                        // profile can never overwrite a saved change.
                        let confirmed = confirm_privacy(&user.privacy, &patch, client.profile(&user.id).ok().as_ref());
                        if client.has_session() {
                            let _ = events.send(Event::Privacy(confirmed));
                        } else {
                            library = LikedLibrary::default();
                            let _ = events.send(Event::SignedOut(Error::Expired.message()));
                        }
                    }
                    Err(error) if !client.has_session() => {
                        library = LikedLibrary::default();
                        let _ = events.send(Event::SignedOut(error.message()));
                    }
                    Err(error) => {
                        let _ = events.send(Event::Failed(error.message(), false));
                    }
                }
                continue;
            }
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
            Command::YoutubeSync { owner, disconnect, result } => {
                use oryva_platform::provider_auth::{Attempt, Provider, Error as AuthError};
                if owner != account_owner || owner.is_empty() || !client.has_session() {
                    let _ = result.send(Err(AuthError::Cancelled));
                    continue;
                }
                let job = Attempt::new(Provider::Youtube, &owner);
                let _ = result.send(job.sync_tv(&mut client, disconnect));
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::ElementSync(owner, element, epoch) => {
                if owner == account_owner && client.has_session() {
                    element.sync_session(&mut client, &owner, epoch);
                    if !client.has_session() {
                        library = LikedLibrary::default();
                        let _ = events.send(Event::SignedOut(Error::Expired.message()));
                    }
                }
                continue;
            }
            Command::ProviderSession { owner, request, result } => {
                if owner != account_owner || !client.has_session() {
                    let _ = result.send(Err("Account changed"));
                    continue;
                }
                let _ = result.send(client.provider_session(request).map_err(|error| error.message()));
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::FollowList { owner, following, result } => {
                if owner != account_owner || !client.has_session() {
                    let _ = result.send(Err("Account changed"));
                    continue;
                }
                let _ = result.send(client.follow_list(&account_owner, following).map_err(|e| e.message()));
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::Comments { owner, track, action, result } => {
                if owner != account_owner || !client.has_session() {
                    let _ = result.send(Err("Account changed"));
                    continue;
                }
                let initial = matches!(action, oryva_platform::account::comments::Action::Read(None));
                let _ = result.send(client.comments(&track, action).map_err(|e| match e {
                    Error::Http { status: 404, .. } if initial && track.starts_with("el:") =>
                        "Comments are unavailable for this track",
                    _ => e.message(),
                }));
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::ImportStep { owner, step, result } => {
                if owner != account_owner || !client.has_session() {
                    let _ = result.send(Err("Account changed"));
                    continue;
                }
                let reply = if matches!(step, crate::imports::Write::ReadLikes) {
                    client.update_likes(&account_id, &mut library).map(|changed| {
                        if changed {
                            if let Some(snapshot) = library.snapshot() { cache.save("likes", snapshot); }
                            let _ = events.send(Event::Likes(library.visible().to_vec(), false));
                        }
                        crate::imports::Checkpoint {
                            tracks: library.visible().iter().map(|t| (**t).clone()).collect(),
                            ..Default::default()
                        }
                    }).map_err(|e| e.message())
                } else {
                    import_step(&mut client, &owner, step)
                };
                let _ = result.send(reply);
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                }
                continue;
            }
            Command::ProfileMedia(owner, action) => {
                if owner != account_owner || !client.has_session() { continue; }
                let response = crate::profile_media::perform(&mut client, action);
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                } else {
                    let _ = events.send(Event::ProfileMedia(owner, response));
                }
                continue;
            }
            Command::UpdateProfile(patch) => {
                let result = client.update_profile(patch);
                let event = match result {
                    Ok(user) if client.has_session() => Event::ProfileUpdated(user),
                    Err(error) if client.has_session() => Event::Failed(error.message(), false),
                    _ => {
                        library = LikedLibrary::default();
                        Event::SignedOut(Error::Expired.message())
                    }
                };
                let _ = events.send(event);
                continue;
            }
            Command::CachePlaylist(owner, id, reply) => {
                if owner == account_owner && !owner.is_empty() && client.has_session()
                    && let Ok(details) = cache.playlist(&mut client, &id)
                    && details.playlist.id == id
                {
                    let _ = reply.send(details.items.into_iter().map(|item| item.track.into()).collect());
                }
                continue;
            }
            Command::Preview(owner, id, updated) => {
                if owner != account_owner || !client.has_session() { continue; }
                let preview = cache.playlist(&mut client, &id).ok().filter(|d| d.playlist.id == id && d.playlist.updated_at == updated)
                    .map(|details| {
                        let count = details.items.len();
                        let mut covers = Vec::new();
                        for item in details.items {
                            let track: Track = item.track.into();
                            if !track.id.starts_with("local:") && !track.cover_url.is_empty() && !covers.contains(&track.cover_url) {
                                covers.push(track.cover_url);
                                if covers.len() == 4 { break; }
                            }
                        }
                        cache.save(&format!("preview:{id}"), &library_cache::Preview {
                            id: id.clone(), updated: updated.clone(), revision: details.playlist.revision,
                            count, covers: covers.clone(),
                        });
                        (count, covers)
                    });
                if !client.has_session() {
                    library = LikedLibrary::default();
                    let _ = events.send(Event::SignedOut(Error::Expired.message()));
                } else {
                    let _ = events.send(Event::Preview(owner, id, updated, preview));
                }
                continue;
            }
            Command::Logout { owner, downloads, youtube } => {
                events.signing_out.store(false, std::sync::atomic::Ordering::Release);
                if !owner.is_empty() && owner != account_owner {
                    let _ = events.send(Event::Failed(Error::Expired.message(), false));
                    continue;
                }
                batch = None;
                if client.has_session() && !account_owner.is_empty() { playback_delivery.deliver(&mut client, &account_owner); }
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                let youtube_sync_failed = youtube && !owner.is_empty() && {
                    use oryva_platform::provider_auth::{Attempt, Provider};
                    Attempt::new(Provider::Youtube, &owner).sync_tv(&mut client, true).is_err()
                };
                let result = client.logout();
                if client.has_session() {
                    let _ = events.send(Event::Failed(Error::Vault.message(), true));
                    continue;
                }
                library = LikedLibrary::default();
                let mut message = result.err().map_or("", |error| match error {
                    Error::Vault => Error::Vault.message(),
                    _ => "Signed out on this device. The server could not confirm logout.",
                });
                if downloads.is_some_and(|files| files.clear().is_err()) {
                    message = "Signed out. Could not remove all downloads.";
                }
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                if youtube && !owner.is_empty() {
                    use oryva_platform::provider_auth::{Attempt, Provider};
                    if Attempt::new(Provider::Youtube, &owner).disconnect().is_err() || youtube_sync_failed {
                        message = "Signed out of Oryva. Could not sign out of YouTube.";
                    }
                }
                let _ = events.send(Event::SignedOut(message));
                continue;
            }
            action => {
                let result = match action {
                    Command::Security(owner, action) => {
                        if owner != account_owner || !owner.starts_with("hyprr:") || !client.has_session() {
                            continue;
                        }
                        let reply = security::execute(&mut client, action, &mut account_email);
                        if !client.has_session() {
                            batch = None;
                            account_email.clear();
                            account_id.clear();
                            account_owner.clear();
                            library = LikedLibrary::default();
                        }
                        reply.map(|reply| match reply {
                            security::Reply::Deleted(cleanup) => Event::DeletionScheduled(cleanup),
                            other => Event::Security(owner, other),
                        })
                    }
                    Command::SaveMusic(owner, patch) => {
                        if owner != account_owner || !client.has_session() { continue; }
                        client.save_profile_music(patch).map(|music| Event::MusicSaved(owner, music))
                    }
                    Command::Follow(owner, follow) => profile::follow_id(&account_owner, &owner)
                        .ok_or(Error::InvalidResponse)
                        .and_then(|id| client.follow_user(id, follow))
                        .map(|(following, count)| Event::Followed(owner, following, count)),
                    Command::ShareProfile(own, owner, title) => client.share_profile(&owner, &title)
                        .map(|url| Event::ProfileShared(own, owner, url)),
                    Command::Playlist(owner, ..) | Command::DeletePlaylist(owner, ..)
                    | Command::AddPlaylistTrack(owner, ..) | Command::RemovePlaylistItem(owner, ..)
                    | Command::MovePlaylistItem(owner, ..)
                        if owner.is_empty() || owner != account_owner || !client.has_session() => continue,
                    Command::Playlist(_, id) => cache.playlist(&mut client, &id).map(|d| playlist_event(&account_owner, d)),
                    Command::SetLiked(track, liked) if track.id.starts_with("local:") => {
                        let entry = if liked {
                            match local_entry(&track.id) {
                                Ok(entry) => Some(entry),
                                Err(_) => {
                                    let _ = events.send(Event::LikesFailed("This audio file is not on this device", true));
                                    continue;
                                }
                            }
                        } else { None };
                        client.set_local_like(&track.id, entry).map(|entries| Event::LocalLikes(resolve_local_entries(entries)))
                            .or_else(|error| {
                                if client.has_session() { Ok(Event::LikesFailed(error.message(), true)) } else { Err(error) }
                            })
                    }
                    Command::SetLiked(track, liked) => client.set_liked(&track, liked).map(|()| {
                        let liked_at = liked.then(|| {
                            TrackDate::Number(
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs_f64()
                                    * 1000.0,
                            )
                        });
                        library.confirm_like(*track, liked_at);
                        if let Some(snapshot) = library.snapshot() { cache.save("likes", snapshot); }
                        Event::Likes(library.visible().to_vec(), true)
                    }).or_else(|error| {
                        if client.has_session() { Ok(Event::LikesFailed(error.message(), true)) } else { Err(error) }
                    }),
                    Command::CreatePlaylist { owner, title, description, cover } => {
                        if owner.is_empty() || owner != account_owner {
                            Err(Error::Expired)
                        } else {
                            client.create_playlist_with_description(&title, &description).map(|playlist| {
                                // The create has committed. A failed PUT must never retry the POST.
                                let Some(bytes) = cover else { return Event::PlaylistCreated(playlist, false) };
                                match client.change_playlist_cover(&playlist.id, Some(&bytes)) {
                                    Ok(updated) => Event::PlaylistCreated(updated, false),
                                    Err(_) => Event::PlaylistCreated(playlist, true),
                                }
                            })
                        }
                    }
                    Command::EditPlaylist(id, title, description, public) => {
                        let write = client.edit_playlist(&id, &title, &description, public).map(drop);
                        after_playlist_write(&mut client, &account_owner, id, write)
                    }
                    Command::DeletePlaylist(_, id) => {
                        let result = delete_playlist(&mut client, id, &account_id, &account_owner);
                        if let Ok(Event::PlaylistDeleted(_, Some(pins), _)) = &result {
                            cache.save("sidebar-pins", pins);
                        }
                        result
                    }
                    Command::PlaylistCover(owner, id, jpeg) => {
                        if owner.is_empty() || owner != account_owner || !client.has_session() { continue; }
                        let write = client.change_playlist_cover(&id, jpeg.as_deref()).map(drop);
                        after_playlist_write(&mut client, &account_owner, id, write)
                    }
                    Command::ShareCatalog(kind, id, title, _, _) if kind == "playlist" => client.share_playlist(&id, &title)
                        .map(Event::CatalogShared),
                    Command::ShareElementTrack(owner, element, epoch, id, title, subtitle, cover) => {
                        if owner.is_empty() || owner != account_owner || !client.has_session() { continue; }
                        let jpeg = element.share_cover(&id, epoch).and_then(|bytes| crate::covers::share_jpeg(&bytes));
                        if element.epoch() != epoch { Err(Error::InvalidResponse) }
                        else { client.share_catalog_with_cover("track", &id, &title, &subtitle, &cover, jpeg.as_deref())
                            .map(Event::CatalogShared) }
                    }
                    Command::ShareCatalog(kind, id, title, subtitle, cover) => client.share_catalog_entity(&kind, &id, &title, &subtitle, &cover)
                        .map(Event::CatalogShared),
                    Command::SharePlaylist(id, title) => client.share_playlist(&id, &title)
                        .map(|url| Event::PlaylistShared(id, url)),
                    Command::SaveCollection(snapshot, saved) => client.set_saved_collection(&snapshot, saved)
                        .map(|()| Event::CollectionSaved(snapshot, saved)),
                    Command::SavePlaylist(snapshot, saved) => client.set_saved_playlist(&snapshot, saved)
                        .map(|()| Event::PlaylistSaved(snapshot, saved)),
                    Command::AddPlaylistTrack(_, id, track) if track.id.starts_with("local:") => {
                        let entry = match local_entry(&track.id) {
                            Ok(entry) => entry,
                            Err(_) => {
                                let _ = events.send(Event::Failed("This audio file is not on this device", false));
                                continue;
                            }
                        };
                        let write = client.set_local_playlist_track(&id, &track.id, Some(entry));
                        after_playlist_write(&mut client, &account_owner, id, write)
                    }
                    Command::AddPlaylistTrack(_, id, track) => {
                        let write = client.add_playlist_track(&id, &track).map(drop);
                        after_playlist_write(&mut client, &account_owner, id, write)
                    }
                    Command::RemovePlaylistItem(_, id, item) => {
                        let write = if let Some(track_id) = item.strip_prefix(LOCAL_ITEM_PREFIX) {
                            client.set_local_playlist_track(&id, track_id, None)
                        } else { client.remove_playlist_item(&id, &item) };
                        after_playlist_write(&mut client, &account_owner, id, write)
                    }
                    Command::BulkLikes { owner, liked, mut remaining, mut local } => {
                        if owner != account_owner || !client.has_session() { continue; }
                        let Some(track) = remaining.pop() else { continue };
                        // As for playlist batches, yield to logout between writes and publish
                        // one confirmed snapshot, including successes before a partial failure.
                        let result = if track.id.starts_with("local:") {
                            let entry = if liked { local_entry(&track.id).map(Some).map_err(|_| Error::InvalidResponse) } else { Ok(None) };
                            entry.and_then(|entry| client.set_local_like(&track.id, entry))
                                .map(|entries| local = Some(resolve_local_entries(entries)))
                        } else {
                            client.set_liked(&track, liked).map(|()| {
                                let date = liked.then(|| TrackDate::Number(std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0));
                                library.confirm_like(track, date);
                            })
                        };
                        if result.is_ok() && !remaining.is_empty() {
                            batch = Some(Command::BulkLikes { owner, liked, remaining, local });
                            continue;
                        }
                        if let Some(snapshot) = library.snapshot() { cache.save("likes", snapshot); }
                        match result {
                            Err(error) if !client.has_session() => Err(error),
                            result => Ok(Event::BulkLikes(library.visible().to_vec(), local, result.err().map(|e| e.message()))),
                        }
                    }
                    Command::Selection { owner, id, mut remaining } => {
                        if owner != account_owner || !client.has_session() { continue; }
                        let Some(change) = remaining.pop() else { continue };
                        let write = match change {
                            PlaylistChange::Add(track) if track.id.starts_with("local:") => {
                                match local_entry(&track.id) {
                                    Ok(entry) => client.set_local_playlist_track(&id, &track.id, Some(entry)),
                                    Err(_) => {
                                        let _ = events.send(Event::PlaylistStale(id, "Local file unavailable. Reload to check the changes."));
                                        continue;
                                    }
                                }
                            }
                            PlaylistChange::Add(track) => client.add_playlist_track(&id, &track).map(drop),
                            PlaylistChange::Remove(item) => match item.strip_prefix(LOCAL_ITEM_PREFIX) {
                                Some(track_id) => client.set_local_playlist_track(&id, track_id, None),
                                None => client.remove_playlist_item(&id, &item),
                            },
                        };
                        if write.is_ok() && !remaining.is_empty() {
                            batch = Some(Command::Selection { owner, id, remaining });
                            continue;
                        }
                        after_playlist_write(&mut client, &account_owner, id, write)
                    }
                    Command::MovePlaylistItem(owner, id, movement, revision) => {
                        let response = match &movement.catalog {
                            Some((item, before)) => client.move_playlist_item(&id, item, before.as_deref(), revision),
                            None => client.playlist(&id),
                        };
                        match response {
                            Ok(details) if movement.catalog.is_none() && details.playlist.revision != revision =>
                                Ok(Event::PlaylistStale(id, "Playlist changed. Reload before reordering.")),
                            Ok(details) => match mixed::save(&owner, &id, movement, &details) {
                                Ok(()) => Ok(playlist_event(&owner, details)),
                                Err(message) => Ok(Event::PlaylistStale(id, message)),
                            },
                            Err(error) if client.has_session() => {
                                Ok(Event::PlaylistStale(id, error.message()))
                            }
                            Err(error) => Err(error),
                        }
                    }
                    _ => unreachable!("not a library operation"),
                };
                let event = match result {
                    Ok(event) => event,
                    Err(error) if !client.has_session() => {
                        library = LikedLibrary::default();
                        Event::SignedOut(error.message())
                    }
                    Err(error) => Event::Failed(error.message(), false),
                };
                if events.send(event).is_err() {
                    break;
                }
                continue;
            }
        };
        let user = match user {
            Ok(Some(user)) => user,
            Ok(None) => {
                let _ = events.send(Event::SignedOut(""));
                continue;
            }
            Err(error)
                if !client.has_session() && (had_session || matches!(error, Error::Expired)) =>
            {
                library = LikedLibrary::default();
                let _ = events.send(Event::SignedOut(error.message()));
                continue;
            }
            Err(error) => {
                if (restoring || logging_in) && matches!(error, Error::Network | Error::Timeout) {
                    let _ = events.send(Event::ConnectionFailed(restoring));
                }
                let _ = events.send(Event::Failed(
                    if !had_session && !restoring { signup::auth_message(&error) } else { error.message() },
                    client.has_session() || (restoring && matches!(error, Error::Vault | Error::InvalidResponse)),
                ));
                continue;
            }
        };
        let id = user.id.clone();
        account_id.clone_from(&id);
        let Some(owner) = client.account_key(&user) else {
            break;
        };
        let prepared = (!had_session || account_owner != owner || !player_loaded).then(|| {
            let result = crate::desktop::AccountPlayer::load_with_legacy(&owner, client.legacy_player(&owner))
                .map_err(|e| e.to_string());
            if result.is_ok() { client.finish_player_import(); }
            player_loaded = result.is_ok();
            result
        });
        account_owner.clone_from(&owner);
        account_email = user.email.clone().unwrap_or_default();
        let mut issues = Vec::new();
        if client.save_session().is_err() {
            issues.push("The system credential store is unavailable. Unlock it and sync again to restore the session after restart.".into());
        }
        if events.send(Event::User(user, owner, restoring, prepared)).is_err() {
            break;
        }

        // Continue independent reads if only one API surface is unavailable.
        // Break immediately if refresh invalidates the account.
        macro_rules! read_section {
            ($name:literal, $request:expr, $publish:expr) => {
                let Some(response) = events.sync_read(|| $request) else { continue };
                match response {
                    Ok(value) => {
                        if let Some(event) = ($publish)(value) {
                            if events.send(event).is_err() {
                                return;
                            }
                        }
                    }
                    Err(error) if !client.has_session() => {
                        library = LikedLibrary::default();
                        let _ = events.send(Event::SignedOut(error.message()));
                        continue;
                    }
                    Err(error) => {
                        issues.push(format!("{}: {}", $name, error.message()));
                    }
                }
            };
        }
        if library.owner() != account_owner {
            library.set_owner(account_owner.clone());
            cache = library_cache::LibraryCache::open(&account_owner);
            if let Some(page) = cache.disk.as_ref().and_then(|disk| client.cached_history(disk)) {
                let _ = events.send(Event::History(page, crate::history::PageMode::Initial, false));
            }
            cache.restore(&mut library, &events);
        }
        if events.signing_out() { continue; }
        match client.update_likes(&id, &mut library) {
            _ if events.signing_out() => continue,
            Ok(changed) => {
                if changed && let Some(snapshot) = library.snapshot() {
                    cache.save("likes", snapshot);
                }
                let event = if changed { Event::Likes(library.visible().to_vec(), false) } else { Event::LikesCurrent };
                if events.send(event).is_err() { return; }
            }
            Err(error) if !client.has_session() => {
                library = LikedLibrary::default();
                let _ = events.send(Event::SignedOut(error.message()));
                continue;
            }
            Err(error) => {
                issues.push(format!("Liked Songs: {}", error.message()));
                let _ = events.send(Event::LikesFailed(error.message(), false));
            }
        }
        read_section!("Playlists", client.playlists(), |value: Vec<UserPlaylist>| {
            cache.index(value, &account_owner)
        });
        read_section!("Saved playlists", client.saved_collections(DetailKind::Playlist), |value| cache.saved(DetailKind::Playlist, value));
        read_section!("Saved albums", client.saved_collections(DetailKind::Album), |value| cache.saved(DetailKind::Album, value));
        read_section!("Saved artists", client.saved_collections(DetailKind::Artist), |value| cache.saved(DetailKind::Artist, value));
        if issues.is_empty() { cache.synced(); }
        if let Err(error) = load_history_days(&mut client, &events, None, &cache) {
            if !client.has_session() {
                library = LikedLibrary::default();
                let _ = events.send(Event::SignedOut(error.message()));
                continue;
            }
            issues.push(format!("History: {}", error.message()));
            let _ = events.send(Event::HistoryFailed(error.message()));
        }
        read_section!("Daily Mixes", client.mixes(), |value| Some(Event::Mixes(
            value
        )));
        read_section!("Sidebar pins", client.pins(&id), |value| {
            cache.save("sidebar-pins", &value);
            Some(Event::Pins(value))
        });
        read_section!("Profile", client.profile(&id), |value| Some(
            Event::Profile(value)
        ));
        read_section!("Profile music", client.profile_customization(), |value| Some(Event::Customization(value)));
        if issues.is_empty() && client.save_session().is_err() {
            issues.push("The system credential store is unavailable. Unlock it and sync again to restore the session after restart.".into());
        }
        if events.signing_out() { continue; }
        let _ = events.send(Event::SyncDone(issues.join("\n")));
        playback_delivery.deliver(&mut client, &account_owner);
        if !client.has_session() {
            library = LikedLibrary::default();
            let _ = events.send(Event::SignedOut(Error::Expired.message()));
        }
    }
}

fn local_entry(id: &str) -> Result<LocalEntry, String> {
    let root = crate::local_media::root().ok_or("Device storage is unavailable")?;
    oryva_platform::local_media::entry(&root, id)
}

fn resolve_local_entries(entries: Vec<LocalEntry>) -> Vec<Track> {
    let root = crate::local_media::root();
    entries.iter().map(|entry| oryva_platform::local_media::resolve_entry(root.as_deref(), entry)).collect()
}

fn playlist_event(owner: &str, details: UserPlaylistDetails) -> Event {
    let order = mixed::load(owner, &details);
    Event::Playlist(owner.into(), details, order)
}

fn after_playlist_write(
    client: &mut AccountClient,
    owner: &str,
    id: String,
    write: Result<(), Error>,
) -> Result<Event, Error> {
    if let Err(error) = write {
        return if client.has_session() {
            Ok(Event::PlaylistStale(id, error.message()))
        } else {
            Err(error)
        };
    }
    match client.playlist(&id) {
        Ok(details) => Ok(playlist_event(owner, details)),
        Err(_) if client.has_session() => Ok(Event::PlaylistStale(
            id,
            "The change was saved. Reload the playlist to see its current contents.",
        )),
        Err(error) => Err(error),
    }
}

fn delete_playlist(client: &mut AccountClient, id: String, account_id: &str, owner: &str) -> Result<Event, Error> {
    if let Err(error) = client.delete_playlist(&id) {
        let absent = client.has_session() && client.playlists().is_ok_and(|list| {
            !list.iter().any(|entry| entry.id == id)
        });
        if !absent { return Err(error); }
    }
    let reference = Playlist { id: id.clone(), title: String::new(), cover: None, author: None };
    let mut message = match client.set_saved_playlist(&reference, false) {
        Ok(()) | Err(Error::Http { status: 404, .. }) => None,
        Err(_) => Some("Playlist deleted. Its saved reference could not be removed."),
    };
    if mixed::forget(owner, &id).is_err() {
        message.get_or_insert("Playlist deleted. Could not clear local positions.");
    }
    let pins = client.pins(account_id).and_then(|mut pins| {
        let count = pins.len();
        pins.retain(|pin| pin.kind != oryva_core::account::PinKind::Playlist || pin.id != id);
        if pins.len() == count { Ok(pins) } else { client.save_pins(account_id, &pins) }
    });
    if pins.is_err() && message.is_none() {
        message = Some("Playlist deleted. Its Sidebar pin could not be checked.");
    }
    if client.has_session() {
        Ok(Event::PlaylistDeleted(id, pins.ok(), message))
    } else {
        Err(Error::Expired)
    }
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

pub(super) struct RecentPlaylist {
    id: String,
    updated: String,
    revision: f64,
    loaded: Instant,
    items: Vec<OwnedPlaylistItem>,
    slots: Vec<i32>,
    duration: i32,
}

impl RecentPlaylist {
    fn matches(&self, playlist: &UserPlaylist) -> bool {
        self.id == playlist.id && self.revision == playlist.revision && self.updated == playlist.updated_at
    }

    fn fresh(&self) -> bool {
        (!self.updated.is_empty() || self.revision > 0.) && self.loaded.elapsed() < Duration::from_secs(60)
    }
}

#[derive(Clone)]
pub(super) struct OwnedPlaylistItem {
    pub(super) track_index: usize,
    id: String,
    search_text: String,
    added: Option<TrackDate>,
}

pub(super) struct LocalArtwork {
    pub updated: String,
    pub custom: i32,
    pub slots: Vec<i32>,
    pub count: Option<i32>,
    pub spotify: bool,
    pub spotify_likes: bool,
}

pub(super) struct PlaylistPreview {
    updated: String,
    revision: f64,
    retry_at: Option<Instant>,
    pub slots: Vec<i32>,
    pub count: Option<usize>,
}

pub(super) fn artwork_slots<'a>(state: &mut State, tracks: impl Iterator<Item = &'a Track>) -> Vec<i32> {
    let mut slots = Vec::new();
    for track in tracks {
        if track.id.starts_with("local:") && !track.cover_url.starts_with("local-cover:") { continue; }
        let slot = state.register_cover(&track.cover_url);
        if slot > 0 && !slots.contains(&slot) { slots.push(slot); }
        if slots.len() == 4 { break; }
    }
    slots
}

// Only one low-priority request in flight. Never queue an entire library
// ahead of interactive account commands or fetch the hidden local carrier.
pub(super) fn request_preview(ui: &MainWindow, state: &mut State) {
    let app = ui.global::<App>();
    let auth = ui.global::<Auth>();
    let picking = app.get_picking_selection() || app.get_playlist_picker_track() >= 0;
    if (!picking && app.get_page() != 3) || state.preview_pending.is_some() || auth.get_busy() || auth.get_locked() { return; }
    let (Some(commands), Some(owner)) = (&state.account_commands, state.desktop.account_owner()) else { return };
    let rows = if picking { ui.get_playlists() } else { app.get_library_rows() };
    for row in rows.iter().filter(|row| row.kind == collections::OWNED) {
        if state.playlist_previews.get(row.id.as_str()).is_some_and(|p|
            p.retry_at.is_none_or(|deadline| Instant::now() < deadline)) { continue; }
        let Some(p) = state.playlists.get(row.position as usize).filter(|p| p.id == row.id.as_str()) else { continue };
        if commands.send(Command::Preview(owner.into(), p.id.clone(), p.updated_at.clone())).is_ok() {
            state.preview_pending = Some(p.id.clone());
        }
        break;
    }
}

fn playlist_order(ui: &MainWindow, state: &State) -> Vec<usize> {
    let items = &state.playlist_items;
    let mut order: Vec<_> = (0..items.len()).collect();
    track_search::sort(&mut order, ui.get_playlist_sort(),
        |i| state.track(items[i].track_index), |i| track_search::timestamp(items[i].added.as_ref()));
    order
}

fn refresh_playlist_search(ui: &MainWindow, state: &State) {
    let query = track_search::Query::new(&ui.get_playlist_query());
    let active = query.is_active();
    let mut matches = Vec::new();
    let mut highlights = Vec::new();
    let mut first_playable = -1;
    let mut first_match = -1;
    for position in playlist_order(ui, state) {
        let item = &state.playlist_items[position];
        let Some(track) = state.track(item.track_index) else { continue };
        let playable = track.only_on_device.is_none();
        if playable && first_playable < 0 { first_playable = position as i32; }
        if !query.matches_text(&item.search_text) { continue; }
        matches.push(position as i32);
        if active {
            if playable && first_match < 0 { first_match = position as i32; }
            highlights.push(query.marks(track));
        }
    }
    ui.set_playlist_first_playable(first_playable);
    ui.set_playlist_first_match(first_match);
    ui.set_playlist_track_matches(model(highlights));
    ui.set_playlist_matches(model(matches));
    ui.set_playlist_filter_active(active);
}

pub(super) fn refresh_playlist_availability(ui: &MainWindow, state: &State) {
    refresh_playlist_search(ui, state);
}

pub(super) fn refresh_track_hearts(ui: &MainWindow, state: &State) {
    // Provider-only tabs keep their search model across library updates.
    // Refresh that model too, so newly materialized rows use the latest likes.
    let update = |rows: ModelRc<crate::TrackRow>| {
        let mut changed = false;
        for (i, mut row) in rows.iter().enumerate() {
            let liked = state.track(row.index as usize).is_some_and(|t| state.liked_ids.contains(&t.id));
            if liked != row.liked {
                row.liked = liked;
                rows.set_row_data(i, row);
                changed = true;
            }
        }
        changed
    };
    update(ui.get_playlist_tracks());
    update(ui.global::<App>().get_detail_tracks());
    // The grouped search callback copies rows. Replace its input on changes so
    // the copied hearts also stay current after playback moves to another track.
    let rows = ui.get_search_model();
    if update(rows.clone()) { ui.set_search_model(model(rows.iter().collect())); }
}

// Only report the materialized snapshot. Provider search has no guaranteed
// total and its headers must never be selectable.
fn selectable_keys(ui: &MainWindow, state: &State, whole: bool) -> Vec<usize> {
    let app = ui.global::<App>();
    let scope = app.get_selection_scope();
    if scope == 1 && whole {
        return state.liked_rows().filter(|&i| state.track(i)
            .is_some_and(|track| track.only_on_device.is_none())).collect();
    }
    if scope == 10 && whole {
        return state.local_media.indices.iter().copied().filter(|&i| state.track(i)
            .is_some_and(|track| track.only_on_device.is_none())).collect();
    }
    if scope == 11 {
        return ui.get_displayed_results().iter().enumerate()
            .filter(|(_, row)| row.kind == crate::SearchDisplayKind::Track && row.track.only_on_device.is_empty())
            .map(|(i, _)| i).collect();
    }
    let rows = match scope {
        1 => ui.get_list_model(),
        8 => ui.get_playlist_tracks(),
        9 => app.get_detail_tracks(),
        12 => app.get_artist_saved(),
        10 => app.get_local_tracks(),
        _ => return vec![],
    };
    let positions = match scope {
        8 if !whole => Some(ui.get_playlist_matches()),
        9 if !whole && app.get_collection_page() => Some(app.get_collection_positions()),
        9 if !whole => Some(app.get_detail_matches()),
        _ => None,
    };
    let length = positions.as_ref().map_or_else(|| rows.row_count(), Model::row_count);
    (0..length).filter_map(|i| {
        let pos = match &positions {
            Some(order) => usize::try_from(order.row_data(i)?).ok()?,
            None => i,
        };
        let row = rows.row_data(pos)?;
        (row.index >= 0 && row.only_on_device.is_empty()).then_some(if matches!(scope, 1 | 10) { row.index as usize } else { pos })
    }).collect()
}

// A like has a stable account track index. An owned playlist has distinct
// occurrences, keyed by stored position until the next confirmed snapshot.
fn install_selection(ui: &MainWindow, state: Rc<RefCell<State>>) {
    let app = ui.global::<App>();
    let weak = ui.as_weak();
    let select_state = state.clone();
    app.on_start_selection(move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let state = select_state.borrow();
        if state.mirror.is_some() { return; }
        let scope = if ui.get_search_open() { 11 }
            else if app.get_page() == 9 && app.get_selecting_saved() { 12 }
            else { app.get_page() };
        let size = match scope {
            1 => state.track_cover_slots.row_count(),
            8 => state.playlist_items.len(),
            9 => app.get_detail_tracks().row_count(),
            10 => state.track_cover_slots.row_count(),
            11 => ui.get_displayed_results().row_count(),
            12 => app.get_artist_saved().row_count(),
            _ => return,
        };
        app.set_selection_scope(scope);
        app.set_selection_anchor(-1);
        app.set_selected_rows(model(vec![false; size]));
        app.set_selected_count(0);
        app.set_selecting(true);
        app.set_selection_loaded_count(selectable_keys(&ui, &state, false).len() as i32);
        app.set_selection_collection_count(selectable_keys(&ui, &state, true).len() as i32);
    });
    let weak = ui.as_weak();
    let select_state = state.clone();
    app.on_refresh_selection_count(move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        if !app.get_selecting() { return; }
        let Ok(state) = select_state.try_borrow() else { return };
        app.set_selection_loaded_count(selectable_keys(&ui, &state, false).len() as i32);
        app.set_selection_collection_count(selectable_keys(&ui, &state, true).len() as i32);
    });
    let weak = ui.as_weak();
    let select_state = state.clone();
    app.on_select_collection(move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let state = select_state.borrow();
        if !app.get_selecting() || state.mirror.is_some() { return; }
        let mut flags = vec![false; app.get_selected_rows().row_count()];
        for key in selectable_keys(&ui, &state, true) {
            if let Some(flag) = flags.get_mut(key) { *flag = true; }
        }
        app.set_selected_count(flags.iter().filter(|&&checked| checked).count() as i32);
        app.set_selected_rows(model(flags));
    });
    let weak = ui.as_weak();
    app.on_select_range(move |from, to, checked| {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        if !app.get_selecting() { return; }
        let selected = app.get_selected_rows();
        let mut count = app.get_selected_count();
        let scope = app.get_selection_scope();
        let rows = match scope {
            1 => ui.get_list_model(),
            8 => ui.get_playlist_tracks(),
            9 => app.get_detail_tracks(),
            12 => app.get_artist_saved(),
            10 => app.get_local_tracks(),
            11 => ModelRc::default(),
            _ => return,
        };
        let results = ui.get_displayed_results();
        let length = if scope == 11 { results.row_count() } else { rows.row_count() };
        for i in from.min(to).max(0)..=from.max(to).min(length as i32 - 1) {
            let position = match scope {
                8 => ui.get_playlist_matches().row_data(i as usize),
                9 if app.get_collection_page() => app.get_collection_positions().row_data(i as usize),
                9 => app.get_detail_matches().row_data(i as usize),
                _ => Some(i),
            };
            let Some(pos) = position else { continue };
            let row = if scope == 11 {
                results.row_data(pos as usize).filter(|r| r.kind == crate::SearchDisplayKind::Track).map(|r| r.track)
            } else { rows.row_data(pos as usize) };
            let Some(row) = row else { continue };
            if row.index < 0 || !row.only_on_device.is_empty() { continue; }
            let key = if matches!(scope, 1 | 10) { row.index } else { pos } as usize;
            if selected.row_data(key) == Some(!checked) {
                selected.set_row_data(key, checked);
                count += if checked { 1 } else { -1 };
            }
        }
        app.set_selected_count(count);
    });
    let weak = ui.as_weak();
    app.on_apply_selection(move |action, destination| {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        if !app.get_selecting() { return; }
        let mut state = state.borrow_mut();
        let selected = app.get_selected_rows();
        let chosen = |i| selected.row_data(i) == Some(true);
        // Search can hide selected rows. Project the selection over the full
        // sorted snapshot, keeping occurrence metadata for queue entries.
        if state.mirror.is_some() { return; }
        let tracks: Vec<Track> = match app.get_selection_scope() {
            1 => {
                let mut indices: Vec<_> = state.liked_rows().filter(|&i| chosen(i)).collect();
                track_search::sort(&mut indices, app.get_liked_sort(), |i| state.track(i),
                    |i| track_search::timestamp(state.track(i)?.liked_at.as_ref()));
                indices.into_iter().filter_map(|i| state.track(i))
                    .filter(|t| t.only_on_device.is_none()).cloned().collect()
            }
            8 => {
                let mut order = playlist_order(&ui, &state);
                order.retain(|&pos| chosen(pos));
                playable_playlist(&state.playlist_items, order, |i| state.track(i))
                    .map(|(_, track)| track).collect()
            }
            10 => state.local_media.indices.iter().copied().filter(|&i| chosen(i))
                .filter_map(|i| state.track(i)).filter(|t| t.only_on_device.is_none()).cloned().collect(),
            11 => ui.get_displayed_results().iter().enumerate()
                .filter(|(pos, row)| chosen(*pos) && row.kind == crate::SearchDisplayKind::Track)
                .filter_map(|(_, row)| state.track(row.track.index as usize)).filter(|t| t.only_on_device.is_none()).cloned().collect(),
            9 => state.collections.ordered_indices(|pos| chosen(pos))
                .filter_map(|i| state.track(i)).filter(|t| t.only_on_device.is_none() && t.catalog_unavailable != Some(true)).cloned().collect(),
            12 => app.get_artist_saved().iter().enumerate().filter(|(pos, _)| chosen(*pos))
                .filter_map(|(_, row)| state.track(row.index as usize))
                .filter(|t| t.only_on_device.is_none()).cloned().collect(),
            _ => return,
        };
        if tracks.is_empty() { return; }
        if action == 0 {
            state.enqueue_selection(tracks, false);
            publish_player(&ui, &mut state);
        } else {
            let auth = ui.global::<Auth>();
            if auth.get_busy() || auth.get_locked() { return; }
            let (Some(commands), Some(owner)) = (&state.account_commands, state.desktop.account_owner()) else { return };
            if matches!(action, 3 | 4) {
                if !app.get_likes_ready() { return; }
                let liked = action == 3;
                let mut seen = std::collections::HashSet::new();
                let mut remaining: Vec<_> = tracks.into_iter()
                    .filter(|track| state.liked_ids.contains(&track.id) != liked && seen.insert(track.id.clone()))
                    .map(|mut track| { track.playlist_item_id = None; track.playlist_added_at = None; track }).collect();
                remaining.reverse();
                if !remaining.is_empty() {
                    begin(&auth, commands, Command::BulkLikes { owner: owner.into(), liked, remaining, local: None }, "Updating liked songs…");
                }
                app.invoke_end_selection();
                return;
            }
            let (id, mut remaining): (_, Vec<_>) = if action == 1 {
                let Some(target) = state.playlists.get(destination as usize) else { return };
                let mut seen = std::collections::HashSet::new();
                (target.id.clone(), tracks.into_iter().filter(|t| seen.insert(t.id.clone()))
                    .map(|mut track| {
                        track.playlist_item_id = None;
                        track.playlist_added_at = None;
                        PlaylistChange::Add(track)
                    }).collect())
            } else if action == 2 && app.get_selection_scope() == 8 && ui.get_playlist_editable() {
                (state.playlist_id.clone(), tracks.into_iter().filter_map(|t| t.playlist_item_id)
                    .map(PlaylistChange::Remove).collect())
            } else { return };
            remaining.reverse();
            begin(&auth, commands, Command::Selection { owner: owner.into(), id, remaining }, "Updating playlist…");
        }
        app.invoke_end_selection();
    });
}

pub(super) fn install_picker_search(ui: &MainWindow) {
    ui.on_picker_matches(|rows, text, locale| {
        let query = track_search::Query::new(&text);
        model(rows.iter().filter_map(|mut row| {
            let original = query.matches_label(&row.title);
            if let Some(title) = crate::locale::imported_title(locale as usize, &row.provider, &row.title) {
                row.title = title.into();
            }
            (original || query.matches_label(&row.title)).then_some(row)
        }).collect())
    });
}

pub(super) fn install_playlist_page(ui: &MainWindow, state: Rc<RefCell<State>>) {
    install_picker_search(ui);
    let candidates = state.clone();
    ui.on_liked_candidates(move |text| {
        let state = candidates.borrow();
        let query = track_search::Query::new(&text);
        model(state.liked_rows().filter(|&i| state.track(i).is_some_and(|t| query.matches(t)))
            .map(|i| state.track_row(i)).collect())
    });
    install_selection(ui, state.clone());
    let weak = ui.as_weak();
    let search_state = state.clone();
    ui.on_filter_playlist(move || {
        if let Some(ui) = weak.upgrade() {
            refresh_playlist_search(&ui, &search_state.borrow());
        }
    });
    let weak = ui.as_weak();
    let shuffle_state = state.clone();
    ui.on_shuffle_playlist(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut state = shuffle_state.borrow_mut();
        let tracks = playable_playlist(&state.playlist_items, playlist_order(&ui, &state), |index| state.track(index)).map(|(_, track)| track).collect();
        let context = state.playlist_context.clone();
        state.shuffle_selection(tracks, &context);
        publish_player(&ui, &mut state);
    });
    let weak = ui.as_weak();
    let queue_state = state.clone();
    ui.on_enqueue_playlist(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut state = queue_state.borrow_mut();
        let tracks = playable_playlist(&state.playlist_items, playlist_order(&ui, &state), |index| state.track(index)).map(|(_, track)| track).collect();
        state.enqueue_selection(tracks, false);
        publish_player(&ui, &mut state);
    });
    let weak = ui.as_weak();
    ui.on_play_playlist_position(move |position| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(position) = usize::try_from(position) else { return };
        let mut state = state.borrow_mut();
        let Some((tracks, start)) = playlist_playback(&state.playlist_items, playlist_order(&ui, &state), position, |index| state.track(index)) else {
            return;
        };
        let context = state.playlist_context.clone();
        state.play_selection(tracks, start, &context);
        publish_player(&ui, &mut state);
    });
}

pub(super) fn clear_playlist_tracks(ui: &MainWindow) {
    ui.set_playlist_sort(0);
    ui.set_playlist_artwork(ModelRc::default());
    ui.global::<App>().invoke_end_selection();
    ui.set_playlist_query("".into());
    ui.set_playlist_filter_active(false);
    ui.set_playlist_matches(ModelRc::default());
    ui.set_playlist_track_matches(ModelRc::default());
    ui.set_playlist_first_match(-1);
    ui.set_playlist_first_playable(-1);
    ui.set_playlist_tracks(ModelRc::default());
    ui.set_playlist_duration(-1);
}

pub(super) fn publish_playlist_tracks(ui: &MainWindow, state: &mut State, tracks: Vec<(String, Track)>) {
    if ui.global::<App>().get_page() == 8 { ui.global::<App>().invoke_end_selection(); }
    let slots = artwork_slots(state, tracks.iter().map(|(_, t)| t));
    ui.set_playlist_artwork(model(slots));
    ui.set_playlist_duration((tracks.iter().map(|(_, track)| track.duration_ms).sum::<f64>() / 1000.0) as i32);
    let (metadata, tracks): (Vec<_>, Vec<_>) = tracks.into_iter().map(|(id, mut track)| {
        state.recover_artwork(&mut track);
        ((id, track_search::matching_text(&track), track.playlist_added_at.take()), track)
    }).unzip();
    state.playlist_items = state.register_tracks(tracks).into_iter().zip(metadata)
        .map(|(track_index, (id, search_text, added))| OwnedPlaylistItem { track_index, id, search_text, added }).collect();
    let rows: Vec<_> = state.playlist_items.iter().map(|item| state.track_row(item.track_index)).collect();
    ui.set_playlist_tracks(model(rows));
    refresh_playlist_availability(ui, state);
}

fn playlist_playback<'a>(
    items: &[OwnedPlaylistItem],
    order: Vec<usize>,
    position: usize,
    track_at: impl Fn(usize) -> Option<&'a Track>,
) -> Option<(Vec<Track>, usize)> {
    let mut tracks = Vec::with_capacity(items.len());
    let mut start = None;
    for (original_position, track) in playable_playlist(items, order, track_at) {
        if original_position == position {
            start = Some(tracks.len());
        }
        tracks.push(track);
    }
    Some((tracks, start?))
}

fn playable_playlist<'a, 'b>(
    items: &'b [OwnedPlaylistItem],
    order: Vec<usize>,
    track_at: impl Fn(usize) -> Option<&'a Track> + 'b,
) -> impl Iterator<Item = (usize, Track)> + 'b {
    order.into_iter().filter_map(move |position| {
        let item = items.get(position)?;
        let mut track = track_at(item.track_index).filter(|track| track.only_on_device.is_none())?.clone();
        track.playlist_item_id = Some(item.id.clone());
        track.playlist_added_at = item.added.clone();
        Some((position, track))
    })
}

pub fn install(
    ui: &MainWindow,
    state: Rc<RefCell<State>>,
    profile_started: Option<Instant>,
) -> Timer {
    let (commands, rx) = mpsc::channel();
    let draft = Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
    crate::profile_media::install(ui, state.clone(), commands.clone(), draft.clone());
    {
        let mut state = state.borrow_mut();
        state.account_commands = Some(commands.clone());
        state.desktop.account_commands = Some(commands.clone());
    }
    let (tx, events) = mpsc::channel();
    let signing_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let responses = Events {
        sender: tx,
        window: ui.as_weak(),
        signing_out: signing_out.clone(),
    };
    let spawned = std::thread::Builder::new()
        .name("oryva-account".into())
        .spawn(move || run_worker(rx, responses));
    let auth = ui.global::<Auth>();
    auth.set_locked(true);
    auth.set_enabled(true);
    if spawned.is_ok() {
        auth.set_busy(true);
        auth.set_message("Restoring session…".into());
        let _ = commands.send(Command::Restore);
    } else {
        auth.set_message("The account service could not start. Reopen Oryva and try again.".into());
    }
    signup::install(ui, commands.clone());
    security::install(ui, commands.clone());
    auth.on_change_password({
        let weak = ui.as_weak();
        let commands = commands.clone();
        let state = state.clone();
        move |request, code, password, confirm| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_busy() || auth.get_locked() || !auth.get_can_reset() { return; }
            let owner = ui.global::<App>().get_account_profile().owner.to_string();
            let reset = if request {
                if auth.invoke_remaining(auth.get_password_deadline()) > 0 { return; }
                None
            } else {
                let challenge = auth.get_password_challenge().to_string();
                if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) || challenge.is_empty() {
                    auth.set_message("Six-digit code".into()); return;
                }
                if let Err(message) = signup::validate_credentials(&auth.get_email(), &password) {
                    auth.set_message(message.into()); return;
                }
                if password != confirm { auth.set_message("Passwords do not match.".into()); return; }
                state.borrow_mut().desktop.checkpoint_history(true, false, false);
                Some((Zeroizing::new(password.to_string()), oryva_platform::account::Verification {
                    challenge, code: Zeroizing::new(code.to_string()),
                }))
            };
            begin(&auth, &commands, Command::Password(owner, reset), if request { "Send code" } else { "Save new password" });
        }
    });
    let sign_in = {
        let weak = ui.as_weak();
        let commands = commands.clone();
        move |email: slint::SharedString, password: slint::SharedString, restore: bool| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            let email = email.trim().to_lowercase();
            let step = if restore { crate::AuthStep::RestoreAccount } else { crate::AuthStep::Login };
            if !auth.get_locked() || auth.get_busy() || auth.get_recoverable() || auth.get_step() != step { return; }
            if let Err(message) = signup::validate_credentials(&email, &password) {
                auth.set_message(message.into());
                return;
            }
            let password = Zeroizing::new(password.to_string());
            let command = if restore { Command::RestoreAccount(email, password) } else { Command::Login(email, password) };
            begin(&auth, &commands, command, "Signing in…");
        }
    };
    auth.on_login({
        let sign_in = sign_in.clone();
        move |email, password| sign_in(email, password, false)
    });
    auth.on_restore_account(move |email, password| sign_in(email, password, true));
    auth.on_retry({
        let weak = ui.as_weak();
        let commands = commands.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                let auth = ui.global::<Auth>();
                let command = if auth.get_locked() {
                    Command::Restore
                } else {
                    Command::Sync
                };
                begin(&auth, &commands, command, "");
            }
        }
    });
    auth.on_logout({
        let weak = ui.as_weak();
        let commands = commands.clone();
        let state = state.clone();
        move |delete_downloads| {
            if let Some(ui) = weak.upgrade() {
                let auth = ui.global::<Auth>();
                if auth.get_busy() && !auth.get_syncing() { return; }
                auth.set_syncing(false);
                auth.set_busy(false);
                signing_out.store(true, std::sync::atomic::Ordering::Release);
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                state.borrow().desktop.providers.cancel_sign_ins(&ui);
                let mut state = state.borrow_mut();
                let desktop = &mut state.desktop;
                desktop.checkpoint_history(true, false, false);
                let owner = desktop.account_owner().unwrap_or_default().to_owned();
                let scoped = !owner.is_empty() && !ui.global::<Auth>().get_locked();
                begin(
                    &ui.global::<Auth>(),
                    &commands,
                    Command::Logout {
                        owner,
                        downloads: if scoped && delete_downloads { desktop.downloads.clone() } else { None },
                        youtube: scoped && desktop.player.preferences.logout_youtube,
                    },
                    "Signing out…",
                );
            }
        }
    });
    auth.on_set_privacy({
        let weak = ui.as_weak();
        let commands = commands.clone();
        let state = state.clone();
        move |key, value| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_locked() {
                return;
            }
            let mut patch = Privacy::default();
            match key {
                0 => patch.is_public = Some(value),
                1 => patch.show_activity = Some(value),
                2 => patch.show_history = Some(value),
                3 => patch.show_liked_tracks = Some(value),
                4 => patch.participate_leaderboards = Some(value),
                _ => return,
            }

            let mut st = state.borrow_mut();
            let options = auth.get_privacy().iter().collect::<Vec<_>>();
            if st.privacy_save.rollback.is_none() {
                st.privacy_save.rollback = Some(options.clone());
            }
            // Optimistically update the model so fast toggles and
            // profile refreshes see the intended value.
            let mut next = options;
            if let Some(row) = next.iter_mut().find(|row| row.key == key) {
                row.checked = value;
            }
            publish_privacy(&auth, next);

            if st.privacy_save.in_flight {
                st.privacy_save.queued = Some(merge_privacy_patch(st.privacy_save.queued.take(), &patch));
                return;
            }

            if commands.send(Command::Privacy(patch)).is_ok() {
                st.privacy_save.in_flight = true;
                auth.set_message("".into());
            } else {
                if let Some(rollback) = st.privacy_save.rollback.take() {
                    publish_privacy(&auth, rollback);
                }
                st.privacy_save.queued = None;
                st.privacy_save.in_flight = false;
                auth.set_message("The account service could not start. Reopen Oryva and try again.".into());
            }
        }
    });
    auth.on_update_profile({
        let weak = ui.as_weak();
        let commands = commands.clone();
        move |field, input| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_locked() || auth.get_busy() { return; }
            let input = input.trim();
            let patch = match field.as_str() {
                "displayName" if input != auth.get_display_name().as_str() => {
                    serde_json::json!({ "displayName": (!input.is_empty()).then_some(input) })
                }
                "bio" if input.encode_utf16().count() > 500 => {
                    auth.set_message("Bio must be 500 characters or fewer.".into());
                    return;
                }
                "bio" if input != auth.get_bio().as_str() => {
                    serde_json::json!({ "bio": (!input.is_empty()).then_some(input) })
                }
                "username" => {
                    let name = input.strip_prefix('@').unwrap_or(input);
                    if name == auth.get_username().as_str() { return; }
                    if !(3..=30).contains(&name.len()) || !name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_') {
                        auth.set_message("Username must be 3-30 lowercase letters, numbers, or underscores.".into());
                        return;
                    }
                    serde_json::json!({ "username": name })
                }
                _ => return,
            };
            begin(&auth, &commands, Command::UpdateProfile(patch), "Saving profile…");
        }
    });
    let pending_open = Rc::new(RefCell::new(None));
    ui.on_open_playlist({
        let pending_open = pending_open.clone();
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_locked() { return; }
            let mut state = state.borrow_mut();
            let Some(playlist) = state.playlists.get(index as usize).cloned() else {
                return;
            };
            let id = playlist.id.clone();
            *pending_open.borrow_mut() = None;
            if state.playlist_id == id && ui.get_playlist_editable() && !auth.get_busy()
                && state.recent_playlists.iter().any(|page| page.matches(&playlist) && page.fresh())
            {
                show_playlist_summary(&ui, &mut state, &playlist);
                ui.global::<App>().invoke_end_selection();
                ui.set_playlist_sort(0);
                ui.set_playlist_query("".into());
                refresh_playlist_availability(&ui, &state);
                ui.global::<App>().invoke_nav(8);
                return;
            }
            ui.set_playlist_editable(false);
            ui.set_playlist_share_link("".into());
            show_playlist_summary(&ui, &mut state, &playlist);
            state.playlist_items.clear();
            state.playlist_id.clone_from(&id);
            clear_playlist_tracks(&ui);
            ui.global::<App>().invoke_nav(8);
            // Reuse stable track indices, never an old copy of like/playback state.
            if let Some(pos) = state.recent_playlists.iter().position(|p| p.matches(&playlist)
                && p.items.iter().all(|item| state.track(item.track_index).is_some()))
            {
                let cached = state.recent_playlists.remove(pos).unwrap();
                state.playlist_context = format!("playlist:{id}");
                state.playlist_revision = cached.revision;
                state.playlist_items.clone_from(&cached.items);
                ui.set_playlist_duration(cached.duration);
                ui.set_playlist_artwork(model(cached.slots.clone()));
                ui.set_playlist_tracks(model(cached.items.iter().map(|item| state.track_row(item.track_index)).collect()));
                refresh_playlist_availability(&ui, &state);
                let fresh = cached.fresh();
                state.recent_playlists.push_front(cached);
                if fresh && !auth.get_busy() {
                    ui.set_playlist_editable(true);
                    return;
                }
            }
            if auth.get_busy() {
                *pending_open.borrow_mut() = state.desktop.account_owner().map(|owner| (owner.to_owned(), id));
            } else if let Some(owner) = state.desktop.account_owner() {
                begin(&auth, &commands, Command::Playlist(owner.into(), id), "Loading playlist…");
            }
        }
    });
    ui.global::<App>().on_toggle_like({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.global::<App>().get_likes_ready() {
                return;
            }
            let state = state.borrow();
            let Some(track) = state.track(index as usize) else {
                return;
            };
            begin(
                &ui.global::<Auth>(),
                &commands,
                Command::SetLiked(
                    Box::new(track.clone()),
                    !state.liked_ids.contains(&track.id),
                ),
                "Updating Liked Songs…",
            );
        }
    });
    ui.on_reset_playlist_draft({
        let draft = draft.clone();
        move || { draft.lock().unwrap().take(); }
    });
    ui.on_save_playlist_title({
        let weak = ui.as_weak();
        let commands = commands.clone();
        let state = state.clone();
        move |title, description| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_busy() || auth.get_locked() || ui.get_choosing_art() || !ui.global::<App>().get_creating_playlist() { return; }
            let Some(owner) = state.borrow().desktop.account_owner().map(str::to_owned) else { return };
            let title = title.trim();
            let description = description.trim();
            if title.is_empty() || title.encode_utf16().count() > 50 || description.encode_utf16().count() > 300 { return; }
            begin(&auth, &commands, Command::CreatePlaylist {
                owner, title: title.into(), description: description.into(), cover: draft.lock().unwrap().clone(),
            }, "Creating playlist…");
        }
    });
    ui.on_edit_playlist({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |title, description, public| {
            let Some(ui) = weak.upgrade() else { return };
            if title.trim().is_empty() || !ui.get_playlist_editable() { return; }
            begin(&ui.global::<Auth>(), &commands,
                Command::EditPlaylist(state.borrow().playlist_id.clone(), title.trim().into(), description.trim().into(), public),
                "Saving playlist…");
        }
    });
    ui.on_delete_playlist({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_playlist_editable() { return; }
            let state = state.borrow();
            let Some(owner) = state.desktop.account_owner() else { return };
            begin(&ui.global::<Auth>(), &commands,
                Command::DeletePlaylist(owner.into(), state.playlist_id.clone()), "Deleting playlist…");
        }
    });
    ui.global::<App>().on_share_oryva_element({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |id, title, artists| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_busy() || auth.get_locked() { return; }
            let app = ui.global::<App>();
            if app.get_share_element_id() != id || id.is_empty() { return; }
            let kind = if oryva_platform::element::track_link(&id).is_some() { "track" }
                else if app.get_detail().id == id && app.get_detail().kind == collections::ARTIST
                    && !app.get_detail().element_artist_id.is_empty() { "artist" }
                else if id.strip_prefix("el_artist:").is_some_and(|raw|
                    oryva_platform::element::track_link(&format!("el:{raw}")).is_some()) { "artist" }
                else { return };
            ui.global::<App>().set_home_share_open(true);
            let state = state.borrow();
            let cover = app.get_share_element_cover().to_string();
            let command = if kind == "track" && let Some(catalog) = &state.catalog
                && let Some(owner) = state.desktop.account_owner() {
                Command::ShareElementTrack(owner.to_owned(), catalog.element.clone(), catalog.element.epoch(),
                    id.to_string(), title.to_string(), artists.to_string(), cover)
            } else {
                Command::ShareCatalog(kind.into(), id.to_string(), title.to_string(), artists.to_string(), cover)
            };
            begin(&auth, &commands, command, "Creating public link…");
        }
    });
    ui.global::<App>().on_share_chart_track({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            let app = ui.global::<App>();
            if auth.get_busy() || auth.get_locked() { return; }
            let Ok(index) = usize::try_from(index) else { return };
            let state = state.borrow();
            let Some(track) = state.track(index) else { return };
            if ["local:", "daily-mix", "mix-", "yt-account:"].iter().any(|prefix| track.id.starts_with(*prefix)) { return; }
            if let Some(link) = oryva_platform::element::track_link(&track.id) {
                app.set_share_element_id(track.id.as_str().into());
                app.set_share_element_title(track.title.as_str().into());
                app.set_share_element_artists(track.artists.as_str().into());
                app.set_share_element_cover(track.cover_url.as_str().into());
                app.set_share_element_url(link.into());
                return;
            }
            app.set_home_share_open(true);
            begin(&auth, &commands,
                Command::ShareCatalog("track".into(), track.id.clone(), track.title.clone(), track.artists.clone(), track.cover_url.clone()),
                "Creating public link…");
        }
    });
    let share_collection = {
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |target: crate::CollectionRow| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            let app = ui.global::<App>();
            if auth.get_busy() || auth.get_locked() || target.id.is_empty() { return; }
            if target.kind == collections::ARTIST && (target.id.starts_with("el_artist:") || !target.element_artist_id.is_empty()) {
                let element_id = if target.element_artist_id.is_empty() { &target.id } else { &target.element_artist_id };
                let link = state.borrow().catalog.as_ref().and_then(|c| c.element.artist_link(element_id));
                app.set_share_element_title(target.title);
                app.set_share_element_cover(target.cover_url);
                app.set_share_element_artists("".into());
                app.set_share_element_url(link.unwrap_or_default().into());
                app.set_share_element_id(target.id);
                return;
            }
            let kind = match target.kind {
                collections::ARTIST => "artist",
                collections::ALBUM => "album",
                collections::PLAYLIST => "playlist",
                _ => return,
            };
            app.set_home_share_open(true);
            begin(&auth, &commands,
                Command::ShareCatalog(kind.into(), target.id.to_string(), target.title.to_string(),
                    target.subtitle.to_string(), target.cover_url.to_string()), "Creating public link…");
        }
    };
    ui.global::<App>().on_share_collection(share_collection.clone());
    ui.global::<App>().on_share_release({
        let weak = ui.as_weak();
        let share = share_collection.clone();
        move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(target) = ui.global::<App>().get_release_targets().iter().find(|row| row.id == id) else { return };
            if target.kind == collections::ALBUM { share(target); }
        }
    });
    ui.global::<App>().on_share_detail({
        let weak = ui.as_weak();
        move || if let Some(ui) = weak.upgrade() {
            let app = ui.global::<App>();
            if app.get_page() == 9 && app.get_detail_ready() { share_collection(app.get_detail()); }
        }
    });
    ui.on_share_playlist({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_playlist_editable() || !ui.get_playlist_public() { return; }
            begin(&ui.global::<Auth>(), &commands,
                Command::SharePlaylist(state.borrow().playlist_id.clone(), ui.get_playlist_title().to_string()),
                "Creating public link…");
        }
    });
    ui.on_reload_playlist({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let state = state.borrow();
            let id = state.playlist_id.clone();
            if !id.is_empty() && let Some(owner) = state.desktop.account_owner() {
                begin(
                    &ui.global::<Auth>(),
                    &commands,
                    Command::Playlist(owner.into(), id),
                    "Loading playlist…",
                );
            }
        }
    });
    ui.on_add_playlist_track({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_playlist_editable() {
                return;
            }
            let state = state.borrow();
            let Some(track) = state.track(index as usize) else {
                return;
            };
            let Some(owner) = state.desktop.account_owner() else { return };
            begin(
                &ui.global::<Auth>(),
                &commands,
                Command::AddPlaylistTrack(owner.into(), state.playlist_id.clone(), Box::new(track.clone())),
                "Adding track…",
            );
        }
    });
    ui.on_add_track_to_playlist({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |index, destination| {
            let Some(ui) = weak.upgrade() else { return };
            let state = state.borrow();
            let (Some(track), Some(playlist)) = (state.track(index as usize), state.playlists.get(destination as usize)) else { return };
            let Some(owner) = state.desktop.account_owner() else { return };
            begin(
                &ui.global::<Auth>(), &commands,
                Command::AddPlaylistTrack(owner.into(), playlist.id.clone(), Box::new(track.clone())),
                "Adding track…",
            );
        }
    });
    ui.on_remove_playlist_item({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |position| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_playlist_editable() {
                return;
            }
            let state = state.borrow();
            let Some(item) = state.playlist_items.get(position as usize) else {
                return;
            };
            let Some(owner) = state.desktop.account_owner() else { return };
            begin(&ui.global::<Auth>(), &commands,
                Command::RemovePlaylistItem(owner.into(), state.playlist_id.clone(), item.id.clone()), "Removing track…");
        }
    });
    ui.on_move_playlist_item({
        let weak = ui.as_weak();
        let state = state.clone();
        let commands = commands.clone();
        move |from, to| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_playlist_editable() || ui.get_playlist_filter_active() || ui.get_playlist_sort() != 0 || from == to { return; }
            let state = state.borrow();
            let Some(owner) = state.desktop.account_owner() else { return };
            let order = state.playlist_items.iter().map(|item| item.id.clone()).collect();
            let Some(movement) = mixed::plan(order, from as usize, to as usize) else { return };
            begin(&ui.global::<Auth>(), &commands,
                Command::MovePlaylistItem(owner.into(), state.playlist_id.clone(), movement, state.playlist_revision),
                "Saving playlist order…");
        }
    });
    let weak = ui.as_weak();
    let next_sync = Rc::new(std::cell::Cell::new(
        Instant::now() + Duration::from_secs(120),
    ));
    let next_after_event = next_sync.clone();
    let checking = Rc::new(std::cell::Cell::new(false));
    let checked = checking.clone();
    let mut profile_started = profile_started;
    ui.on_account_ready(move || {
        let Some(ui) = weak.upgrade() else { return };
        let auth = ui.global::<Auth>();
        while let Ok(event) = events.try_recv() {
            if matches!(event, Event::SessionChecked) {
                checked.set(false);
                continue;
            }
            if matches!(&event, Event::SyncDone(message) if message.is_empty())
                && let Some(started) = profile_started.take()
            {
                println!("ACCOUNT_SYNC_READY_MS={}", started.elapsed().as_millis());
            }
            // A late restore must not restart the startup deadline.
            if matches!(&event, Event::User(_, _, false, _)) && auth.get_locked() {
                crate::startup::begin(&ui, &state);
            }
            if !matches!(event, Event::Preview(..) | Event::Security(_, security::Reply::Panel(_))) {
                next_after_event.set(Instant::now() + Duration::from_secs(120));
            }
            // A second visit while the first request was running is satisfied by its reply.
            if let Event::Playlist(owner, details, _) = &event {
                let mut pending = pending_open.borrow_mut();
                if pending.as_ref().is_some_and(|(who, id)| who == owner && *id == details.playlist.id) {
                    pending.take();
                }
            }
            apply(&ui, &mut state.borrow_mut(), event);
        }
        // Account sync and edits share a single worker. Resolve the last click
        // against the refreshed library, never the old row position.
        if !auth.get_busy() && let Some((owner, id)) = pending_open.borrow_mut().take() {
            let state = state.borrow();
            if !auth.get_locked() && state.desktop.account_owner() == Some(owner.as_str())
                && ui.global::<App>().get_page() == 8 && state.playlist_id == id
                && let Some(commands) = &state.account_commands {
                begin(&auth, commands, Command::Playlist(owner, id), "Loading playlist…");
            }
        }
    });
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut next_check = Instant::now() + Duration::from_secs(30);
    timer.start(TimerMode::Repeated, Duration::from_secs(15), move || {
        let Some(ui) = weak.upgrade() else { return };
        let auth = ui.global::<Auth>();
        if auth.get_locked() || auth.get_busy() || auth.get_loading_sessions() { return; }
        let settings = ui.global::<crate::Settings>();
        let account_open = ui.global::<Shell>().get_settings_open() && settings.get_account_open();
        if Instant::now() >= next_sync.get() && !account_open {
            begin(&auth, &commands, Command::Sync, "");
            next_sync.set(Instant::now() + Duration::from_secs(120));
            next_check = Instant::now() + Duration::from_secs(30);
        } else if auth.get_can_reset() && !checking.get() && Instant::now() >= next_check
            && !(account_open && settings.get_account_dialog() == crate::AccountDialog::Closed) {
            next_check = Instant::now() + Duration::from_secs(30);
            // AccountSettings already refreshes the open list every 30s.
            let owner = ui.global::<App>().get_account_profile().owner.to_string();
            checking.set(commands.send(Command::CheckSession(owner)).is_ok());
        }
    });
    timer
}

pub(crate) fn begin(auth: &Auth, commands: &Sender<Command>, command: Command, message: &str) {
    if auth.get_busy() {
        return;
    }
    if commands.send(command).is_ok() {
        auth.set_busy(true);
        auth.set_message(message.into());
    } else {
        auth.set_message("The account service could not start. Reopen Oryva and try again.".into());
    }
}

fn registration_date(value: &serde_json::Value) -> Option<chrono::NaiveDate> {
    let stamp = if let Some(raw) = value.as_str() {
        let raw = raw.trim();
        if let Some(date) = raw.get(..10).and_then(|s| s.parse().ok()) {
            return Some(date);
        }
        raw.parse::<i64>().ok()?
    } else {
        value.as_i64()?
    };
    if stamp <= 0 { return None; }
    let ms = if stamp < 10_000_000_000 { stamp.checked_mul(1000)? } else { stamp };
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.date_naive())
}

#[test]
fn registration_date_accepts_profile_dates_and_numeric_strings() {
    for raw in ["\"2026-01-01T04:00:00Z\"", "\"1767225600000\"", "1767225600"] {
        let value = serde_json::from_str(raw).unwrap();
        assert_eq!(registration_date(&value).unwrap().to_string(), "2026-01-01");
    }
    assert!(registration_date(&serde_json::json!(0)).is_none());
}

fn apply(ui: &MainWindow, state: &mut State, event: Event) {
    let auth = ui.global::<Auth>();
    let app = ui.global::<App>();
    match event {
        Event::SessionChecked => {}
        Event::ConnectionFailed(restoring) => {
            crate::connection_issue(ui, if restoring { crate::NetworkIssue::Session } else { crate::NetworkIssue::Login });
        }
        Event::PendingDeletion(date) => {
            if !auth.get_locked() || auth.get_step() != crate::AuthStep::Login { return; }
            let local = date.with_timezone(&chrono::Local);
            auth.set_delete_date(local.date_naive().to_string().into());
            auth.set_delete_time(local.format("%H:%M (UTC%:z)").to_string().into());
            auth.set_message("".into());
            auth.set_deletion_scheduled(false);
            auth.set_reset_done(false);
            auth.set_busy(false);
            auth.set_step(crate::AuthStep::RestoreAccount);
        }
        Event::Signup(response) => signup::apply(&auth, response),
        Event::Security(owner, reply) => {
            if !auth.get_locked() && app.get_account_profile().owner == owner.as_str() {
                security::apply(&auth, reply);
            }
        }
        Event::PasswordCode(owner, receipt) => {
            if auth.get_locked() || app.get_account_profile().owner != owner.as_str() { return; }
            auth.set_busy(false);
            auth.set_message("".into());
            auth.set_password_challenge(receipt.challenge.into());
            auth.set_password_deadline(signup::now_seconds().wrapping_add(receipt.retry_after as i32));
        }
        Event::User(user, owner, _, prepared) => {
            crate::connection_restored(ui, crate::NetworkIssue::Login);
            crate::connection_restored(ui, crate::NetworkIssue::Session);
            state.covers.disk = crate::desktop::profile_dir().ok()
                .map(|root| oryva_platform::artwork_cache::ArtworkCache::new(&root, &owner));
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
            state.desktop.providers.set_owner(ui, Some(&owner), state.account_commands.clone());
            let mut card = app.get_account_profile();
            if card.owner != owner.as_str() {
                security::clear(&auth);
                auth.set_joined("".into());
                auth.set_password_challenge("".into());
                auth.set_password_deadline(0);
                auth.set_privacy(ModelRc::default());
                card = Default::default();
                card.owner = owner.as_str().into();
                app.set_account_profile(card);
            }
            if state.fetches.is_none() {
                state.fetches = state.catalog.clone().map(crate::remote::Fetches::new);
                state.home_pending = if state.fetches.is_some() { crate::remote::HOME_FEED_COUNT } else { 0 };
                app.set_home_loading(true);
                app.set_weekly_loading(state.fetches.is_some());
                app.set_all_time_loading(state.fetches.is_some());
            }
            auth.set_can_reset(owner.starts_with("hyprr:") && user.email.as_ref().is_some_and(|s| !s.is_empty()));
            if let Some(date) = user.created_at.as_ref().and_then(registration_date) {
                auth.set_joined(date.to_string().into());
            }
            match state.desktop.restore_account_player(owner, prepared) {
                Ok(true) => {
                    state.session_restore_error = false;
                    crate::profile_media::reset(&auth);
                    ui.set_choosing_art(false);
                    state.youtube_playlists.clear();
                    ui.global::<crate::Settings>().set_youtube_connected(false);
                    let tracks = state
                        .desktop
                        .player
                        .queue()
                        .entries()
                        .iter()
                        .map(|track| track.as_ref().clone())
                        .collect();
                    state.register_tracks(tracks);
                    ui.global::<Shell>()
                        .set_expanded(state.desktop.sidebar_expanded);
                    app.set_view_mode(state.desktop.liked_view);
                    crate::settings::publish(ui, &state.desktop.player.preferences);
                    crate::settings::restore_library(ui, state);
                    collections::publish_pins(ui, state, Vec::new());
                    publish_player(ui, state);
                }
                Ok(false) => {}
                Err(error) => {
                    state.session_restore_error = true;
                    eprintln!("Restore account playback state: {error}");
                },
            }
            show_profile_identity(ui, state, &user);
            auth.set_email(user.email.as_deref().unwrap_or("").into());
            let options = privacy_options(&user.privacy);
            if !options.is_empty() {
                publish_privacy(&auth, options);
            }
            auth.set_locked(false);
            auth.set_syncing(true);
            auth.set_recoverable(false);
            auth.set_message(Default::default());
        }
        Event::Likes(likes, write) => {
            let pulse = write && state.desktop.player.queue().current().is_some_and(|track|
                !state.liked_ids.contains(&track.id) && likes.iter().any(|liked| liked.id == track.id));
            publish_likes(ui, state, &likes);
            if pulse { state.vibe.trigger_like(); }
            if write {
                auth.set_busy(false);
                auth.set_message("".into());
            }
        }
        Event::LikesFailed(message, write) => {
            app.set_likes_error(message.into());
            if write {
                auth.set_busy(false);
                auth.set_message(message.into());
            }
        }
        Event::LikesCurrent => {
            app.set_likes_ready(true);
            app.set_likes_error("".into());
        }
        Event::BulkLikes(likes, local, error) => {
            if let Some(tracks) = local { state.local_likes = tracks; }
            publish_likes(ui, state, &likes);
            auth.set_busy(false);
            app.set_likes_error(error.unwrap_or_default().into());
            auth.set_message(error.unwrap_or_default().into());
        }
        Event::LocalLikes(tracks) => {
            state.local_likes = tracks;
            publish_combined_likes(ui, state);
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::HistoryFailed(error) => {
            app.set_history_loading(false);
            app.set_history_error(error.into());
        }
        Event::History(page, mode, filling) => {
            crate::history::publish_account(ui, state, page, mode, filling);
            super::sync_history_shortcut(ui, state);
            if !state.has_server_mixes {
                state.mixes = crate::home::account_mix_cards(state);
                crate::home::publish_mixes(&app, &state.mixes);
            }
        }
        Event::Mixes(mixes) => {
            for (position, mix) in mixes.iter().enumerate() {
                state.history_mix_identities.insert(mix.id.clone(), (mix.title.clone(), position as i32 + 1));
            }
            let mixes: Vec<_> = mixes
                .into_iter()
                .enumerate()
                .filter_map(|(index, mix)| {
                    let mut seen = std::collections::HashSet::new();
                    let tracks: Vec<_> = mix.tracks.into_iter().map(Track::from)
                        .filter(|track| !track.id.is_empty() && track.catalog_unavailable != Some(true)
                            && seen.insert(track.id.clone()))
                        .take(oryva_core::mixes::TRACKS_PER_MIX).collect();
                    if tracks.len() < oryva_core::mixes::MIN_MIX_TRACKS { return None; }
                    Some(MixCard {
                        index: index as i32 + 1,
                        id: mix.id,
                        title: mix.title.into(),
                        artists: crate::home::mix_artists(&mix.cluster_artists, &tracks),
                        track_indices: state.register_tracks(tracks),
                    })
                })
                .collect();
            state.has_server_mixes = !mixes.is_empty();
            state.mixes = if state.has_server_mixes { mixes } else { crate::home::account_mix_cards(state) };
            crate::home::publish_mixes(&app, &state.mixes);
            crate::history::refresh_titles(ui, state);
        }
        Event::Preview(owner, id, updated, result) => {
            if state.desktop.account_owner() != Some(&owner) || state.preview_pending.as_ref() != Some(&id) { return; }
            state.preview_pending = None;
            let Some(p) = state.playlists.iter().find(|p| p.id == id && p.updated_at == updated) else { return };
            if state.playlist_previews.get(&id).is_some_and(|p| p.count.is_some()) { return; }
            let local = read_local_entries(p.description.as_deref().unwrap_or_default()).unwrap_or_default().len();
            let revision = p.revision;
            let count = result.as_ref().map(|(n, _)| n + local);
            let slots = result.into_iter().flat_map(|(_, urls)| urls).map(|url| state.register_cover(&url)).collect();
            let retry_at = count.is_none().then(|| Instant::now() + Duration::from_secs(30));
            let pinned = state.pins.iter().any(|pin| pin.id == id);
            state.playlist_previews.insert(id, PlaylistPreview { updated, revision, slots, count, retry_at });
            publish_picker_rows(ui, state);
            if pinned { collections::refresh_pin_art(ui, state); }
            collections::library_rows(ui, state);
        }
        Event::Playlists(owner, playlists, artwork, previews) => {
            if app.get_account_profile().owner != owner.as_str() { return; }
            for preview in previews {
                let Some(row) = playlists.iter().find(|p| p.id == preview.id) else { continue };
                let local = read_local_entries(row.description.as_deref().unwrap_or_default()).unwrap_or_default().len();
                let slots = preview.covers.iter().map(|url| state.register_cover(url)).collect();
                state.playlist_previews.insert(preview.id, PlaylistPreview {
                    updated: preview.updated, revision: preview.revision, slots,
                    count: Some(preview.count.saturating_add(local)), retry_at: None,
                });
            }
            state.electron_art.clear();
            for (id, electron_art::Selected { updated, image, urls, count, spotify, spotify_likes }) in artwork {
                let custom = image.map_or(0, |url| state.register_cover(&url));
                let slots = urls.iter().map(|url| state.register_cover(url)).collect();
                state.electron_art.insert(id, LocalArtwork { updated, custom, slots, count, spotify, spotify_likes });
            }
            // The original client uses a hidden carrier playlist for local-file likes.
            // Never render it as a normal playlist or offer it as a destination.
            let previous = std::mem::take(&mut state.local_likes);
            if let Some(carrier) = playlists.iter().find(|playlist| is_local_likes(&playlist.title)) {
                if !carrier.is_public {
                    match read_local_entries(carrier.description.as_deref().unwrap_or_default()) {
                        Ok(entries) => state.local_likes = resolve_local_entries(entries),
                        Err(error) => app.set_likes_error(error.message().into()),
                    }
                } else {
                    state.local_likes.clear();
                    app.set_likes_error("The local likes metadata playlist is not private".into());
                }
            } else { state.local_likes.clear(); }
            state.playlists = playlists.into_iter().filter(|playlist| !is_local_likes(&playlist.title)).collect();
            publish_playlists(ui, state);
            if previous != state.local_likes { publish_combined_likes(ui, state); }
        }
        Event::SavedCollections(kind, entries) => {
            let kind_id = match kind {
                DetailKind::Album => collections::ALBUM, DetailKind::Artist => collections::ARTIST,
                DetailKind::Playlist => collections::PLAYLIST,
            };
            state.saved_collection_dates.retain(|(kind, _), _| *kind != kind_id);
            let mut rows = Vec::new();
            for (entry, date) in entries {
                for row in collections::search_rows(state, vec![entry]) {
                    state.saved_collection_dates.insert((kind_id, row.id.to_string()), date);
                    rows.push(row);
                }
            }
            match kind {
                DetailKind::Album => state.saved_albums = rows,
                DetailKind::Artist => state.saved_artists = rows,
                DetailKind::Playlist => state.saved_playlists = rows,
            }
            collections::library_rows(ui, state);
            collections::update_saved_status(ui, state);
        }
        Event::CollectionSaved(snapshot, saved) => {
            let mut rows = collections::search_rows(state, vec![snapshot]);
            if let Some(row) = rows.pop() {
                let items = if row.kind == collections::ALBUM { &mut state.saved_albums } else { &mut state.saved_artists };
                items.retain(|entry| entry.id != row.id);
                let key = (row.kind, row.id.to_string());
                state.saved_collection_dates.remove(&key);
                if saved {
                    state.saved_collection_dates.insert(key, collection_now_ms());
                    items.push(row);
                }
            }
            collections::library_rows(ui, state);
            collections::update_saved_status(ui, state);
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::PlaylistSaved(playlist, saved) => {
            let key = (collections::PLAYLIST, playlist.id.clone());
            state.saved_collection_dates.remove(&key);
            if saved { state.saved_collection_dates.insert(key, collection_now_ms()); }
            state.saved_playlists.retain(|row| row.id != playlist.id.as_str());
            if saved {
                let mut rows = collections::search_rows(state, vec![oryva_core::catalog::SearchResult::Playlist(playlist)]);
                state.saved_playlists.append(&mut rows);
            }
            collections::library_rows(ui, state);
            collections::update_saved_status(ui, state);
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::Playlist(owner, details, order) => {
            if state.desktop.account_owner() != Some(owner.as_str()) { return; }
            let UserPlaylistDetails { playlist, items } = details;
            let mut tracks: Vec<_> = items.into_iter().map(|item| {
                let mut track: Track = item.track.into();
                state.recover_artwork(&mut track);
                track.playlist_added_at = Some(TrackDate::Text(item.added_at));
                (item.id, track)
            }).collect();
            let slots = artwork_slots(state, tracks.iter().map(|(_, t)| t));
            let local = read_local_entries(playlist.description.as_deref().unwrap_or_default());
            let count = tracks.len() + local.as_ref().map_or(0, Vec::len);
            state.playlist_previews.insert(playlist.id.clone(), PlaylistPreview {
                updated: playlist.updated_at.clone(), revision: playlist.revision, slots, count: Some(count), retry_at: None,
            });
            if state.playlist_id != playlist.id {
                update_playlist_summary(ui, state, playlist, false);
                auth.set_busy(false);
                auth.set_message("".into());
                return;
            }
            state.playlist_context = format!("playlist:{}", playlist.id);
            state.playlist_id.clone_from(&playlist.id);
            state.playlist_revision = playlist.revision;
            let mut local_error = None;
            match local {
                Ok(entries) => {
                    let mut existing: std::collections::HashSet<_> = tracks.iter().map(|(_, t)| t.id.clone()).collect();
                    tracks.extend(resolve_local_entries(entries).into_iter().filter_map(|mut track| {
                        if !existing.insert(track.id.clone()) { return None; }
                        track.liked_at = None;
                        Some((track.playlist_item_id.take()?, track))
                    }));
                    match order {
                        Ok(saved) => mixed::apply(&mut tracks, &saved),
                        Err(_) => local_error = Some("Could not read local positions. Showing default order."),
                    }
                }
                Err(error) => local_error = Some(error.message()),
            }
            show_playlist_summary(ui, state, &playlist);
            ui.set_playlist_editable(true);
            publish_playlist_tracks(ui, state, tracks);
            state.recent_playlists.retain(|p| p.id != playlist.id);
            if local_error.is_none() && state.playlist_items.len() <= 5000 {
                state.recent_playlists.push_front(RecentPlaylist {
                    id: playlist.id.clone(), updated: playlist.updated_at.clone(), revision: playlist.revision,
                    loaded: Instant::now(), items: state.playlist_items.clone(),
                    slots: ui.get_playlist_artwork().iter().collect(), duration: ui.get_playlist_duration(),
                });
                state.recent_playlists.truncate(6);
            }
            update_playlist_summary(ui, state, playlist, false);
            auth.set_busy(false);
            auth.set_message(local_error.unwrap_or("").into());
        }
        Event::PlaylistCreated(playlist, cover_failed) => {
            let id = playlist.id.clone();
            update_playlist_summary(ui, state, playlist, true);
            auth.set_busy(false);
            app.set_creating_playlist(false);
            auth.set_message(if cover_failed { "Playlist created. Could not upload cover." } else { "Playlist created." }.into());
            if app.get_picking_selection() || app.get_playlist_picker_track() >= 0 {
                let weak = ui.as_weak();
                let owner = state.desktop.account_owner().map(str::to_owned);
                let track = app.get_playlist_picker_track();
                let selection = app.get_picking_selection();
                let Some(position) = state.playlists.iter().position(|p| p.id == id) else { return };
                slint::Timer::single_shot(Duration::ZERO, move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let app = ui.global::<App>();
                    if owner.as_deref() != Some(app.get_account_profile().owner.as_str())
                        || app.get_playlist_picker_track() != track || app.get_picking_selection() != selection { return; }
                    if selection { app.invoke_apply_selection(1, position as i32); }
                    else { ui.invoke_add_track_to_playlist(track, position as i32); }
                    app.set_playlist_picker_track(-1);
                    app.set_picking_selection(false);
                });
            }
        }
        Event::PlaylistDeleted(id, pins, message) => {
            state.recent_playlists.retain(|p| p.id != id);
            state.playlists.retain(|playlist| playlist.id != id);
            state.saved_collection_dates.remove(&(collections::PLAYLIST, id.clone()));
            state.saved_playlists.retain(|playlist| playlist.id != id.as_str());
            auth.set_busy(false);
            auth.set_message(message.unwrap_or("Playlist deleted.").into());
            if state.playlist_id == id {
                state.playlist_id.clear();
                state.playlist_context.clear();
                state.playlist_items.clear();
                clear_playlist_tracks(ui);
                ui.set_playlist_identity("".into());
                ui.set_playlist_editable(false);
                if app.get_page() == 8 { app.invoke_nav(3); }
            }
            publish_playlists(ui, state);
            if let Some(pins) = pins { collections::publish_pins(ui, state, pins); }
        }
        Event::CatalogShared(url) => {
            if app.get_home_share_open() && !url.is_empty() {
                app.set_home_share_open(false);
                app.set_share_element_id("".into());
                app.set_share_element_cover("".into());
                app.set_share_element_url("".into());
                ui.invoke_copy_share_link(url.into());
            }
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::PlaylistShared(id, url) => {
            if state.playlist_id == id && ui.get_playlist_public() && !auth.get_locked() {
                if app.get_page() == 8 { ui.invoke_copy_share_link(url.as_str().into()); }
                ui.set_playlist_share_link(url.into());
            }
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::PlaylistStale(id, message) => {
            state.recent_playlists.retain(|p| p.id != id);
            if state.playlist_id == id {
                ui.set_playlist_editable(false);
            }
            auth.set_busy(false);
            auth.set_message(message.into());
        }
        Event::Pins(pins) => {
            if state.collections.previous_pin_order.is_none() {
                collections::publish_pins(ui, state, pins);
            }
        }
        Event::PinsSaved(result) => {
            app.set_pin_busy(false);
            let previous = state.collections.previous_pin_order.take();
            match result {
                Ok(pins) => {
                    app.set_pin_status("".into());
                    collections::publish_pins(ui, state, pins);
                }
                Err(message) => {
                    if let Some(pins) = previous { collections::publish_pins(ui, state, pins); }
                    app.set_pin_status(message.into());
                }
            }
        }
        Event::ProfileMedia(owner, response) => {
            if Some(owner.as_str()) == state.desktop.account_owner() {
                crate::profile_media::apply(ui, state, response);
            }
        }
        Event::Profile(mut profile) => {
            if auth.get_joined().is_empty() && !profile.id.is_empty()
                && app.get_account_profile().owner.split_once(':').is_some_and(|(_, id)| id == profile.id)
                && let Some(date) = profile.created_at.as_ref().and_then(registration_date)
            {
                auth.set_joined(date.to_string().into());
            }
            if let Some(privacy) = &mut profile.privacy {
                let local = auth.get_privacy().iter().collect::<Vec<_>>();
                let preserve_local = state.privacy_save.in_flight;
                for row in &local {
                    match row.key {
                        0 => {
                            privacy.is_public = if preserve_local {
                                Some(row.checked)
                            } else {
                                privacy.is_public.or(profile.is_public).or(Some(row.checked))
                            };
                        }
                        1 => {
                            privacy.show_activity = if preserve_local {
                                Some(row.checked)
                            } else {
                                privacy.show_activity.or(Some(row.checked))
                            };
                        }
                        2 => {
                            privacy.show_history = if preserve_local {
                                Some(row.checked)
                            } else {
                                privacy.show_history.or(Some(row.checked))
                            };
                        }
                        3 => {
                            privacy.show_liked_tracks = if preserve_local {
                                Some(row.checked)
                            } else {
                                privacy.show_liked_tracks.or(Some(row.checked))
                            };
                        }
                        4 => {
                            privacy.participate_leaderboards = if preserve_local {
                                Some(row.checked)
                            } else {
                                privacy.participate_leaderboards.or(Some(row.checked))
                            };
                        }
                        _ => {}
                    }
                }
                if privacy.is_public.is_none() { privacy.is_public = profile.is_public; }
                publish_privacy(&auth, privacy_options(privacy));
                profile::privacy(&app, privacy);
            }
            let mut card = app.get_account_profile();
            profile::stats(&mut card, &profile);
            app.set_account_profile(card);
        }
        Event::MusicSaved(owner, music) => {
            if state.desktop.account_owner() != Some(owner.as_str()) { return; }
            let mut card = app.get_account_profile();
            profile::music(state, &mut card, music);
            app.set_account_profile(card);
            if ui.get_mobile() && app.get_favorite_open() {
                app.set_favorite_open(false);
                app.set_favorite_results(Default::default());
            }
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::Customization(music) => {
            let mut card = app.get_account_profile();
            profile::music(state, &mut card, music);
            app.set_account_profile(card);
        }
        Event::Followed(owner, following, count) => {
            let mut card = app.get_public_profile();
            if card.owner == owner.as_str() {
                card.following = following;
                if let Some(count) = count { card.followers = count.to_string().into(); }
                app.set_public_profile(card);
            }
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::ProfileShared(own, owner, url) => {
            let card = if own { app.get_account_profile() } else { app.get_public_profile() };
            if card.owner == owner.as_str() && card.can_share {
                ui.invoke_copy_share_link(url.into());
            }
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::Privacy(privacy) => {
            profile::privacy(&app, &privacy);
            publish_privacy(&auth, privacy_options(&privacy));
            if state.privacy_save.in_flight {
                if let Some(next) = state.privacy_save.queued.take() {
                    if let Some(commands) = &state.account_commands {
                        if commands.send(Command::Privacy(next)).is_ok() {
                            auth.set_message("".into());
                            return;
                        }
                    }
                    if let Some(rollback) = state.privacy_save.rollback.take() {
                        publish_privacy(&auth, rollback);
                    }
                    state.privacy_save.in_flight = false;
                    auth.set_message(privacy_save_error("The account service could not start. Reopen Oryva and try again.").into());
                    return;
                }
                state.privacy_save.in_flight = false;
                state.privacy_save.rollback = None;
            }
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::ProfileUpdated(user) => {
            show_profile_identity(ui, state, &user);
            auth.set_busy(false);
            auth.set_message("".into());
        }
        Event::Failed(message, recoverable) => {
            auth.set_syncing(false);
            let was_privacy_save = state.privacy_save.in_flight;
            if was_privacy_save {
                if let Some(rollback) = state.privacy_save.rollback.take() {
                    publish_privacy(&auth, rollback);
                }
                state.privacy_save.in_flight = false;
                state.privacy_save.queued = None;
            }
            auth.set_busy(false);
            auth.set_recoverable(recoverable);
            auth.set_message(if was_privacy_save { privacy_save_error(message).into() } else { message.into() });
        }
        Event::SyncDone(message) => {
            if !auth.get_syncing() { return; }
            auth.set_syncing(false);
            auth.set_busy(false);
            let message = if state.session_restore_error {
                format!("{}{}Could not restore player state. Player settings are not being saved; retry account sync.", message, if message.is_empty() { "" } else { "\n" })
            } else { message };
            auth.set_message(message.into());
        }
        Event::DeletionScheduled(cleanup) => {
            apply(ui, state, Event::SignedOut(vault_warning(cleanup)));
            auth.set_deletion_scheduled(true);
        }
        Event::PasswordUpdated(cleanup) => {
            apply(ui, state, Event::SignedOut(vault_warning(cleanup)));
            auth.set_reset_done(true);
        }
        Event::SignedOut(message) => {
            auth.set_syncing(false);
            security::clear(&auth);
            if !auth.get_locked() {
                state.clear_account(ui);
                publish_player(ui, state);
            }
            auth.set_locked(true);
            auth.set_step(crate::AuthStep::Login);
            auth.set_deletion_scheduled(false);
            auth.set_reset_done(false);
            auth.invoke_initialize_form();
            auth.set_recoverable(false);
            auth.set_busy(false);
            auth.set_message(message.into());
            auth.set_name("".into());
            auth.set_display_name("".into());
            auth.set_username("".into());
            auth.set_email("".into());
            auth.set_joined("".into());
            auth.set_can_reset(false);
            auth.set_password_challenge("".into());
            auth.set_password_deadline(0);
            auth.set_bio("".into());
            crate::profile_media::reset(&auth);
            ui.set_choosing_art(false);
            auth.set_privacy(ModelRc::default());
        }
    }
}

fn vault_warning(cleanup: VaultCleanup) -> &'static str {
    match cleanup {
        VaultCleanup::Cleared => "",
        // The server already completed the password change or deletion request.
        // Only the local cleanup failed; don't ask the user to repeat the operation.
        VaultCleanup::Pending => "Session revoked. Oryva could not remove the saved session from this device.",
    }
}

#[test]
fn revoked_session_warning_distinguishes_local_cleanup_from_a_failed_request() {
    assert_eq!(vault_warning(VaultCleanup::Cleared), "");
    let warning = vault_warning(VaultCleanup::Pending);
    assert_ne!(warning, Error::Vault.message());
    assert_eq!(crate::locale::lookup(2, warning), "Сеанс завершён. Не удалось удалить его данные с устройства.");
}

fn show_profile_identity(ui: &MainWindow, state: &mut State, user: &User) {
    let auth = ui.global::<Auth>();
    let app = ui.global::<App>();
    auth.set_name(user.name().into());
    auth.set_display_name(user.display_name.as_deref().unwrap_or("").into());
    auth.set_username(user.username.as_deref().unwrap_or("").into());
    auth.set_bio(user.bio.as_deref().unwrap_or("").into());
    let mut card = app.get_account_profile();
    card.display_name = auth.get_display_name();
    card.username = auth.get_username();
    if card.bio != auth.get_bio() {
        card.bio = auth.get_bio();
        card.bio_lines = ModelRc::default();
    }
    let avatar = state.catalog.as_ref().map(|catalog|
        catalog.profile_media_url(user.avatar_url.as_deref().unwrap_or_default())).unwrap_or_default();
    card.avatar_slot = state.register_avatar(&avatar);
    app.set_account_profile(card);
    profile::privacy(&app, &user.privacy);
}

pub(super) fn publish_likes(ui: &MainWindow, state: &mut State, likes: &[Arc<Track>]) {
    state.catalog_likes = likes.to_vec();
    let app = ui.global::<App>();
    app.set_likes_ready(true);
    app.set_likes_error("".into());
    publish_combined_likes(ui, state);
}
fn liked_time(track: &Track) -> i64 {
    match track.liked_at.as_ref() {
        Some(TrackDate::Number(time)) if time.is_finite() => *time as i64,
        Some(TrackDate::Text(time)) => oryva_platform::account::collection_date_ms(time),
        _ => i64::MIN,
    }
}
fn publish_combined_likes(ui: &MainWindow, state: &mut State) {
    let app = ui.global::<App>();
    let mut tracks: Vec<Track> = state.catalog_likes.iter().map(|track| (**track).clone())
        .chain(state.local_likes.iter().cloned()).collect();
    tracks.sort_by_cached_key(|track| std::cmp::Reverse(liked_time(track)));
    let mut seen = std::collections::HashSet::new();
    tracks.retain(|track| seen.insert(track.id.clone()));
    for track in &mut tracks { state.recover_artwork(track); }
    let count = tracks.len();
    state.liked_ids = tracks.iter().map(|track| track.id.clone()).collect();
    let indices = state.register_tracks(tracks);
    state.liked_indices = Some(indices);
    crate::local_media::refresh_rows(ui, state);
    crate::refresh_search_library(ui, state, false);
    crate::history::refresh_likes(ui, state);
    refresh_track_hearts(ui, state);
    state.sync_vibe_likes();
    app.set_track_count(count as i32);
    refresh_likes(ui, state);
    collections::library_rows(ui, state);
    ui.set_liked_thumbs(model(liked_thumbs(state)));
    if let Some(track) = state.desktop.player.queue().current() {
        app.set_now_liked(state.liked_ids.contains(&track.id));
    }
    if !state.has_server_mixes {
        state.mixes = crate::home::account_mix_cards(state);
        crate::home::publish_mixes(&app, &state.mixes);
    }
}

fn show_playlist_summary(ui: &MainWindow, state: &mut State, playlist: &UserPlaylist) {
    let description = playlist.description.as_deref().unwrap_or_default();
    if let Some(cover) = playlist_cover(description) { state.register_cover(cover); }
    let target = collections::owned_playlist(state, playlist, 0);
    ui.set_playlist_identity(playlist.id.as_str().into());
    let title = crate::locale::imported_title(ui.global::<crate::Language>().get_selected() as usize,
        &target.provider, &playlist.title).unwrap_or(&playlist.title);
    ui.set_playlist_title(title.into());
    ui.set_playlist_source(collections::source_label(description).into());
    ui.set_playlist_description(playlist_description(description).into());
    ui.set_playlist_public(playlist.is_public);
    ui.set_playlist_cover_slot(target.cover_slot);
    ui.set_playlist_pin(target.clone());
    ui.set_playlist_pinned(collections::is_pinned(state, &target));
}

fn publish_playlists(ui: &MainWindow, state: &mut State) {
    let existing = state.playlists.iter().find(|p|
        p.description.as_deref().and_then(oryva_platform::account::playlist_source) == Some("yandex"));
    ui.global::<crate::Settings>().set_yandex_import_id(existing.map_or("", |p| &p.id).into());
    state.playlist_previews.retain(|id, preview| preview.count.is_some()
        && state.playlists.iter().any(|p| p.id == *id && p.updated_at == preview.updated && p.revision == preview.revision));
    for cover in state.playlists.iter().filter_map(|playlist| playlist_cover(playlist.description.as_deref().unwrap_or_default()))
        .map(str::to_owned).collect::<Vec<_>>()
    {
        state.register_cover(&cover);
    }
    publish_picker_rows(ui, state);
    if !state.pins.is_empty() { collections::refresh_pin_art(ui, state); }
    collections::library_rows(ui, state);
    crate::history::refresh_titles(ui, state);
}

fn publish_picker_rows(ui: &MainWindow, state: &State) {
    ui.set_playlists(model(state.playlists.iter().enumerate()
        .map(|(index, playlist)| collections::owned_playlist(state, playlist, index)).collect()));
}

fn update_playlist_summary(
    ui: &MainWindow,
    state: &mut State,
    playlist: UserPlaylist,
    created: bool,
) {
    if let Some(existing) = state
        .playlists
        .iter_mut()
        .find(|entry| entry.id == playlist.id)
    {
        *existing = playlist;
    } else if created {
        state.playlists.insert(0, playlist);
    }
    publish_playlists(ui, state);
}

#[cfg(test)]
mod playlist_tests {
    use super::*;

    #[test]
    fn recent_playlist_checks_revision_even_without_timestamp() {
        let mut summary: UserPlaylist = serde_json::from_value(serde_json::json!({
            "id": "p", "title": "List", "isPublic": false, "createdAt": "", "updatedAt": "", "revision": 4
        })).unwrap();
        let mut cached = RecentPlaylist { id: "p".into(), revision: 4., updated: String::new(),
            loaded: Instant::now(), items: vec![], slots: vec![], duration: 0 };
        assert!(cached.matches(&summary) && cached.fresh());
        summary.revision += 1.;
        assert!(!cached.matches(&summary));
        cached.loaded -= Duration::from_secs(60);
        assert!(!cached.fresh());
    }

    #[test]
    fn filtered_positions_keep_duplicate_occurrences_and_full_playable_context() {
        let tracks = [
            Track { id: "a".into(), title: "Unrelated".into(), ..Track::default() },
            Track { id: "local:b".into(), title: "Match local".into(), only_on_device: Some("Another device".into()), ..Track::default() },
            Track { id: "c".into(), title: "Match remote".into(), ..Track::default() },
        ];
        let items: Vec<_> = [0, 1, 2, 0, 2].into_iter().enumerate().map(|(position, track_index)| {
            OwnedPlaylistItem {
                track_index,
                id: format!("item-{position}"),
                search_text: track_search::matching_text(&tracks[track_index]),
                added: Some(TrackDate::Number(position as f64)),
            }
        }).collect();

        let order = (0..items.len()).collect::<Vec<_>>();
        assert!(playlist_playback(&items, order.clone(), 1, |index| tracks.get(index)).is_none());

        let (queue, start) = playlist_playback(&items, order, 4, |index| tracks.get(index)).unwrap();
        let occurrences: Vec<_> = queue.iter().map(|t| t.playlist_item_id.as_deref().unwrap()).collect();
        assert_eq!(occurrences, ["item-0", "item-2", "item-3", "item-4"]);
        assert_eq!(start, 3);
        let (queue, start) = playlist_playback(&items, vec![4, 3, 2, 1, 0], 2, |index| tracks.get(index)).unwrap();
        assert_eq!(start, 2);
        assert_eq!(queue[0].playlist_item_id.as_deref(), Some("item-4"));
        assert_eq!(track_search::timestamp(queue[start].playlist_added_at.as_ref()), Some(2));
    }
}

fn merge_privacy_patch(previous: Option<Privacy>, patch: &Privacy) -> Privacy {
    let mut merged = previous.unwrap_or_default();
    if patch.is_public.is_some() { merged.is_public = patch.is_public; }
    if patch.show_activity.is_some() { merged.show_activity = patch.show_activity; }
    if patch.show_history.is_some() { merged.show_history = patch.show_history; }
    if patch.show_liked_tracks.is_some() { merged.show_liked_tracks = patch.show_liked_tracks; }
    if patch.participate_leaderboards.is_some() { merged.participate_leaderboards = patch.participate_leaderboards; }
    merged
}

fn privacy_save_error(_message: &str) -> &'static str {
    "Couldn't save account settings. Try again."
}

/// Merge privacy values after a successful privacy update.
/// Requested fields win (the request succeeded), the update
/// response is next, and the profile re-read only fills fields
/// that neither source reported.
fn confirm_privacy(update: &Privacy, patch: &Privacy, profile: Option<&Profile>) -> Privacy {
    let mut confirmed = update.clone();
    for (target, source) in [
        (&mut confirmed.is_public, patch.is_public),
        (&mut confirmed.show_activity, patch.show_activity),
        (&mut confirmed.show_history, patch.show_history),
        (&mut confirmed.show_liked_tracks, patch.show_liked_tracks),
        (&mut confirmed.participate_leaderboards, patch.participate_leaderboards),
    ] {
        if source.is_some() {
            *target = source;
        }
    }
    if let Some(profile) = profile {
        if let Some(privacy) = &profile.privacy {
            if confirmed.is_public.is_none() { confirmed.is_public = privacy.is_public; }
            if confirmed.show_activity.is_none() { confirmed.show_activity = privacy.show_activity; }
            if confirmed.show_history.is_none() { confirmed.show_history = privacy.show_history; }
            if confirmed.show_liked_tracks.is_none() { confirmed.show_liked_tracks = privacy.show_liked_tracks; }
            if confirmed.participate_leaderboards.is_none() { confirmed.participate_leaderboards = privacy.participate_leaderboards; }
        }
        if confirmed.is_public.is_none() { confirmed.is_public = profile.is_public; }
    }
    confirmed
}

#[cfg(test)]
mod privacy_tests {
    use super::*;

    fn profile_with(is_public: Option<bool>, privacy: Option<Privacy>) -> Profile {
        Profile { is_public, privacy, ..Default::default() }
    }

    #[test]
    fn requested_patch_wins_over_stale_profile_read() {
        // The profile re-read can lag behind the saved change.
        let patch = Privacy { is_public: Some(true), ..Default::default() };
        let stale = profile_with(Some(false), Some(Privacy { is_public: Some(false), ..Default::default() }));
        let confirmed = confirm_privacy(&Privacy::default(), &patch, Some(&stale));
        assert_eq!(confirmed.is_public, Some(true));
    }

    #[test]
    fn requested_patch_wins_over_stale_update_response() {
        let patch = Privacy { is_public: Some(false), ..Default::default() };
        let update = Privacy { is_public: Some(true), ..Default::default() };
        let confirmed = confirm_privacy(&update, &patch, None);
        assert_eq!(confirmed.is_public, Some(false));
    }

    #[test]
    fn unpatched_fields_keep_the_update_response_value() {
        let patch = Privacy { is_public: Some(true), ..Default::default() };
        let update = Privacy { show_history: Some(true), ..Default::default() };
        let confirmed = confirm_privacy(&update, &patch, None);
        assert_eq!(confirmed.is_public, Some(true));
        assert_eq!(confirmed.show_history, Some(true));
    }

    #[test]
    fn profile_read_only_fills_missing_fields() {
        let patch = Privacy::default();
        let stale = profile_with(
            Some(false),
            Some(Privacy { show_activity: Some(true), ..Default::default() }),
        );
        let confirmed = confirm_privacy(&Privacy::default(), &patch, Some(&stale));
        assert_eq!(confirmed.is_public, Some(false));
        assert_eq!(confirmed.show_activity, Some(true));
    }

    #[test]
    fn profile_top_level_fills_missing_is_public() {
        let confirmed = confirm_privacy(&Privacy::default(), &Privacy::default(), Some(&profile_with(Some(false), None)));
        assert_eq!(confirmed.is_public, Some(false));
    }

    #[test]
    fn queued_patch_merges_latest_values() {
        let first = Privacy { is_public: Some(true), ..Default::default() };
        let second = Privacy { show_history: Some(false), ..Default::default() };
        let merged = merge_privacy_patch(Some(first), &second);
        assert_eq!(merged.is_public, Some(true));
        assert_eq!(merged.show_history, Some(false));
    }

    #[test]
    fn queued_patch_replaces_same_field() {
        let first = Privacy { is_public: Some(true), ..Default::default() };
        let second = Privacy { is_public: Some(false), ..Default::default() };
        let merged = merge_privacy_patch(Some(first), &second);
        assert_eq!(merged.is_public, Some(false));
    }

    #[test]
    fn privacy_save_error_is_localized_key() {
        assert_eq!(
            privacy_save_error("No internet connection"),
            "Couldn't save account settings. Try again."
        );
    }
}

fn privacy_options(privacy: &Privacy) -> Vec<PrivacyOption> {
    [
        (
            "Public profile",
            "Allow others to search for your profile and view your public information.",
            privacy.is_public,
        ),
        (
            "Share playback activity",
            "Show what track you are currently listening to on your profile.",
            privacy.show_activity,
        ),
        (
            "Share listening history",
            "Allow others to see your recently played songs on your profile.",
            privacy.show_history,
        ),
        (
            "Share liked songs",
            "Make your liked songs visible on your public profile.",
            privacy.show_liked_tracks,
        ),
        (
            "Leaderboards participation",
            "Appear in top listener leaderboards for artists and global rankings.",
            privacy.participate_leaderboards,
        ),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(key, (name, description, value))| {
        value.map(|checked| PrivacyOption {
            key: key as i32,
            title: name.into(),
            description: description.into(),
            checked,
        })
    })
    .collect()
}

fn publish_privacy(auth: &Auth, options: Vec<PrivacyOption>) {
    auth.set_privacy(crate::settings::sync_switches(auth.get_privacy(), options, |row| row.key));
}
