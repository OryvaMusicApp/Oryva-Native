use crate::{MainWindow, ProviderAccount, Settings, SettingsPage, State, account::Command};
use oryva_core::client_track::Track;
use oryva_platform::integrations::{Access, Provider, ProviderProfile, ProviderRequest, ProviderSession};
use slint::{ComponentHandle, Timer, TimerMode};
use std::{cell::RefCell, io::Read, rc::Rc, sync::{Arc, Weak, mpsc}, time::{Duration, Instant}};

const MAX_BYTES: u64 = 16 * 1024 * 1024;
const INVALID: &str = "Expected a track CSV from Exportify";

pub(crate) enum Write {
    FindYandex(Option<String>),
    ReadLikes,
    Begin(ImportPlan),
    Finish(String, ImportPlan),
    Reconcile(String, Box<Track>),
    Add(String, Box<Track>),
    Like(Box<Track>),
}

pub(crate) struct ImportPlan {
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
        if matches!(self.source, "yandex" | "spotify") {
            format!("\u{2063}lane-source:{}", self.source)
        } else {
            format!("\u{2063}oryva-source:{}", self.source)
        }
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
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            let access = Access::native_youtube(owner)?;
            let profile = access.profile(Provider::Youtube).unwrap_or_default();
            return Ok(YoutubeUpdate::Connected(access, profile, None));
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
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
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
                { crate::provider_window::spotify(&owner, action, &alive).map(|p| Update::Account(0, p)) }
                #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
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
                    self.revision = revision;
                    account.connected = profile.is_some();
                    let profile = profile.unwrap_or_default();
                    account.name = profile.name.into();
                    account.subtitle = profile.subtitle.into();
                    account.avatar = slint::Image::default();
                    self.avatar_slot = profile.avatar.as_deref().map_or(0, |url| state.register_cover(url) as usize);
                }
                Ok(Update::Unchanged) => {}
                Err(error) => account.message = error.into(),
            }
        } else if (visible || (!spotify && self.checked.is_none())) && self.checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(if spotify { 120 } else { 30 }))
            && !settings.get_import_busy() && !settings.get_import_ready() {
            self.start(state, &mut account, spotify, Action::Check);
        } else if visible && self.avatar_slot > 0 {
            let image = state.cover_image(crate::cover_key(self.avatar_slot - 1, ui.window().scale_factor(), 64.0, 14.0));
            if image.size().width == 0 { return; }
            self.avatar_slot = 0;
            account.avatar = image;
        } else { return; }
        if spotify { settings.set_spotify_account(account); } else { settings.set_yandex_account(account); }
    }
}

// Keep just the current CSV row. Exportify supports escaped quotes, quoted
// line breaks and backslash-escaped commas within individual artist names.
fn parse(text: &str) -> Result<Vec<(String, String)>, &'static str> {
    let mut chars = text.trim_start_matches('\u{feff}').chars().peekable();
    let mut columns = None;
    let mut tracks = Vec::new();
    let mut ids = std::collections::HashSet::new();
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
        let Some((uri, title, artists)) = columns else {
            let index = |name| {
                row.iter()
                    .position(|v| v.trim().eq_ignore_ascii_case(name))
                    .ok_or(INVALID)
            };
            columns = Some((
                index("track uri")?,
                index("track name")?,
                index("artist name(s)")?,
            ));
            continue;
        };
        let get = |i: usize| row.get(i).map_or("", |v| v.trim());
        let Some(id) = get(uri).strip_prefix("spotify:track:") else {
            continue;
        };
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        let mut artist = String::new();
        for ch in get(artists).chars() {
            if ch == ',' {
                if artist.ends_with('\\') {
                    artist.pop();
                } else if !artist.trim().is_empty() {
                    break;
                } else {
                    continue;
                }
            }
            artist.push(ch);
        }
        if !get(title).is_empty() && !artist.trim().is_empty() && ids.insert(id.to_owned()) {
            if tracks.len() >= 10_000 || get(title).len() > 1024 || artist.len() > 1024 {
                return Err("CSV is too large");
            }
            tracks.push((get(title).into(), artist.trim().into()));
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
    yandex: bool,
    progress: SaveProgress,
}
#[derive(Default)]
struct SaveProgress {
    id: Option<String>,
    create_attempted: bool,
    finished: bool,
    uncertain: bool,
    added: usize,
    liked: usize,
    missing: Option<Vec<Track>>,
    also_like: Option<bool>,
}

impl Review {
    fn save(&mut self, also_like: bool, mut write: impl FnMut(Write) -> Result<Checkpoint, &'static str>,
            mut progress: impl FnMut(usize) -> Result<(), &'static str>) -> Result<(), &'static str> {
        let p = &mut self.progress;
        let plan = |lookup_only| ImportPlan {
            title: self.title.clone(),
            ids: self.tracks.iter().map(|t| t.id.clone()).collect(),
            source: if self.yandex { "yandex" } else { "spotify" },
            yandex_likes: self.yandex,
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
            let track = Box::new(self.tracks[p.added].clone());
            let step = if p.uncertain { Write::Reconcile(id.clone(), track) }
                else { Write::Add(id.clone(), track) };
            p.uncertain = true;
            write(step)?;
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
enum ResultState {
    Progress(String),
    Review(Review),
    Partial(Review, String),
    Saved(String, String),
    Done(String),
}
#[derive(Default)]
struct Import {
    owner: Option<String>,
    job: Option<mpsc::Receiver<ResultState>>,
    review: Option<Review>,
    saved: Option<String>,
}

fn pick() -> Result<Option<(String, String)>, &'static str> {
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
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    Err("File picker unavailable")
}

fn reset(settings: &Settings, import: &mut Import) {
    import.job = None;
    import.review = None;
    import.saved = None;
    settings.set_import_retry(false);
    settings.set_import_open(false);
    settings.set_import_busy(false);
    settings.set_import_saving(false);
    settings.set_import_ready(false);
    settings.set_import_message("".into());
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    let current = Rc::new(RefCell::new(Import::default()));
    let settings = ui.global::<Settings>();
    settings.on_cancel_import({
        let weak = ui.as_weak();
        let current = current.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                let settings = ui.global::<Settings>();
                if !settings.get_import_saving() {
                    reset(&settings, &mut current.borrow_mut());
                }
            }
        }
    });
    settings.on_import_tracks({
        let weak = ui.as_weak();
        let current = current.clone();
        let state = state.clone();
        move |yandex| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            if settings.get_import_busy() {
                return;
            }
            let mut import = current.borrow_mut();
            reset(&settings, &mut import);
            let state = state.borrow();
            import.owner = state.desktop.account_owner().map(str::to_owned);
            let account = state.account_commands.clone().zip(import.owner.clone());
            let existing = settings.get_yandex_import_id();
            let existing = (!existing.is_empty()).then(|| existing.to_string());
            let catalog = state.catalog.clone().filter(|_| import.owner.is_some());
            let (send, receive) = mpsc::sync_channel(2);
            import.job = Some(receive);
            settings.set_import_busy(true);
            settings.set_import_yandex(yandex);
            settings.set_import_message(
                if yandex {
                    "Reading liked tracks from Yandex Music…"
                } else {
                    "Exportify CSV"
                }
                .into(),
            );
            let locale = ui.global::<crate::Language>().get_selected() as usize;
            let _ = std::thread::Builder::new()
                .name("oryva-match-import".into())
                .spawn(move || {
                    let result = (|| {
                        let (title, songs) = if yandex {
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
                                    tracks: found.tracks, total, yandex: true,
                                    progress: SaveProgress { id: Some(found.id), added: total, finished: true,
                                        also_like: Some(true), ..Default::default() },
                                });
                            }
                            let access = session(&commands, &owner, ProviderRequest::Read(Provider::Yandex, 0))?
                                .session.filter(Access::active).ok_or("Not signed in")?;
                            let (total, songs) = access.yandex_likes(|| {
                                matches!(
                                    send.try_send(ResultState::Progress(
                                        "Reading liked tracks from Yandex Music…".into()
                                    )),
                                    Err(mpsc::TrySendError::Disconnected(_))
                                )
                            })?;
                            let catalog = catalog.as_ref().ok_or("Could not reach the Oryva catalog")?;
                            let tracks = oryva_platform::integrations::yandex_import::match_songs(
                                catalog, &songs, |done, count| {
                                    let label = crate::locale::lookup(locale, "Matching tracks in Oryva: {done} of {total}")
                                        .replace("{done}", &done.to_string()).replace("{total}", &count.to_string());
                                    !matches!(send.try_send(ResultState::Progress(label)), Err(mpsc::TrySendError::Disconnected(_)))
                                })?;
                            if tracks.is_empty() { return Err("No matching tracks found"); }
                            return Ok(Review {
                                title: "Music from Yandex".to_owned(), total, tracks,
                                yandex: true, progress: SaveProgress::default(),
                            });
                        } else {
                            let Some((title, text)) = pick()? else {
                                return Err("");
                            };
                            (title, parse(&text)?)
                        };
                        let catalog =
                            catalog.ok_or("Sign in to your Oryva account to import tracks.")?;
                        let total = songs.len();
                        let mut tracks = Vec::new();
                        let mut matched = std::collections::HashSet::new();
                        let mut errors = 0;
                        for (i, (song, artist)) in songs.into_iter().enumerate() {
                            if let Err(mpsc::TrySendError::Disconnected(_)) = send
                                .try_send(ResultState::Progress(crate::locale::lookup(locale, "Matching tracks in Oryva: {done} of {total}")
                                    .replace("{done}", &i.to_string()).replace("{total}", &total.to_string())))
                            {
                                return Err("");
                            }
                            match catalog.chart_track(&song, &artist) {
                                Ok(found) => {
                                    errors = 0;
                                    tracks.extend(found.filter(|t| matched.insert(t.id.clone())));
                                }
                                Err(_) => {
                                    errors += 1;
                                    if errors >= 3 {
                                        return Err("Could not reach the Oryva catalog");
                                    }
                                }
                            }
                        }
                        if tracks.is_empty() {
                            return Err("No matching tracks found");
                        }
                        Ok(Review {
                            progress: SaveProgress::default(),
                            title,
                            total,
                            tracks,
                            yandex,
                        })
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
            let state = state.borrow();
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
            let also_like = review.yandex && state.desktop.player.preferences.yandex_also_like;
            let (send, receive) = mpsc::sync_channel(2);
            import.job = Some(receive);
            settings.set_import_busy(true);
            settings.set_import_saving(true);
            settings.set_import_ready(false);
            let locale = ui.global::<crate::Language>().get_selected() as usize;
            let _ = std::thread::Builder::new()
                .name("oryva-save-import".into())
                .spawn(move || {
                    // Yield the account worker between tracks for playback and logout.
                    let write = |step| {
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
                    let result = review.save(also_like, write, |saved| {
                        let label = crate::locale::lookup(locale, "Saving tracks…");
                        match send.try_send(ResultState::Progress(format!("{label} {saved}/{total} · {}%", saved * 100 / total))) {
                            Err(mpsc::TrySendError::Disconnected(_)) => Err("Cancelled"),
                            _ => Ok(()),
                        }
                    });
                    let _ = commands.send(Command::Sync);
                    let p = &review.progress;
                    let mut message = crate::locale::lookup(locale, "Added to playlist: {added}. No match: {skipped}.")
                        .replace("{added}", &p.added.to_string()).replace("{skipped}", &(review.total - total).to_string());
                    if p.also_like == Some(true) {
                        message.push(' ');
                        message.push_str(&crate::locale::lookup(locale, "Added to Liked Songs: {added}. Failed: {failed}.")
                            .replace("{added}", &p.liked.to_string()).replace("{failed}", &p.missing.as_ref().map_or(p.added, Vec::len).to_string()));
                    }
                    let outcome = match (result, p.id.clone()) {
                        (Ok(()), Some(id)) => ResultState::Saved(id, message),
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
            let revision = shared.borrow().as_ref().filter(|(id, _)| id == &owner).map(|(_, r)| *r);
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
    let mut native_youtube = false;
    let mut youtube_avatar_slot = 0;
    let mut youtube_avatar_loaded = false;
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let current_owner = state.borrow().desktop.account_owner().map(str::to_owned);
        if owner != current_owner {
            generation.set(generation.get().wrapping_add(1));
            shared.borrow_mut().take();
            library.borrow_mut().take();
            native_youtube = false;
            owner = current_owner;
            checked_youtube = None;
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
                    clear_youtube(&ui, &mut state);
                    settings.set_youtube_connected(true);
                    settings.set_youtube_name(profile.name.into());
                    settings.set_youtube_subtitle(profile.subtitle.into());
                    youtube_avatar_slot = profile.avatar.as_deref().map_or(0, |url| state.register_cover(url));
                    youtube_avatar_loaded = false;
                    settings.set_youtube_avatar(slint::Image::default());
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
            } else if let Ok(result) = rx.try_recv() {
                job.take();
                match result {
                    Ok(playlists) => {
                        state.youtube_playlists = playlists.into_iter().map(|(id, title)| {
                            crate::collections::row(crate::collections::PLAYLIST, &id, &title, "YouTube", "")
                        }).collect();
                        crate::collections::library_rows(&ui, &state);
                    }
                    Err(error) => settings.set_provider_message(error.into()),
                }
            }
        }
        drop(job);
        if settings.get_provider_ready() {
            let mut state = state.borrow_mut();
            yandex.borrow_mut().tick(&ui, &mut state, SettingsPage::Yandex);
            spotify.borrow_mut().tick(&ui, &mut state, SettingsPage::Spotify);
        }
        // Restore on login, then check revisions without reloading unchanged libraries.
        // Local Google grants are refreshed through the vault, never the TV endpoint.
        let due = if native {
            state.borrow().desktop.youtube.as_ref().is_none_or(|a| a.refresh_due())
        } else { true };
        if owner.is_some() && due && settings.get_provider_ready()
            && !settings.get_youtube_busy() && !settings.get_provider_busy()
            && checked_youtube.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
            checked_youtube = Some(Instant::now());
            settings.invoke_youtube_restore();
        }
        if owner.is_some() && ui.global::<crate::Shell>().get_settings_open() {
            let mut state = state.borrow_mut();
            let scale = ui.window().scale_factor();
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
            && !settings.get_youtube_connected()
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
            import.owner = state.borrow().desktop.account_owner().map(str::to_owned);
        }
        if let Some(id) = &import.saved {
            settings.set_import_open(state.borrow().playlists.iter().any(|p| &p.id == id));
        }
        let Some(job) = &import.job else { return };
        match job.try_recv() {
            Err(mpsc::TryRecvError::Empty) => (),
            Ok(ResultState::Progress(message)) => settings.set_import_message(message.into()),
            Ok(ResultState::Partial(review, message)) => {
                reset(&settings, &mut import);
                settings.set_import_message(message.into());
                settings.set_import_ready(true);
                settings.set_import_retry(true);
                import.review = Some(review);
            }
            Ok(ResultState::Saved(id, message)) => {
                reset(&settings, &mut import);
                settings.set_import_message(message.into());
                import.saved = Some(id);
            }
            Ok(ResultState::Review(review)) => {
                reset(&settings, &mut import);
                settings.set_import_ready(true);
                settings.set_import_message(
                    format!(
                        "{} · {}/{} matched",
                        review.title,
                        review.tracks.len(),
                        review.total
                    )
                    .into(),
                );
                import.review = Some(review);
            }
            other => {
                reset(&settings, &mut import);
                settings.set_import_message(match other {
                    Ok(ResultState::Done(message)) => message.into(),
                    _ => "Import failed".into(),
                });
            }
        }
    });
    timer
}

#[test]
fn existing_import_skips_local_and_liked_tracks_and_retries_only_failures() {
    let track = |id: &str| Track { id: id.into(), ..Default::default() };
    let mut review = Review {
        title: "Test".into(), tracks: ["local:1", "liked", "a", "b", "b"].map(track).into(),
        total: 5, yandex: true,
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
        total: 1, yandex: true, progress: SaveProgress::default(),
    };
    assert_eq!(review.save(true, |op| match op {
        Write::Begin(_) => Ok(Checkpoint { id: "playlist".into(), ..Default::default() }),
        Write::Add(_, _) => Err("Timeout"),
        _ => panic!("unexpected write"),
    }, |_| Ok(())), Err("Timeout"));
    assert_eq!(review.save(false, |op| match op {
        Write::Reconcile(id, _) if id == "playlist" => Ok(Checkpoint::default()),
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
        total: 2, yandex: true, progress: SaveProgress::default(),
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
        Write::Add(id, track) if id == "existing" => { added.push(track.id); Ok(Checkpoint::default()) }
        Write::Finish(id, plan) if id == "existing" && plan.pending_label() == label => Ok(Checkpoint::default()),
        _ => panic!("unexpected repeated step"),
    }, |_| Ok(())).unwrap();
    assert_eq!(added, ["two"]);
    assert!(review.progress.finished);
}

#[test]
fn exportify_quotes_ids_and_artist_separators() {
    let text = "\u{feff}Artist Name(s),Track Name,Track URI\r\n\"A\\, B,C\",\"One \"\"Two\"\"\nThree\",spotify:track:12X\r\nbad,no,spotify:episode:xyz";
    assert_eq!(
        parse(text).unwrap(),
        [("One \"Two\"\nThree".to_owned(), "A, B".to_owned())]
    );
    assert!(parse(&format!("{text}\n\"unterminated")).is_err());
    assert!(parse("artist,title\nx,y").is_err());
    assert_eq!(parse(&format!("{text}\r\nИсполнитель,Дубль,spotify:track:12X")).unwrap().len(), 1);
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
