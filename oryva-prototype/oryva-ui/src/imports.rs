pub(crate) mod write_guard;
use crate::{MainWindow, ProviderAccount, Settings, SettingsPage, State, account::Command};
use oryva_core::client_track::Track;
use oryva_platform::integrations::{Access, Provider, ProviderProfile, ProviderRequest, ProviderSession};
use slint::{ComponentHandle, Model, Timer, TimerMode};
use oryva_platform::integrations::yandex_import::{Matched, Proposal, RecordingIndex};
use oryva_platform::integrations::playlist::Artwork;
use std::{cell::RefCell, io::Read, rc::Rc, sync::{Arc, Weak, mpsc}, time::{Duration, Instant}};

const MAX_BYTES: u64 = 16 * 1024 * 1024;
const INVALID: &str = "Expected a track CSV from Exportify";
pub(crate) const UNCONFIRMED: &str = "Write not confirmed. Check the playlist and retry.";

pub(crate) enum Write {
    FindYandex(Option<String>),
    ReadLikes,
    Begin(ImportPlan),
    Finish(String, ImportPlan),
    Batch(String, usize, Vec<Track>),
    Add(String, usize, Box<Track>),
    Like(Box<Track>),
}

pub(crate) struct ImportPlan {
    cover: String,
    pub title: String,
    pub ids: Vec<String>,
    pub source: &'static str,
    pub lookup_only: bool,
    pub yandex_likes: bool,
}

impl ImportPlan {
    // Only the private, unfinished playlist carries this correlation label.
    // No provider credentials or track list are written to its description.
    pub fn pending_label(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for field in [self.source, &self.title].into_iter().chain(self.ids.iter().map(String::as_str)) {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        format!("Oryva import in progress · {:.32}", format!("{:x}", hash.finalize()))
    }

    // Pending playlists created before the rename must still resume by exact hash.
    pub fn matches_pending(label: &str, description: &str) -> bool {
        description == label || label.strip_prefix("Oryva ").is_some_and(|suffix| {
            description.strip_prefix("\x4c\x61\x6e\x65 ") == Some(suffix)
        })
    }

    pub fn tag(&self) -> String {
        // Electron 1.8.21 only understands the original wire prefix.
        let mut tag = if matches!(self.source, "yandex" | "spotify") {
            format!("\u{2063}lane-source:{}", self.source)
        } else {
            format!("\u{2063}oryva-source:{}", self.source)
        };
        if !self.cover.is_empty() {
            tag.push_str("\u{2063}oryva-cover:");
            tag.push_str(&self.cover);
        }
        tag
    }
}

#[derive(Default)]
pub(crate) struct Checkpoint {
    pub tracks: Vec<Track>,
    pub id: String,
    pub added: usize,
    pub finished: bool,
}

enum YoutubeUpdate {
    Unchanged,
    CheckVault,
    Expired(u64),
    Connected(Access, ProviderProfile, Option<u64>),
    Disconnected,
    Changed,
}

fn disconnect_youtube(
    commands: &mpsc::Sender<Command>, owner: &str, displayed: u64,
) -> Result<YoutubeUpdate, &'static str> {
    let remote = session(commands, owner, ProviderRequest::Read(Provider::Youtube, 0))?;
    if remote.session.is_none() { return Ok(YoutubeUpdate::Disconnected); }
    // Never adopt a newer revision for a destructive retry.
    if remote.revision != displayed { return Ok(YoutubeUpdate::Changed); }
    let reply = session(commands, owner, ProviderRequest::DisconnectYoutube(displayed))?;
    if reply.session.is_some() { return Ok(YoutubeUpdate::Changed); }
    Ok(YoutubeUpdate::Disconnected)
}

fn restore_youtube(
    commands: &mpsc::Sender<Command>, owner: &str, native: bool, known: u64,
) -> Result<YoutubeUpdate, &'static str> {
    if native {
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
        {
            let synced = crate::provider_accounts::sync_tv(commands, owner, false);
            if known > 0 && synced == Ok(Some(known)) {
                return Ok(YoutubeUpdate::Unchanged);
            }
            let Ok(mut access) = Access::native_youtube(owner) else {
                return Ok(YoutubeUpdate::CheckVault);
            };
            let profile = access.native_youtube_profile(owner).unwrap_or_default();
            return Ok(YoutubeUpdate::Connected(access, profile, None));
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
        return Err("Account unavailable");
    }
    let remote = session(commands, owner, ProviderRequest::Read(Provider::Youtube, known))?;
    // The server intentionally omits the payload for an unchanged revision.
    if known > 0 && remote.revision <= known { return Ok(YoutubeUpdate::Unchanged); }
    let Some(access) = remote.session else { return Ok(YoutubeUpdate::Disconnected) };
    if !access.active() { return Ok(YoutubeUpdate::Expired(remote.revision)); }
    let profile = access.profile(Provider::Youtube)?;
    Ok(YoutubeUpdate::Connected(access, profile, Some(remote.revision)))
}

fn clear_youtube(ui: &MainWindow, state: &mut State) {
    state.collections.cancel_youtube(ui);
    state.desktop.youtube = None;
    state.youtube_playlists.clear();
    let settings = ui.global::<Settings>();
    settings.set_youtube_connected(false);
    settings.set_youtube_name("".into());
    settings.set_youtube_subtitle("".into());
    settings.set_youtube_avatar(slint::Image::default());
    crate::collections::library_rows(ui, state);
}

fn session(
    commands: &mpsc::Sender<Command>,
    owner: &str,
    request: ProviderRequest,
) -> Result<ProviderSession, &'static str> {
    let (result, rx) = mpsc::sync_channel(1);
    commands
        .send(Command::ProviderSession {
            owner: owner.to_owned(),
            request,
            result,
        })
        .map_err(|_| "Account unavailable")?;
    rx.recv().map_err(|_| "Account unavailable")?
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) enum Action { Check, Connect, Disconnect }

enum Update {
    Unchanged,
    Account(u64, Option<ProviderProfile>),
}

fn yandex_account(
    commands: &mpsc::Sender<Command>, owner: &str, action: Action, known: u64,
    alive: &Weak<()>,
) -> Result<Update, &'static str> {
    const SYNC: &str = "Could not sync the Yandex connection.";
    // A conditional GET omits the grant on an unchanged revision. Never
    // mistake that omission for permission to replace a connection.
    let since = if action == Action::Check { known } else { 0 };
    let remote = session(commands, owner, ProviderRequest::Read(Provider::Yandex, since))
        .map_err(|_| SYNC)?;
    if action == Action::Disconnect && remote.revision != known {
        return Err(SYNC);
    }
    if action == Action::Check && known > 0 && remote.revision <= known {
        return Ok(Update::Unchanged);
    }
    let write = |access| {
        if alive.upgrade().is_none() { return Err("Account changed"); }
        session(commands, owner, ProviderRequest::SetYandex {
            revision: remote.revision, session: access,
        }).map_err(|_| SYNC)
    };
    let result = match action {
        Action::Disconnect => write(None)?,
        Action::Connect if remote.session.is_none() => {
            if alive.upgrade().is_none() { return Err("Account changed"); }
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
            {
                let Some(access) = crate::provider_window::yandex_login(alive)? else {
                    return Ok(Update::Unchanged);
                };
                write(Some(access))?
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
            return Err("Link this account in Oryva Desktop first, then try again.");
        }
        _ => remote,
    };
    // The grant is authoritative even when the optional identity API is down.
    let profile = result.session.filter(Access::active)
        .map(|access| access.profile(Provider::Yandex).unwrap_or_default());
    Ok(Update::Account(result.revision, profile))
}

#[derive(Default)]
struct Link {
    owner: Option<String>,
    alive: Arc<()>,
    job: Option<mpsc::Receiver<Result<Update, &'static str>>>,
    checked: Option<Instant>,
    revision: u64,
    avatar_slot: usize,
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
fn spotify_account(owner: &str, action: Action, alive: &Weak<()>) -> Result<Option<ProviderProfile>, &'static str> {
    use oryva_platform::provider_auth::{Attempt, Provider, Registration, Error};
    // Electron signs in through the Spotify web player window. Only an
    // explicit OAuth client id selects the PKCE browser flow.
    if !Attempt::spotify_configured() {
        return spotify_web_account(owner, action, alive);
    }
    let job = Attempt::new(Provider::Spotify, owner);
    let result = match action {
        Action::Check => job.restore(),
        Action::Disconnect => job.disconnect().map(|_| None),
        Action::Connect => std::thread::scope(|scope| {
            let login = scope.spawn(|| job.sign_in(Registration::spotify(), |url| webbrowser::open(url).is_ok()));
            while !login.is_finished() {
                if alive.strong_count() == 0 { job.cancel(); break; }
                std::thread::sleep(Duration::from_millis(100));
            }
            login.join().unwrap_or(Err(Error::Failed)).map(Some)
        }),
    };
    spotify_profile(result, job.spotify_avatar())
}

/// Electron's Spotify flow: the in-app login window leaves only the web
/// session cookie, and Oryva talks to the web player API with it.
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
fn spotify_web_account(owner: &str, action: Action, alive: &Weak<()>) -> Result<Option<ProviderProfile>, &'static str> {
    use oryva_platform::provider_auth::{Attempt, Error, Provider};
    let job = Attempt::new(Provider::Spotify, owner);
    let result = match action {
        Action::Check => job.restore(),
        Action::Disconnect => {
            #[cfg(target_os = "android")]
            oryva_platform::provider_auth::spotify_web_clear();
            #[cfg(not(target_os = "android"))]
            let _ = crate::provider_window::spotify_disconnect(owner, alive);
            job.disconnect().map(|_| None)
        }
        Action::Connect => std::thread::scope(|scope| {
            let login = scope.spawn(|| job.sign_in_web(|| spotify_web_login(owner, alive)));
            while !login.is_finished() {
                if alive.strong_count() == 0 {
                    job.cancel();
                    spotify_web_cancel();
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            login.join().unwrap_or(Err(Error::Failed)).map(Some)
        }),
    };
    spotify_profile(result, job.spotify_avatar())
}

#[cfg(target_os = "android")]
fn spotify_web_login(
    _owner: &str,
    _alive: &Weak<()>,
) -> Result<Option<zeroize::Zeroizing<String>>, oryva_platform::provider_auth::Error> {
    oryva_platform::provider_auth::spotify_web_login()
}

#[cfg(not(target_os = "android"))]
fn spotify_web_login(
    owner: &str,
    alive: &Weak<()>,
) -> Result<Option<zeroize::Zeroizing<String>>, oryva_platform::provider_auth::Error> {
    crate::provider_window::spotify_login(owner, alive)
        .map(|cookie| cookie.map(zeroize::Zeroizing::new))
        .map_err(|_| oryva_platform::provider_auth::Error::Browser)
}

#[cfg(target_os = "android")]
fn spotify_web_cancel() {
    oryva_platform::provider_auth::spotify_web_cancel();
}

// The desktop login window exits on its own when the account goes away.
#[cfg(not(target_os = "android"))]
fn spotify_web_cancel() {}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
fn spotify_profile(
    result: Result<Option<String>, oryva_platform::provider_auth::Error>,
    avatar: Option<&str>,
) -> Result<Option<ProviderProfile>, &'static str> {
    use oryva_platform::provider_auth::Error;
    result
        .map(|name| name.map(|name| ProviderProfile { name, avatar: avatar.map(str::to_owned), ..Default::default() }))
        .map_err(|error| match error {
            Error::Cancelled => "Cancelled",
            Error::Expired => "Session expired. Sign in again.",
            Error::Forbidden => "Spotify access denied",
            other => crate::provider_accounts::error_text(other),
        })
}

#[cfg(all(test, any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
#[test]
fn spotify_failure_stages_have_distinct_messages() {
    use oryva_platform::provider_auth::Error::*;
    let messages = [Browser, Network, SpotifySession, SpotifyProfile, RateLimited, Vault, Forbidden, Expired]
        .map(|error| spotify_profile(Err(error), None).err().unwrap());
    assert_eq!(messages.iter().collect::<std::collections::HashSet<_>>().len(), messages.len());
}

impl Link {
    fn start(&mut self, state: &State, account: &mut ProviderAccount, spotify: bool, action: Action) {
        // A click can arrive between account replacement and the next UI tick.
        if self.job.is_some() || self.owner.as_deref() != state.desktop.account_owner() { return; }
        let Some((commands, owner)) = state.account_commands.clone()
            .zip(self.owner.clone()) else { return };
        let (tx, rx) = mpsc::sync_channel(1);
        let alive = Arc::downgrade(&self.alive);
        let known = self.revision;
        self.checked = Some(Instant::now());
        account.message = "".into();
        let worker = std::thread::Builder::new().name("oryva-provider".into()).spawn(move || {
            let result = if spotify {
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                { spotify_account(&owner, action, &alive).map(|p| Update::Account(0, p)) }
                #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
                { Err("Spotify sign-in is not available on this platform.") }
            } else {
                yandex_account(&commands, &owner, action, known, &alive)
            };
            let _ = tx.send(result);
        });
        if worker.is_ok() {
            self.job = Some(rx);
            account.busy = true;
            account.connecting = action == Action::Connect;
        } else {
            account.message = "Account unavailable".into();
        }
    }

    fn tick(&mut self, ui: &MainWindow, state: &mut State, page: SettingsPage) {
        let settings = ui.global::<Settings>();
        let spotify = page == SettingsPage::Spotify;
        let mut account = if spotify { settings.get_spotify_account() } else { settings.get_yandex_account() };
        let visible = ui.global::<crate::Shell>().get_settings_open() && settings.get_page() == page;
        if let Some(rx) = &self.job {
            let result = match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("Account unavailable"),
                Ok(result) => result,
            };
            self.job = None;
            account.busy = false;
            account.connecting = false;
            self.checked = Some(Instant::now());
            match result {
                Ok(Update::Account(revision, profile)) => {
                    // A temporarily throttled web profile still has a valid session.
                    if spotify && account.connected && profile.as_ref().is_some_and(|p| p.name.is_empty()) {
                        settings.set_spotify_account(account);
                        return;
                    }
                    self.revision = revision;
                    account.connected = profile.is_some();
                    let profile = profile.unwrap_or_default();
                    account.name = profile.name.into();
                    account.subtitle = profile.subtitle.into();
                    let slot = profile.avatar.as_deref().map_or(0, |url| state.register_avatar(url) as usize);
                    if slot != self.avatar_slot {
                        self.avatar_slot = slot;
                        account.avatar = slint::Image::default();
                    }
                }
                Ok(Update::Unchanged) => {}
                Err(error) => account.message = error.into(),
            }
        } else if (visible || self.checked.is_none()) && self.checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(if spotify { 120 } else { 30 }))
            && !settings.get_import_busy() && !settings.get_import_ready() {
            self.start(state, &mut account, spotify, Action::Check);
        } else if visible && self.avatar_slot > 0 && account.avatar.size().width == 0 {
            let image = state.cover_image(crate::cover_key(self.avatar_slot - 1, ui.window().scale_factor(), 64.0, 14.0));
            if image.size().width == 0 { return; }
            account.avatar = image;
        } else { return; }
        if spotify { settings.set_spotify_account(account); } else { settings.set_yandex_account(account); }
    }
}

// Keep just the current CSV row. Exportify supports escaped quotes, quoted
// line breaks and backslash-escaped commas within individual artist names.
fn parse(text: &str) -> Result<Vec<oryva_platform::integrations::yandex_import::Song>, &'static str> {
    let mut chars = text.trim_start_matches('\u{feff}').chars().peekable();
    let mut columns = None;
    let mut tracks = Vec::new();
    let mut position = 0;
    while chars.peek().is_some() {
        let mut row = vec![];
        loop {
            if row.len() >= 512 {
                return Err(INVALID);
            }
            let mut field = String::new();
            if chars.next_if_eq(&'"').is_some() {
                loop {
                    let ch = chars.next().ok_or(INVALID)?;
                    if ch == '"' && chars.next_if_eq(&'"').is_none() {
                        break;
                    }
                    field.push(ch);
                }
            } else {
                while let Some(c) = chars.next_if(|c| !matches!(c, ',' | '\r' | '\n' | '"')) {
                    field.push(c);
                }
            }
            row.push(field);
            match chars.next() {
                Some(',') => continue,
                Some('\r') => {
                    chars.next_if_eq(&'\n');
                }
                Some('\n') | None => {}
                _ => return Err(INVALID),
            }
            break;
        }
        let Some((uri, title, artists, album, duration, isrc, date, track, disc, explicit)) = columns else {
            let index = |name| {
                row.iter()
                    .position(|v| v.trim().eq_ignore_ascii_case(name))
                    .ok_or(INVALID)
            };
            columns = Some((
                index("track uri")?,
                index("track name")?,
                index("artist name(s)")?,
                index("album name").ok(),
                index("track duration (ms)").ok(),
                index("isrc").ok(),
                index("release date").ok(),
                index("track number").ok(),
                index("disc number").ok(),
                index("explicit").ok(),
            ));
            continue;
        };
        let get = |i: usize| row.get(i).map_or("", |v| v.trim());
        position += 1;
        let Some(id) = get(uri).strip_prefix("spotify:track:") else {
            continue;
        };
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        let mut credits = Vec::new();
        let mut artist = String::new();
        for ch in get(artists).chars() {
            if ch == ',' {
                if artist.ends_with('\\') {
                    artist.pop();
                } else if !artist.trim().is_empty() {
                    credits.push(artist.trim().to_owned());
                    artist.clear();
                    continue;
                } else {
                    continue;
                }
            }
            artist.push(ch);
        }
        if !artist.trim().is_empty() { credits.push(artist.trim().to_owned()); }
        if !get(title).is_empty() {
            let mut song = oryva_platform::integrations::yandex_import::Song::exportify(
                get(title), credits, album.map(get), duration.and_then(|i| get(i).parse().ok()));
            song.position = Some(position - 1);
            song.source_id = Some(id.to_owned());
            song.isrc = isrc.map(get).filter(|s| !s.is_empty()).map(str::to_owned);
            song.release_date = date.map(get).filter(|s| !s.is_empty()).map(str::to_owned);
            song.track_number = track.and_then(|i| get(i).parse().ok());
            song.disc_number = disc.and_then(|i| get(i).parse().ok());
            song.explicit = explicit.and_then(|i| get(i).to_ascii_lowercase().parse().ok());
            tracks.push(song);
        }
    }
    if tracks.is_empty() {
        Err("The CSV contains no Spotify tracks")
    } else {
        Ok(tracks)
    }
}

struct Review {
    title: String,
    tracks: Vec<Track>,
    total: usize,
    source: &'static str,
    yandex_likes: bool,
    progress: SaveProgress,
    proposals: Vec<(usize, Proposal)>,
}
#[derive(Default)]
struct SaveProgress {
    positions: Vec<usize>,
    replacements: std::collections::BTreeMap<usize, Track>,
    accepted: std::collections::HashSet<(usize, String)>,
    retry_rows: Vec<oryva_platform::integrations::yandex_import::ImportTrack>,
    unavailable: usize,
    duplicates: usize,
    exact: usize,
    review_count: usize,
    unmatched: usize,
    csv: bool,
    cover: String,
    id: Option<String>,
    create_attempted: bool,
    finished: bool,
    uncertain: bool,
    require_advance: bool,
    single_only: bool,
    added: usize,
    liked: usize,
    missing: Option<Vec<Track>>,
    also_like: Option<bool>,
}

impl Review {
    fn remember_source(&mut self, mut rows: Vec<oryva_platform::integrations::yandex_import::ImportTrack>) {
        for (i, row) in rows.iter_mut().enumerate() { row.position.get_or_insert(i); }
        rows.retain(|row| row.availability != Some(false));
        self.progress.unavailable = self.total.saturating_sub(rows.len());
        self.progress.unmatched = rows.len().saturating_sub(self.tracks.len());
        if self.progress.unmatched > 0 { self.progress.retry_rows = rows; }
    }

    fn summary(&self, locale: usize) -> String {
        let p = &self.progress;
        crate::locale::lookup(locale, "Received {n} · Exact {e} · Review {r} · Missing {m} · Unavailable {u} · Duplicates {d}")
            .replace("{n}", &self.total.to_string()).replace("{e}", &p.exact.to_string())
            .replace("{r}", &p.review_count.to_string()).replace("{m}", &p.unmatched.to_string())
            .replace("{u}", &p.unavailable.to_string()).replace("{d}", &p.duplicates.to_string())
    }

    fn single_link(&self, from_link: bool) -> bool {
        from_link && !self.progress.csv && self.total == 1 && self.tracks.len() == 1
    }

    fn save_single(&self, write: impl FnOnce(Write) -> Result<Checkpoint, &'static str>) -> Result<(), &'static str> {
        let [track] = self.tracks.as_slice() else { return Err("No matching tracks found") };
        write(Write::Like(Box::new(track.clone()))).map(drop)
    }

    fn matched(title: String, total: usize, source: &'static str, yandex_likes: bool, rows: Vec<Matched>) -> Self {
        let mut proposals = Vec::new();
        let mut positions = Vec::with_capacity(rows.len());
        let tracks: Vec<_> = rows.into_iter().enumerate().map(|(index, row)| {
            positions.push(row.position);
            if let Some(proposal) = row.proposal { proposals.push((index, proposal)); }
            row.track
        }).collect();
        let progress = SaveProgress {
            positions,
            exact: tracks.len() - proposals.len(), review_count: proposals.len(),
            unmatched: total.saturating_sub(tracks.len()), ..Default::default()
        };
        Self { title, total, source, yandex_likes, tracks, proposals, progress }
    }

    fn selection(&self, accept: impl Fn(usize) -> bool) -> (Vec<usize>, usize) {
        let mut proposals = self.proposals.iter().enumerate().peekable();
        let mut ids = std::collections::HashSet::new();
        let mut recordings = RecordingIndex::default();
        let mut selected = Vec::new();
        let mut duplicates = 0;
        let mut candidates: Vec<_> = self.tracks.iter().enumerate().filter(|(current, _)| {
            if let Some((row, _)) = proposals.next_if(|(_, (position, _))| position == current)
                && !accept(row) { return false; }
            true
        }).map(|(i, t)| (self.progress.positions.get(i).copied().unwrap_or(i), i, t)).collect();
        if !self.progress.replacements.is_empty() {
            candidates.extend(self.progress.replacements.iter().enumerate().map(|(i, (&pos, t))| (pos, self.tracks.len() + i, t)));
            candidates.sort_by_key(|row| row.0);
        }
        for (_, index, track) in candidates {
            let keep = if matches!(self.source, "yandex" | "yandex-playlist") {
                recordings.insert(track)
            } else {
                ids.insert(&track.id)
            };
            if keep { selected.push(index); } else { duplicates += 1; }
        }
        (selected, duplicates)
    }

    fn apply_decisions(&mut self, accept: impl Fn(usize) -> bool) {
        let (selected, duplicates) = self.selection(accept);
        self.progress.duplicates = duplicates;
        let replacements = std::mem::take(&mut self.progress.replacements);
        self.progress.unmatched = self.progress.unmatched.saturating_sub(replacements.len());
        self.progress.review_count += replacements.len();
        self.tracks.extend(replacements.into_values());
        let mut tracks = std::mem::take(&mut self.tracks);
        self.tracks = selected.into_iter().map(|i| std::mem::take(&mut tracks[i])).collect();
        self.proposals.clear();
    }

    fn save(&mut self, also_like: bool, mut write: impl FnMut(Write) -> Result<Checkpoint, &'static str>,
            mut progress: impl FnMut(usize) -> Result<(), &'static str>) -> Result<(), &'static str> {
        let p = &mut self.progress;
        let plan = |lookup_only| ImportPlan {
            cover: p.cover.clone(),
            title: self.title.clone(),
            ids: self.tracks.iter().map(|t| t.id.clone()).collect(),
            source: self.source,
            yandex_likes: self.yandex_likes,
            lookup_only,
        };
        let also_like = *p.also_like.get_or_insert(also_like);
        if p.id.is_none() {
            let lookup_only = std::mem::replace(&mut p.create_attempted, true);
            let checkpoint = write(Write::Begin(plan(lookup_only)))?;
            p.id = Some(checkpoint.id);
            p.added = checkpoint.added;
            p.finished = checkpoint.finished;
        }
        let id = p.id.as_ref().unwrap();
        while p.added < self.tracks.len() {
            progress(p.added)?;
            if p.uncertain {
                // A timeout may have committed any prefix. Never re-send it blindly.
                let saved = write(Write::Begin(plan(true)))?;
                if saved.id != *id || saved.added < p.added || saved.added > self.tracks.len() {
                    return Err("Imported playlist changed. Check your library.");
                }
                // A stale read after a lost reply is not proof that the POST failed.
                // Keep Retry read-only until the server confirms progress.
                if p.require_advance && saved.added == p.added {
                    return Err(UNCONFIRMED);
                }
                p.added = saved.added;
                p.finished = saved.finished;
                p.uncertain = false;
                p.require_advance = false;
                continue;
            }
            if !p.single_only && self.tracks.len() - p.added > 1 {
                let end = (p.added + 100).min(self.tracks.len());
                p.uncertain = true;
                let saved = write(Write::Batch(id.clone(), p.added, self.tracks[p.added..end].to_vec()))
                    .inspect_err(|error| p.require_advance = ambiguous_write(error))?;
                if saved.added == end - p.added {
                    p.added = end;
                    p.uncertain = false;
                } else {
                    p.single_only = true;
                }
                continue;
            }
            let track = Box::new(self.tracks[p.added].clone());
            p.uncertain = true;
            write(Write::Add(id.clone(), p.added, track)).inspect_err(|error| p.require_advance = ambiguous_write(error))?;
            p.uncertain = false;
            p.added += 1;
        }
        if !p.finished {
            progress(p.added)?;
            write(Write::Finish(id.clone(), plan(true)))?;
            p.finished = true;
        }
        if also_like {
            if p.missing.is_none() {
                progress(p.added)?;
                let mut index = oryva_platform::integrations::yandex_import::RecordingIndex::default();
                for track in write(Write::ReadLikes)?.tracks { index.remember(&track); }
                p.missing = Some(self.tracks.iter().filter(|track|
                    !track.id.starts_with("local:") && index.insert(track)).cloned().collect());
                p.missing.as_mut().unwrap().reverse();
            }
            let missing = p.missing.as_mut().unwrap();
            let mut failure = None;
            for i in (0..missing.len()).rev() {
                progress(p.added)?;
                for attempt in 0..=2 {
                    match write(Write::Like(Box::new(missing[i].clone()))) {
                        Ok(_) => { missing.swap_remove(i); p.liked += 1; break; }
                        Err(error @ ("Account changed" | "Account unavailable")) => return Err(error),
                        Err(error @ "Too many requests. Wait a moment and try again.") => {
                            if attempt == 2 { return Err(error); }
                            for _ in 0..(15 << attempt) {
                                std::thread::sleep(Duration::from_millis(100));
                                progress(p.added)?;
                            }
                        }
                        Err(error) => { failure = Some(error); break; }
                    }
                }
            }
            if let Some(error) = failure { return Err(error); }
        }
        Ok(())
    }
}
fn ambiguous_write(error: &str) -> bool {
    matches!(error, UNCONFIRMED | "Account unavailable")
}

enum ResultState {
    Preview(String, Vec<(String, String, String)>),
    Cover(usize, String),
    Progress(String, usize, usize),
    Review(Review),
    RetryFailed(Review, &'static str),
    Partial(Review, String),
    Saved(String, String, String, String),
    Done(String),
}
#[derive(Default)]
struct Import {
    search: Option<mpsc::Receiver<Result<Vec<Track>, String>>>,
    results: Vec<Track>,
    alive: Option<Arc<()>>,
    saving: Option<Arc<std::sync::atomic::AtomicBool>>,
    owner: Option<String>,
    job: Option<mpsc::Receiver<ResultState>>,
    review: Option<Review>,
    saved: Option<String>,
    source: Option<(bool, String)>,
    matches: oryva_platform::integrations::yandex_import::MatchCache,
}

fn pick(#[cfg(target_os = "android")] activity: Option<slint::android::AndroidApp>) -> Result<Option<(String, String)>, &'static str> {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Exportify CSV", &["csv"])
            .pick_file()
        else {
            return Ok(None);
        };
        let title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Spotify")
            .trim();
        let mut text = String::new();
        let file = std::fs::File::open(&path).map_err(|_| "Could not read the file")?;
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= MAX_BYTES)
        {
            return Err("CSV is too large");
        }
        file.take(MAX_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|_| INVALID)?;
        if text.len() as u64 > MAX_BYTES {
            return Err("CSV is too large");
        }
        Ok(Some((title.chars().take(100).collect(), text)))
    }
    #[cfg(target_os = "android")]
    {
        let Some(bytes) = crate::profile_media::pick_document(activity.ok_or("File picker unavailable")?, "pickCsv")? else {
            return Ok(None);
        };
        if bytes == [0] { return Err("CSV is too large"); }
        let (name, body) = std::str::from_utf8(&bytes).map_err(|_| INVALID)?.split_once('\0').ok_or(INVALID)?;
        if body.len() as u64 > MAX_BYTES { return Err("CSV is too large"); }
        let title = name.rsplit_once('.').filter(|(_, ext)| ext.eq_ignore_ascii_case("csv"))
            .map_or(name, |(stem, _)| stem).trim();
        Ok(Some((if title.is_empty() { "Spotify".into() } else { title.chars().take(100).collect() }, body.into())))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
    Err("File picker unavailable")
}

fn preview(settings: &Settings, state: &mut State, review: &Review) {
    if !settings.get_import_from_link() { return; }
    let single = review.single_link(true);
    settings.set_import_single(single);
    settings.set_import_cover(state.register_cover(&review.progress.cover));
    settings.set_import_total(review.total as i32);
    settings.set_import_selected(review.tracks.len() as i32);
    let covers = review.tracks.iter().filter(|t| !t.cover_url.is_empty()).take(4)
        .map(|t| state.register_cover(&t.cover_url)).collect::<Vec<_>>();
    settings.set_import_artwork(slint::ModelRc::new(slint::VecModel::from(covers)));
    settings.set_import_title(if single { "".into() } else { review.title.as_str().into() });
    settings.set_import_source(match review.source {
        "spotify" => "Spotify", "apple" => "Apple Music", "youtube" => "YouTube",
        "yandex" | "yandex-playlist" => "Yandex Music", "deezer" => "Deezer",
        "soundcloud" => "SoundCloud", "element" => "Element", other => other,
    }.into());
    let limit = if review.proposals.is_empty() { 3 } else { 1 };
    let rows = review.tracks.iter().take(limit).map(|track| crate::ImportPreview {
        origin: crate::track_origin(&track.id),
        title: track.title.as_str().into(), artist: track.artists.as_str().into(),
        cover_slot: state.register_cover(&track.cover_url),
    }).collect::<Vec<_>>();
    settings.set_import_preview(slint::ModelRc::new(slint::VecModel::from(rows)));
}

fn reset(settings: &Settings, import: &mut Import) {
    import.search = None;
    import.results.clear();
    settings.set_replacement_index(-1);
    settings.set_replacement_results(Default::default());
    settings.set_replacement_status("".into());
    settings.set_missing_tracks(Default::default());
    settings.set_import_exact(0);
    settings.set_accepted_count(0);
    import.alive = None;
    if let Some(cancelled) = import.saving.take() {
        cancelled.store(true, std::sync::atomic::Ordering::Release);
    }
    import.job = None;
    import.review = None;
    import.saved = None;
    settings.set_import_retry(false);
    settings.set_import_missing(0);
    settings.set_import_preview(Default::default());
    settings.set_import_artwork(Default::default());
    settings.set_import_total(0);
    settings.set_import_selected(0);
    settings.set_import_single(false);
    settings.set_import_cover(0);
    settings.set_import_also_like(false);
    settings.set_import_complete(false);
    settings.set_import_title("".into());
    settings.set_import_fraction(-1.);
    settings.set_import_choices(Default::default());
    settings.set_import_open(false);
    settings.set_import_busy(false);
    settings.set_import_saving(false);
    settings.set_import_ready(false);
    settings.set_import_message("".into());
}

fn update_count(settings: &Settings, review: &Review) {
    let choices = settings.get_import_choices();
    settings.set_accepted_count(choices.iter().filter(|row| row.accepted).count() as i32);
    let (selected, _) = review.selection(|i| choices.row_data(i).is_some_and(|c| c.accepted));
    settings.set_import_selected(selected.len() as i32);
}

fn publish_missing(settings: &Settings, review: &Review) {
    let p = &review.progress;
    let matched: std::collections::HashSet<_> = p.positions.iter().copied().collect();
    let rows = p.retry_rows.iter().filter_map(|row| {
        let position = row.position?;
        if matched.contains(&position) { return None; }
        let replacement = p.replacements.get(&position);
        Some(crate::ImportChoice {
            original: row.title.as_str().into(), artist: row.artists.join(", ").into(),
            candidate: replacement.map_or("", |t| t.title.as_str()).into(),
            detail: replacement.map_or("", |t| t.artists.as_str()).into(),
            accepted: replacement.is_some(), position: position as i32, ..Default::default()
        })
    }).collect::<Vec<_>>();
    settings.set_import_missing(rows.len().saturating_sub(p.replacements.len()) as i32);
    settings.set_missing_tracks(slint::ModelRc::new(slint::VecModel::from(rows)));
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    let current = Rc::new(RefCell::new(Import::default()));
    let settings = ui.global::<Settings>();
    settings.on_search_replacement({
        let weak = ui.as_weak();
        let current = current.clone();
        let state = state.clone();
        move |index, query| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            let mut import = current.borrow_mut();
            import.search = None;
            import.results.clear();
            settings.set_replacement_results(Default::default());
            settings.set_replacement_status("".into());
            if settings.get_missing_tracks().row_data(index as usize).is_none() {
                settings.set_replacement_index(-1);
                return;
            }
            let state = state.borrow();
            if !settings.get_import_ready() || import.owner.as_deref() != state.desktop.account_owner() { return; }
            settings.set_replacement_index(index);
            let query = query.trim().to_owned();
            if query.is_empty() { return; }
            let Some(catalog) = state.catalog.clone() else { return };
            let (send, receive) = mpsc::channel();
            import.search = Some(receive);
            settings.set_replacement_status("Loading…".into());
            std::thread::spawn(move || {
                let result = catalog.search_music(&query, false).map(|(tracks, _)| tracks.into_iter()
                    .filter(|t| !t.id.is_empty() && t.catalog_unavailable != Some(true)).take(20).collect());
                let _ = send.send(result);
            });
        }
    });
    settings.on_pick_replacement({
        let weak = ui.as_weak();
        let current = current.clone();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            let mut import = current.borrow_mut();
            if !settings.get_import_ready() || import.owner.as_deref() != state.borrow().desktop.account_owner() { return; }
            let Some(row) = settings.get_missing_tracks().row_data(settings.get_replacement_index() as usize) else { return };
            let selected = import.results.get(index as usize).cloned();
            let Some(review) = &mut import.review else { return };
            if index == -1 {
                review.progress.replacements.remove(&(row.position as usize));
            } else if let Some(track) = selected {
                review.progress.replacements.insert(row.position as usize, track);
            } else { return; }
            publish_missing(&settings, review);
            update_count(&settings, review);
            settings.set_replacement_index(-1);
            import.search = None;
            import.results.clear();
        }
    });
    settings.on_choose_match({
        let current = current.clone();
        let weak = ui.as_weak();
        move |index, accepted| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            let choices = settings.get_import_choices();
            for i in 0..choices.row_count() {
                if (index < 0 || index as usize == i) && let Some(mut item) = choices.row_data(i) {
                    item.accepted = accepted;
                    choices.set_row_data(i, item);
                }
            }
            if let Some(review) = &current.borrow().review { update_count(&settings, review); }
        }
    });
    settings.on_cancel_import({
        let weak = ui.as_weak();
        let current = current.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                let settings = ui.global::<Settings>();
                let mut import = current.borrow_mut();
                if let Some(cancelled) = &import.saving {
                    // Keep the import gate closed while an acknowledged write is in flight.
                    cancelled.store(true, std::sync::atomic::Ordering::Release);
                } else {
                    if import.review.as_ref().is_some_and(|review| review.progress.csv) {
                        ui.global::<crate::App>().set_creating_playlist(false);
                    }
                    reset(&settings, &mut import);
                }
            }
        }
    });
    settings.on_retry_missing({
        let weak = ui.as_weak();
        let current = current.clone();
        let state = state.clone();
        move || {
            use oryva_platform::integrations::yandex_import as matching;
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            let mut import = current.borrow_mut();
            let state = state.borrow();
            if !settings.get_import_ready() || settings.get_import_busy() || settings.get_import_retry()
                || import.owner.is_none() || import.owner.as_deref() != state.desktop.account_owner() { return; }
            let Some(catalog) = state.catalog.clone() else { return };
            let Some(mut review) = import.review.take() else { return };
            if review.progress.retry_rows.is_empty() || review.progress.create_attempted {
                import.review = Some(review);
                return;
            }
            let choices = settings.get_import_choices();
            review.progress.accepted = review.proposals.iter().enumerate()
                .filter(|(i, _)| choices.row_data(*i).is_some_and(|choice| choice.accepted))
                .map(|(_, (index, p))| (p.position, review.tracks[*index].id.clone())).collect();
            let mut saved = matching::SavedRecordings::default();
            saved.matches = import.matches.clone();
            saved.matches.retry_missing();
            let alive = Arc::downgrade(import.alive.insert(Arc::new(())));
            let (send, receive) = mpsc::sync_channel(2);
            import.job = Some(receive);
            settings.set_import_busy(true);
            settings.set_import_ready(false);
            settings.set_import_message("Importing…".into());
            let locale = ui.global::<crate::Language>().get_selected() as usize;
            std::thread::spawn(move || {
                let rows = std::mem::take(&mut review.progress.retry_rows);
                let progress = |done: usize, total: usize| {
                    if alive.strong_count() == 0 { return false; }
                    if done.is_multiple_of(25) {
                        let label = crate::locale::lookup(locale, "Matching tracks in Oryva: {done} of {total}")
                            .replace("{done}", &done.to_string()).replace("{total}", &total.to_string());
                        let _ = send.try_send(ResultState::Progress(label, done, total));
                    }
                    true
                };
                match matching::match_saved_songs(&catalog, &rows, &saved, progress, |_,_| {}) {
                    Ok(matches) => {
                        let matches = matches.into_iter().filter(|row| !review.progress.replacements.contains_key(&row.position)).collect();
                        let mut updated = Review::matched(review.title, review.total, review.source, review.yandex_likes, matches);
                        updated.progress.replacements = review.progress.replacements;
                        updated.progress.csv = review.progress.csv;
                        updated.progress.accepted = review.progress.accepted;
                        updated.progress.cover = review.progress.cover;
                        updated.remember_source(rows);
                        let _ = send.send(ResultState::Review(updated));
                    }
                    Err(error) => {
                        review.progress.retry_rows = rows;
                        let _ = send.send(ResultState::RetryFailed(review, error));
                    }
                }
            });
        }
    });
    settings.on_import_tracks({
        let weak = ui.as_weak();
        let current = current.clone();
        let state = state.clone();
        move |yandex, link| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            if settings.get_import_busy() || settings.get_import_ready() {
                return;
            }
            let spotify_likes = link == "spotify-likes";
            let element_likes = link == "element-likes";
            let playlist = oryva_platform::integrations::playlist::parse(&link);
            if !link.is_empty() && playlist.is_none() && !element_likes && !spotify_likes {
                settings.set_import_message("Unrecognized or unsupported link".into());
                return;
            }
            let mut import = current.borrow_mut();
            reset(&settings, &mut import);
            let state = state.borrow();
            let source = (yandex, link.to_string());
            if import.owner.as_deref() != state.desktop.account_owner() || import.source.as_ref() != Some(&source) {
                import.matches = Default::default();
            }
            import.source = Some(source);
            let matches = import.matches.clone();
            import.owner = state.desktop.account_owner().map(str::to_owned);
            let account = state.account_commands.clone().zip(import.owner.clone());
            let alive = Arc::downgrade(import.alive.insert(Arc::new(())));
            let existing = settings.get_yandex_import_id();
            let existing = (!existing.is_empty()).then(|| existing.to_string());
            let catalog = state.catalog.clone().filter(|_| import.owner.is_some());
            let (send, receive) = mpsc::sync_channel(2);
            import.job = Some(receive);
            settings.set_import_busy(true);
            settings.set_import_yandex(yandex);
            settings.set_import_element(element_likes);
            settings.set_import_from_link(playlist.is_some() && !spotify_likes);
            if import.owner.is_none() {
                reset(&settings, &mut import);
                settings.set_import_message("Sign in to your Oryva account to import tracks.".into());
                return;
            }
            if spotify_likes && !settings.get_spotify_account().connected {
                reset(&settings, &mut import);
                settings.set_import_message("Sign in to import personal playlists.".into());
                return;
            }
            settings.set_import_message(
                if spotify_likes {
                    "Liked Songs from Spotify"
                } else if playlist.is_some() || element_likes {
                    "Importing…"
                } else if yandex {
                    "Reading liked tracks from Yandex Music…"
                } else {
                    "Exportify CSV"
                }
                .into(),
            );
            let locale = ui.global::<crate::Language>().get_selected() as usize;
            let saved = if !element_likes && state.liked_indices.is_some() {
                state.liked_rows().filter_map(|i| state.track(i)).cloned().collect::<Vec<_>>()
            } else { Vec::new() };
            #[cfg(target_os = "android")]
            let activity = crate::profile_media::PICKER_ACTIVITY.with_borrow(Clone::clone);
            let _ = std::thread::Builder::new()
                .name("oryva-match-import".into())
                .spawn(move || {
                    use oryva_platform::integrations::yandex_import as matching;
                    let mut saved = matching::SavedRecordings::new(saved);
                    saved.matches = matches;
                    let result = (|| {
                        let source = playlist.as_ref().map(|p| p.source)
                            .unwrap_or(if yandex { "yandex" } else { "spotify" });
                        let cancelled = || alive.strong_count() == 0;
                        if element_likes {
                            let catalog = catalog.as_ref().ok_or("Could not reach the Oryva catalog")?;
                            let tracks = catalog.element.favorites(cancelled)
                                .map_err(|_| "Couldn’t complete this step. Try again.")?;
                            if tracks.is_empty() { return Err("No results found"); }
                            let total = tracks.len();
                            return Ok(Review {
                                title: "Liked Songs from Element".into(), total, tracks,
                                source: "element", proposals: Vec::new(), yandex_likes: false,
                                progress: SaveProgress { exact: total, ..Default::default() },
                            });
                        }
                        let last = std::sync::Mutex::new(None::<Instant>);
                        let fetching = |done: usize, total: usize| {
                            let name = crate::locale::lookup(locale, if spotify_likes { "Liked Songs from Spotify" } else { "Importing…" });
                            let label = if total > 0 { format!("{name} · {done}/{total}") } else { format!("{name} · {done}") };
                            let _ = send.try_send(ResultState::Progress(label, done, total.max(done)));
                        };
                        let progress = |done: usize, total: usize| {
                            if cancelled() { return false; }
                            let mut last = last.lock().unwrap();
                            if done != total && last.is_some_and(|t| t.elapsed() < Duration::from_millis(120)) {
                                return true;
                            }
                            *last = Some(Instant::now());
                            let label = crate::locale::lookup(locale, "Matching tracks in Oryva: {done} of {total}")
                                .replace("{done}", &done.to_string()).replace("{total}", &total.to_string());
                            !matches!(send.try_send(ResultState::Progress(label, done, total)), Err(mpsc::TrySendError::Disconnected(_)))
                        };
                        let show = |title: &str, pairs: Vec<(String, String)>, art: &Artwork| {
                            let rows = pairs.into_iter().map(|pair| {
                                let url = art.metadata.iter().take(3).find(|row| row.preview() == pair)
                                    .and_then(|row| row.cover_url.clone()).or_else(|| art.previews.get(&pair).cloned()).unwrap_or_default();
                                (pair.0, pair.1, url)
                            }).collect();
                            let _ = send.send(ResultState::Preview(title.to_owned(), rows));
                        };
                        let cover = |i, track: &Track| {
                            if !track.cover_url.is_empty() {
                                let _ = send.send(ResultState::Cover(i, track.cover_url.clone()));
                            }
                        };
                        let mut art = Artwork::default();
                        let match_yandex = |title: String, total: usize, songs: Vec<oryva_platform::integrations::yandex_import::Song>, likes: bool, art: Artwork| {
                            let catalog = catalog.as_ref().ok_or("Could not reach the Oryva catalog")?;
                            if !likes {
                                show(&title, songs.iter().take(3).map(|s| s.preview()).collect(), &art);
                            }
                            let tracks = matching::match_saved_songs(catalog, &songs, &saved, progress, cover)?;
                            if songs.is_empty() { return Err("No matching tracks found"); }
                            let mut review = Review::matched(title, total, if likes { "yandex" } else { "yandex-playlist" }, likes, tracks);
                            review.remember_source(songs);
                            review.progress.cover = art.cover;
                            Ok(review)
                        };
                        let (title, songs) = if let Some(playlist) = playlist {
                            let catalog = catalog.as_ref().ok_or("Sign in to your Oryva account to import tracks.")?;
                            if matches!(source, "youtube" | "soundcloud") {
                                let (title, tracks) = playlist.canonical_with_art(catalog, cancelled, &mut art)?;
                                let total = art.received.max(tracks.len());
                                let progress = SaveProgress { cover: art.cover, exact: tracks.len(), unavailable: total - tracks.len(), ..Default::default() };
                                return Ok(Review { title, total, tracks, source,
                                    proposals: vec![], yandex_likes: false, progress });
                            }
                            if source == "yandex" {
                                let (title, total, songs) = playlist.yandex_with_art(cancelled, &mut art)?;
                                return match_yandex(title, total, songs, false, art);
                            }
                            if source == "apple" && let Some(album) = playlist.apple_album(catalog, cancelled, &mut art) {
                                show(&album.title, album.songs.iter().take(3).cloned().collect(), &art);
                                let tracks = matching::match_saved_album(catalog, &album, &saved, progress, cover)?;
                                if album.songs.is_empty() { return Err("No matching tracks found"); }
                                let rows = matching::playlist_rows(&album.songs, Some(&album));
                                let mut review = Review::matched(album.title, album.songs.len(), source, false, tracks);
                                review.remember_source(rows);
                                review.progress.cover = art.cover;
                                return Ok(review);
                            }
                            if cancelled() { return Err(""); }
                            let public = playlist.read_with_art(cancelled, &mut art);
                            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                            let public = if source == "spotify" && !cancelled()
                                && let Some(page) = playlist.spotify_page()
                                && !page.contains("/track/") && let Some((_, owner)) = &account {
                                use oryva_platform::provider_auth::{Attempt, Provider};
                                let full = Attempt::new(Provider::Spotify, owner).spotify_metadata(&page, cancelled, fetching);
                                match full {
                                    Ok((mut title, rows, received)) => {
                                        if let Ok((name, _)) = &public && (title == "Spotify" || title.trim().is_empty()) {
                                            title.clone_from(name);
                                        }
                                        art.received = received;
                                        art.total = Some(received);
                                        art.metadata = rows;
                                        Ok((title, art.metadata.iter().map(matching::Song::preview).collect()))
                                    }
                                    Err(error) if public.is_err() || cancelled() => Err(error),
                                    _ => public,
                                }
                            } else { public };
                            public.map_err(|e| if e == "Sign in to Spotify" {
                                "Sign in to import personal playlists."
                            } else { e })?
                        } else if yandex {
                            let (commands, owner) =
                                account.ok_or("Sign in to your Oryva account to import tracks.")?;
                            let (result, rx) = mpsc::sync_channel(1);
                            commands.send(Command::ImportStep {
                                owner: owner.clone(), step: Write::FindYandex(existing), result,
                            }).map_err(|_| "Account unavailable")?;
                            let found = rx.recv().map_err(|_| "Account unavailable")??;
                            if found.finished {
                                let total = found.tracks.len();
                                if total == 0 { return Err("No matching tracks found"); }
                                return Ok(Review {
                                    title: crate::locale::lookup(locale, "Add to Liked Songs").into(),
                                    tracks: found.tracks, total, source: "yandex", yandex_likes: true, proposals: vec![],
                                    progress: SaveProgress { id: Some(found.id), added: total, exact: total, finished: true,
                                        also_like: Some(true), ..Default::default() },
                                });
                            }
                            let access = session(&commands, &owner, ProviderRequest::Read(Provider::Yandex, 0))?
                                .session.filter(Access::active).ok_or("Not signed in")?;
                            let (total, songs) = access.yandex_likes(cancelled)?;
                            return match_yandex("Music from Yandex".into(), total, songs, true, art);
                        } else {
                            let (title, songs, received) = if spotify_likes {
                                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                                {
                                    use oryva_platform::provider_auth::{Attempt, Provider};
                                    let (_, owner) = account.ok_or("Account unavailable")?;
                                    let title = crate::locale::lookup(locale, "Liked Songs from Spotify").to_string();
                                    let (_, songs, received) = Attempt::new(Provider::Spotify, &owner)
                                        .spotify_metadata("https://open.spotify.com/collection/tracks", cancelled, fetching)?;
                                    (title, songs, received)
                                }
                                #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
                                return Err("Spotify sign-in is not available on this platform.");
                            } else {
                                let (title, text) = pick(#[cfg(target_os = "android")] activity)?.ok_or("")?;
                                let songs = parse(&text)?;
                                let received = songs.len();
                                (title, songs, received)
                            };
                            if cancelled() { return Err(""); }
                            show(&title, songs.iter().take(3).map(|s| s.preview()).collect(), &art);
                            let tracks = matching::match_saved_exportify(
                                catalog.as_ref().ok_or("Could not reach the Oryva catalog")?, &songs, &saved, progress, cover)?;
                            if songs.is_empty() { return Err("No matching tracks found"); }
                            let mut review = Review::matched(title, received, "spotify", false, tracks);
                            review.remember_source(songs);
                            review.progress.csv = true;
                            return Ok(review);
                        };
                        let catalog =
                            catalog.ok_or("Sign in to your Oryva account to import tracks.")?;
                        let total = art.received.max(songs.len());
                        show(&title, songs.iter().take(3).cloned().collect(), &art);
                        let rows = if art.metadata.len() == songs.len() && !art.metadata.is_empty()
                            && !(source == "spotify" && art.metadata.iter().all(|s| s.album.is_none())
                                && art.total.is_none()) {
                            art.metadata
                        } else if let Some(album) = art.resolve_album(&catalog, &title, &songs, cancelled) {
                            let tracks = matching::match_saved_album(&catalog, &album, &saved, progress, cover)?;
                            let mut review = Review::matched(title, total, source, false, tracks);
                            review.remember_source(matching::playlist_rows(&songs, Some(&album)));
                            review.progress.cover = art.cover;
                            return Ok(review);
                        } else {
                            matching::playlist_rows(&songs, None)
                        };
                        if rows.is_empty() {
                            return Err("No matching tracks found");
                        }
                        let tracks = matching::match_saved_songs(&catalog, &rows, &saved, progress, cover)?;
                        let mut review = Review::matched(title, total, source, false, tracks);
                        review.remember_source(rows);
                        review.progress.cover = art.cover;
                        Ok(review)
                    })();
                    let _ =
                        send.send(result.map_or_else(
                            |e: &str| ResultState::Done(e.into()),
                            ResultState::Review,
                        ));
                });
        }
    });
    settings.on_confirm_import({
        let weak = ui.as_weak();
        let current = current.clone();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            let mut import = current.borrow_mut();
            let mut state = state.borrow_mut();
            if import.owner.as_deref() != state.desktop.account_owner() {
                return;
            }
            let (Some(owner), Some(commands), Some(mut review)) = (
                import.owner.clone(),
                state.account_commands.clone(),
                import.review.take(),
            ) else {
                return;
            };
            if !review.progress.create_attempted && review.progress.id.is_none() {
                let choices = settings.get_import_choices();
                if review.progress.replacements.is_empty() && review.tracks.len() == review.proposals.len() && !choices.iter().any(|c| c.accepted) {
                    settings.set_import_message("No matching tracks found".into());
                    import.review = Some(review);
                    return;
                }
                review.apply_decisions(|row| choices.row_data(row).is_some_and(|c| c.accepted));
                settings.set_import_choices(Default::default());
            }
            let also_like = (review.yandex_likes && state.desktop.player.preferences.yandex_also_like)
                || (settings.get_import_from_link() && settings.get_import_also_like());
            let single = review.single_link(settings.get_import_from_link());
            preview(&settings, &mut state, &review);
            let added = review.progress.added;
            settings.set_import_fraction(added as f32 / review.tracks.len().max(1) as f32);
            settings.set_import_message(format!("{} {added}/{}", crate::locale::lookup(
                ui.global::<crate::Language>().get_selected() as usize, "Saving tracks…"), review.tracks.len()).into());
            let (send, receive) = mpsc::sync_channel(2);
            import.job = Some(receive);
            settings.set_import_busy(true);
            settings.set_import_saving(true);
            let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            import.saving = Some(cancelled.clone());
            settings.set_import_ready(false);
            let locale = ui.global::<crate::Language>().get_selected() as usize;
            let _ = std::thread::Builder::new()
                .name("oryva-save-import".into())
                .spawn(move || {
                    // Yield the account worker between tracks for playback and logout.
                    let write = |step| {
                        if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("Cancelled"); }
                        let (result, rx) = mpsc::sync_channel(1);
                        commands
                            .send(Command::ImportStep {
                                owner: owner.clone(),
                                step,
                                result,
                            })
                            .map_err(|_| "Account unavailable")?;
                        rx.recv().unwrap_or(Err("Account unavailable"))
                    };
                    let total = review.tracks.len();
                    if single {
                        let result = review.save_single(write);
                        let _ = commands.send(Command::Sync);
                        let outcome = match result {
                            Ok(()) => ResultState::Done(crate::locale::lookup(locale, "Added to Liked Songs: {added}. Failed: {failed}.")
                                .replace("{added}", "1").replace("{failed}", "0")),
                            Err(error) => ResultState::Partial(review, error.into()),
                        };
                        let _ = send.send(outcome);
                        return;
                    }
                    let result = review.save(also_like, write, |saved| {
                        if cancelled.load(std::sync::atomic::Ordering::Acquire) { return Err("Cancelled"); }
                        let label = crate::locale::lookup(locale, "Saving tracks…");
                        match send.try_send(ResultState::Progress(format!("{label} {saved}/{total} · {}%", saved * 100 / total), saved, total)) {
                            Err(mpsc::TrySendError::Disconnected(_)) => Err("Cancelled"),
                            _ => Ok(()),
                        }
                    });
                    let _ = commands.send(Command::Sync);
                    if cancelled.load(std::sync::atomic::Ordering::Acquire) && result.is_err() {
                        let _ = send.send(ResultState::Partial(review, "Cancelled".into()));
                        return;
                    }
                    let p = &review.progress;
                let mut message = crate::locale::lookup(locale, "Added to playlist: {added}. No match: {skipped}.")
                    .replace("{added}", &p.added.to_string()).replace("{skipped}", &p.unmatched.to_string());
                message.push_str(&format!(" {}", review.summary(locale)));
                    if p.also_like == Some(true) {
                        message.push(' ');
                        message.push_str(&crate::locale::lookup(locale, "Added to Liked Songs: {added}. Failed: {failed}.")
                            .replace("{added}", &p.liked.to_string()).replace("{failed}", &p.missing.as_ref().map_or(p.added, Vec::len).to_string()));
                    }
                    let outcome = match (result, p.id.clone()) {
                        (Ok(()), Some(id)) => ResultState::Saved(id, message, review.title, review.progress.cover),
                        (Err(error), _) => ResultState::Partial(review, format!("{} · {message}", crate::locale::lookup(locale, error))),
                        _ => ResultState::Done(result.err().unwrap_or("Import failed").into()),
                    };
                    let _ = send.send(outcome);
                });
        }
    });
    settings.on_open_import({
        let weak = ui.as_weak();
        let current = current.clone();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let index = {
                let state = state.borrow();
                let import = current.borrow();
                if import.owner.as_deref() != state.desktop.account_owner() { return; }
                state.playlists.iter().position(|p| Some(&p.id) == import.saved.as_ref())
            };
            if let Some(index) = index {
                ui.global::<crate::App>().set_creating_playlist(false);
                ui.global::<crate::Shell>().set_settings_open(false);
                ui.invoke_open_playlist(index as i32);
            }
        }
    });
    let (linked_tx, linked_rx) = mpsc::sync_channel(1);
    let generation = Rc::new(std::cell::Cell::new(0u64));
    let shared = Rc::new(RefCell::new(None::<(String, u64)>));
    let request_youtube = |disconnect: bool| {
        let generation = generation.clone();
        let shared = shared.clone();
        let weak = ui.as_weak();
        let state = state.clone();
        let linked_tx = linked_tx.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            let state = state.borrow();
            if settings.get_provider_busy() { return; }
            let Some((commands, owner)) = state.account_commands.clone()
                .zip(state.desktop.account_owner().map(str::to_owned)) else {
                settings.set_provider_message("Sign in to Oryva first.".into());
                return;
            };
            let native = settings.get_youtube_oauth_connected();
            let revision = if native {
                state.desktop.youtube.as_ref().filter(|a| !a.refresh_due()).and_then(|a| a.tv_revision())
            } else {
                shared.borrow().as_ref().filter(|(id, _)| id == &owner).map(|(_, r)| *r)
            };
            if disconnect && (native || revision.is_none()) { return; }
            let request = generation.get().wrapping_add(1);
            generation.set(request);
            settings.set_provider_busy(true);
            settings.set_provider_message("".into());
            let send = linked_tx.clone();
            if std::thread::Builder::new().name("oryva-youtube-account".into()).spawn(move || {
                let result = match revision.filter(|_| disconnect) {
                    Some(revision) => disconnect_youtube(&commands, &owner, revision),
                    None => restore_youtube(&commands, &owner, native, revision.unwrap_or_default()),
                };
                let _ = send.send((owner, request, result));
            }).is_err() {
                settings.set_provider_busy(false);
                settings.set_provider_message("Account unavailable".into());
            }
        }
    };
    settings.on_youtube_restore(request_youtube(false));
    settings.on_youtube_disconnect(request_youtube(true));
    let library = Rc::new(RefCell::new(None));
    settings.on_youtube_library_refresh({
        let library = library.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let state = state.borrow();
            let Some(access) = state.desktop.youtube.clone() else { return };
            if !state.desktop.player.preferences.youtube_library || library.borrow().is_some() { return; }
            let (send, receive) = mpsc::sync_channel(1);
            *library.borrow_mut() = Some((access.clone(), receive));
            if std::thread::Builder::new().name("oryva-youtube-library".into()).spawn(move || {
                let _ = send.send(access.playlists());
            }).is_err() {
                library.borrow_mut().take();
                ui.global::<Settings>().set_provider_message("Account unavailable".into());
            }
        }
    });
    let yandex = Rc::new(RefCell::new(Link::default()));
    let spotify = Rc::new(RefCell::new(Link::default()));
    let link = |service: Rc<RefCell<Link>>, is_spotify: bool| {
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            if settings.get_import_busy() || settings.get_import_ready() { return; }
            let mut account = if is_spotify { settings.get_spotify_account() } else { settings.get_yandex_account() };
            let action = if account.connected { Action::Disconnect } else { Action::Connect };
            service.borrow_mut().start(&state.borrow(), &mut account, is_spotify, action);
            if is_spotify { settings.set_spotify_account(account); } else { settings.set_yandex_account(account); }
        }
    };
    settings.on_yandex_link(link(yandex.clone(), false));
    settings.on_spotify_link(link(spotify.clone(), true));
    let weak = ui.as_weak();
    let timer = Timer::default();
    let mut prompted = None;
    let mut owner = None::<String>;
    let mut checked_youtube = None::<Instant>;
    let mut retry_library = None::<Instant>;
    let mut native_youtube = false;
    let mut youtube_avatar_slot = 0;
    let mut youtube_avatar_loaded = false;
    let mut avatar_epoch = None;
    let mut avatar_request = None::<std::sync::mpsc::Receiver<Result<String, String>>>;
    let mut avatar_slot = 0;
    let mut avatar_checked = None::<Instant>;
    let mut element_checked = None::<Instant>;
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let current_owner = state.borrow().desktop.account_owner().map(str::to_owned);
        let element = state.borrow().catalog.as_ref().map(|c| c.element.clone());
        let epoch = element.as_ref().filter(|e| e.connected()).map(|e| e.epoch());
        if owner != current_owner || avatar_epoch != epoch {
            element_checked = None;
            settings.set_element_connected(epoch.is_some());
            if epoch.is_some() {
                let mut state = state.borrow_mut();
                let crate::State { covers, library, remote_covers, .. } = &mut *state;
                covers.retry_element(library.covers.len(), remote_covers);
                let app = ui.global::<crate::App>();
                app.set_cover_retry_epoch(app.get_cover_retry_epoch().wrapping_add(1));
            }
            avatar_epoch = epoch;
            avatar_slot = 0;
            avatar_request = None;
            avatar_checked = None;
            settings.set_element_avatar(Default::default());
        }
        if let (Some(owner), Some(provider)) = (&current_owner, &element)
            && provider.session_ready() && !settings.get_element_busy()
            && element_checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
            && let Some(commands) = &state.borrow().account_commands
        {
            element_checked = Some(Instant::now());
            let _ = commands.send(Command::ElementSync(owner.clone(), provider.clone(), provider.epoch()));
        }
        if owner != current_owner {
            generation.set(generation.get().wrapping_add(1));
            shared.borrow_mut().take();
            library.borrow_mut().take();
            native_youtube = false;
            owner = current_owner;
            checked_youtube = None;
            retry_library = None;
            youtube_avatar_slot = 0;
            youtube_avatar_loaded = false;
            clear_youtube(&ui, &mut state.borrow_mut());
            settings.set_provider_message("".into());
            settings.set_youtube_name("".into());
            settings.set_youtube_subtitle("".into());
            settings.set_youtube_avatar(slint::Image::default());
            *yandex.borrow_mut() = Link { owner: owner.clone(), ..Link::default() };
            *spotify.borrow_mut() = Link { owner: owner.clone(), ..Link::default() };
            settings.set_yandex_account(ProviderAccount::default());
            settings.set_spotify_account(ProviderAccount::default());
            settings.set_provider_ready(owner.is_some() && state.borrow().account_commands.is_some());
            settings.set_provider_busy(false);
        }
        let native = settings.get_youtube_oauth_connected() && owner.is_some();
        if native != native_youtube {
            native_youtube = native;
            generation.set(generation.get().wrapping_add(1));
            settings.set_provider_busy(false);
            settings.set_provider_message("".into());
            checked_youtube = Some(Instant::now());
            shared.borrow_mut().take();
            library.borrow_mut().take();
            clear_youtube(&ui, &mut state.borrow_mut());
            if native { settings.invoke_youtube_restore(); }
        }
        if let Ok((id, request, result)) = linked_rx.try_recv()
            && request == generation.get() && owner.as_ref() == Some(&id)
        {
            settings.set_provider_busy(false);
            checked_youtube = Some(Instant::now());
            match result {
                Ok(YoutubeUpdate::Unchanged) => {}
                Ok(YoutubeUpdate::CheckVault) => {
                    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
                    state.borrow().desktop.providers.check_youtube(&ui);
                }
                Ok(YoutubeUpdate::Expired(revision)) => {
                    *shared.borrow_mut() = Some((id, revision));
                    library.borrow_mut().take();
                    clear_youtube(&ui, &mut state.borrow_mut());
                    settings.set_provider_message("Session expired. Sign in again.".into());
                }
                Ok(YoutubeUpdate::Connected(access, profile, revision)) => {
                    *shared.borrow_mut() = revision.map(|r| (id, r));
                    let mut state = state.borrow_mut();
                    library.borrow_mut().take();
                    if !state.desktop.youtube.as_ref().is_some_and(|old| old.same_youtube_session(&access)) {
                        clear_youtube(&ui, &mut state);
                    }
                    settings.set_youtube_connected(true);
                    settings.set_youtube_name(profile.name.into());
                    settings.set_youtube_subtitle(profile.subtitle.into());
                    let slot = profile.avatar.as_deref().map_or(0, |url| state.register_avatar(url));
                    if slot != youtube_avatar_slot || settings.get_youtube_avatar().size().width == 0 {
                        youtube_avatar_slot = slot;
                        youtube_avatar_loaded = false;
                        settings.set_youtube_avatar(slint::Image::default());
                    }
                    state.desktop.youtube = Some(Arc::new(access));
                    drop(state);
                    settings.invoke_youtube_library_refresh();
                }
                Ok(update) => {
                    shared.borrow_mut().take();
                    library.borrow_mut().take();
                    clear_youtube(&ui, &mut state.borrow_mut());
                    if matches!(update, YoutubeUpdate::Changed) { settings.invoke_youtube_restore(); }
                }
                Err(error) => settings.set_provider_message(error.into()),
            }
        }
        let mut job = library.borrow_mut();
        if let Some((access, rx)) = job.as_ref() {
            let mut state = state.borrow_mut();
            if !state.desktop.youtube.as_ref().is_some_and(|a| Arc::ptr_eq(a, access)) {
                job.take();
            } else if let Some(result) = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("Account unavailable")),
                Err(mpsc::TryRecvError::Empty) => None,
            } {
                let complete = result.as_ref().is_ok_and(|rows| access.youtube_library_complete(rows));
                job.take();
                match result {
                    Ok(playlists) => {
                        // A partial response from Data API or Music must not
                        // replace the other service's playlists in this session.
                        retry_library = (!complete).then(Instant::now);
                        let previous = std::mem::take(&mut state.youtube_playlists);
                        state.youtube_playlists = playlists.into_iter().map(|(id, title)| {
                            crate::collections::row(crate::collections::PLAYLIST, &id, &title, "YouTube", "")
                        }).collect();
                        if !complete {
                            let present = state.youtube_playlists.iter().map(|p| p.id.to_string()).collect::<std::collections::HashSet<_>>();
                            state.youtube_playlists.extend(previous.into_iter().filter(|p| !present.contains(p.id.as_str())));
                        }
                        crate::collections::library_rows(&ui, &state);
                    }
                    Err(error) => {
                        retry_library = Some(Instant::now());
                        settings.set_provider_message(error.into());
                    }
                }
            }
        }
        drop(job);
        if retry_library.is_some_and(|at| at.elapsed() >= Duration::from_secs(30))
            && settings.get_youtube_connected() && !settings.get_provider_busy() {
            retry_library = None;
            settings.invoke_youtube_library_refresh();
        }
        if settings.get_provider_ready() {
            let mut state = state.borrow_mut();
            yandex.borrow_mut().tick(&ui, &mut state, SettingsPage::Yandex);
            spotify.borrow_mut().tick(&ui, &mut state, SettingsPage::Spotify);
        }
        // Restore on login, then check revisions without reloading unchanged libraries.
        // The shared TV client must also observe remote sign-out before expiry.
        let due = if native {
            state.borrow().desktop.youtube.as_ref().is_none_or(|a| a.refresh_due() || a.tv_revision().is_some())
        } else { true };
        if owner.is_some() && due && settings.get_provider_ready()
            && !settings.get_youtube_busy() && !settings.get_provider_busy()
            && checked_youtube.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
            checked_youtube = Some(Instant::now());
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
            let retrying = state.borrow().desktop.providers.retry_youtube(&ui);
            #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
            let retrying = false;
            if !retrying { settings.invoke_youtube_restore(); }
        }
        if owner.is_some() && ui.global::<crate::Shell>().get_settings_open() {
            let mut state = state.borrow_mut();
            let scale = ui.window().scale_factor();
            if settings.get_page() == crate::SettingsPage::Element {
                settings.set_element_connected(epoch.is_some());
                if let (Some(element), Some(epoch)) = (element, epoch) {
                    if avatar_request.is_none() && avatar_checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(900)) {
                        let (tx, rx) = std::sync::mpsc::sync_channel(1);
                        avatar_checked = Some(Instant::now());
                        if std::thread::Builder::new().name("element-avatar".into()).spawn(move || {
                            let _ = tx.send(element.account_avatar(epoch));
                        }).is_ok() { avatar_request = Some(rx); }
                    }
                    if let Some(rx) = &avatar_request {
                        match rx.try_recv() {
                            Ok(Ok(url)) => {
                                avatar_request = None;
                                let slot = state.register_avatar(&url);
                                if slot != avatar_slot {
                                    avatar_slot = slot;
                                    settings.set_element_avatar(Default::default());
                                }
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => {}
                            _ => {
                                avatar_request = None;
                                avatar_checked = Instant::now().checked_sub(Duration::from_secs(870));
                            }
                        }
                    }
                    if avatar_slot > 0 && settings.get_element_avatar().size().width == 0 {
                        let image = state.cover_image(crate::cover_key(avatar_slot as usize - 1, scale, 64.0, 14.0));
                        if image.size().width > 0 {
                            settings.set_element_avatar(image);
                        }
                    }
                }
            }
            if settings.get_page() == crate::SettingsPage::Youtube && settings.get_youtube_connected()
                && youtube_avatar_slot > 0 && !youtube_avatar_loaded {
                let image = state.cover_image(crate::cover_key(youtube_avatar_slot as usize - 1, scale, 64.0, 14.0));
                if image.size().width > 0 { settings.set_youtube_avatar(image); youtube_avatar_loaded = true; }
            }
        }
        if settings.get_youtube_connected()
            && state
                .borrow()
                .desktop
                .youtube
                .as_ref()
                .is_none_or(|a| !a.active())
        {
            if !settings.get_provider_busy() {
                // Retain the revision so a stale response cannot revive this grant.
                settings.set_provider_message("Session expired. Sign in again.".into());
                library.borrow_mut().take();
                clear_youtube(&ui, &mut state.borrow_mut());
                checked_youtube = None;
            }
        }
        let session = ui.global::<crate::App>().get_youtube_retry_session();
        if !session.is_empty() && prompted.as_ref() != Some(&session)
            && !settings.get_youtube_oauth_connected() && !settings.get_youtube_busy()
            && !settings.get_youtube_connected() && !settings.get_provider_busy()
            && checked_youtube.is_some() && settings.get_provider_message().is_empty()
            && !settings.get_youtube_declined() && !settings.get_youtube_notice()
        {
            settings.invoke_youtube_prompt();
            prompted = Some(session);
        } else if session.is_empty() {
            prompted = None;
        }
        let mut import = current.borrow_mut();
        if import.owner.as_deref() != state.borrow().desktop.account_owner() {
            reset(&settings, &mut import);
            import.matches = Default::default();
            import.source = None;
            import.owner = state.borrow().desktop.account_owner().map(str::to_owned);
        }
        if let Some(id) = &import.saved {
            settings.set_import_open(state.borrow().playlists.iter().any(|p| &p.id == id));
        }
        if let Some(search) = &import.search {
            match search.try_recv() {
                Err(mpsc::TryRecvError::Empty) => (),
                result => {
                    import.search = None;
                    match result {
                        Ok(Ok(tracks)) => {
                            settings.set_replacement_status(if tracks.is_empty() { "No results found" } else { "" }.into());
                            let rows = tracks.iter().map(|t| crate::ImportPreview {
                                title: t.title.as_str().into(), artist: t.artists.as_str().into(),
                                cover_slot: state.borrow_mut().register_cover(&t.cover_url),
                                origin: crate::track_origin(&t.id),
                            }).collect::<Vec<_>>();
                            settings.set_replacement_results(slint::ModelRc::new(slint::VecModel::from(rows)));
                            import.results = tracks;
                        }
                        _ => settings.set_replacement_status("Could not reach the Oryva catalog".into()),
                    }
                }
            }
        }
        let Some(job) = &import.job else { return };
        match job.try_recv() {
            Err(mpsc::TryRecvError::Empty) => (),
            Ok(ResultState::Cover(i, url)) => {
                let rows = settings.get_import_preview();
                if let Some(mut row) = rows.row_data(i) && row.cover_slot == 0 {
                    row.cover_slot = state.borrow_mut().register_cover(&url);
                    rows.set_row_data(i, row);
                }
            }
            Ok(ResultState::Preview(title, songs)) => {
                if settings.get_import_from_link() {
                    if songs.len() > 1 { settings.set_import_title(title.into()); }
                    let rows = songs.into_iter().map(|(title, artist, url)| crate::ImportPreview {
                        origin: Default::default(),
                        title: title.into(), artist: artist.into(), cover_slot: state.borrow_mut().register_cover(&url),
                    }).collect::<Vec<_>>();
                    settings.set_import_preview(slint::ModelRc::new(slint::VecModel::from(rows)));
                }
            }
            Ok(ResultState::Progress(message, done, total)) => {
                settings.set_import_fraction(done as f32 / total.max(1) as f32);
                settings.set_import_message(message.into());
            }
            Ok(ResultState::Partial(review, message)) => {
                reset(&settings, &mut import);
                preview(&settings, &mut state.borrow_mut(), &review);
                settings.set_import_message(message.into());
                settings.set_import_ready(true);
                settings.set_import_retry(true);
                import.review = Some(review);
            }
            Ok(ResultState::Saved(id, message, title, cover)) => {
                reset(&settings, &mut import);
                import.matches = Default::default();
                import.source = None;
                settings.set_import_complete(true);
                settings.set_import_title(title.into());
                settings.set_import_cover(state.borrow_mut().register_cover(&cover));
                settings.set_import_message(message.into());
                import.saved = Some(id);
            }
            Ok(ResultState::RetryFailed(review, error)) => {
                settings.set_import_ready(true);
                settings.set_import_busy(false);
                settings.set_import_message(error.into());
                import.review = Some(review);
                import.job = None;
            }
            Ok(ResultState::Review(review)) => {
                let also_like = settings.get_import_also_like();
                reset(&settings, &mut import);
                settings.set_import_also_like(also_like);
                if review.progress.csv {
                    settings.set_import_from_link(true);
                    ui.global::<crate::Shell>().set_settings_open(false);
                    ui.global::<crate::Auth>().set_message("".into());
                    ui.global::<crate::App>().set_creating_playlist(true);
                }
                preview(&settings, &mut state.borrow_mut(), &review);
                let choices = review.proposals.iter().map(|(index, proposal)| {
                    let track = &review.tracks[*index];
                    let seconds = (track.duration_ms / 1000.).round() as u64;
                    crate::ImportChoice {
                        original: proposal.original.rsplit_once(" — ").map_or(proposal.original.as_str(), |p| p.0).into(),
                        artist: proposal.original.rsplit_once(" — ").map_or("", |p| p.1).into(),
                        candidate: track.title.as_str().into(),
                        detail: format!("{} · {}:{:02}", track.artists, seconds / 60, seconds % 60).into(),
                        score: proposal.score as i32,
                        position: proposal.position as i32,
                        accepted: review.progress.accepted.contains(&(proposal.position, track.id.clone())),
                    }
                }).collect::<Vec<_>>();
                settings.set_import_choices(slint::ModelRc::new(slint::VecModel::from(choices)));
                settings.set_import_ready(true);
                let matched = review.tracks.len() - review.proposals.len();
                settings.set_import_exact(matched as i32);
                publish_missing(&settings, &review);
                update_count(&settings, &review);
                settings.set_import_message(if settings.get_import_from_link() {
                    review.summary(ui.global::<crate::Language>().get_selected() as usize).into()
                } else {
                    let title = crate::locale::imported_title(ui.global::<crate::Language>().get_selected() as usize,
                        review.source, &review.title).unwrap_or(&review.title);
                    format!("{title} · {matched}/{}", review.total).into()
                });
                import.review = Some(review);
            }
            other => {
                reset(&settings, &mut import);
                settings.set_import_message(match other {
                    Ok(ResultState::Done(message)) => message.into(),
                    _ => "Failed to import playlist".into(),
                });
            }
        }
    });
    timer
}

#[test]
fn retry_preserves_source_positions_and_skips_unavailable_rows() {
    let mut review = Review::matched("List".into(), 3, "spotify", false, vec![]);
    let mut rows = oryva_platform::integrations::yandex_import::playlist_rows(
        &[("Hidden".into(), "A".into()), ("Song".into(), "B".into())], None);
    rows[0].availability = Some(false);
    review.remember_source(rows);
    assert_eq!(review.progress.unavailable, 2);
    assert_eq!(review.progress.unmatched, 1);
    assert_eq!(review.progress.retry_rows[0].position, Some(1));
}

#[test]
fn import_cover_preserves_source_and_resume_identity() {
    for source in ["spotify", "apple", "youtube", "yandex-playlist", "deezer", "soundcloud", "element"] {
        let mut plan = ImportPlan { source, title: "Fixture".into(), ids: vec!["a".into()],
            lookup_only: false, yandex_likes: false, cover: String::new() };
        let identity = plan.pending_label();
        plan.cover = "https://i.scdn.co/test".into();
        assert_eq!(identity, plan.pending_label());
        assert_eq!(oryva_platform::account::playlist_source(&plan.tag()), Some(source));
        assert_eq!(oryva_platform::account::playlist_cover(&plan.tag()), Some(plan.cover.as_str()));
        assert!(oryva_platform::account::playlist_description(&plan.tag()).is_empty());
    }
}

#[test]
fn single_link_only_likes_the_selected_track() {
    let mut review = Review::matched("Example".into(), 1, "spotify", false, vec![Matched {
        position: 0,
        track: Track { id: "fixture".into(), ..Default::default() }, proposal: None,
    }]);
    assert!(review.single_link(true));
    assert!(!review.single_link(false));
    review.progress.csv = true;
    assert!(!review.single_link(true), "a one-track CSV still creates a playlist");
    review.progress.csv = false;
    review.save_single(|step| {
        assert!(matches!(step, Write::Like(track) if track.id == "fixture"));
        Ok(Checkpoint::default())
    }).unwrap();
    review.total = 5;
    assert!(!review.single_link(true));
}

#[test]
fn replacements_keep_source_order_and_the_footer_counts_only_saved_ids() {
    let track = |id: &str| Track { id: id.into(), ..Default::default() };
    let mut review = Review::matched("Test".into(), 5, "spotify", false,
        [(0, "a"), (2, "c"), (4, "e")].map(|(position, id)| Matched {
            position, track: track(id), proposal: None,
        }).to_vec());
    review.progress.replacements.insert(3, track("c"));
    review.progress.replacements.insert(1, track("b"));
    assert_eq!(review.selection(|_| true).0.len(), 4);
    review.apply_decisions(|_| true);
    assert_eq!(review.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c", "e"]);
    assert_eq!(review.progress.duplicates, 1);
}

#[test]
fn decisions_keep_source_order_and_rejected_duplicates_do_not_shadow_later_tracks() {
    let rows = ["a","b","c","b","c"].into_iter().enumerate().map(|(position, id)| Matched {
        position,
        track: Track { id: id.into(), ..Default::default() },
        proposal: matches!(position, 1 | 2).then(|| Proposal { position, original: id.into(), score: 60 }),
    }).collect();
    let mut review = Review::matched("Test".into(), 5, "spotify", false, rows);
    review.apply_decisions(|row| row == 1);
    assert_eq!((review.progress.exact, review.progress.review_count, review.progress.duplicates), (3,2,1));
    assert_eq!(review.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a", "c", "b"]);
}

#[test]
fn committed_batch_with_lost_reply_is_not_sent_twice() {
    let mut review = Review {
        title: "Test".into(), total: 100, source: "apple", yandex_likes: false,
        tracks: (0..100).map(|i| Track { id: i.to_string(), ..Default::default() }).collect(),
        progress: SaveProgress::default(), proposals: vec![],
    };
    let mut writes = 0;
    let mut stored = Vec::new();
    let mut server = |op| match op {
        Write::Begin(plan) => {
            assert!(plan.ids.starts_with(&stored));
            Ok(Checkpoint { id: "p".into(), added: stored.len(), ..Default::default() })
        }
        Write::Batch(_, offset, tracks) => {
            assert_eq!(offset, stored.len());
            writes += 1;
            stored.extend(tracks.into_iter().map(|t| t.id));
            Err(UNCONFIRMED)
        }
        Write::Finish(_, plan) => { assert_eq!(plan.ids, stored); Ok(Checkpoint::default()) }
        _ => panic!("unexpected write"),
    };
    assert_eq!(review.save(false, &mut server, |_| Ok(())), Err(UNCONFIRMED));
    let stale = review.save(false, |op| {
        assert!(matches!(op, Write::Begin(_)));
        Ok(Checkpoint { id: "p".into(), ..Default::default() })
    }, |_| Ok(()));
    assert_eq!(stale, Err(UNCONFIRMED));
    review.save(false, &mut server, |_| Ok(())).unwrap();
    assert_eq!(writes, 1);
}

#[test]
fn import_batch_recovery_preserves_prefix_and_limits_requests() {
    let mut review = Review {
        title: "Test".into(),
        tracks: (0..1069).map(|i| Track { id: i.to_string(), ..Default::default() }).collect(),
        total: 1069, source: "deezer", yandex_likes: false, progress: SaveProgress::default(), proposals: vec![],
    };
    let mut stored = Vec::new();
    let mut writes = 0;
    let mut server = |op| match op {
        Write::Begin(plan) => {
            assert_eq!(plan.lookup_only, !stored.is_empty());
            Ok(Checkpoint { id: "p".into(), added: stored.len(), ..Default::default() })
        }
        Write::Batch(id, offset, tracks) => {
            assert_eq!(offset, stored.len());
            assert_eq!(id, "p");
            writes += 1;
            let added = if writes == 2 { 37 } else { tracks.len() };
            stored.extend(tracks.into_iter().take(added).map(|t| t.id));
            if writes == 2 { Err("Timeout") } else { Ok(Checkpoint { added, ..Default::default() }) }
        }
        Write::Finish(_, plan) => {
            assert_eq!(stored, plan.ids);
            Ok(Checkpoint::default())
        }
        _ => panic!("unexpected write"),
    };
    assert_eq!(review.save(false, &mut server, |_| Ok(())), Err("Timeout"));
    review.save(false, &mut server, |_| Ok(())).unwrap();
    assert_eq!(writes, 12);
    assert_eq!(review.progress.added, 1069);
    assert!(review.progress.finished);
}

#[test]
fn cancellation_after_last_track_does_not_finalize_or_like() {
    let mut review = Review {
        title: "Test".into(), tracks: vec![Track { id: "1".into(), ..Default::default() }],
        total: 1, source: "yandex", yandex_likes: true, progress: SaveProgress::default(), proposals: vec![],
    };
    let result = review.save(true, |op| match op {
        Write::Begin(_) => Ok(Checkpoint { id: "pending".into(), ..Default::default() }),
        Write::Add(..) => Ok(Checkpoint::default()),
        _ => panic!("write after cancellation"),
    }, |done| if done == 1 { Err("Cancelled") } else { Ok(()) });
    assert_eq!(result, Err("Cancelled"));
    assert_eq!(review.progress.added, 1);
    assert!(!review.progress.finished);
}

#[test]
fn existing_import_skips_local_and_liked_tracks_and_retries_only_failures() {
    let track = |id: &str| Track { id: id.into(), ..Default::default() };
    let mut review = Review {
        title: "Test".into(), tracks: ["local:1", "liked", "a", "b", "b"].map(track).into(),
        total: 5, source: "yandex", yandex_likes: true, proposals: vec![],
        progress: SaveProgress { id: Some("existing".into()), added: 5, finished: true, ..Default::default() },
    };
    let mut attempts = Vec::new();
    assert_eq!(review.save(true, |op| match op {
        Write::ReadLikes => Ok(Checkpoint { tracks: vec![track("liked")], ..Default::default() }),
        Write::Like(t) => {
            attempts.push(t.id.clone());
            if t.id == "a" { Err("Failed") } else { Ok(Checkpoint::default()) }
        }
        _ => panic!("must not modify the existing playlist"),
    }, |_| Ok(())), Err("Failed"));
    assert_eq!(attempts, ["a", "b"]);
    review.save(true, |op| {
        assert!(matches!(op, Write::Like(t) if t.id == "a"));
        Ok(Checkpoint::default())
    }, |_| Ok(())).unwrap();
    assert_eq!(review.progress.liked, 2);
}

#[test]
fn import_resume_reconciles_ambiguous_add_and_retries_only_the_failed_like() {
    let mut review = Review {
        title: "Test".into(), tracks: vec![Track { id: "one".into(), ..Default::default() }],
        total: 1, source: "yandex", yandex_likes: true, progress: SaveProgress::default(), proposals: vec![],
    };
    assert_eq!(review.save(true, |op| match op {
        Write::Begin(_) => Ok(Checkpoint { id: "playlist".into(), ..Default::default() }),
        Write::Add(..) => Err("Timeout"),
        _ => panic!("unexpected write"),
    }, |_| Ok(())), Err("Timeout"));
    assert_eq!(review.save(false, |op| match op {
        Write::Begin(plan) if plan.lookup_only => Ok(Checkpoint { id: "playlist".into(), added: 1, ..Default::default() }),
        Write::Finish(_, _) | Write::ReadLikes => Ok(Checkpoint::default()),
        Write::Like(_) => Err("Rate limited"),
        _ => panic!("unexpected repeat"),
    }, |_| Ok(())), Err("Rate limited"));
    assert_eq!((review.progress.added, review.progress.liked), (1, 0));
    review.save(false, |op| {
        assert!(matches!(op, Write::Like(_)));
        Ok(Checkpoint::default())
    }, |_| Ok(())).unwrap();
    assert_eq!((review.progress.added, review.progress.liked), (1, 1));
}

#[test]
fn import_lost_create_reply_rechecks_the_same_operation_and_resumes_prefix() {
    let mut review = Review {
        title: "Test".into(), tracks: ["one","two"].map(|id| Track { id: id.into(), ..Default::default() }).into(),
        total: 2, source: "yandex", yandex_likes: true, progress: SaveProgress::default(), proposals: vec![],
    };
    let mut label = String::new();
    assert_eq!(review.save(false, |op| {
        let Write::Begin(plan) = op else { panic!("unexpected write") };
        assert!(!plan.lookup_only);
        label = plan.pending_label();
        let legacy = label.replacen("Oryva ", "\x4c\x61\x6e\x65 ", 1);
        assert_ne!(label, legacy);
        assert!(ImportPlan::matches_pending(&label, &legacy));
        assert!(!ImportPlan::matches_pending(&label, &format!("{legacy}x")));
        Err("Timeout")
    }, |_| Ok(())), Err("Timeout"));
    let mut added = Vec::new();
    review.save(false, |op| match op {
        Write::Begin(plan) => {
            assert!(plan.lookup_only);
            assert_eq!(plan.pending_label(), label);
            Ok(Checkpoint { id: "existing".into(), added: 1, ..Default::default() })
        }
        Write::Add(id, 1, track) if id == "existing" => { added.push(track.id); Ok(Checkpoint::default()) }
        Write::Finish(id, plan) if id == "existing" && plan.pending_label() == label => Ok(Checkpoint::default()),
        _ => panic!("unexpected repeated step"),
    }, |_| Ok(())).unwrap();
    assert_eq!(added, ["two"]);
    assert!(review.progress.finished);
}

#[test]
fn exportify_quotes_ids_and_artist_separators() {
    let text = "\u{feff}Artist Name(s),Track Name,Track URI\r\n\"A\\, B,C\",\"One \"\"Two\"\"\nThree\",spotify:track:12X\r\nbad,no,spotify:episode:xyz";
    let rows = parse(text).unwrap();
    assert_eq!(rows.len(), 1);
    let (title, artists) = rows[0].identity();
    assert_eq!(title, "One \"Two\"\nThree");
    assert_eq!(artists, ["A, B", "C"]);
    assert!(parse(&format!("{text}\n\"unterminated")).is_err());
    assert!(parse("artist,title\nx,y").is_err());
    let repeated = parse(&format!("{text}\r\nИсполнитель,Дубль,spotify:track:12X")).unwrap();
    assert_eq!(repeated.len(), 2);
    assert_eq!(repeated[1].position, Some(2));
}

#[test]
fn youtube_disconnect_never_adopts_another_clients_revision() {
    for (revision, fail_write) in [(7, false), (8, false), (7, true)] {
        let (tx, rx) = mpsc::channel();
        let account = std::thread::spawn(move || {
            let Command::ProviderSession { owner, request: ProviderRequest::Read(Provider::Youtube, 0), result }
                = rx.recv().unwrap() else { panic!("expected read") };
            assert_eq!(owner, "liner:fixture");
            let session = serde_json::from_value(serde_json::json!({"accessToken":""})).unwrap();
            result.send(Ok(ProviderSession { revision, session: Some(session) })).unwrap();
            if revision == 7 {
                let Command::ProviderSession { owner, request: ProviderRequest::DisconnectYoutube(7), result }
                    = rx.recv().unwrap() else { panic!("expected conditional disconnect") };
                assert_eq!(owner, "liner:fixture");
                result.send(if fail_write { Err("Account unavailable") }
                    else { Ok(ProviderSession { revision: 8, session: None }) }).unwrap();
            }
            assert!(rx.recv().is_err());
        });
        let result = disconnect_youtube(&tx, "liner:fixture", 7);
        drop(tx);
        account.join().unwrap();
        assert!(match (revision, fail_write) {
            (8, _) => matches!(result, Ok(YoutubeUpdate::Changed)),
            (_, true) => matches!(result, Err("Account unavailable")),
            _ => matches!(result, Ok(YoutubeUpdate::Disconnected)),
        });
    }
}

#[test]
fn yandex_check_never_launches_login_and_disconnect_uses_current_revision() {
    let (tx, rx) = mpsc::channel();
    let live = Arc::new(());
    let alive = Arc::downgrade(&live);
    let account = std::thread::spawn(move || {
        for expected in [0, 7, 8, 0, 0] {
            let Command::ProviderSession { owner, request: ProviderRequest::Read(Provider::Yandex, known), result }
                = rx.recv().unwrap() else { panic!("expected read") };
            assert_eq!(owner, "liner:fixture");
            assert_eq!(known, expected);
            result.send(Ok(ProviderSession { revision: 7, session: None })).unwrap();
        }
        let Command::ProviderSession { owner, request: ProviderRequest::SetYandex { revision, session: None }, result }
            = rx.recv().unwrap() else { panic!("expected unlink") };
        assert_eq!(owner, "liner:fixture");
        assert_eq!(revision, 7);
        result.send(Ok(ProviderSession { revision: 8, session: None })).unwrap();
    });
    let run = |action, known| yandex_account(&tx, "liner:fixture", action, known, &alive).unwrap();
    assert!(matches!(run(Action::Check, 0), Update::Account(7, None)));
    assert!(matches!(run(Action::Check, 7), Update::Unchanged));
    assert!(matches!(run(Action::Check, 8), Update::Unchanged));
    assert!(yandex_account(&tx, "liner:fixture", Action::Disconnect, 6, &alive).is_err());
    assert!(matches!(run(Action::Disconnect, 7), Update::Account(8, None)));
    account.join().unwrap();
}
