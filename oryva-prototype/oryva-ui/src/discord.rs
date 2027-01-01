//! Discord IPC runs independently of the audio callback and the UI thread.
use crate::{MainWindow, Settings, State};
use oryva_core::{
    client_track::Track,
    player_state::{DiscordPreferences, Status},
};
use serde_json::{Value, json};
use slint::{ComponentHandle, Timer, TimerMode};
use std::{
    cell::RefCell,
    io::{self, Read, Write},
    rc::Rc,
    sync::mpsc::{self, Receiver, SyncSender},
    time::{Duration, Instant, SystemTime},
};

fn text(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect()
}

// Discord may omit a custom avatar; derive its public default avatar locally.
#[derive(Debug, PartialEq, Eq)]
struct ReadyUser {
    name: String,
    avatar: Option<String>,
}

fn ready_user(user: &Value) -> ReadyUser {
    let name = text(user["username"].as_str().unwrap_or("Discord"));
    let avatar = user["id"].as_str().filter(|id| id.len() <= 20 && id.bytes().all(|c| c.is_ascii_digit()))
        .and_then(|id| {
            let snowflake = id.parse::<u64>().ok()?;
            if let Some(hash) = user["avatar"].as_str().filter(|h| {
                let hex = h.strip_prefix("a_").unwrap_or(h);
                hex.len() == 32 && hex.bytes().all(|c| c.is_ascii_hexdigit())
            }) {
                // A static PNG also works for animated avatars.
                Some(format!("https://cdn.discordapp.com/avatars/{id}/{hash}.png?size=128"))
            } else {
                let index = user["discriminator"].as_str().and_then(|n| n.parse::<u64>().ok())
                    .filter(|&n| n != 0).map_or((snowflake >> 22) % 6, |n| n % 5);
                Some(format!("https://cdn.discordapp.com/embed/avatars/{index}.png"))
            }
        });
    ReadyUser { name, avatar }
}

fn paused_text(value: &str) -> String {
    // Don't truncate away the paused marker for long artist/title combinations.
    let mut value: String = text(value).chars().take(119).collect();
    value.push_str(" (Paused)");
    value
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresenceState {
    Playing,
    Paused,
    Loading,
}

/// Everything that changes the Discord activity card. Position and observation
/// time are deliberately kept out: Discord advances its own timeline, so the
/// card must not be resent every tick while a track keeps playing.
#[derive(Clone, PartialEq)]
struct Presence {
    device: String,
    track: Track,
    state: PresenceState,
    prefs: DiscordPreferences,
    duration_secs: u64,
    badge: String,
    rate: f64,
}

struct Sample {
    presence: Presence,
    position_ms: f64,
    at_ms: u64,
}

struct RemoteInput {
    id: String,
    track: Track,
    badge: String,
    playing: bool,
    loading: bool,
    position_ms: f64,
    rate: f64,
}

struct LocalInput {
    track: Track,
    badge: String,
    status: Status,
    position_ms: f64,
    duration_ms: f64,
    rate: f64,
}

enum DeviceInput {
    Remote(RemoteInput),
    Local(LocalInput),
}

/// The active device is the only source of truth for presence. When a peer
/// takes over, the local queue is intentionally left paused and stale; it must
/// never overwrite the remote transport's track, status or timeline.
fn select_device(remote: Option<RemoteInput>, local: LocalInput) -> DeviceInput {
    remote.map(DeviceInput::Remote).unwrap_or(DeviceInput::Local(local))
}

fn sample(at_ms: u64, device: DeviceInput, prefs: &DiscordPreferences) -> Option<Sample> {
    let (presence, position_ms) = match device {
        DeviceInput::Remote(remote) => {
            let state = if remote.playing {
                PresenceState::Playing
            } else if remote.loading {
                PresenceState::Loading
            } else {
                PresenceState::Paused
            };
            let presence = Presence {
                device: remote.id,
                duration_secs: (remote.track.duration_ms.max(0.0) / 1000.) as u64,
                track: remote.track,
                state,
                prefs: prefs.clone(),
                badge: remote.badge,
                rate: remote.rate,
            };
            (presence, remote.position_ms)
        }
        DeviceInput::Local(local) => {
            let state = match local.status {
                Status::Playing => PresenceState::Playing,
                Status::Paused => PresenceState::Paused,
                Status::Loading if !local.track.id.is_empty() => PresenceState::Loading,
                _ => return None,
            };
            let presence = Presence {
                device: "local".into(),
                duration_secs: (if local.duration_ms > 0. { local.duration_ms } else { local.track.duration_ms } / 1000.) as u64,
                track: local.track,
                state,
                prefs: prefs.clone(),
                badge: local.badge,
                rate: local.rate,
            };
            (presence, local.position_ms)
        }
    };
    Some(Sample { presence, position_ms, at_ms })
}

/// A manual seek is a discontinuity beyond normal playback progress, like
/// Electron's 2500 ms threshold. Cap the prediction so a track ending does not
/// look like a seek on every tick.
fn seeked(previous: &Sample, next: &Sample) -> bool {
    if previous.presence.state != PresenceState::Playing
        || next.presence.state != PresenceState::Playing
        || previous.presence.device != next.presence.device
        || previous.presence.track.id != next.presence.track.id
    {
        return false;
    }
    let elapsed = next.at_ms.saturating_sub(previous.at_ms) as f64;
    let expected = (previous.position_ms + elapsed * previous.presence.rate)
        .min(next.presence.duration_secs as f64 * 1000.);
    (next.position_ms - expected).abs() > 2500.
}

/// Push only on a real change: device/track/status/preferences/cover/badge or
/// a seek. An unchanged activity is identical JSON and is dropped by the IPC
/// worker, so Discord never receives duplicate SET_ACTIVITY commands.
fn should_send(previous: Option<&Sample>, next: Option<&Sample>) -> bool {
    match (previous, next) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(previous), Some(next)) => previous.presence != next.presence || seeked(previous, next),
    }
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// Peer-provided URLs are never used for file or network access. Resolve the
// artwork from the locally registered catalog entry (or the YouTube fallback)
// just like the player UI does, so Discord gets a public URL we already trust.
fn enrich(state: &State, mut track: Track) -> Track {
    if track.cover_url.is_empty() {
        if let Some(url) = state
            .desktop
            .index_of(&track.id)
            .and_then(|index| state.track(index))
            .map(|local| local.cover_url.as_str())
            .filter(|url| !url.is_empty())
        {
            track.cover_url = url.to_owned();
        } else {
            state.recover_artwork(&mut track);
        }
    }
    track
}

fn primary_artist(track: &Track) -> Option<&str> {
    track.artist_id.as_deref().filter(|id| !id.is_empty() && *id != "unknown")
        .or_else(|| track.artist_list.as_ref()?.first()?.id.as_deref())
        .filter(|id| !id.is_empty() && *id != "unknown")
}

fn badge_id<'a>(state: &'a State, track: &'a Track) -> Option<&'a str> {
    if track.id.starts_with("el:") { return None; }
    primary_artist(track).or_else(|| primary_artist(state.track(state.desktop.index_of(&track.id)?)?))
}

fn artist_badge(state: &State, track: &Track) -> String {
    let artist_id = badge_id(state, track);
    state
        .saved_artists
        .iter()
        .find(|row| Some(row.id.as_str()) == artist_id)
        .map_or(String::new(), |row| row.cover_url.to_string())
}

// One public lookup at a time. Cache misses as well as images and never
// apply a late result to a different artist or account.
#[derive(Default)]
struct BadgeCache {
    entries: std::collections::VecDeque<(String, String)>,
    pending: Option<Receiver<(String, String)>>,
}

impl BadgeCache {
    fn update(&mut self, state: &State, presence: &mut Presence) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(entry) => {
                    if self.entries.len() >= 128 { self.entries.pop_front(); }
                    self.entries.push_back(entry);
                    self.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if presence.track.id.starts_with("local:") || presence.track.only_on_device.is_some()
            || (presence.state == PresenceState::Paused && !presence.prefs.paused) { return; }
        if presence.track.id.starts_with("el:") {
            if !presence.prefs.artwork || public_image(&presence.track.cover_url) { return; }
            let key = format!("cover:{}", presence.track.id);
            if let Some((_, url)) = self.entries.iter().find(|(k, _)| k == &key) {
                if !url.is_empty() { presence.track.cover_url.clone_from(url); }
            } else if self.pending.is_none() && presence.state == PresenceState::Playing
                && let Some(catalog) = state.catalog.clone() {
                let track = presence.track.clone();
                let (send, receive) = mpsc::sync_channel(1);
                if std::thread::Builder::new().name("discord-element-art".into()).spawn(move || {
                    let url = catalog.element_presence_cover(&track).unwrap_or_default();
                    let _ = send.send((key, url));
                }).is_ok() { self.pending = Some(receive); }
            }
            return;
        }
        if !presence.prefs.artist_badge || !presence.badge.is_empty() { return; }
        let Some(id) = badge_id(state, &presence.track) else { return };
        if let Some((_, url)) = self.entries.iter().find(|(key, _)| key == id) {
            presence.badge.clone_from(url);
        } else if self.pending.is_none() && let Some(catalog) = state.catalog.clone() {
            let id = id.to_owned();
            let (send, receive) = mpsc::sync_channel(1);
            if std::thread::Builder::new().name("oryva-discord-badge".into()).spawn(move || {
                let url = catalog.artist_image(&id).unwrap_or_default();
                let _ = send.send((id, url));
            }).is_ok() { self.pending = Some(receive); }
        }
    }
}

/// What integrations see right now: (device, track id, transport state).
/// Exposed for the Connect fixture test, which must prove that a phone taking
/// over cannot leave the stale local player in Discord.
pub(crate) fn active_snapshot(state: &State) -> Option<(String, String, PresenceState)> {
    active_sample(state).map(|sample| {
        (sample.presence.device, sample.presence.track.id, sample.presence.state)
    })
}

fn active_sample(state: &State) -> Option<Sample> {
    let remote = state.mirror.as_ref().map(|mirror| {
        let (track, playing, loading, position_ms, rate) = mirror.now_playing();
        let track = enrich(state, track);
        let badge = artist_badge(state, &track);
        RemoteInput {
            id: mirror.id().to_owned(),
            track,
            badge,
            playing,
            loading,
            position_ms,
            rate: rate as f64,
        }
    });
    let player = &state.desktop.player;
    let local_track = player.queue().current().map(|track| enrich(state, track.clone()));
    let local = LocalInput {
        badge: local_track
            .as_ref()
            .map_or(String::new(), |track| artist_badge(state, track)),
        track: local_track.unwrap_or_default(),
        status: player.status,
        position_ms: player.position_ms,
        duration_ms: player.duration_ms,
        rate: player.preferences.playback_rate,
    };
    sample(wall_ms(), select_device(remote, local), &player.preferences.discord)
}

fn public_image(url: &str) -> bool {
    url.len() <= 256 && url.starts_with("https://")
        && !url.contains(['?', '#', '@']) && url::Url::parse(url).is_ok()
}

fn activity(
    track: &Track,
    p: &DiscordPreferences,
    state: PresenceState,
    start: u64,
    duration: u64,
    badge: &str,
) -> Value {
    if track.only_on_device.is_some()
        || (state == PresenceState::Paused && !p.paused)
    {
        return Value::Null;
    }
    let local = track.id.starts_with("local:");
    let metadata = |value: &str| {
        let value = text(value);
        if local && (value.starts_with(['/', '\\']) || value.contains(":\\")
            || value.contains(":/") || value.starts_with("~/") || value.starts_with("../"))
        {
            String::new()
        } else {
            value
        }
    };
    let mut artist = metadata(&track.artists);
    if artist.is_empty() {
        artist = text(&track.artist_list.iter().flatten().map(|a| metadata(&a.name))
            .filter(|name| !name.is_empty()).collect::<Vec<_>>().join(", "));
    }
    if artist.is_empty() { artist = "Unknown Artist".into(); }
    let mut title = metadata(&track.title);
    if title.is_empty() { title = "Unknown Title".into(); }
    let (name, mode) = match p.format {
        1 => (artist.clone(), 1),
        2 => (title.clone(), 2),
        3 => (format!("{artist} - {title}"), 1),
        4 => (format!("{title} - {artist}"), 2),
        _ => ("Oryva".into(), 0),
    };
    let mut details = if mode == 2 {
        name.clone()
    } else {
        title.clone()
    };
    let mut state_text = if mode == 1 {
        name.clone()
    } else {
        artist.clone()
    };
    if state == PresenceState::Paused {
        let field = if mode == 2 { &mut details } else { &mut state_text };
        *field = paused_text(field);
    }
    let field = |s: &str| {
        let mut value = text(s);
        if value.chars().count() == 1 { value.push(' '); }
        value
    };
    let mut a = json!({"type":2, "name":field(&name), "details":field(&details),
        "state":field(&state_text), "status_display_type":mode});
    if p.timeline && state == PresenceState::Playing && duration > 0 {
        a["timestamps"] = json!({"start":start,"end":start.saturating_add(duration)});
    }
    // Never pass local paths, signed URLs or account-specific query strings to Discord.
    let public = public_image;
    let element = oryva_platform::element::track_link(&track.id);
    if element.is_some() && p.artwork && !public(&track.cover_url) {
        a["assets"]["large_image"] = json!("https://web.elemsocial.com/logo192.png");
        a["assets"]["large_text"] = json!("Element");
    } else if local && p.artwork {
        a["assets"]["large_image"] = json!("https://avatars.githubusercontent.com/u/368020446");
        a["assets"]["large_text"] = json!("Oryva");
    } else if !local && p.artwork && public(&track.cover_url) {
        a["assets"]["large_image"] = json!(track.cover_url);
        a["assets"]["large_text"] = json!(
            track
                .album
                .as_ref()
                .map(|album| field(&album.title)).filter(|s| !s.is_empty())
                .unwrap_or_else(|| field(&title))
        );
    }
    if !local && p.artist_badge && public(badge) {
        a["assets"]["small_image"] = json!(badge);
        a["assets"]["small_text"] = json!(field(&artist));
    }
    let mut buttons = vec![];
    if p.listen_button && let Some(link) = element {
        buttons.push(json!({"label":"Listen on Element","url":link}));
    } else if p.listen_button && !track.id.is_empty() {
        buttons.push(
            json!({"label":"Oryva on GitHub","url":"https://github.com/OryvaMusicApp/oryva-app"}),
        );
    }
    if p.download_button {
        buttons.push(json!({"label":"Get Oryva","url":"https://discord.gg/sMhsNJuvRD"}));
    }
    if !buttons.is_empty() {
        a["buttons"] = Value::Array(buttons);
    }
    a
}

trait Pipe: Read + Write {}
impl<T: Read + Write> Pipe for T {}

fn connect() -> io::Result<Box<dyn Pipe>> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        for dir in std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .into_iter()
            .chain([std::env::temp_dir()])
        {
            for subdir in [
                "",
                "app/com.discordapp.Discord",
                "app/dev.vencord.Vesktop",
                "snap.discord",
            ] {
                for i in 0..10 {
                    if let Ok(stream) =
                        UnixStream::connect(dir.join(subdir).join(format!("discord-ipc-{i}")))
                    {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
                        return Ok(Box::new(stream));
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    for i in 0..10 {
        if let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\pipe\discord-ipc-{i}"))
        {
            return Ok(Box::new(file));
        }
    }
    Err(io::ErrorKind::NotConnected.into())
}

fn send(pipe: &mut dyn Pipe, op: u32, body: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(body)?;
    pipe.write_all(&op.to_le_bytes())?;
    pipe.write_all(&(bytes.len() as u32).to_le_bytes())?;
    pipe.write_all(&bytes)
}

fn receive(pipe: &mut dyn Pipe) -> io::Result<Value> {
    loop {
        let mut header = [0; 8];
        pipe.read_exact(&mut header)?;
        let op = u32::from_le_bytes(header[..4].try_into().unwrap());
        let len = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        if len > 64 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut body = vec![0; len];
        pipe.read_exact(&mut body)?;
        let value: Value = serde_json::from_slice(&body)?;
        match op {
            3 => send(pipe, 4, &value)?,
            1 if value["evt"] != "ERROR" => return Ok(value),
            _ => return Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }
}

fn session(
    pipe: &mut dyn Pipe,
    input: Receiver<Value>,
    ready: SyncSender<ReadyUser>,
) -> io::Result<()> {
    send(pipe, 0, &json!({"v":1,"client_id":"1561339119617974362"}))?;
    let hello = receive(pipe)?;
    if hello["evt"] != "READY" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let _ = ready.send(ready_user(&hello["data"]["user"]));
    let mut previous: Option<Value> = None;
    let mut updated = Instant::now();
    for nonce in 1u64.. {
        let next = input.recv();
        let stopping = next.is_err();
        let value = next.unwrap_or(Value::Null);
        if previous.as_ref() != Some(&value) || updated.elapsed() >= Duration::from_secs(30) {
            send(
                pipe,
                1,
                &json!({"cmd":"SET_ACTIVITY","nonce":nonce.to_string(),
                "args":{"pid":std::process::id(),"activity":value}}),
            )?;
            // IPC may include unrelated dispatch events. Wait for the
            // actual SET_ACTIVITY acknowledgment before marking it updated.
            let expected = nonce.to_string();
            loop {
                let reply = receive(pipe)?;
                if reply["nonce"].as_str() == Some(expected.as_str()) { break; }
            }
            previous = Some(value);
            updated = Instant::now();
        }
        if stopping {
            break;
        }
    }
    Ok(())
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    let weak = ui.as_weak();
    let timer = Timer::default();
    let mut worker = None;
    let mut owner = None;
    let mut retry = Instant::now();
    let mut start = 0u64;
    let mut previous: Option<Sample> = None;
    let mut avatar_slot = 0;
    let mut avatar_loaded = false;
    let mut badges = BadgeCache::default();
    let mut last_sent = Instant::now();
    timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let mut borrowed = state.borrow_mut();
        let state = &mut *borrowed;
        let enabled = state.desktop.player.preferences.discord.enabled
            && !state.session_restore_error && !ui.global::<crate::Auth>().get_locked();
        let current_owner = state.desktop.account_owner();
        if !enabled || owner.as_deref() != current_owner {
            worker = None;
            badges = BadgeCache::default();
            previous = None;
            start = 0;
            owner = current_owner.map(str::to_owned);
            settings.set_discord_user("".into());
            settings.set_discord_avatar(slint::Image::default());
            avatar_slot = 0;
            avatar_loaded = false;
            if !enabled {
                return;
            }
        }
        if worker.is_none() && Instant::now() >= retry {
            let (send, input) = mpsc::sync_channel(1);
            let (ready, status) = mpsc::sync_channel(1);
            let _ = std::thread::Builder::new()
                .name("oryva-discord".into())
                .spawn(move || {
                    if let Ok(mut pipe) = connect() {
                        let _ = session(&mut *pipe, input, ready);
                    }
                });
            worker = Some((send, status));
        }
        let Some((send, status)) = &worker else {
            return;
        };
        if let Ok(user) = status.try_recv() {
            settings.set_discord_user(user.name.into());
            let slot = user.avatar.as_deref().map_or(0, |url| state.register_avatar(url));
            if slot != avatar_slot {
                avatar_slot = slot;
                avatar_loaded = false;
                settings.set_discord_avatar(slint::Image::default());
            }
        }
        if avatar_slot > 0 && !avatar_loaded
            && ui.global::<crate::Shell>().get_settings_open()
            && settings.get_page() == crate::SettingsPage::Discord
        {
            let key = crate::cover_key(avatar_slot as usize - 1, ui.window().scale_factor(), 64.0, 14.0);
            let image = state.cover_image(key);
            if image.size().width > 0 {
                settings.set_discord_avatar(image);
                avatar_loaded = true;
            }
        }
        let mut next = active_sample(state);
        if !settings.get_discord_user().is_empty() && let Some(sample) = &mut next {
            badges.update(state, &mut sample.presence);
        }
        let changed = should_send(previous.as_ref(), next.as_ref());
        if !changed && last_sent.elapsed() < Duration::from_secs(1) { return; }
        if changed {
            start = next.as_ref().map_or(0, |next| {
                (next.at_ms / 1000).saturating_sub(((next.position_ms / 1000.) as u64).min(next.presence.duration_secs))
            });
        }
        let value = match &next {
            Some(next) => {
                let presence = &next.presence;
                activity(
                    &presence.track,
                    &presence.prefs,
                    presence.state,
                    start,
                    presence.duration_secs,
                    &presence.badge,
                )
            }
            None => Value::Null,
        };
        let result = send.try_send(value);
        if result.is_ok() {
            last_sent = Instant::now();
            if changed { previous = next; }
        } else if let Err(mpsc::TrySendError::Disconnected(_)) = result {
            worker = None;
            previous = None;
            start = 0;
            settings.set_discord_user("".into());
            settings.set_discord_avatar(slint::Image::default());
            avatar_slot = 0;
            avatar_loaded = false;
            retry = Instant::now() + Duration::from_secs(4);
        }
    });
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, title: &str, artists: &str, duration_ms: f64) -> Track {
        Track { id: id.into(), title: title.into(), artists: artists.into(), duration_ms, ..Track::default() }
    }

    fn local(status: Status, track: Track, position_ms: f64, duration_ms: f64) -> LocalInput {
        LocalInput {
            track,
            badge: String::new(),
            status,
            position_ms,
            duration_ms,
            rate: 1.0,
        }
    }

    fn remote(id: &str, track: Track, playing: bool, loading: bool, position_ms: f64) -> RemoteInput {
        RemoteInput {
            id: id.into(),
            track,
            badge: String::new(),
            playing,
            loading,
            position_ms,
            rate: 1.0,
        }
    }

    #[test]
    fn ready_user_uses_only_valid_discord_cdn_paths() {
        let valid = ready_user(&json!({"id":"123456789012345678","username":"Test","avatar":"0123456789abcdef0123456789abcdef"}));
        assert_eq!(valid.name, "Test");
        assert_eq!(valid.avatar.as_deref(), Some("https://cdn.discordapp.com/avatars/123456789012345678/0123456789abcdef0123456789abcdef.png?size=128"));
        assert!(ready_user(&json!({"id":"../private","avatar":"https://bad.invalid"})).avatar.is_none());
        assert_eq!(ready_user(&json!({"id":"123","discriminator":"0004"})).avatar.as_deref(),
            Some("https://cdn.discordapp.com/embed/avatars/4.png"));
    }

    #[test]
    fn loading_card_uses_artist_credits_and_electron_buttons_without_timeline() {
        let track = Track {
            id: "fixture".into(), title: "X".into(),
            artist_list: Some(vec![oryva_core::client_track::ArtistCredit {
                id: Some("UCfixture".into()), name: "Guest".into(),
            }]),
            ..Default::default()
        };
        assert_eq!(primary_artist(&track), Some("UCfixture"));
        let prefs = DiscordPreferences::default();
        let next = sample(0, DeviceInput::Local(local(Status::Loading, track, 0., 120_000.)), &prefs).unwrap();
        let card = activity(&next.presence.track, &prefs, next.presence.state, 10, 120, "");
        assert!(card.get("timestamps").is_none());
        assert_eq!(card["state"], "Guest");
        assert_eq!(card["details"], "X ");
        assert_eq!(card["buttons"][0]["url"], "https://github.com/OryvaMusicApp/oryva-app");
        assert_eq!(card["buttons"][1]["label"], "Get Oryva");
    }

    #[test]
    fn pause_marker_is_preserved_in_all_formats() {
        let track = Track { title: "x".repeat(160), artists: "y".repeat(160), ..Default::default() };
        for format in 0..5 {
            let prefs = DiscordPreferences { format, ..Default::default() };
            let a = activity(&track, &prefs, PresenceState::Paused, 10, 90, "");
            if format == 0 { assert_eq!(a["name"], "Oryva"); }
            assert!(a["details"].as_str().unwrap().ends_with(" (Paused)") ||
                a["state"].as_str().unwrap().ends_with(" (Paused)"));
            assert!(a.get("timestamps").is_none());
        }
    }

    #[test]
    fn paused_format_and_private_artwork() {
        let track = Track {
            title: "Test".into(),
            artists: "Example".into(),
            cover_url: "https://example.invalid/a?signature=private".into(),
            ..Default::default()
        };
        let mut prefs = DiscordPreferences {
            format: 4,
            ..Default::default()
        };
        let a = activity(&track, &prefs, PresenceState::Paused, 10, 90, "");
        assert_eq!(a["details"], "Test - Example (Paused)");
        assert!(a.get("timestamps").is_none() && a.get("assets").is_none());
        prefs.paused = false;
        assert!(activity(&track, &prefs, PresenceState::Paused, 10, 90, "").is_null());
        assert_eq!(
            activity(&track, &prefs, PresenceState::Playing, 10, 90, "")["timestamps"]["end"],
            100
        );
    }

    #[test]
    fn local_tracks_publish_metadata_without_file_references() {
        let mut track = track("local:test", "Test", "Example", 90_000.);
        track.cover_url = "local-cover:local:test".into();
        let prefs = DiscordPreferences { format: 0, timeline: true, paused: true, artist_badge: true, ..Default::default() };
        let card = activity(&track, &prefs, PresenceState::Playing, 10, 90, "https://example.invalid/avatar");
        assert_eq!(card["details"], "Test");
        assert_eq!(card["state"], "Example");
        assert_eq!(card["timestamps"]["end"], 100);
        assert_eq!(card["assets"], json!({"large_image":"https://avatars.githubusercontent.com/u/368020446","large_text":"Oryva"}));
        assert!(!card.to_string().contains("local:test"));
        let hidden = DiscordPreferences { artwork: false, ..prefs.clone() };
        assert!(activity(&track, &hidden, PresenceState::Playing, 10, 90, "").get("assets").is_none());
        let paused = activity(&track, &prefs, PresenceState::Paused, 10, 90, "");
        assert!(paused.get("timestamps").is_none() && !paused.is_null());
        track.title = "/private/fixture.flac".into();
        track.artists = r"C:\private\fixture".into();
        assert!(!activity(&track, &prefs, PresenceState::Playing, 10, 90, "").to_string().contains("private"));
        track.only_on_device = Some("Other device".into());
        assert!(activity(&track, &prefs, PresenceState::Playing, 10, 90, "").is_null());
    }

    #[test]
    fn active_device_follows_phone_and_never_the_stale_local_player() {
        let prefs = DiscordPreferences { format: 1, ..Default::default() };
        let stale = local(Status::Paused, track("old", "Old track", "Old artist", 180_000.), 42_000., 180_000.);
        let phone = remote("phone", track("new", "Phone track", "Phone artist", 200_000.), true, false, 12_000.);
        // A remote device always wins, even while the local queue is paused
        // with an old track still loaded (the exact RPC desync scenario).
        let active = select_device(Some(phone), stale);
        let next = sample(1_000_000, active, &prefs).unwrap();
        assert_eq!(next.presence.device, "phone");
        assert_eq!(next.presence.track.id, "new");
        assert_eq!(next.presence.state, PresenceState::Playing);
        let card = activity(
            &next.presence.track,
            &next.presence.prefs,
            next.presence.state,
            (next.at_ms / 1000).saturating_sub((next.position_ms / 1000.) as u64),
            next.presence.duration_secs,
            &next.presence.badge,
        );
        assert_eq!(card["name"], "Phone artist");
        assert_eq!(card["details"], "Phone track");
        assert_eq!(card["timestamps"]["start"], 988);
        assert_eq!(card["timestamps"]["end"], 1188);
        assert_eq!(should_send(None, Some(&next)), true);
    }

    #[test]
    fn pc_phone_pc_switches_force_a_fresh_card() {
        let prefs = DiscordPreferences::default();
        let pc = sample(
            0,
            select_device(None, local(Status::Playing, track("a", "PC track", "A", 100_000.), 1_000., 100_000.)),
            &prefs,
        )
        .unwrap();
        let phone = sample(
            1_000,
            select_device(
                Some(remote("phone", track("b", "Phone track", "B", 120_000.), true, false, 3_000.)),
                local(Status::Paused, track("a", "PC track", "A", 100_000.), 1_000., 100_000.),
            ),
            &prefs,
        )
        .unwrap();
        let back = sample(
            2_000,
            select_device(None, local(Status::Playing, track("b", "Phone track", "B", 120_000.), 4_000., 120_000.)),
            &prefs,
        )
        .unwrap();
        assert_eq!([pc.presence.device.as_str(), phone.presence.device.as_str(), back.presence.device.as_str()], ["local", "phone", "local"]);
        assert!(should_send(Some(&pc), Some(&phone)));
        assert!(should_send(Some(&phone), Some(&back)));
        assert_eq!(activity(&pc.presence.track, &prefs, pc.presence.state, 0, pc.presence.duration_secs, "")["details"], "PC track");
        assert_eq!(activity(&phone.presence.track, &prefs, phone.presence.state, 0, phone.presence.duration_secs, "")["details"], "Phone track");
        assert_eq!(activity(&back.presence.track, &prefs, back.presence.state, 0, back.presence.duration_secs, "")["details"], "Phone track");
    }

    #[test]
    fn pause_resume_and_seek_fix_the_timeline_without_duplicate_updates() {
        let prefs = DiscordPreferences::default();
        let mut previous = sample(
            0,
            select_device(None, local(Status::Playing, track("a", "Song", "Artist", 120_000.), 10_000., 120_000.)),
            &prefs,
        )
        .unwrap();
        let start = |s: &Sample| (s.at_ms / 1000).saturating_sub((s.position_ms / 1000.) as u64);
        assert_eq!(activity(&previous.presence.track, &prefs, previous.presence.state, start(&previous), previous.presence.duration_secs, "")["timestamps"]["start"], 0);
        // Normal progress: same activity, no new update, stable timestamp.
        let playing = sample(
            1_000,
            select_device(None, local(Status::Playing, track("a", "Song", "Artist", 120_000.), 11_000., 120_000.)),
            &prefs,
        )
        .unwrap();
        assert!(!should_send(Some(&previous), Some(&playing)));
        assert_eq!(start(&playing), start(&previous));
        // Pause drops timestamps and marks the card.
        let paused = sample(
            2_000,
            select_device(None, local(Status::Paused, track("a", "Song", "Artist", 120_000.), 12_000., 120_000.)),
            &prefs,
        )
        .unwrap();
        assert!(should_send(Some(&playing), Some(&paused)));
        let card = activity(&paused.presence.track, &prefs, paused.presence.state, start(&paused), paused.presence.duration_secs, "");
        assert!(card.get("timestamps").is_none());
        assert!(card["state"].as_str().unwrap().ends_with(" (Paused)"));
        // Resume re-anchors the timeline from the real position.
        let resumed = sample(
            30_000,
            select_device(None, local(Status::Playing, track("a", "Song", "Artist", 120_000.), 14_000., 120_000.)),
            &prefs,
        )
        .unwrap();
        assert!(should_send(Some(&paused), Some(&resumed)));
        assert_eq!(start(&resumed), 16);
        assert_eq!(activity(&resumed.presence.track, &prefs, resumed.presence.state, start(&resumed), resumed.presence.duration_secs, "")["timestamps"]["start"], 16);
        previous = resumed;
        // Forward seek of 30 s is a discontinuity, so the card is refreshed.
        let seeked = sample(
            31_000,
            select_device(None, local(Status::Playing, track("a", "Song", "Artist", 120_000.), 45_000., 120_000.)),
            &prefs,
        )
        .unwrap();
        assert!(should_send(Some(&previous), Some(&seeked)));
        assert_eq!(start(&seeked), 0);
        assert_eq!(activity(&seeked.presence.track, &prefs, seeked.presence.state, start(&seeked), seeked.presence.duration_secs, "")["timestamps"]["start"], 0);
        // A track ending is not a seek: prediction is capped at the duration.
        let almost_over = sample(
            120_000,
            select_device(None, local(Status::Playing, track("a", "Song", "Artist", 120_000.), 120_000., 120_000.)),
            &prefs,
        )
        .unwrap();
        let ended = sample(
            121_000,
            select_device(None, local(Status::Playing, track("a", "Song", "Artist", 120_000.), 120_000., 120_000.)),
            &prefs,
        )
        .unwrap();
        assert!(!should_send(Some(&almost_over), Some(&ended)));
    }

    #[test]
    fn settings_and_device_state_changes_force_a_refresh() {
        let prefs = DiscordPreferences::default();
        let base = sample(
            0,
            select_device(None, local(Status::Playing, track("a", "Song", "Artist", 100_000.), 1_000., 100_000.)),
            &prefs,
        )
        .unwrap();
        let mut other = prefs.clone();
        other.artwork = false;
        other.timeline = false;
        other.format = 2;
        let changed_settings = sample(
            100,
            select_device(None, local(Status::Playing, track("a", "Song", "Artist", 100_000.), 1_100., 100_000.)),
            &other,
        )
        .unwrap();
        assert!(should_send(Some(&base), Some(&changed_settings)));
        // Disconnect clears presence; reconnect sends the fresh card again.
        assert!(should_send(Some(&base), None));
        assert!(should_send(None, Some(&base)));
        assert!(!should_send(None, None));
        // Loading still shows the track but carries no timeline.
        let loading = sample(
            0,
            select_device(
                Some(remote("phone", track("b", "Loading", "Artist", 90_000.), false, true, 0.)),
                local(Status::Idle, Track::default(), 0., 0.),
            ),
            &prefs,
        )
        .unwrap();
        assert_eq!(loading.presence.state, PresenceState::Loading);
        let card = activity(&loading.presence.track, &prefs, loading.presence.state, 0, loading.presence.duration_secs, "");
        assert_eq!(card["details"], "Loading");
        assert!(card.get("timestamps").is_none());
    }

    #[test]
    #[ignore = "requires public YouTube Music search"]
    fn live_element_public_album_art() {
        let song = track("el:42", "Білі ночі", "Маша Кондратенко, OSTY", 170000.);
        let url = oryva_platform::catalog::Catalog::new().unwrap().element_presence_cover(&song).unwrap();
        assert!(public_image(&url));
        let song = Track { cover_url: url.clone(), ..song };
        let prefs = DiscordPreferences { artwork: true, ..Default::default() };
        let card = activity(&song, &prefs, PresenceState::Playing, 10, 170, "");
        assert_eq!(card["assets"]["large_image"], url);
    }

    #[test]
    fn element_activity_links_only_to_public_track() {
        let prefs = DiscordPreferences { artwork: true, listen_button: true, ..Default::default() };
        let song = Track { id:"el:42".into(), cover_url:"element:1234".into(), ..Default::default() };
        let card = activity(&song, &prefs, PresenceState::Playing, 10, 100, "");
        assert_eq!(card["buttons"][0]["url"], "https://elemsocial.com/music/t/42");
        assert_eq!(card["assets"]["large_text"], "Element");
        assert!(!card.to_string().contains("element:1234"));
    }

    #[test]
    fn remote_artwork_and_artist_badge_are_synced_from_trusted_urls() {
        let mut prefs = DiscordPreferences::default();
        let track = Track {
            id: "remote:1".into(),
            title: "Remote".into(),
            artists: "Artist".into(),
            cover_url: "https://cdn.example.invalid/cover.jpg".into(),
            duration_ms: 100_000.,
            ..Track::default()
        };
        let card = activity(&track, &prefs, PresenceState::Playing, 10, 100, "https://cdn.example.invalid/artist.jpg");
        assert_eq!(card["assets"]["large_image"], "https://cdn.example.invalid/cover.jpg");
        assert_eq!(card["assets"]["small_image"], "https://cdn.example.invalid/artist.jpg");
        prefs.artwork = false;
        prefs.artist_badge = false;
        assert!(activity(&track, &prefs, PresenceState::Playing, 10, 100, "https://cdn.example.invalid/artist.jpg").get("assets").is_none());
    }
}
