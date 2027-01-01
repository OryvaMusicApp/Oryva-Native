use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        OnceLock,
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

use oryva_core::player_state::{AudioQuality, DefaultPlaybackContext, Preferences, ShortcutBinding};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel, platform::Key};

use crate::{
    App, MainWindow, IntegrationOption as OptionId, IntegrationRow, SettingEntry, SettingId, Settings, SettingsGroup, SettingsPage, SettingsTab,
    ShortcutAction, ShortcutEntry, ShortcutRow, ShortcutScope, State, Theme,
};

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
pub(super) fn update(ui: &MainWindow, background: bool) {
    let settings = ui.global::<Settings>();
    if settings.get_update_busy() { return; }
    let installed = settings.get_version().trim_start_matches('v').to_owned();
    #[cfg(target_os = "android")]
    if installed.split('.').count() != 3 {
        if !background { settings.set_about_message("Updates are unavailable for this Android package.".into()); }
        return;
    }
    #[cfg(windows)]
    if oryva_platform::portable_data().is_some() {
        if !background { settings.set_about_message("Use the portable ZIP and keep your data directory.".into()); }
        return;
    }
    let approved = settings.get_update_version().to_string();
    settings.set_update_busy(true);
    settings.set_up_to_date(false);
    if !background {
        settings.set_about_message("Checking for updates…".into());
    }
    let weak = ui.as_weak();
    let worker = std::thread::Builder::new().name("oryva-update".into()).spawn(move || {
        let result = oryva_platform::updates::check(&installed).and_then(|offer| {
            let Some(offer) = offer else { return Ok((None, false)); };
            let dir = crate::desktop::profile_dir().map_err(|_| "missing profile")?.join("updates");
            let path = offer.download(dir)?;
            if background || approved != offer.version { return Ok((Some(offer), false)); }
            #[cfg(target_os = "windows")]
            std::process::Command::new(&path).spawn()?;
            #[cfg(target_os = "macos")]
            if !std::process::Command::new("open").arg(&path).status()?.success() {
                return Err("cannot open disk image".into());
            }
            #[cfg(target_os = "linux")]
            {
                let appimage = path.extension().is_some_and(|ext| ext == "AppImage");
                let target = if appimage { path.parent().unwrap() } else { &path };
                if !std::process::Command::new("xdg-open").arg(target).status()?.success() {
                    return Err("cannot open package".into());
                }
            }
            #[cfg(target_os = "android")]
            let _ = path;
            Ok((None, true))
        });
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let settings = ui.global::<Settings>();
            settings.set_update_busy(false);
            match &result {
                Err(error) if oryva_platform::updates::connection_failed(error.as_ref()) =>
                    crate::connection_issue(&ui, crate::NetworkIssue::Updates),
                Ok(_) => crate::connection_restored(&ui, crate::NetworkIssue::Updates),
                _ => {}
            }
            if background && result.is_err() { return; }
            settings.set_update_version("".into());
            let message = match result {
                Err(_) => "Could not check or install the update. Please retry.",
                Ok((None, false)) => {
                    settings.set_up_to_date(true);
                    ""
                }
                Ok((Some(offer), false)) => {
                    settings.set_update_version(offer.version.into());
                    ""
                }
                #[cfg(target_os = "android")]
                Ok((_, true)) if !crate::android_media::install_update() => "Allow Oryva to install updates and retry.",
                Ok((_, true)) => "Download verified. Finish installation outside Oryva.",
            };
            settings.set_about_message(message.into());
        });
    });
    if worker.is_err() {
        settings.set_update_busy(false);
        if !background { settings.set_about_message("Could not start the update check.".into()); }
    }
}

// Keep Slint repeaters alive during toggles, but rebuild after filtering or reordering.
pub(super) fn sync_switches<T: Clone + PartialEq + 'static, K: PartialEq>(
    current: ModelRc<T>, rows: Vec<T>, key: impl Fn(&T) -> K,
) -> ModelRc<T> {
    if current.row_count() != rows.len() || rows.iter().enumerate().any(|(i, row)| {
        current.row_data(i).is_none_or(|old| key(&old) != key(row))
    }) {
        return model(rows);
    }
    for (i, row) in rows.into_iter().enumerate() {
        if current.row_data(i).as_ref() != Some(&row) {
            current.set_row_data(i, row);
        }
    }
    current
}

fn distribution_name(release: &str) -> Option<String> {
    ["NAME=", "PRETTY_NAME="].iter().find_map(|key| {
        let value = release.lines().find_map(|line| line.strip_prefix(key))?
            .trim().trim_matches(['"', '\'']).trim();
        if value.is_empty() || value.chars().any(char::is_control) { return None; }
        Some(format!("PC ({})", value.chars().take(35).collect::<String>()))
    })
}

pub(super) struct ConnectDevice {
    pub name: &'static str,
    pub kind: &'static str,
}

fn connect_device_for(os: &str) -> ConnectDevice {
    static LINUX_NAME: OnceLock<String> = OnceLock::new();
    let name = match os {
        "android" => return ConnectDevice { name: "Android", kind: "phone" },
        "windows" => "PC (Windows)",
        "macos" => "Mac",
        "linux" => LINUX_NAME.get_or_init(|| {
            ["/etc/os-release", "/usr/lib/os-release"].into_iter()
                .find_map(|path| distribution_name(&std::fs::read_to_string(path).ok()?))
                .unwrap_or_else(|| "PC (Linux)".into())
        }).as_str(),
        _ => "Oryva",
    };
    ConnectDevice { name, kind: "desktop" }
}

pub(super) fn connect_device() -> ConnectDevice {
    connect_device_for(std::env::consts::OS)
}

// Only the display label, never a serial number or hardware identifier.
fn account_model() -> String {
    #[cfg(target_os = "android")]
    let name = crate::android_media::device_model().unwrap_or_default();
    #[cfg(target_os = "linux")]
    let name = {
        let field = |key: &str| std::fs::read_to_string(format!("/sys/class/dmi/id/{key}")).ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !matches!(s.to_ascii_lowercase().as_str(), "" | "none" | "default string"
                | "system product name" | "system manufacturer" | "to be filled by o.e.m."));
        let model = field("product_name").or_else(|| field("board_name")).unwrap_or_default();
        match field("sys_vendor") {
            Some(brand) if !model.is_empty() && !model.to_lowercase().starts_with(&brand.to_lowercase()) =>
                format!("{brand} {model}"),
            _ => model,
        }
    };
    #[cfg(target_os = "macos")]
    let name = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "hw.model"])
        .output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    #[cfg(target_os = "windows")]
    let name = {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("reg.exe").creation_flags(0x08000000)
            .args(["query", r"HKLM\HARDWARE\DESCRIPTION\System\BIOS", "/v", "SystemProductName"])
            .output().ok().filter(|o| o.status.success()).and_then(|o| String::from_utf8_lossy(&o.stdout)
                .split_once("REG_SZ").map(|(_, model)| model.trim().to_owned())).unwrap_or_default()
    };
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "windows", target_os = "macos")))]
    let name = String::new();
    name.trim().chars().filter(|c| !c.is_control()).take(64).collect()
}

#[test]
fn android_connect_identifies_as_a_phone_without_linux_distribution_detection() {
    let device = connect_device_for("android");
    assert_eq!((device.name, device.kind), ("Android", "phone"));
    for os in ["linux", "macos", "windows"] {
        assert_eq!(connect_device_for(os).kind, "desktop");
    }
}

#[test]
fn linux_connect_name_prefers_short_distro_and_handles_missing_fields() {
    assert_eq!(distribution_name("PRETTY_NAME=\"Fedora Linux 43\"\nNAME=\"Fedora Linux\"").as_deref(), Some("PC (Fedora Linux)"));
    assert_eq!(distribution_name("NAME=''\nPRETTY_NAME='Test Linux'").as_deref(), Some("PC (Test Linux)"));
    assert_eq!(distribution_name("ID=test"), None);
}

fn integration_rows(settings: &Settings, prefs: &Preferences, query: &str) {
    let d = &prefs.discord;
    let sync_rows = |current, rows| sync_switches(current, rows, |row: &IntegrationRow| row.option);
    let rows = |entries: &[(OptionId, &str, &str, bool)]| entries.iter()
        .filter(|(_, title, description, _)| query.is_empty() || matches(query, &[title, description])
            || crate::locale::matches(title, query) || crate::locale::matches(description, query))
        .map(|&(option, title, description, checked)| IntegrationRow {
            option, title: title.into(), description: description.into(), checked,
        }).collect::<Vec<_>>();
    settings.set_youtube_rows(sync_rows(settings.get_youtube_rows(), rows(&[
        (OptionId::AccountPlayback, "Play through your account", "Request YouTube audio with your signed-in account so streams are not blocked.", prefs.youtube_account_playback),
        (OptionId::Prompt, "Ask to sign in", "Show the sign-in card when YouTube blocks playback instead of skipping the track.", prefs.youtube_prompt),
        (OptionId::SyncLibrary, "Sync library", "Show playlists from your YouTube account in the library next to Oryva playlists.", prefs.youtube_library),
    ])));
    settings.set_youtube_account_rows(sync_rows(settings.get_youtube_account_rows(), rows(&[
        (OptionId::LogoutYoutube, "Sign out with Oryva", "Sign out of YouTube when you sign out of Oryva.", prefs.logout_youtube),
    ])));
    settings.set_discord_display(sync_rows(settings.get_discord_display(), rows(&[
        (OptionId::Format, "Status Format", "Choose what appears in Discord's 'Listening to...' status header.", false),
        (OptionId::Timeline, "Playback Timeline", "Display interactive progress bar with elapsed and remaining track time.", d.timeline),
        (OptionId::Artwork, "Track Artwork", "Show track or album cover in the Discord activity card.", d.artwork),
        (OptionId::ArtistBadge, "Artist Photo Badge", "Display the artist photo in a small circular badge on the bottom corner.", d.artist_badge),
        (OptionId::Paused, "Show when Paused", "Keep status visible on Discord with a paused indicator when music is paused.", d.paused),
    ])));
    settings.set_discord_buttons(sync_rows(settings.get_discord_buttons(), rows(&[
        (OptionId::ListenButton, "'Listen on Oryva' Button", "Add an interactive button linking to the song on Oryva.", d.listen_button),
        (OptionId::DownloadButton, "'Get Oryva' Button", "Add a button inviting people to the Oryva Discord server.", d.download_button),
    ])));
    settings.set_show_presence(query.is_empty() || crate::locale::matches("Discord Rich Presence", query));
    settings.set_presence(d.enabled && settings.get_presence_available());
    settings.set_discord_format(i32::from(d.format.min(4)));
    settings.set_also_like(prefs.yandex_also_like);
    settings.set_sync_theme(prefs.sync_theme);
    settings.set_connect_audio(sync_rows(settings.get_connect_audio(), [
        (OptionId::SyncLanguage, "Sync interface language", prefs.sync_language),
        (OptionId::SyncQuality, "Sync playback quality", prefs.sync_quality),
        (OptionId::SyncMix, "Sync normalization, mono and balance", prefs.sync_mix),
        (OptionId::SyncCrossfade, "Sync crossfade", prefs.sync_crossfade),
        (OptionId::SyncEffects, "Sync equalizer and reverb", prefs.sync_effects),
    ].into_iter().map(|(option, title, checked)| IntegrationRow {
        option, title: title.into(), checked, ..Default::default()
    }).collect()));
    settings.set_device_name(if prefs.device_name.is_empty() {
        connect_device().name
    } else { &prefs.device_name }.into());
    settings.set_download_likes(prefs.download_likes);
    settings.set_logout_downloads(prefs.logout_downloads as i32);
    settings.set_logout_youtube(prefs.logout_youtube);
    settings.set_download_limit(match prefs.download_limit_gb { n @ (2 | 5 | 20 | 255) => n.into(), _ => 5 });
}

fn change_options(ui: &MainWindow, state: &mut State, change: impl FnOnce(&mut Preferences)) {
    let settings = ui.global::<Settings>();
    let prefs = &mut state.desktop.player.preferences;
    change(prefs);
    integration_rows(&settings, prefs, &settings.get_query().trim().to_lowercase());
    state.save_playback_preferences(ui);
}

const GROUPS: &[(&str, &[SettingsPage])] = &[
    (
        "Player",
        &[
            SettingsPage::Playback,
            SettingsPage::Audio,
            SettingsPage::Shortcuts,
        ],
    ),
    (
        "Interface",
        &[SettingsPage::Appearance, SettingsPage::Overlay],
    ),
    (
        "Integrations",
        &[
            SettingsPage::Youtube,
            SettingsPage::Yandex,
            SettingsPage::Spotify,
            SettingsPage::Element,
            SettingsPage::Connect,
            SettingsPage::Discord,
        ],
    ),
    (
        "Application",
        &[
            SettingsPage::Profile,
            SettingsPage::Account,
            SettingsPage::Storage,
            SettingsPage::About,
        ],
    ),
];

// Keep the renderer and preference IDs stable; only the popup follows AppearanceTab.
const THEME_ORDER: [i32; 11] = [10, 9, 8, 1, 0, 2, 3, 4, 5, 6, 7];
const THEMES: &[(&str, &str)] = &[
    ("amoled", "AMOLED"),
    ("dark", "Dark"),
    ("violet", "Violet"),
    ("ocean", "Ocean"),
    ("ruby", "Ruby"),
    ("amber", "Amber"),
    ("coffee", "Coffee"),
    ("spotify", "Spotify"),
    ("light", "Light"),
    ("system", "System"),
    ("custom", "Custom"),
];

type Entry = (SettingId, &'static str, &'static str, &'static str);

pub(super) fn theme_index(preset: &str) -> Option<i32> {
    THEMES.iter().position(|(id, _)| *id == preset).map(|n| n as i32)
}

const AUDIO: &[Entry] = &[
    (SettingId::Normalize, "Volume normalization", "Even out volume between tracks.", "нормализация громкости quiet normal loud тихий обычный громкий"),
    (SettingId::Mono, "Mono audio", "Combine the left and right channels.", "моно-аудио"),
    (SettingId::Balance, "Channel balance", "", "баланс каналов"),
    (SettingId::Crossfade, "Crossfade", "Fade out the current track as the next one starts.", "плавный переход кроссфейд затухание"),
    (SettingId::Output, "Audio output device", "Choose where to play music.", "аудиоустройство источник вывода звука"),
];

const PLAYBACK: &[Entry] = &[
    (SettingId::Exclusions, "Hidden from recommendations", "Tracks and artists you asked us not to recommend.", "исключения скрыто"),
    (
        SettingId::Autoplay,
        "Autoplay similar tracks",
        "Automatically add similar songs when your queue ends.",
        "",
    ),
    #[cfg(target_os = "android")]
    (
        SettingId::TrackClick,
        "Double-click on track",
        "Choose what happens when you double-click a song card.",
        "",
    ),
    (
        SettingId::Resume,
        "Default playback context",
        "Restore your last queue on startup or start empty.",
        "",
    ),
    (
        SettingId::PauseOnDeviceChange,
        "Pause on device change",
        "Automatically pause playback when the audio output device changes.",
        "",
    ),
    #[cfg(any(target_os = "linux", windows))]
    (
        SettingId::CloseToTray,
        "Minimize to tray on close",
        "Keep playing in the background when the system tray is available.",
        "трей фон закрытие tray background appindicator gnome",
    ),
];

const APPEARANCE: &[Entry] = &[
    (
        SettingId::Language,
        "Language",
        "Select the interface language",
        "",
    ),
    (
        SettingId::Theme,
        "Theme",
        "Choose the overall appearance of the app.",
        "тема оформление color palette",
    ),
    (
        SettingId::CustomColor,
        "Theme color",
        "Pick a color. Oryva softens it and adapts the rest of the palette.",
        "custom color hex цвет",
    ),
    (
        SettingId::Liked,
        "Liked Songs",
        "",
        "любимые треки нравится",
    ),
    (
        SettingId::Cached,
        "Cached songs",
        "",
        "кэш кэшированные треки cache",
    ),
    (
        SettingId::Local,
        "On this device",
        "",
        "на этом устройстве my tracks",
    ),
    (
        SettingId::RememberCategory,
        "Remember library category",
        "Keep the selected category when you leave and return to Library.",
        "запоминать раздел медиатека",
    ),
    (
        SettingId::RememberLayout,
        "Remember grid or list layout",
        "Keep tiles or list view when you leave and return to Library.",
        "запоминать вид медиатека",
    ),
];

const OVERLAY: &[Entry] = &[
    (
        SettingId::OverlayEnabled,
        "Enable overlay",
        "Show a floating miniature player above other windows.",
        "показать оверлей",
    ),
    (
        SettingId::OverlayPosition,
        "Position",
        "Choose where the overlay appears on your desktop.",
        "позиция left center right",
    ),
    (
        SettingId::OverlayRemember,
        "Remember position",
        "Reopen the mini player where you dragged it.",
        "сохранить место положение",
    ),
    (
        SettingId::OverlayGlobal,
        "Global shortcut",
        "Toggle the desktop overlay from any application across the system.",
        "горячая клавиша",
    ),
    (
        SettingId::OverlayAutoShow,
        "Auto-show on minimize",
        "Automatically show the overlay when Oryva is minimized.",
        "свернуть",
    ),
    (
        SettingId::OverlayTopmost,
        "Always on top",
        "Keep the overlay floating above other windows.",
        "поверх окон",
    ),
];

const STORAGE: &[Entry] = &[
    (
        SettingId::LocalFiles,
        "My tracks",
        "Browse music imported on this device.",
        "локальная музыка",
    ),
    (
        SettingId::AudioCache,
        "Audio cache",
        "Cached streams can be replayed without downloading again.",
        "cached offline кэш кеш очистить",
    ),
    (
        SettingId::CacheLimit,
        "Maximum cache size",
        "Older cached files are removed first.",
        "cache limit unlimited лимит хранилища без ограничений",
    ),
];

struct Shortcut {
    action: ShortcutAction,
    id: &'static str,
    title: &'static str,
    description: &'static str,
    key: DefaultKey,
    modifiers: i32,
}

use ShortcutAction as Action;
const CONTROL: i32 = 1;
const ALT: i32 = 2;
const SHIFT: i32 = 4;
const META: i32 = 8;
const SEARCH_MODIFIER: i32 = if cfg!(target_os = "macos") {
    META
} else {
    CONTROL
};

enum DefaultKey {
    Unassigned,
    Text(char),
    Special(Key),
}

use DefaultKey::{Special, Text};

const fn shortcut(
    action: Action,
    id: &'static str,
    title: &'static str,
    description: &'static str,
    key: DefaultKey,
    modifiers: i32,
) -> Shortcut {
    Shortcut {
        action,
        id,
        title,
        description,
        key,
        modifiers,
    }
}

const PLAY_PAUSE: Shortcut = shortcut(
    Action::PlayPause,
    "playPause",
    "Play / Pause",
    "Toggle audio playback.",
    Text(' '),
    0,
);
const SEARCH: Shortcut = shortcut(
    Action::Search,
    "search",
    "Search music",
    "Quickly open the search dialog.",
    Text('k'),
    SEARCH_MODIFIER,
);
const SEEK_FORWARD: Shortcut = shortcut(
    Action::SeekForward,
    "seekForward",
    "Seek forward (+5s)",
    "Fast forward playback position by 5 seconds.",
    Special(Key::RightArrow),
    0,
);
const SEEK_BACKWARD: Shortcut = shortcut(
    Action::SeekBackward,
    "seekBackward",
    "Seek backward (-5s)",
    "Rewind playback position by 5 seconds.",
    Special(Key::LeftArrow),
    0,
);
const VOLUME_UP: Shortcut = shortcut(
    Action::VolumeUp,
    "volumeUp",
    "Volume up",
    "Increase playback volume by 5%.",
    Special(Key::UpArrow),
    0,
);
const VOLUME_DOWN: Shortcut = shortcut(
    Action::VolumeDown,
    "volumeDown",
    "Volume down",
    "Decrease playback volume by 5%.",
    Special(Key::DownArrow),
    0,
);

const NEXT: Shortcut = shortcut(
        Action::Next,
        "nextTrack",
        "Next track",
        "Skip to the next song in the queue.",
        Special(Key::RightArrow),
        CONTROL,
    );
const PREVIOUS: Shortcut = shortcut(
        Action::Previous,
        "prevTrack",
        "Previous track",
        "Return to previous track or track start.",
        Special(Key::LeftArrow),
        CONTROL,
    );
const MUTE: Shortcut = shortcut(
        Action::Mute,
        "toggleMute",
        "Mute / Unmute",
        "Toggle audio mute state.",
        Text('m'),
        0,
    );

const SHORTCUTS: &[Shortcut] = &[
    PLAY_PAUSE, MUTE, PREVIOUS, NEXT, SEEK_BACKWARD, SEEK_FORWARD, VOLUME_DOWN, VOLUME_UP,
    SEARCH,
    shortcut(
        Action::Queue,
        "toggleQueue",
        "Queue",
        "Open or close the playback queue panel.",
        Text('q'),
        0,
    ),
    shortcut(
        Action::Lyrics,
        "toggleLyrics",
        "Lyrics",
        "Open or close synchronized lyrics panel.",
        Text('l'),
        0,
    ),
    shortcut(
        Action::Fullscreen,
        "toggleFullscreen",
        "Fullscreen / Player view",
        "Toggle immersive fullscreen player view.",
        Text('f'),
        0,
    ),
    shortcut(
        Action::Back,
        "back",
        "Close panel / Go back",
        "Close the active panel or return to the previous page.",
        Special(Key::Escape),
        0,
    ),
];

const TOGGLE_OVERLAY: Shortcut = shortcut(
    Action::ToggleOverlay,
    "toggleOverlay",
    "Toggle miniplayer overlay",
    "Show or hide the floating desktop overlay from anywhere in the OS.",
    Text('o'),
    ALT | SHIFT,
);

const fn unassigned(row: Shortcut) -> Shortcut {
    Shortcut { key: DefaultKey::Unassigned, modifiers: 0, ..row }
}

const SYSTEM_SHORTCUTS: &[Shortcut] = &[
    TOGGLE_OVERLAY,
    shortcut(
        Action::QuickLike,
        "quickLikeSong",
        "Quick like current song",
        "Like or unlike current playing track system-wide without focusing the player.",
        Text('l'),
        ALT | SHIFT,
    ),
    unassigned(PLAY_PAUSE),
    unassigned(MUTE),
    unassigned(PREVIOUS),
    unassigned(NEXT),
    unassigned(SEEK_BACKWARD),
    unassigned(SEEK_FORWARD),
    unassigned(VOLUME_DOWN),
    unassigned(VOLUME_UP),
    shortcut(Action::FocusMain, "focusMainWindow", "Show Oryva",
        "Focus and bring the main application window to front.", DefaultKey::Unassigned, 0),
];

const OVERLAY_SHORTCUTS: &[Shortcut] = &[
    PLAY_PAUSE,
    shortcut(
        Action::Next,
        "nextTrack",
        "Next track",
        "Skip to the next song in the queue.",
        Text(']'),
        0,
    ),
    shortcut(
        Action::Previous,
        "prevTrack",
        "Previous track",
        "Return to previous track or track start.",
        Text('['),
        0,
    ),
    shortcut(
        Action::Like,
        "likeTrack",
        "Like / Unlike",
        "Add or remove track from favorite tracks.",
        Text('l'),
        0,
    ),
    SEEK_FORWARD,
    SEEK_BACKWARD,
    VOLUME_UP,
    VOLUME_DOWN,
    shortcut(
        Action::FocusMain,
        "focusMainWindow",
        "Switch to main window",
        "Focus and bring the main application window to front.",
        Text('f'),
        0,
    ),
];

impl Shortcut {
    fn default_binding(&self) -> ShortcutBinding {
        let key = match self.key {
            DefaultKey::Unassigned => return ShortcutBinding { key: String::new(), modifiers: 0 },
            Text(key) => key,
            Special(key) => char::from(key),
        };
        ShortcutBinding {
            key: key.to_string(),
            modifiers: self.modifiers,
        }
    }

    fn effective_binding(&self, scope: ShortcutScope, prefs: &Preferences) -> ShortcutBinding {
        scope
            .bindings(prefs)
            .get(self.id)
            .map(|saved| ShortcutBinding {
                key: shortcut_key(&saved.key),
                modifiers: saved.modifiers,
            })
            .unwrap_or_else(|| self.default_binding())
    }
}

impl ShortcutScope {
    const ALL: [Self; 3] = [Self::Main, Self::Overlay, Self::System];

    fn label(self) -> &'static str {
        match self {
            Self::Main => "Main App",
            Self::Overlay => "Overlay",
            Self::System => "Global",
        }
    }

    fn definitions(self) -> &'static [Shortcut] {
        match self {
            Self::Main => SHORTCUTS,
            Self::Overlay => OVERLAY_SHORTCUTS,
            Self::System => SYSTEM_SHORTCUTS,
        }
    }

    fn bindings(self, prefs: &Preferences) -> &std::collections::BTreeMap<String, ShortcutBinding> {
        match self {
            Self::Main => &prefs.main_shortcuts,
            Self::Overlay => &prefs.overlay_shortcuts,
            Self::System => &prefs.global_shortcuts,
        }
    }

    fn bindings_mut(
        self,
        prefs: &mut Preferences,
    ) -> &mut std::collections::BTreeMap<String, ShortcutBinding> {
        match self {
            Self::Main => &mut prefs.main_shortcuts,
            Self::Overlay => &mut prefs.overlay_shortcuts,
            Self::System => &mut prefs.global_shortcuts,
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
#[cfg(target_os = "linux")]
pub(super) fn portal_shortcuts(prefs: &Preferences, language: usize)
    -> impl Iterator<Item = (Action, &'static str, &'static str, ShortcutBinding)> + '_
{
    SYSTEM_SHORTCUTS.iter()
        .filter(|s| s.action != Action::ToggleOverlay || prefs.overlay.enabled)
        .map(move |s| (s.action, s.id, crate::locale::lookup(language, s.title),
            s.effective_binding(ShortcutScope::System, prefs)))
}

pub(super) fn system_shortcuts(prefs: &Preferences) -> Vec<(Action, ShortcutBinding)> {
    SYSTEM_SHORTCUTS
        .iter()
        .map(|shortcut| {
            (
                shortcut.action,
                shortcut.effective_binding(ShortcutScope::System, prefs),
            )
        })
        .collect()
}

fn shortcut_key(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut chars = lower.chars();
    let Some(key) = chars.next().filter(|_| chars.next().is_none()) else {
        return lower;
    };
    if key == char::from(Key::Backtab) {
        return char::from(Key::Tab).to_string();
    }
    // Slint sends logical text. Use Electron's Russian/Ukrainian QWERTY fallback
    // for recorded, previously saved and incoming keys alike.
    if !key.is_ascii() {
        let cyrillic = "йцукенгшщзхъфывапролджэячсмитьбюёіїєґ";
        let qwerty = "qwertyuiop[]asdfghjkl;'zxcvbnm,.`s]'\\";
        if let Some((_, latin)) = cyrillic
            .chars()
            .zip(qwerty.chars())
            .find(|&(ch, _)| ch == key)
        {
            return latin.to_string();
        }
    }
    lower
}

fn named_key(code: char) -> Option<&'static str> {
    [
        (Key::LeftArrow, "Left"),
        (Key::RightArrow, "Right"),
        (Key::UpArrow, "Up"),
        (Key::DownArrow, "Down"),
        (Key::Tab, "Tab"),
        (Key::Return, "Return"),
        (Key::Backspace, "Backspace"),
        (Key::Delete, "Delete"),
        (Key::Insert, "Insert"),
        (Key::Home, "Home"),
        (Key::End, "End"),
        (Key::PageUp, "PageUp"),
        (Key::PageDown, "PageDown"),
    ]
    .into_iter()
    .find_map(|(key, label)| (code == char::from(key)).then_some(label))
}

fn key_label(key: &str) -> String {
    match key.chars().next() {
        Some(' ') => "Space".into(),
        Some('+') => "Plus".into(),
        Some(c) if c == char::from(Key::Escape) => "Esc".into(),
        Some(c) if function_keys().contains(&c) => {
            format!("F{}", u32::from(c) - u32::from(char::from(Key::F1)) + 1)
        }
        Some(c) => named_key(c).map_or_else(|| key.to_uppercase(), str::to_owned),
        None => "None".into(),
    }
}

fn function_keys() -> std::ops::RangeInclusive<char> {
    char::from(Key::F1)..=char::from(Key::F24)
}

#[derive(Clone, Copy)]
enum ShortcutFormat {
    Accelerator,
    Display,
    Keycap,
}

fn modifiers(mask: i32, format: ShortcutFormat) -> impl Iterator<Item = &'static str> {
    let mac = cfg!(target_os = "macos");
    [
        (CONTROL, "Control", "Ctrl", "Ctrl"),
        (ALT, "Alt", if mac { "Opt" } else { "Alt" }, "⌥"),
        (SHIFT, "Shift", "Shift", "⇧"),
        (META, "Command", if mac { "Cmd" } else { "Win" }, "⌘"),
    ]
    .into_iter()
    .filter_map(move |(flag, accelerator, display, symbol)| {
        (mask & flag != 0).then_some(match format {
            ShortcutFormat::Accelerator => accelerator,
            ShortcutFormat::Keycap if mac => symbol,
            _ => display,
        })
    })
}

fn search_alternate() -> ShortcutBinding {
    ShortcutBinding {
        key: "l".into(),
        modifiers: SEARCH_MODIFIER,
    }
}

fn find_shortcut(scope: ShortcutScope, binding: &ShortcutBinding, prefs: &Preferences) -> Action {
    if binding.key.is_empty() { return Action::None; }
    scope
        .definitions()
        .iter()
        .find(|shortcut| shortcut.effective_binding(scope, prefs) == *binding)
        .map_or_else(
            || {
                // Only an unclaimed alternate of the default search binding is active.
                if scope == ShortcutScope::Main
                    && *binding == search_alternate()
                    && SEARCH.effective_binding(scope, prefs) == SEARCH.default_binding()
                {
                    Action::Search
                } else {
                    Action::None
                }
            },
            |shortcut| shortcut.action,
        )
}

fn visible_shortcuts(scope: ShortcutScope) -> impl Iterator<Item = &'static Shortcut> {
    // Escape is handled by the window; Electron's shortcut editor has no editable Escape row.
    scope
        .definitions()
        .iter()
        .filter(|row| row.action != Action::Back)
}

fn shortcut_parts(binding: &ShortcutBinding, format: ShortcutFormat) -> Vec<String> {
    modifiers(binding.modifiers, format)
        .map(str::to_owned)
        .chain(std::iter::once(key_label(&binding.key)))
        .collect()
}

fn shortcut_translation_matches(id: &str, query: &str) -> bool {
    static TERMS: OnceLock<std::collections::HashMap<&str, &str>> = OnceLock::new();
    TERMS
        .get_or_init(|| {
            include_str!("../assets/shortcuts-search.tsv")
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .collect()
        })
        .get(id)
        .is_some_and(|terms| terms.split('\t').any(|term| term.contains(query)))
}

fn binding_matches(binding: &ShortcutBinding, query: &str) -> bool {
    use ShortcutFormat::*;
    // Search both Electron's stored accelerator and the labels the user sees.
    if binding.modifiers == 0 {
        return key_label(&binding.key).to_lowercase().contains(query);
    }
    // A complete single-letter chord like Ctrl+L must not also match Ctrl+Left.
    let chord = query.rsplit_once('+').is_some_and(|(_, last)| last.len() == 1);
    [Accelerator, Display, Keycap]
        .into_iter()
        .filter(|format| cfg!(target_os = "macos") || !matches!(format, Keycap))
        .any(|format| {
            let keys = shortcut_parts(binding, format).join("+").to_lowercase();
            if chord {
                keys.strip_suffix(query)
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('+'))
            } else {
                keys.contains(query)
            }
        })
}

fn alternate_matches(query: &str, prefs: &Preferences) -> bool {
    let chord = query
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(query);
    let alternate = search_alternate();
    !chord.is_empty()
        && binding_matches(&alternate, chord)
        && find_shortcut(ShortcutScope::Main, &alternate, prefs) == Action::Search
}

fn matching_shortcuts<'a>(
    scope: ShortcutScope,
    prefs: &'a Preferences,
    query: &'a str,
) -> impl Iterator<Item = (&'static Shortcut, ShortcutBinding)> + 'a {
    let all = query.is_empty() || shortcut_translation_matches(scope.label(), query);
    let key_query = query.split('+').map(str::trim).collect::<Vec<_>>().join("+");
    visible_shortcuts(scope).filter_map(move |row| {
        let binding = row.effective_binding(scope, prefs);
        let matched = all
            || matches(query, &[row.title, row.description])
            || shortcut_translation_matches(row.id, query)
            || binding_matches(&binding, &key_query)
            || row.action == Action::Search
                && binding == row.default_binding()
                && alternate_matches(&key_query, prefs);
        matched.then_some((row, binding))
    })
}

const UI_FONT_FAMILY: &str = "SF Pro Display";

fn shortcut_columns(width: f32) -> usize {
    if width >= 552.0 { 2 } else { 1 }
}

fn volume_keys_match(query: &str) -> bool {
    query.is_empty()
        || shortcut_translation_matches("Volume keys", query)
        || "при удержании".contains(query)
}

fn shortcut_filter(local: &str, global: &str) -> (String, bool) {
    // The local field filters action cards only. Settings search also indexes
    // the volume controls. As in ShortcutsTab, choose the source before trimming.
    let source = if local.is_empty() { global } else { local };
    let query = source.trim().to_lowercase();
    let volume = query.is_empty() || local.is_empty() && volume_keys_match(&query);
    (query, volume)
}

fn publish_shortcuts(settings: &Settings, prefs: &Preferences) {
    let (query, volume) = shortcut_filter(&settings.get_shortcut_query(), &settings.get_query());
    settings.set_searching_shortcuts(!query.is_empty());
    settings.set_show_volume_keys(volume);
    if settings.get_page() != SettingsPage::Shortcuts {
        // Selecting this tab always builds the cards from the current preferences.
        return;
    }

    let language = settings.get_shortcut_language() as usize;
    let columns = shortcut_columns(settings.get_shortcut_width());
    let mut rows = Vec::new();
    let mut row = Vec::new();
    for scope in ShortcutScope::ALL {
        if query.is_empty() && scope != settings.get_shortcut_scope() {
            continue;
        }
        for (shortcut, binding) in matching_shortcuts(scope, prefs, &query) {
            let customized = binding != shortcut.default_binding();
            let actual = (scope == ShortcutScope::System).then(|| {
                settings.get_portal_keys().iter().find(|(action, _)| *action == shortcut.action)
            }).flatten();
            let keys = if let Some((_, label)) = actual {
                vec![label.to_string()]
            } else if binding.key.is_empty() {
                vec![crate::locale::lookup(language, "Not assigned").to_owned()]
            } else {
                shortcut_parts(&binding, ShortcutFormat::Keycap)
            };
            let failed = scope == ShortcutScope::System
                && settings.get_global_failed().iter().any(|a| a == shortcut.action);
            if row.len() == columns {
                rows.push(ShortcutRow { entries: model(std::mem::take(&mut row)) });
            }
            row.push(ShortcutEntry {
                failed,
                action: shortcut.action,
                scope,
                title: shortcut.title.into(),
                keys: model(keys.into_iter().map(Into::into).collect()),
                customized,
            });
        }
    }
    if !row.is_empty() {
        rows.push(ShortcutRow { entries: model(row) });
    }
    settings.set_shortcut_rows(model(rows));
}

const AUDIO_SEARCH: &str = include_str!("../assets/audio-settings-search.tsv");
pub(super) const QUALITY_MODES: [AudioQuality; 3] = [AudioQuality::High, AudioQuality::Standard, AudioQuality::Low];

fn quality_matches(query: &str) -> bool {
    query.is_empty() || ["Preferred default quality", "Download quality", "Maximum available", "Standard Quality", "Data saver",
        "Audio sources", "OpenSubsonic", "Navidrome", "Audius", "Find matching recordings when the original is unavailable"]
        .iter().any(|label| crate::locale::matches(label, query))
}

fn matches(query: &str, texts: &[&str]) -> bool {
    texts.iter().any(|text| text.to_lowercase().contains(query))
}

fn matches_playback_translation(pair: usize, query: &str) -> bool {
    let columns = 1 + 2 * pair..3 + 2 * pair;
    matches_settings_translation(include_str!("../assets/playback-search.tsv"), columns, query)
}

fn matches_settings_translation(
    translations: &str,
    columns: std::ops::Range<usize>,
    query: &str,
) -> bool {
    query.is_empty()
        || translations.lines()
            .filter(|line| !line.starts_with('#'))
            .any(|line| {
                line.split('\t')
                    .skip(columns.start)
                    .take(columns.len())
                    .any(|text| text.to_lowercase().contains(query))
            })
}

const OVERLAY_SEARCH: &str = include_str!("../assets/overlay-search.tsv");

fn entry_matches(&(id, title, description, keywords): &Entry, query: &str) -> bool {
    match id {
        SettingId::Autoplay => matches_playback_translation(1, query),
        SettingId::TrackClick => matches_playback_translation(2, query),
        SettingId::Resume => matches_playback_translation(3, query)
            || crate::locale::matches(title, query) || crate::locale::matches(description, query),
        SettingId::PauseOnDeviceChange => matches_playback_translation(4, query),
        SettingId::OverlayEnabled => matches_settings_translation(OVERLAY_SEARCH, 3..5, query),
        SettingId::OverlayPosition => matches_settings_translation(OVERLAY_SEARCH, 5..7, query),
        SettingId::OverlayGlobal => matches_settings_translation(OVERLAY_SEARCH, 7..9, query)
            || crate::locale::matches(title, query),
        SettingId::OverlayAutoShow => matches_settings_translation(OVERLAY_SEARCH, 9..11, query),
        SettingId::OverlayTopmost => matches_settings_translation(OVERLAY_SEARCH, 11..13, query),
        SettingId::OverlayRemember | SettingId::CloseToTray | SettingId::Exclusions | SettingId::Output | SettingId::Language | SettingId::Theme | SettingId::CustomColor | SettingId::Liked
        | SettingId::Normalize | SettingId::Mono | SettingId::Balance
        | SettingId::Crossfade | SettingId::Local | SettingId::RememberLayout | SettingId::RememberCategory
        | SettingId::Cached | SettingId::CacheLimit | SettingId::LocalFiles | SettingId::AudioCache => {
            matches(query, &[title, description, keywords])
                || (id == SettingId::LocalFiles && crate::locale::matches("Open folder", query))
                || crate::locale::matches(title, query)
                || crate::locale::matches(description, query)
        }
    }
}

fn matching_entries(entries: &[Entry], query: &str) -> Vec<SettingEntry> {
    entries
        .iter()
        .filter(|entry| entry_matches(entry, query))
        .map(|&(id, title, description, _)| SettingEntry {
            id,
            title: title.into(),
            description: description.into(),
        })
        .collect()
}

fn tab(page: SettingsPage) -> (&'static str, &'static str, &'static str) {
    match page {
        SettingsPage::Playback => (
            "Playback",
            "Queue behavior and click actions.",
            "",
        ),
        SettingsPage::Audio => (
            "Audio",
            "",
            "",
        ),
        SettingsPage::Shortcuts => (
            "Shortcuts",
            "Customize global system-wide and player keyboard shortcuts.",
            "",
        ),
        SettingsPage::Appearance => (
            "Appearance",
            "Choose the overall appearance of the app.",
            "",
        ),
        SettingsPage::Overlay => (
            "Overlay",
            "Desktop overlay behavior, global shortcut and position settings.",
            "mini player always on top minimize overlay оверлей",
        ),
        SettingsPage::Youtube => (
            "YouTube",
            "Sign in to your YouTube account to prevent playback errors.",
            "sign in google import playback видео sign out with Oryva выходить вместе с Oryva",
        ),
        SettingsPage::Yandex => (
            "Yandex Music",
            "Import your liked tracks from Yandex Music.",
            "яндекс музыка импорт",
        ),
        SettingsPage::Element => ("Element", "elemsocial.com", "music музыка sign in"),
        SettingsPage::Spotify => (
            "Spotify",
            "Liked Songs from Spotify",
            "спотифай импорт",
        ),
        SettingsPage::Connect => (
            "Oryva Connect",
            "Play on one device and control it from another signed in to the same account.",
            "devices sync remote устройства синхронизация синхронизировать",
        ),
        SettingsPage::Discord => (
            "Discord RPC",
            "Show what you're listening to on Discord with album art, artist badge and progress bar.",
            "rich presence artwork timeline дискорд",
        ),
        SettingsPage::Account => (
            "Account", "Email, password and devices.",
            "registration delete account почта пароль регистрация удалить аккаунт устройства",
        ),
        SettingsPage::Profile => (
            "Profile",
            "Your profile and appearance.",
            "avatar name biography statistics public sign out privacy sync профиль приватность",
        ),
        SettingsPage::Storage => (
            "Cache & Storage",
            "Downloads, imported music and temporary files.",
            "disk folder files offline cache storage хранилище кэш загрузки",
        ),
        SettingsPage::About => (
            "About",
            "Music player with synced lyrics, offline listening and Oryva Connect.",
            "updates version Telegram support GitHub о приложении обновления поддержка",
        ),
    }
}

pub(super) fn groups(query: &str, has_shortcuts: bool) -> Vec<SettingsGroup> {
    let query = query.trim().to_lowercase();
    let translated_tabs: Vec<&str> = if query.is_empty() {
        Vec::new()
    } else {
        include_str!("../assets/settings-nav-search.tsv").lines()
            .filter_map(|line| line.split_once('\t'))
            // The shared navigation index also contains the mobile-only row.
            .filter(|(tab, _)| cfg!(target_os = "android") || *tab != "Playback"
                || !matches_playback_translation(2, &query))
            .filter(|(_, texts)| texts.split('\t').any(|text| text.contains(query.as_str())))
            .map(|(tab, _)| tab)
            .collect()
    };
    let mut profile = None;
    let mut groups: Vec<_> = GROUPS
        .iter()
        .filter_map(|(group, pages)| {
            let tabs: Vec<_> = pages
                .iter()
                .copied()
                .filter_map(|page| {
                    if cfg!(target_os = "android") && matches!(page,
                        SettingsPage::Shortcuts | SettingsPage::Overlay | SettingsPage::Discord
                    ) {
                        return None;
                    }
                    let (title, description, keywords) = tab(page);
                    let entries = match page {
                        SettingsPage::Playback => PLAYBACK,
                        SettingsPage::Audio => AUDIO,
                        SettingsPage::Appearance => APPEARANCE,
                        SettingsPage::Overlay => OVERLAY,
                        SettingsPage::Storage => STORAGE,
                        _ => &[],
                    };
                    let tab_matches = match page {
                        SettingsPage::Playback => matches_playback_translation(0, &query),
                        SettingsPage::Overlay => matches_settings_translation(OVERLAY_SEARCH, 1..3, &query),
                        SettingsPage::Audio => quality_matches(&query) || matches_settings_translation(AUDIO_SEARCH, 1..5, &query),
                        SettingsPage::Account => matches(&query, &[title, description, keywords, "sessions сессии"])
                            || [title, description, "Registration date", "Change email", "Password", "Reset password", "Delete account", "Devices"]
                                .iter().any(|text| crate::locale::matches(text, &query)),
                        _ => matches(&query, &[title, description, keywords]),
                    };
                    let found = tab_matches || translated_tabs.contains(&title)
                        || entries.iter().any(|entry| entry_matches(entry, &query))
                        || page == SettingsPage::Shortcuts && (has_shortcuts || volume_keys_match(&query));
                    if !found { return None; }
                    if matches!(page, SettingsPage::Account | SettingsPage::Profile) {
                        let page = SettingsPage::Profile;
                        profile = Some(SettingsTab { page, title: tab(page).0.into() });
                        return None;
                    }
                    Some(SettingsTab { page, title: title.into() })
                })
                .collect();
            (!tabs.is_empty()).then(|| SettingsGroup {
                title: (*group).into(),
                tabs: model(tabs),
            })
        })
        .collect();
    if let Some(tab) = profile {
        groups.insert(0, SettingsGroup { title: "".into(), tabs: model(vec![tab]) });
    }
    groups
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

fn search(settings: &Settings, prefs: &Preferences, text: &str) {
    let query = text.trim().to_lowercase();
    let has_shortcuts = !query.is_empty() && ShortcutScope::ALL
        .into_iter()
        .any(|scope| matching_shortcuts(scope, prefs, &query).next().is_some());
    let groups = groups(text, has_shortcuts);
    settings.set_query(text.into());
    integration_rows(settings, prefs, &query);
    settings.set_playback_entries(model(matching_entries(PLAYBACK, &query)));
    settings.set_audio_entries(model(matching_entries(AUDIO, &query)));
    settings.set_overlay_entries(model(matching_entries(OVERLAY, &query)));
    settings.set_storage_entries(model(matching_entries(STORAGE, &query)));
    let appearance = matching_entries(APPEARANCE, &query);
    settings.set_theme_entries(model(
        appearance
            .iter()
            .filter(|row| matches!(row.id, SettingId::Language | SettingId::Theme))
            .cloned()
            .collect(),
    ));
    settings.set_show_custom_color(
        appearance
            .iter()
            .any(|row| row.id == SettingId::CustomColor),
    );
    settings.set_library_entries(model(
        appearance
            .into_iter()
            .filter(|row| {
                !matches!(
                    row.id,
                    SettingId::Language | SettingId::Theme | SettingId::CustomColor
                )
            })
            .collect(),
    ));
    publish_shortcuts(settings, prefs);
    settings.set_show_quality(quality_matches(&query));
    settings.set_show_diagnostics(matches_settings_translation(AUDIO_SEARCH, 4..5, &query));
    if let Some(first) = groups.first().and_then(|group| group.tabs.row_data(0)) {
        let selected = settings.get_page();
        if !groups
            .iter()
            .any(|group| group.tabs.iter().any(|tab| tab.page == selected))
        {
            settings.invoke_select_page(first.page);
        }
    }
    settings.set_groups(model(groups));
}

fn theme_frame(ui: &MainWindow) -> slint::Image {
    let size = ui.window().size();
    ui.window().take_snapshot().ok()
        .filter(|s| s.width() == size.width && s.height() == size.height)
        .map(slint::Image::from_rgba8).unwrap_or_default()
}

fn change_theme(ui: &MainWindow, state: &Rc<RefCell<State>>, preset: Option<&str>, color: Option<String>) {
    {
        let mut state = state.borrow_mut();
        let prefs = &mut state.desktop.player.preferences;
        if let Some(id) = preset { prefs.theme_preset = id.into(); }
        if let Some(color) = color { prefs.custom_color = color; }
        prefs.theme_version = oryva_platform::connect::now().max(prefs.theme_version.saturating_add(1));
    }
    apply_theme(ui, state, false);
}

pub(super) fn apply_theme(ui: &MainWindow, state: &Rc<RefCell<State>>, remote: bool) {
    let settings = ui.global::<Settings>();
    let animate = !ui.global::<App>().get_reduced_motion() && !ui.global::<crate::Auth>().get_locked() && {
        let state = state.borrow();
        let prefs = &state.desktop.player.preferences;
        settings.get_theme() != displayed_theme(prefs) || (settings.get_theme() == 10
            && (!settings.get_custom_color().eq_ignore_ascii_case(&prefs.custom_color)
                || ui.global::<Theme>().get_custom_tint() != i32::from(prefs.custom_tint)))
    };
    // Snapshot rendering calls back into the cover cache and needs the state borrow released.
    if animate {
        ui.invoke_finish_theme();
        settings.set_previous_canvas(ui.global::<Theme>().get_canvas());
        settings.set_previous_theme(theme_frame(ui));
        if remote {
            let size = ui.window().size();
            settings.set_reveal_x(size.width as f32 / ui.window().scale_factor() / 2.);
            settings.set_reveal_y(size.height as f32 / ui.window().scale_factor() / 2.);
        }
    }
    // Capture the destination palette without the first frame of hover color animations.
    ui.global::<Theme>().set_switching(true);
    publish(ui, &state.borrow().desktop.player.preferences);
    state.borrow_mut().save_playback_preferences(ui);
    if animate {
        settings.set_next_theme(theme_frame(ui));
        settings.set_revealing(true);
    }
    ui.global::<Theme>().set_switching(false);
}

fn displayed_theme(prefs: &Preferences) -> i32 {
    theme_index(match prefs.theme_preset.as_str() {
        "liquid-glass" => "dark",
        preset => preset,
    }).unwrap_or(0)
}

pub(super) fn publish(ui: &MainWindow, prefs: &Preferences) {
    let settings = ui.global::<Settings>();
    settings.set_audio_alternatives(prefs.audio_alternatives);
    settings.set_audio_audius(prefs.audio_audius);
    settings.set_audio_element(prefs.audio_element);
    settings.set_audio_server_first(prefs.audio_server_first);
    integration_rows(&settings, prefs, &settings.get_query().trim().to_lowercase());
    publish_overlay_binding(&settings, prefs);
    settings.set_autoplay(prefs.autoplay_similar);
    settings.set_resume(prefs.default_playback_context == DefaultPlaybackContext::Resume);
    settings.set_pause_on_device_change(prefs.pause_on_device_change);
    settings.set_normalize_volume(prefs.normalize_volume);
    settings.set_normalization_level(i32::from(prefs.normalization_level.min(2)));
    settings.set_mono_audio(prefs.mono_audio);
    settings.set_channel_balance(i32::from(prefs.channel_balance.clamp(-100, 100)));
    settings.set_crossfade_index(match prefs.crossfade_seconds {
        s @ (5 | 10 | 15 | 20) => i32::from(s / 5),
        _ => 0,
    });
    settings.set_output_id(prefs.audio_output_id.as_str().into());
    settings.invoke_update_output();
    settings.set_quality(QUALITY_MODES.iter().position(|q| *q == prefs.audio_quality).unwrap_or(0) as i32);
    settings.set_download_quality(i32::from(prefs.download_quality == AudioQuality::Standard));
    settings.set_show_liked(prefs.show_liked_collection);
    settings.set_close_to_tray(prefs.close_to_tray);
    settings.set_show_cached(prefs.show_cached_collection);
    settings.set_show_local(prefs.show_local_collection);
    settings.set_hide_yandex_imports(prefs.hide_yandex_imports);
    settings.set_hide_element_imports(prefs.hide_element_imports);
    settings.set_hide_spotify_imports(prefs.hide_spotify_imports);
    settings.set_remember_category(prefs.remember_library_category);
    settings.set_remember_layout(prefs.remember_library_layout);
    settings.set_classic_cover(prefs.classic_mobile_cover);
    settings.set_volume_step(match prefs.volume_shortcut_step {
        step @ (1 | 2 | 5 | 10) => i32::from(step),
        _ => 5,
    });
    settings.set_volume_repeats(prefs.volume_shortcut_repeats);
    let theme = displayed_theme(prefs);
    ui.global::<Theme>().set_preset(theme);
    ui.global::<Theme>().set_custom_tint(i32::from(prefs.custom_tint.min(100)));
    let color = parse_color(&prefs.custom_color).unwrap_or(0x9288ad);
    ui.global::<Theme>()
        .set_custom_seed(slint::Color::from_rgb_u8(
            (color >> 16) as u8,
            (color >> 8) as u8,
            color as u8,
        ));
    settings.set_custom_color(format!("#{color:06X}").into());
    settings.set_overlay_enabled(prefs.overlay.enabled);
    settings.set_overlay_position(prefs.overlay.position.clamp(0, 2));
    settings.set_overlay_remember(prefs.overlay.remember_position);
    settings.set_overlay_topmost(prefs.overlay.topmost);
    settings.set_overlay_auto_show(prefs.overlay.auto_show);
    settings.set_cache_limit(i32::from(crate::desktop::cache_limit_gb(prefs.audio_cache_limit_gb)));
    settings.set_theme(theme);
    settings.set_theme_row(THEME_ORDER.iter().position(|&id| id == theme).unwrap() as i32);
    settings.set_recording(Action::None);
    settings.set_shortcut_message("".into());
    settings.set_global_enabled(prefs.global_shortcuts_enabled);
    if settings.get_page() == SettingsPage::Shortcuts {
        publish_shortcuts(&settings, prefs);
    }
}

#[derive(Clone, Copy)]
enum StorageAction {
    Refresh,
    Clear,
    RemoveDownloads,
    Limit(u8),
}

struct StorageUsage {
    local: (usize, u64),
    downloads: (usize, u64),
    free: Option<u64>,
    cache: Option<(usize, u64)>,
    cleared: Option<u64>,
}

struct StorageJob {
    owner: Option<String>,
    result: Receiver<std::io::Result<StorageUsage>>,
}

pub(super) fn install_storage(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    let task = Rc::new(RefCell::new(None::<StorageJob>));
    let settings = ui.global::<Settings>();
    settings.on_set_logout_downloads({
        let weak = ui.as_weak();
        let state = state.clone();
        move |choice| {
            use oryva_core::player_state::LogoutDownloads::*;
            let Some(ui) = weak.upgrade() else { return };
            if let Some(&policy) = [Ask, Delete, Keep].get(choice as usize) {
                change_options(&ui, &mut state.borrow_mut(), |p| p.logout_downloads = policy);
            }
        }
    });
    settings.on_set_download_limit({
        let weak = ui.as_weak();
        let state = state.clone();
        move |limit| {
            if let Some(ui) = weak.upgrade() && matches!(limit, 2 | 5 | 20 | 255) {
                change_options(&ui, &mut state.borrow_mut(), |p| p.download_limit_gb = limit as u8);
            }
        }
    });
    settings.on_remove_downloads({
        let weak = ui.as_weak();
        let state = state.clone();
        let task = task.clone();
        move || {
            if let Some(ui) = weak.upgrade() && task.borrow().is_none() {
                let mut state = state.borrow_mut();
                change_options(&ui, &mut state, |p| p.download_likes = false);
                start_storage_job(&ui, &mut state, &mut task.borrow_mut(), StorageAction::RemoveDownloads);
            }
        }
    });
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    settings.on_open_local_folder({
        let weak = ui.as_weak();
        move || {
            let weak = weak.clone();
            let _ = std::thread::Builder::new().name("oryva-local-folder".into()).spawn(move || {
                if !crate::local_media::root().is_some_and(|path| open_music_folder(&path)) {
                    let _ = weak.upgrade_in_event_loop(|ui| {
                        let settings = ui.global::<Settings>();
                        settings.set_imported_count(-1);
                        settings.set_local_usage("Could not open the music folder.".into());
                    });
                }
            });
        }
    });
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    settings.on_open_cache_folder({
        let state = state.clone();
        let weak = ui.as_weak();
        move || {
            let Some(cache) = state.borrow().desktop.audio_cache.clone() else { return };
            let weak = weak.clone();
            let _ = std::thread::Builder::new().name("oryva-cache-folder".into()).spawn(move || {
                if !open_music_folder(cache.directory()) {
                    let _ = weak.upgrade_in_event_loop(|ui| ui.global::<Settings>().set_cache_usage("Could not open the cache folder.".into()));
                }
            });
        }
    });
    settings.on_clear_cache({
        let weak = ui.as_weak();
        let state = state.clone();
        let task = task.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                start_storage_job(
                    &ui,
                    &mut state.borrow_mut(),
                    &mut task.borrow_mut(),
                    StorageAction::Clear,
                );
            }
        }
    });
    settings.on_set_cache_limit({
        let weak = ui.as_weak();
        let state = state.clone();
        let task = task.clone();
        move |limit| {
            if let Some(ui) = weak.upgrade()
                && let Ok(limit) = u8::try_from(limit)
                && crate::desktop::cache_limit_gb(limit) == limit
            {
                start_storage_job(
                    &ui,
                    &mut state.borrow_mut(),
                    &mut task.borrow_mut(),
                    StorageAction::Limit(limit),
                );
            }
        }
    });

    let weak = ui.as_weak();
    let mut last_update = None;
    let mut displayed_owner = None;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(300), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let mut state = state.borrow_mut();
        let owner = state.desktop.account_owner();
        let mut task = task.borrow_mut();
        if displayed_owner.as_deref() != owner {
            displayed_owner = owner.map(str::to_owned);
            settings.set_cache_usage("".into());
            settings.set_cache_size("".into());
            settings.set_freed_size("".into());
            settings.set_cached_count(0);
            settings.set_imported_count(0);
            settings.set_local_usage("".into());
            settings.set_download_size("".into());
            settings.set_local_size("".into());
            settings.set_total_size("".into());
            settings.set_music_fraction(0.);
            settings.set_cache_has_files(false);
            last_update = None;
        }
        settings.set_cache_available(state.desktop.audio_cache.is_some());
        if let Some(job) = task.as_ref() {
            let result = match job.result.try_recv() {
                Ok(result) => result.ok(),
                Err(TryRecvError::Disconnected) => None,
                Err(TryRecvError::Empty) => return,
            };
            if job.owner.as_deref() == owner {
                if let Some(usage) = result {
                    let music = usage.local.1.saturating_add(usage.downloads.1);
                    let total = music.saturating_add(usage.cache.unwrap_or_default().1);
                    settings.set_local_size(format_bytes(music).into());
                    settings.set_download_size(format_bytes(usage.downloads.1).into());
                    settings.set_total_size(format_bytes(total).into());
                    settings.set_music_fraction(music as f32 / total.max(1) as f32);
                    settings.set_free_space(usage.free.map(format_bytes).unwrap_or_default().into());
                    settings.set_imported_count(usage.local.0 as i32);
                    settings.set_local_usage(format_bytes(usage.local.1).into());
                    settings.set_cache_usage("".into());
                    settings.set_cached_count(usage.cache.unwrap_or_default().0 as i32);
                    settings.set_freed_size(usage.cleared.map(format_bytes).unwrap_or_default().into());
                    settings.set_cache_has_files(usage.cache.is_some_and(|(count, _)| count > 0));
                    settings.set_cache_size(usage.cache.map_or_else(String::new, |(_, bytes)| format_bytes(bytes)).into());
                } else {
                    settings.set_cache_usage("Could not read or update the audio cache.".into());
                    settings.set_cache_has_files(false);
                }
                last_update = Some(Instant::now());
            }
            *task = None;
            settings.set_cache_busy(false);
        }
        if ui.global::<crate::Shell>().get_settings_open()
            && settings.get_page() == SettingsPage::Storage
        {
            if last_update.is_none_or(|last| last.elapsed() >= Duration::from_secs(10)) {
                start_storage_job(&ui, &mut state, &mut task, StorageAction::Refresh);
            }
        } else {
            last_update = None;
        }
    });
    timer
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn open_music_folder(dir: &std::path::Path) -> bool {
    let manager = if cfg!(windows) { "explorer.exe" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::fs::create_dir_all(dir).and_then(|_| std::process::Command::new(manager).arg(dir).status())
        .is_ok_and(|s| cfg!(windows) || s.success())
}

fn start_storage_job(
    ui: &MainWindow,
    state: &mut State,
    task: &mut Option<StorageJob>,
    action: StorageAction,
) {
    if task.is_some() {
        return;
    }
    let settings = ui.global::<Settings>();
    let cache = state.desktop.audio_cache.clone();
    if matches!(action, StorageAction::Clear) { state.desktop.invalidate_alternatives(); }
    let downloads = state.desktop.downloads.clone();
    if !matches!(action, StorageAction::Refresh) && cache.is_none() {
        return;
    }
    let owner = state.desktop.account_owner().map(str::to_owned);
    let (send, result) = mpsc::sync_channel(1);
    let worker = std::thread::Builder::new()
        .name("oryva-storage-settings".into())
        .spawn(move || {
            let usage = (|| {
                let mut before_clear = None;
                let downloads = if let Some(files) = downloads {
                    if matches!(action, StorageAction::RemoveDownloads) { files.clear()?; }
                    files.usage()?
                } else { (0, 0) };
                let free = crate::desktop::profile_dir().ok().and_then(|dir| fs2::available_space(dir).ok());
                let cache = if let Some(cache) = cache {
                    match action {
                        StorageAction::Refresh | StorageAction::RemoveDownloads => {}
                        StorageAction::Clear => {
                            before_clear = cache.usage().ok().map(|(_, bytes)| bytes);
                            cache.clear()?;
                        }
                        StorageAction::Limit(limit) => {
                            cache.set_limit(crate::desktop::cache_limit_bytes(limit));
                            cache.enforce_limit()?;
                        }
                    }
                    Some(cache.usage()?)
                } else {
                    None
                };
                let local = crate::local_media::root()
                    .map_or_else(Vec::new, |root| oryva_platform::local_media::records(&root));
                Ok(StorageUsage {
                    downloads,
                    free,
                    local: (local.len(), local.iter().map(|record| record.size).sum()),
                    cleared: before_clear.zip(cache).map(|(before, (_, after))| before.saturating_sub(after)),
                    cache,
                })
            })();
            let _ = send.send(usage);
        });
    if worker.is_err() {
        settings.set_cache_usage("Could not start the storage operation.".into());
        return;
    }
    if let StorageAction::Limit(limit) = action {
        state.desktop.player.preferences.audio_cache_limit_gb = limit;
        settings.set_cache_limit(i32::from(limit));
        state.save_playback_preferences(ui);
    }
    settings.set_cache_busy(true);
    *task = Some(StorageJob { owner, result });
}

fn format_bytes(bytes: u64) -> String {
    const MIB: u64 = 1 << 20;
    if bytes >= MIB * 1024 {
        format!("{:.1} GB", bytes as f64 / (MIB * 1024) as f64)
    } else if bytes >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn parse_color(value: &str) -> Option<u32> {
    let value = value.trim();
    let color = value.strip_prefix('#').unwrap_or(value);
    (color.len() == 6 && color.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(color, 16).ok())
        .flatten()
}

pub(super) fn restore_library(ui: &MainWindow, state: &State) {
    let prefs = &state.desktop.player.preferences;
    let app = ui.global::<App>();
    app.set_trends_worldwide(prefs.trends_worldwide);
    app.set_library_tab(if prefs.remember_library_category {
        prefs.library_category.clamp(0, 3)
    } else {
        0
    });
    app.set_library_list(prefs.remember_library_layout && prefs.library_list_layout);
    crate::collections::library_rows(ui, state);
}

fn publish_exclusions(ui: &MainWindow, state: &Rc<RefCell<State>>, job: &Rc<RefCell<Option<Timer>>>) {
    use crate::HiddenItem;
    job.borrow_mut().take();
    let settings = ui.global::<Settings>();
    let weak_state = Rc::downgrade(state);
    let mut state = state.borrow_mut();
    let prefs = &state.desktop.player.preferences;
    let mut tracks: Vec<_> = prefs.hidden_recommendation_tracks.iter().map(|id| {
        let live = state.index_of(id).and_then(|index| state.track(index));
        let saved = prefs.hidden_songs.get(id);
        let label = prefs.hidden_track_labels.get(id).unwrap_or(id);
        let (title, artists) = label.rsplit_once(" · ").unwrap_or((label, ""));
        let album = live.and_then(|t| t.album.as_ref()).or_else(|| saved.and_then(|t| t.album.as_ref()))
            .filter(|_| !id.starts_with("local:"));
        let primary = live.map(crate::vibe_session::primary)
            .or_else(|| saved.map(|t| t.primary.name.as_str()))
            .unwrap_or_else(|| artists.split(',').next().unwrap_or("").trim());
        let artist_id = live.and_then(|t| t.artist_list.as_ref().and_then(|list| list.first())
            .and_then(|a| a.id.as_deref()).or(t.artist_id.as_deref()))
            .filter(|id| *id != "unknown" && !id.is_empty())
            .or_else(|| saved.and_then(|t| t.primary.id.as_deref()));
        HiddenItem {
            origin: crate::track_origin(id),
            key: id.as_str().into(),
            title: live.map(|t| t.title.as_str()).or_else(|| saved.map(|t| t.title.as_str())).unwrap_or(title).into(),
            artists: live.map(|t| t.artists.as_str()).or_else(|| saved.map(|t| t.artists.as_str())).unwrap_or(artists).into(),
            primary_name: primary.into(), artist_id: artist_id.unwrap_or_default().into(),
            album_id: album.map_or("", |a| a.id.as_str()).into(),
            album_title: album.map_or("", |a| a.title.as_str()).into(),
            cover_url: live.map(|t| t.cover_url.as_str()).filter(|s| !s.is_empty())
                .or_else(|| saved.map(|t| t.cover.as_str())).unwrap_or_default().into(),
            ..Default::default()
        }
    }).collect();
    let mut artists: Vec<_> = prefs.hidden_recommendation_artists.iter().map(|key| {
        let credit = prefs.hidden_credits.get(key);
        let name = credit.map_or(key.as_str(), |c| c.name.as_str());
        HiddenItem {
            key: key.as_str().into(), title: name.into(), primary_name: name.into(),
            artist_id: credit.and_then(|c| c.id.as_deref()).unwrap_or_default().into(),
            ..Default::default()
        }
    }).collect();
    artists.sort_by(|a, b| a.key.as_str().cmp(b.key.as_str()));
    tracks.sort_by_cached_key(|t| t.title.to_lowercase());
    for t in &mut tracks { t.cover_slot = state.register_cover(&t.cover_url); }
    settings.set_hidden_tracks(model(tracks));
    let rows = model(artists);
    settings.set_hidden_artists(rows.clone());
    let Some(catalog) = state.catalog.clone().filter(|_| rows.row_count() > 0) else { return };
    let requests: Vec<_> = rows.iter().map(|a| (a.key.to_string(), a.artist_id.to_string(), a.title.to_string())).collect();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for (key, id, name) in requests {
            let url = crate::collections::portrait_url(&catalog, &id, &name);
            if tx.send((key, url)).is_err() { break; }
        }
    });
    let weak = ui.as_weak();
    let stop = Rc::downgrade(job);
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
        let (Some(ui), Some(state)) = (weak.upgrade(), weak_state.upgrade()) else { return };
        // Account switches clear the model. Never register late artwork on another account.
        if ui.global::<Settings>().get_hidden_artists() == rows && ui.global::<crate::Shell>().get_settings_open() {
            loop {
                match rx.try_recv() {
                    Ok((key, Some(url))) => {
                        if let Some((i, mut row)) = rows.iter().enumerate().find(|(_, r)| r.key.as_str() == key) {
                            row.cover_slot = state.borrow_mut().register_cover(&url);
                            row.cover_url = url.into();
                            rows.set_row_data(i, row);
                        }
                    }
                    Ok((_, None)) => {}
                    Err(TryRecvError::Empty) => return,
                    Err(TryRecvError::Disconnected) => break,
                }
            }
        }
        if let Some(job) = stop.upgrade() { job.borrow_mut().take(); }
    });
    *job.borrow_mut() = Some(timer);
}

fn install_playback(ui: &MainWindow, state: Rc<RefCell<State>>) {
    let settings = ui.global::<Settings>();
    settings.on_preview_balance({
        let weak = ui.as_weak();
        let state = state.clone();
        move |balance| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let prefs = &mut state.desktop.player.preferences;
            if prefs.mono_audio || !(-100..=100).contains(&balance) { return; }
            prefs.channel_balance = balance as i8;
            ui.global::<Settings>().set_channel_balance(balance);
            state.desktop.sync_mix();
        }
    });
    settings.on_change_mix({
        let weak = ui.as_weak();
        let state = state.clone();
        move |normalize, level, mono, balance| {
            let Some(ui) = weak.upgrade() else { return };
            if !(0..=2).contains(&level) || !(-100..=100).contains(&balance) { return; }
            let mut state = state.borrow_mut();
            let prefs = &mut state.desktop.player.preferences;
            prefs.normalize_volume = normalize;
            prefs.normalization_level = level as u8;
            prefs.mono_audio = mono;
            prefs.channel_balance = balance as i8;
            let settings = ui.global::<Settings>();
            settings.set_normalize_volume(normalize);
            settings.set_normalization_level(level);
            settings.set_mono_audio(mono);
            settings.set_channel_balance(balance);
            state.desktop.sync_mix();
            if let Some(remote) = &mut state.mirror {
                remote.audio(crate::connect::AudioChange::Mix { normalize, level: level as u8, mono, balance: balance as i8 });
            }
            state.save_playback_preferences(&ui);
        }
    });
    settings.on_choose_crossfade({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if !(0..=4).contains(&index) { return; }
            let mut state = state.borrow_mut();
            state.desktop.player.preferences.crossfade_seconds = index as u8 * 5;
            if let Some(remote) = &mut state.mirror {
                remote.audio(crate::connect::AudioChange::Crossfade { seconds: index as u8 * 5 });
            }
            ui.global::<Settings>().set_crossfade_index(index);
            state.save_playback_preferences(&ui);
        }
    });
    settings.on_open_hidden({
        let weak = ui.as_weak();
        move |item, artist| {
            use crate::collections::{row, ARTIST, ALBUM};
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let shell = ui.global::<crate::Shell>();
            let mut target = if artist && !item.primary_name.is_empty() {
                row(ARTIST, &item.artist_id, &item.primary_name, "", if item.artists.is_empty() { &item.cover_url } else { "" })
            } else if !item.album_id.is_empty() {
                row(ALBUM, &item.album_id, &item.album_title, &item.artists, &item.cover_url)
            } else {
                shell.invoke_open_search();
                app.set_search_filter(0);
                shell.invoke_search(format!("{} {}", item.title, item.artists).trim().into(), true);
                return;
            };
            if !target.cover_url.is_empty() { target.cover_slot = item.cover_slot; }
            shell.set_search_open(false);
            app.invoke_open_collection(target);
        }
    });
    settings.on_manage_hidden({
        let state = state.clone();
        let weak = ui.as_weak();
        let portraits = Rc::new(RefCell::new(None));
        move |key, artist| {
            let Some(ui) = weak.upgrade() else { return };
            if key.is_empty() {
                publish_exclusions(&ui, &state, &portraits);
                return;
            }
            let settings = ui.global::<Settings>();
            let rows = if artist { settings.get_hidden_artists() } else { settings.get_hidden_tracks() };
            if let Some(i) = rows.iter().position(|row| row.key == key)
                && let Some(model) = rows.as_any().downcast_ref::<VecModel<crate::HiddenItem>>()
            {
                let mut state = state.borrow_mut();
                state.desktop.restore_recommendation(&key, artist);
                state.save_playback_preferences(&ui);
                model.remove(i);
            }
        }
    });
    settings.on_refresh_outputs({
        let weak = ui.as_weak();
        move || {
            let weak = weak.clone();
            let _ = std::thread::Builder::new().name("oryva-outputs".into()).spawn(move || {
                let rows = oryva_platform::output_device::outputs();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    let settings = ui.global::<Settings>();
                    settings.set_output_ids(model(rows.iter().map(|(id, _)| id.as_str().into()).collect()));
                    settings.set_output_labels(model(rows.into_iter().map(|(_, label)| label.into()).collect()));
                    settings.invoke_update_output();
                });
            });
        }
    });
    settings.on_update_output({
        let weak = ui.as_weak();
        move || if let Some(ui) = weak.upgrade() {
            let settings = ui.global::<Settings>();
            let selected = settings.get_output_ids().iter().position(|id| id == settings.get_output_id());
            settings.set_output_index(selected.map_or(-1, |i| i as i32));
        }
    });
    settings.on_choose_output({
        let weak = ui.as_weak();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            let Some(id) = settings.get_output_ids().row_data(index as usize) else { return };
            let mut state = state.borrow_mut();
            state.desktop.change_output(id.to_string());
            settings.set_output_id(id);
            settings.set_output_index(index);
            state.save_playback_preferences(&ui);
        }
    });
}

#[cfg(target_os = "linux")]
fn is_gnome(desktop: &str) -> bool {
    desktop.split(':').any(|name| name.trim().eq_ignore_ascii_case("gnome"))
}

#[cfg(target_os = "linux")]
fn install_tray_help(ui: &MainWindow) {
    const URL: &str = "https://extensions.gnome.org/extension/615/appindicator-support/";
    let desktop = ["XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP", "DESKTOP_SESSION"]
        .into_iter().filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.trim().is_empty()).unwrap_or_default();
    let settings = ui.global::<Settings>();
    settings.set_gnome_tray(is_gnome(&desktop));
    let weak = ui.as_weak();
    settings.on_open_tray_help(move || {
        let weak = weak.clone();
        std::thread::spawn(move || {
            // Ask GNOME to dispatch HTTPS, including browsers installed via Flatpak.
            let opened = std::process::Command::new("gio").args(["open", URL])
                .status().is_ok_and(|status| status.success())
                || std::process::Command::new("xdg-open").arg(URL)
                    .status().is_ok_and(|status| status.success());
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.global::<Settings>().set_tray_help_url(if opened { "" } else { URL }.into());
            });
        });
    });
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) {
    let options = ui.global::<Settings>();
    options.on_audio_source_change({
        let weak = ui.as_weak();
        let state = state.clone();
        move |which, enabled| {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let prefs = &mut state.desktop.player.preferences;
            match which {
                0 => prefs.audio_alternatives = enabled,
                1 => prefs.audio_audius = enabled,
                2 => prefs.audio_element = enabled,
                3 => prefs.audio_server_first = enabled,
                _ => return,
            }
            publish(&ui, prefs);
            state.desktop.invalidate_alternatives();
            state.save_playback_preferences(&ui);
        }
    });
    options.on_music_server_login({
        let weak = ui.as_weak();
        let state = state.clone();
        move |address, key| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            if settings.get_music_server_busy() { return; }
            let state = state.borrow();
            let Some(owner) = state.desktop.account_owner().map(str::to_owned) else {
                settings.set_music_server_error("Not signed in".into());
                return;
            };
            let Some(server) = state.desktop.music_server() else { return };
            let address = address.to_string();
            let key = zeroize::Zeroizing::new(key.to_string());
            settings.set_music_server_busy(true);
            settings.set_music_server_error("".into());
            let weak = weak.clone();
            std::thread::spawn(move || {
                let result = server.configure(&owner, &address, &key);
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if !server.belongs_to(&owner) { return; }
                    let settings = ui.global::<Settings>();
                    settings.set_music_server_busy(false);
                    settings.set_music_server_connected(server.connected());
                    if result.is_err() { settings.set_music_server_error("Couldn’t complete this step. Try again.".into()); }
                });
            });
        }
    });
    if let Some(element) = state.borrow().catalog.as_ref().map(|c| c.element.clone()) {
        let weak = ui.as_weak();
        options.on_element_login(move |email, secret| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            if settings.get_element_busy() {return}
            settings.set_element_error("".into());
            if element.connected() {
                element.sign_out();
                settings.set_element_avatar(Default::default());
                settings.set_element_connected(false);
                settings.set_element_verify(false);
                return;
            }
            let element = element.clone();
            let epoch = element.epoch();
            let weak = weak.clone();
            let verify = settings.get_element_verify();
            settings.set_element_busy(true);
            let email = email.to_string();
            let secret = zeroize::Zeroizing::new(secret.to_string());
            std::thread::spawn(move || {
                let result = element.login(epoch, &email, &secret, verify);
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if element.epoch()!=epoch {return}
                    let settings = ui.global::<Settings>();
                    settings.set_element_busy(false);
                    settings.set_element_connected(element.connected());
                    settings.set_element_verify(matches!(result, Ok(false)));
                    if let Err(error) = result {
                        settings.set_element_error(if error == "Check your system keyring." {
                            error.into()
                        } else { "Couldn’t complete this step. Try again.".into() });
                    }
                });
            });
        });
    }
    install_playback(ui, state.clone());
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    state.borrow().desktop.providers.install(ui);
    options.set_presence_available(cfg!(any(target_os = "linux", target_os = "macos", target_os = "windows")));
    options.set_local_youtube_available(cfg!(any(target_os = "linux", target_os = "macos", target_os = "windows", target_os = "android")));
    options.on_change_option({
        let weak = ui.as_weak();
        let state = state.clone();
        move |option, value| {
            let Some(ui) = weak.upgrade() else { return };
            change_options(&ui, &mut state.borrow_mut(), |prefs| {
                *match option {
                    OptionId::AccountPlayback => &mut prefs.youtube_account_playback,
                    OptionId::LogoutYoutube => &mut prefs.logout_youtube,
                    OptionId::Prompt => &mut prefs.youtube_prompt,
                    OptionId::SyncLibrary => &mut prefs.youtube_library,
                    OptionId::AlsoLike => &mut prefs.yandex_also_like,
                    OptionId::SyncLanguage => &mut prefs.sync_language,
                    OptionId::SyncQuality => &mut prefs.sync_quality,
                    OptionId::SyncMix => &mut prefs.sync_mix,
                    OptionId::SyncCrossfade => &mut prefs.sync_crossfade,
                    OptionId::SyncEffects => &mut prefs.sync_effects,
                    OptionId::SyncTheme => {
                        if prefs.sync_theme != value {
                            let now = oryva_platform::connect::now();
                            prefs.theme_preference_version = now.max(prefs.theme_preference_version.saturating_add(1));
                            if value {
                                prefs.theme_version = now.max(prefs.theme_version.saturating_add(1));
                            }
                        }
                        &mut prefs.sync_theme
                    }
                    OptionId::DownloadLikes => &mut prefs.download_likes,
                    OptionId::Presence => &mut prefs.discord.enabled,
                    OptionId::Timeline => &mut prefs.discord.timeline,
                    OptionId::Artwork => &mut prefs.discord.artwork,
                    OptionId::ArtistBadge => &mut prefs.discord.artist_badge,
                    OptionId::Paused => &mut prefs.discord.paused,
                    OptionId::ListenButton => &mut prefs.discord.listen_button,
                    OptionId::DownloadButton => &mut prefs.discord.download_button,
                    OptionId::Format => return,
                } = value;
            });
            if option == OptionId::SyncLibrary {
                let settings = ui.global::<Settings>();
                crate::collections::library_rows(&ui, &state.borrow());
                if value && settings.get_youtube_connected() && state.borrow().youtube_playlists.is_empty() {
                    settings.invoke_youtube_library_refresh();
                }
            }
        }
    });
    options.on_set_discord_format({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            if let Some(ui) = weak.upgrade() && (0..5).contains(&index) {
                change_options(&ui, &mut state.borrow_mut(), |p| p.discord.format = index as u8);
            }
        }
    });
    options.on_rename_device({
        let weak = ui.as_weak();
        let state = state.clone();
        move |name| {
            let Some(ui) = weak.upgrade() else { return };
            change_options(&ui, &mut state.borrow_mut(), |p| p.device_name = name.trim().chars().take(40).collect());
        }
    });
    let settings = ui.global::<Settings>();
    let shortcut_feedback = Rc::new(Timer::default());
    settings.set_legacy_effects(std::env::var("ORYVA_UI_SETTINGS_RENDER").as_deref() == Ok("legacy"));
    settings.set_macos(cfg!(target_os = "macos"));
    #[cfg(target_os = "linux")]
    install_tray_help(ui);
    settings.set_ui_font(UI_FONT_FAMILY.into());
    settings.set_shortcut_counts(model(
        ShortcutScope::ALL.map(|scope| visible_shortcuts(scope).count() as i32).to_vec(),
    ));
    settings.on_show_recording_modifiers({
        let weak = ui.as_weak();
        move |mask| {
            if let Some(ui) = weak.upgrade() {
                let settings = ui.global::<Settings>();
                let held = modifiers(mask, ShortcutFormat::Display).collect::<Vec<_>>().join(" + ");
                if settings.get_recording_modifiers() != held.as_str() {
                    settings.set_recording_modifiers(held.into());
                    if settings.get_recording() != Action::None {
                        settings.invoke_refresh_shortcuts();
                    }
                }
            }
        }
    });
    settings.on_refresh_shortcuts({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                let settings = ui.global::<Settings>();
                if settings.get_page() == SettingsPage::Shortcuts {
                    publish_shortcuts(&settings, &state.borrow().desktop.player.preferences);
                }
            }
        }
    });
    settings.set_theme_order(model(THEME_ORDER.to_vec()));
    settings.set_themes(model(
        THEME_ORDER.iter().map(|&id| THEMES[id as usize].1.into()).collect(),
    ));
    settings.set_version(concat!("v", env!("CARGO_PKG_VERSION")).into());
    #[cfg(target_os = "android")]
    if let Some(version) = crate::android_media::app_version() {
        settings.set_version(format!("v{version}").into());
    }
    settings.set_device_phone(connect_device().kind == "phone");
    #[cfg(target_os = "android")]
    {
        let model_name = account_model();
        oryva_platform::account::set_session_device_name(&model_name);
        settings.set_account_model(model_name.into());
    }
    #[cfg(not(target_os = "android"))]
    {
        let weak = ui.as_weak();
        let _ = std::thread::Builder::new().name("oryva-device-model".into()).spawn(move || {
            let model = account_model();
            oryva_platform::account::set_session_device_name(&model);
            let _ = weak.upgrade_in_event_loop(move |ui| ui.global::<Settings>().set_account_model(model.into()));
        });
    }
    settings.set_account_platform(match std::env::consts::OS {
        "linux" => "Linux", "macos" => "macOS", "android" => "Android", "windows" => "Windows",
        "ios" => "iOS", other => other,
    }.into());
    settings.on_initial(|name| name.trim().chars().next().unwrap_or('O').to_uppercase().to_string().into());
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    {
        settings.set_about_links_available(true);
        settings.on_open_about_link({
            let weak = ui.as_weak();
            move |link| {
                let url = match link {
                    0 => "https://t.me/oryvamusic_chat",
                    1 => "https://discord.gg/sMhsNJuvRD",
                    2 => "https://github.com/OryvaMusicApp/Oryva-Native",
                    3 => "https://exportify.app/",
                    5 => "https://www.donationalerts.com/r/therikky_",
                    6 => "https://oryva.ink/privacy/",
                    4 => {
                        if let Some(ui) = weak.upgrade() {
                            update(&ui, false);
                        }
                        return;
                    }
                    _ => return,
                };
                let weak = weak.clone();
                let _ = std::thread::Builder::new().name("oryva-about-link".into()).spawn(move || {
                    if webbrowser::open(url).is_err() {
                        let _ = weak.upgrade_in_event_loop(|ui| {
                            ui.global::<Settings>().set_about_message("Could not open the link.".into());
                        });
                    }
                });
            }
        });
    }
    settings.on_select_page({
        let weak = ui.as_weak();
        let state = state.clone();
        move |page| {
            if let Some(ui) = weak.upgrade() {
                let settings = ui.global::<Settings>();
                settings.set_recording(Action::None);
                settings.set_shortcut_message("".into());
                let (title, description, _) = tab(page);
                settings.set_title(title.into());
                settings.set_description(description.into());
                settings.set_page(page);
                if page == SettingsPage::Audio && let Ok(state) = state.try_borrow() {
                    settings.set_music_server_connected(state.desktop.music_server().is_some_and(|s| s.connected()));
                    settings.set_music_server_error("".into());
                }
                if page == SettingsPage::Element && let Ok(state) = state.try_borrow() {
                    settings.set_element_connected(state.catalog.as_ref().is_some_and(|c| c.element.connected()));
                }
                settings.invoke_refresh_provider();
                if page == SettingsPage::Shortcuts {
                    // A hidden page may have skipped a preferences refresh.
                    if let Ok(state) = state.try_borrow() {
                        publish_shortcuts(&settings, &state.desktop.player.preferences);
                    }
                }
            }
        }
    });
    settings.on_search({
        let weak = ui.as_weak();
        let state = state.clone();
        move |text| {
            if let Some(ui) = weak.upgrade() {
                let settings = ui.global::<Settings>();
                if settings.get_query() == text && settings.get_recording() == Action::None {
                    // Closing settings can reset the local scope/query without
                    // changing the global text. Don't reuse the old filtered rows.
                    if settings.get_page() == SettingsPage::Shortcuts {
                        settings.invoke_refresh_shortcuts();
                    }
                    return;
                }
                settings.set_recording(Action::None);
                settings.set_shortcut_message("".into());
                search(
                    &settings,
                    &state.borrow().desktop.player.preferences,
                    text.as_str(),
                );
            }
        }
    });
    settings.invoke_select_page(SettingsPage::Playback);
    search(&settings, &state.borrow().desktop.player.preferences, "");
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    install_diagnostics(ui, state.clone());

    settings.on_find_shortcut({
        let state = state.clone();
        move |scope, key, modifiers| {
            find_shortcut(
                scope,
                &ShortcutBinding {
                    key: shortcut_key(&key),
                    modifiers,
                },
                &state.borrow().desktop.player.preferences,
            )
        }
    });
    settings.on_bind_shortcut({
        let weak = ui.as_weak();
        let state = state.clone();
        let feedback = shortcut_feedback.clone();
        move |scope, action, key, modifiers| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(shortcut) = scope
                .definitions()
                .iter()
                .find(|row| row.action == action && action != Action::Back)
            else {
                return;
            };
            let key = shortcut_key(&key);
            let Some(code) = key.chars().next().filter(|_| key.chars().count() == 1) else {
                return;
            };
            if !(code.is_alphanumeric()
                || code.is_ascii_punctuation()
                || code == ' '
                || named_key(code).is_some()
                || function_keys().contains(&code))
            {
                return;
            }
            if scope != ShortcutScope::Overlay
                && modifiers == (CONTROL | SHIFT)
                && code == 'v'
            {
                show_shortcut_error(&ui, &feedback, "This shortcut is reserved.");
                return;
            }
            let binding = ShortcutBinding { key, modifiers };
            if scope == ShortcutScope::System
                && !ui
                    .global::<Settings>()
                    .invoke_supported_global_key(binding.key.as_str().into(), modifiers)
            {
                show_shortcut_error(&ui, &feedback, "Use a supported key with at least one modifier.");
                return;
            }
            let mut state = state.borrow_mut();
            if update_shortcut(
                &ui,
                &mut state.desktop.player.preferences,
                scope,
                shortcut,
                binding,
                &feedback,
            ) {
                state.save_playback_preferences(&ui);
            }
        }
    });
    settings.on_reset_shortcut({
        let weak = ui.as_weak();
        let state = state.clone();
        let feedback = shortcut_feedback.clone();
        move |scope, action| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(shortcut) = scope
                .definitions()
                .iter()
                .find(|row| row.action == action && action != Action::Back)
            else {
                return;
            };
            let mut state = state.borrow_mut();
            if update_shortcut(
                &ui,
                &mut state.desktop.player.preferences,
                scope,
                shortcut,
                shortcut.default_binding(),
                &feedback,
            ) {
                state.save_playback_preferences(&ui);
            }
        }
    });
    settings.on_reset_all_shortcuts({
        let weak = ui.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = state.borrow_mut();
            let prefs = &mut state.desktop.player.preferences;
            for scope in ShortcutScope::ALL {
                scope.bindings_mut(prefs).clear();
            }
            let defaults = Preferences::default();
            prefs.volume_shortcut_repeats = defaults.volume_shortcut_repeats;
            prefs.volume_shortcut_step = defaults.volume_shortcut_step;
            publish(&ui, prefs);
            let settings = ui.global::<Settings>();
            search(&settings, prefs, &settings.get_query());
            state.save_playback_preferences(&ui);
        }
    });

    settings.on_set_toggle({
        let weak = ui.as_weak();
        let state = state.clone();
        move |setting, value| {
            let Some(ui) = weak.upgrade() else { return };
            let app = ui.global::<App>();
            let mut state = state.borrow_mut();
            let prefs = &mut state.desktop.player.preferences;
            let changed = match setting {
                crate::SettingsToggle::Autoplay => prefs.autoplay_similar != value,
                crate::SettingsToggle::PauseOnDeviceChange => prefs.pause_on_device_change != value,
                crate::SettingsToggle::Resume => (prefs.default_playback_context == DefaultPlaybackContext::Resume) != value,
                crate::SettingsToggle::VolumeRepeats => prefs.volume_shortcut_repeats != value,
                crate::SettingsToggle::GlobalShortcuts => prefs.global_shortcuts_enabled != value,
                crate::SettingsToggle::HideYandexImports => prefs.hide_yandex_imports != value,
                crate::SettingsToggle::HideElementImports => prefs.hide_element_imports != value,
                crate::SettingsToggle::HideSpotifyImports => prefs.hide_spotify_imports != value,
                crate::SettingsToggle::Liked => prefs.show_liked_collection != value,
                crate::SettingsToggle::CloseToTray => prefs.close_to_tray != value,
                crate::SettingsToggle::Cached => prefs.show_cached_collection != value,
                crate::SettingsToggle::Local => prefs.show_local_collection != value,
                crate::SettingsToggle::RememberCategory => prefs.remember_library_category != value,
                crate::SettingsToggle::RememberLayout => prefs.remember_library_layout != value,
                crate::SettingsToggle::ClassicCover => prefs.classic_mobile_cover != value,
                crate::SettingsToggle::OverlayEnabled => prefs.overlay.enabled != value,
                crate::SettingsToggle::OverlayRemember => prefs.overlay.remember_position != value,
                crate::SettingsToggle::OverlayTopmost => prefs.overlay.topmost != value,
                crate::SettingsToggle::OverlayAutoShow => prefs.overlay.auto_show != value,
            };
            match setting {
                crate::SettingsToggle::Autoplay => prefs.autoplay_similar = value,
                crate::SettingsToggle::PauseOnDeviceChange => prefs.pause_on_device_change = value,
                crate::SettingsToggle::Resume => {
                    prefs.default_playback_context = if value {
                        DefaultPlaybackContext::Resume
                    } else {
                        DefaultPlaybackContext::Empty
                    }
                }
                crate::SettingsToggle::Liked => prefs.show_liked_collection = value,
                crate::SettingsToggle::ClassicCover => prefs.classic_mobile_cover = value,
                crate::SettingsToggle::CloseToTray => prefs.close_to_tray = value,
                crate::SettingsToggle::Cached => prefs.show_cached_collection = value,
                crate::SettingsToggle::Local => prefs.show_local_collection = value,
                crate::SettingsToggle::HideYandexImports => prefs.hide_yandex_imports = value,
                crate::SettingsToggle::HideElementImports => prefs.hide_element_imports = value,
                crate::SettingsToggle::HideSpotifyImports => prefs.hide_spotify_imports = value,
                crate::SettingsToggle::RememberCategory => {
                    prefs.remember_library_category = value;
                    prefs.library_category = if value { app.get_library_tab() } else { 0 };
                }
                crate::SettingsToggle::RememberLayout => {
                    prefs.remember_library_layout = value;
                    prefs.library_list_layout = value && app.get_library_list();
                }
                crate::SettingsToggle::VolumeRepeats => prefs.volume_shortcut_repeats = value,
                crate::SettingsToggle::OverlayEnabled => prefs.overlay.enabled = value,
                crate::SettingsToggle::OverlayRemember => {
                    prefs.overlay.remember_position = value;
                    if !value { prefs.overlay.saved_position = None; }
                }
                crate::SettingsToggle::OverlayTopmost => prefs.overlay.topmost = value,
                crate::SettingsToggle::OverlayAutoShow => prefs.overlay.auto_show = value,
                crate::SettingsToggle::GlobalShortcuts => prefs.global_shortcuts_enabled = value,
            }
            publish(&ui, prefs);
            if changed { state.save_playback_preferences(&ui); }
            if matches!(
                setting,
                crate::SettingsToggle::Liked | crate::SettingsToggle::Local | crate::SettingsToggle::Cached
                | crate::SettingsToggle::HideYandexImports | crate::SettingsToggle::HideSpotifyImports
                | crate::SettingsToggle::HideElementImports
            ) {
                crate::collections::library_rows(&ui, &state);
            }
        }
    });
    settings.on_set_volume_step({
        let weak = ui.as_weak();
        let state = state.clone();
        move |step| {
            let Some(ui) = weak.upgrade() else { return };
            if matches!(step, 1 | 2 | 5 | 10) {
                let mut state = state.borrow_mut();
                let prefs = &mut state.desktop.player.preferences;
                if prefs.volume_shortcut_step == step as u8 { return; }
                prefs.volume_shortcut_step = step as u8;
                publish(&ui, prefs);
                state.save_playback_preferences(&ui);
            }
        }
    });
    settings.on_set_quality({
        let weak = ui.as_weak();
        let state = state.clone();
        move |download, index| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(&quality) = QUALITY_MODES.get(index as usize) else { return };
            let mut state = state.borrow_mut();
            if download {
                if quality == AudioQuality::Low { return; }
                state.desktop.player.preferences.download_quality = quality;
                ui.global::<Settings>().set_download_quality(index);
            } else {
                state.desktop.apply_stream_quality(quality);
                if let Some(remote) = &mut state.mirror {
                    remote.audio(crate::connect::AudioChange::Quality { index: index as u8 });
                }
                ui.global::<Settings>().set_quality(index);
            }
            state.save_playback_preferences(&ui);
        }
    });
    settings.on_set_theme({
        let weak = ui.as_weak();
        let state = state.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(&(id, _)) = THEMES.get(index as usize) else {
                return;
            };
            if state.borrow().desktop.player.preferences.theme_preset == id { return; }
            change_theme(&ui, &state, Some(id), None);
        }
    });
    settings.on_parse_theme_color(|text| {
        parse_color(&text).map_or_else(slint::Color::default, |rgb| {
            slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
        })
    });
    settings.on_format_theme_color(|color| {
        format!("#{:02X}{:02X}{:02X}", color.red(), color.green(), color.blue()).into()
    });
    settings.on_set_custom_color({
        let weak = ui.as_weak();
        let state = state.clone();
        move |value, tint| {
            let Some(ui) = weak.upgrade() else {
                return false;
            };
            let Some(color) = parse_color(&value) else {
                return false;
            };
            let color = format!("#{color:06x}");
            let tint = tint.clamp(0, 100) as u8;
            let color_changed = {
                let mut state = state.borrow_mut();
                let prefs = &mut state.desktop.player.preferences;
                let changed = prefs.custom_color != color;
                if !changed && prefs.custom_tint == tint { return true; }
                prefs.custom_tint = tint;
                changed
            };
            if color_changed {
                change_theme(&ui, &state, None, Some(color));
            } else {
                apply_theme(&ui, &state, false);
            }
            true
        }
    });
    settings.on_set_overlay_position({
        let weak = ui.as_weak();
        let state = state.clone();
        move |position| {
            let Some(ui) = weak.upgrade() else { return };
            if (0..=2).contains(&position) {
                let mut state = state.borrow_mut();
                let prefs = &mut state.desktop.player.preferences.overlay;
                prefs.position = position;
                prefs.saved_position = None;
                ui.global::<Settings>().set_overlay_position(position);
                state.save_playback_preferences(&ui);
                drop(state);
                ui.global::<Settings>().invoke_align_overlay();
            }
        }
    });
    settings.on_save_library_display(move |category, list| {
        let mut state = state.borrow_mut();
        let prefs = &mut state.desktop.player.preferences;
        if prefs.remember_library_category {
            prefs.library_category = category.clamp(0, 3);
        }
        if prefs.remember_library_layout {
            prefs.library_list_layout = list;
        }
    });
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn install_diagnostics(ui: &MainWindow, state: Rc<RefCell<State>>) {
    use std::{
        io::Write,
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    let settings = ui.global::<Settings>();
    let weak = ui.as_weak();
    let saved_folder = Arc::new(Mutex::new(None::<PathBuf>));
    settings.set_diagnostics_available(true);
    settings.on_run_diagnostics({
        let weak = weak.clone();
        let saved_folder = saved_folder.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            if settings.get_diagnostics_busy() {
                return;
            }
            let Some(catalog) = state.borrow().catalog.clone() else {
                settings.set_diagnostics_message("Network access is disabled.".into());
                return;
            };
            let playback = state.borrow().desktop.playback_diagnostics;
            settings.set_diagnostics_busy(true);
            let weak = ui.as_weak();
            let folder = saved_folder.clone();
            let result = std::thread::Builder::new()
                .name("oryva-connectivity-checks".into())
                .spawn(move || {
                    let result = catalog.check_connectivity();
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        let settings = ui.global::<Settings>();
                        let checks = match result {
                            Ok(checks) => checks,
                            Err(error) => {
                                settings.set_diagnostics_busy(false);
                                settings.set_diagnostics_message(error.into());
                                return;
                            }
                        };
                        let passed = checks.iter().filter(|check| check.reachable).count();
                        let time = chrono::Local::now();
                        let summary = format!("{passed}/{} reachable · {}", checks.len(), time.format("%-I:%M:%S %p"));
                        settings.set_diagnostics_message(summary.clone().into());
                        let report = serde_json::json!({
                            "platform": std::env::consts::OS,
                            "version": env!("CARGO_PKG_VERSION"),
                            "checks": checks,
                            "playback": playback,
                        });
                        let _ = slint::spawn_local(async move {
                            let chosen = rfd::AsyncFileDialog::new()
                                .add_filter("JSON report", &["json"])
                                .set_file_name(format!("oryva-connectivity-{}.json", time.format("%Y%m%d-%H%M%S")))
                                .save_file()
                                .await;
                            let settings = ui.global::<Settings>();
                            if let Some(file) = chosen {
                                let path = file.path();
                                let result = std::fs::OpenOptions::new()
                                    .write(true).create_new(true).open(path)
                                    .and_then(|mut file| {
                                        let written = file.write_all(report.to_string().as_bytes());
                                        if written.is_err() {
                                            drop(file);
                                            let _ = std::fs::remove_file(path);
                                        }
                                        written
                                    });
                                match result {
                                    Ok(()) => {
                                        let parent = path.parent().map(PathBuf::from);
                                        settings.set_diagnostics_saved(parent.is_some());
                                        *folder.lock().unwrap() = parent;
                                    }
                                    Err(error) => {
                                        let reason = if error.kind() == std::io::ErrorKind::AlreadyExists {
                                            "File already exists. Choose a new filename."
                                        } else {
                                            "Couldn't save the report."
                                        };
                                        settings.set_diagnostics_message(format!("{summary} · {reason}").into());
                                    }
                                }
                            }
                            settings.set_diagnostics_busy(false);
                        });
                    });
                });
            if result.is_err() {
                settings.set_diagnostics_busy(false);
                settings.set_diagnostics_message("Could not start connectivity checks.".into());
            }
        }
    });
    settings.on_open_diagnostics_folder(move || {
        let Some(path) = saved_folder.lock().unwrap().clone() else { return };
        let weak = weak.clone();
        #[cfg(target_os = "linux")]
        let file_manager = "xdg-open";
        #[cfg(target_os = "macos")]
        let file_manager = "open";
        #[cfg(target_os = "windows")]
        let file_manager = "explorer.exe";
        let _ = std::thread::Builder::new().name("oryva-report-folder".into()).spawn(move || {
            let result = std::process::Command::new(file_manager).arg(path).status();
            if result.is_err() || (!cfg!(target_os = "windows") && result.is_ok_and(|status| !status.success())) {
                let _ = weak.upgrade_in_event_loop(|ui| {
                    ui.global::<Settings>().set_diagnostics_message("Could not open the saved location.".into());
                });
            }
        });
    });
}

fn publish_overlay_binding(settings: &Settings, prefs: &Preferences) {
    let binding = TOGGLE_OVERLAY.effective_binding(ShortcutScope::System, prefs);
    settings.set_overlay_shortcut_customized(binding != TOGGLE_OVERLAY.default_binding());
    settings.set_overlay_shortcut(shortcut_parts(&binding, ShortcutFormat::Display).join(" + ").into());
}

fn update_shortcut(
    ui: &MainWindow,
    prefs: &mut Preferences,
    scope: ShortcutScope,
    shortcut: &Shortcut,
    binding: ShortcutBinding,
    feedback: &Timer,
) -> bool {
    let settings = ui.global::<Settings>();
    let conflicting = ShortcutScope::ALL
        .into_iter()
        .filter(|&other_scope| {
            other_scope == scope
                || prefs.global_shortcuts_enabled
                    && (scope == ShortcutScope::System || other_scope == ShortcutScope::System)
        })
        .find_map(|other_scope| {
            other_scope.definitions().iter().find(|other| {
                !binding.key.is_empty() && (other_scope != scope || other.action != shortcut.action)
                    && other.effective_binding(other_scope, prefs) == binding
            })
        });
    if let Some(other) = conflicting {
        let language = ui.global::<Settings>().get_shortcut_language() as usize;
        let message = crate::locale::lookup(language, "Already used by \"{action}\"")
            .replace("{action}", crate::locale::lookup(language, other.title));
        show_shortcut_error(ui, feedback, &message);
        return false;
    }
    let bindings = scope.bindings_mut(prefs);
    if binding == shortcut.default_binding() {
        bindings.remove(shortcut.id);
    } else {
        bindings.insert(shortcut.id.into(), binding);
    }
    settings.set_recording(Action::None);
    settings.set_shortcut_message("".into());
    if scope == ShortcutScope::System && shortcut.action == Action::ToggleOverlay {
        publish_overlay_binding(&settings, prefs);
    }
    search(&settings, prefs, &settings.get_query());
    true
}

fn show_shortcut_error(ui: &MainWindow, timer: &Timer, message: &str) {
    ui.global::<Settings>().set_shortcut_message(message.into());
    let weak = ui.as_weak();
    timer.start(TimerMode::SingleShot, Duration::from_millis(2500), move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<Settings>().set_shortcut_message("".into());
        }
    });
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn tray_help_is_specific_to_gnome() {
        assert!(super::is_gnome("GNOME"));
        assert!(super::is_gnome("ubuntu:GNOME"));
        assert!(super::is_gnome("gnome"));
        for desktop in ["", "KDE", "X-Cinnamon", "Hyprland", "GNOME-Flashback:Unity"] {
            assert!(!super::is_gnome(desktop));
        }
    }
    use super::*;

    #[test]
    fn account_search_opens_a_single_profile() {
        for query in ["", "сменить почту", "сессии", "password", "профиль"] {
            let groups = groups(query, false);
            assert!(groups[0].title.is_empty());
            assert_eq!(groups[0].tabs.row_count(), 1);
            assert_eq!(groups[0].tabs.row_data(0).unwrap().page, SettingsPage::Profile);
            let pages = groups.iter().flat_map(|group| group.tabs.iter())
                .filter(|tab| matches!(tab.page, SettingsPage::Profile | SettingsPage::Account))
                .map(|tab| tab.page).collect::<Vec<_>>();
            assert_eq!(pages, [SettingsPage::Profile], "{query}");
        }
    }

    #[test]
    fn search_keeps_reference_group_order_and_matches_russian_keywords() {
        assert_eq!(
            groups(" ", true)
                .iter()
                .map(|group| group.tabs.row_count())
                .collect::<Vec<_>>(),
            [1, 3, 2, 6, 2]
        );
        assert_eq!(groups("elemsocial.com", false)[0].tabs.row_data(0).unwrap().page, SettingsPage::Element);
        assert_eq!(groups("сменить почту", false)[0].tabs.row_data(0).unwrap().page, SettingsPage::Profile);
        assert_eq!(groups("из препорука", false)[0].tabs.row_data(0).unwrap().page, SettingsPage::Playback);
        let matched = groups("  ЭКВАЛАЙЗЕР  ", false);
        assert_eq!(matched.len(), 1);
        assert_eq!(
            matched[0].tabs.row_data(0).unwrap().page,
            SettingsPage::Audio
        );
        assert!(groups("no matching setting", false).is_empty());
        assert_eq!(groups("playlist mit importierten titeln ausblenden", false)[0].tabs.row_data(0).unwrap().page, SettingsPage::Yandex);
        assert!(groups("Качество стриминга", false).is_empty());
        for query in ["Качество скачивания", "Предпочтительное качество", "Экономия трафика"] {
            assert_eq!(groups(query, false)[0].tabs.row_data(0).unwrap().page, SettingsPage::Audio);
        }
        assert!(matches_settings_translation(AUDIO_SEARCH, 4..5, "отчёт о соединении"));
        assert!(!quality_matches("эквалайзер"));
    }

    #[test]
    fn search_matches_individual_controls_and_hides_other_rows() {
        #[cfg(not(target_os = "android"))]
        {
            assert!(matching_entries(PLAYBACK, "двойной клик").is_empty());
            assert!(groups("двойной клик", false).is_empty());
        }
        assert_eq!(matching_entries(OVERLAY, "запоминать положение")[0].id, SettingId::OverlayRemember);
        assert_eq!(matching_entries(PLAYBACK, "audio output device").iter().map(|row| row.id).collect::<Vec<_>>(), [SettingId::PauseOnDeviceChange]);
        assert_eq!(matching_entries(AUDIO, "audio output device")[0].id, SettingId::Output);
        for query in ["crossfade", "баланс каналов", "моно-аудио", "нормализация громкости"] {
            assert!(matching_entries(PLAYBACK, query).is_empty());
            assert_eq!(groups(query, false)[0].tabs.row_data(0).unwrap().page, SettingsPage::Audio);
        }
        assert!(matching_entries(PLAYBACK, "play instantly").is_empty());
        assert!(matching_entries(PLAYBACK, "queue behavior").is_empty());
        assert_eq!(groups("queue behavior", false)[0].tabs.row_data(0).unwrap().page, SettingsPage::Playback);
        assert_eq!(matching_entries(APPEARANCE, "overall appearance").len(), 1);
        #[cfg(any(target_os = "linux", windows))]
        {
            assert_eq!(matching_entries(PLAYBACK, "трей")[0].id, SettingId::CloseToTray);
            assert!(matching_entries(APPEARANCE, "трей").is_empty());
        }
        assert_eq!(matching_entries(APPEARANCE, "remember").len(), 2);
        assert_eq!(matching_entries(APPEARANCE, "язык")[0].id, SettingId::Language);
        assert_eq!(matching_entries(APPEARANCE, "idioma")[0].id, SettingId::Language);
        assert!(matching_entries(APPEARANCE, "youtube").is_empty());
    }

    #[test]
    fn shortcut_grid_fits_two_equal_cards_or_one_on_narrow_screens() {
        assert_eq!(shortcut_columns(551.0), 1);
        for width in [552.0, 598.0, 900.0] {
            assert_eq!(shortcut_columns(width), 2);
            for (scope, rows) in ShortcutScope::ALL.into_iter().zip([6, 5, 6]) {
                assert_eq!(visible_shortcuts(scope).count().div_ceil(shortcut_columns(width)), rows);
            }
        }
    }

    #[test]
    fn shortcut_filter_prioritizes_local_actions_and_preserves_settings_volume_search() {
        assert_eq!(
            shortcut_filter("  ТЕКСТ ПЕСНИ ", "Volume step"),
            ("текст песни".to_string(), false)
        );
        assert_eq!(shortcut_filter("  ", "Mute"), (String::new(), true));
        assert_eq!(shortcut_filter("", "  Mute "), ("mute".to_string(), false));
        for query in [
            "volume step", "when holding a key", "шаг громкости", "если удерживать",
            "менять дальше", "один шаг", "lautstärkeschritt", "teclas de volumen",
        ] {
            assert!(shortcut_filter("", query).1, "{query}");
            assert!(!shortcut_filter(query, "").1, "{query}");
            assert!(groups(query, false).iter().any(|group|
                group.tabs.iter().any(|tab| tab.page == SettingsPage::Shortcuts)));
        }
    }

    fn shortcut_results(prefs: &Preferences, query: &str) -> Vec<(ShortcutScope, Action)> {
        ShortcutScope::ALL
            .into_iter()
            .flat_map(|scope| {
                matching_shortcuts(scope, prefs, query).map(move |(row, _)| (scope, row.action))
            })
            .collect()
    }

    #[test]
    fn shortcut_search_uses_localized_titles_descriptions_and_scope_labels() {
        use ShortcutScope::{Main, Overlay, System};
        let prefs = Preferences::default();
        let results = |query: &str| shortcut_results(&prefs, query);
        assert_eq!(results("заглушить"), [(Main, Action::Mute), (System, Action::Mute)]);
        assert_eq!(results("быстро открыть окно поиска"), [(Main, Action::Search)]);
        assert_eq!(results("текст песни"), [(Main, Action::Lyrics)]);
        assert_eq!(results("главное окно"), [(Overlay, Action::FocusMain), (System, Action::FocusMain)]);
        assert_eq!(results("следующий трек"), [(Main, Action::Next), (Overlay, Action::Next), (System, Action::Next)]);
        assert_eq!(results("мини-плеер"), [(System, Action::ToggleOverlay)]);
        for (query, scope, count) in [
            ("haupt-app", Main, 12),
            ("überlagerung", Overlay, 9),
            ("глобальное", System, 11),
            ("глобальные", System, 11),
        ] {
            let rows = results(query);
            assert_eq!(rows.len(), count, "{query}");
            assert!(rows.iter().all(|&(s, _)| s == scope));
        }
        assert!(results("nexttrack").is_empty());
        assert!(results("escape").is_empty());
        assert!(!groups("escape", false).iter().any(|group|
            group.tabs.iter().any(|tab| tab.page == SettingsPage::Shortcuts)));
    }

    #[test]
    fn shortcut_search_tracks_rebindings_and_only_offers_an_available_alternate() {
        use ShortcutScope::Main;
        let mut prefs = Preferences::default();
        let alternate = search_alternate();
        let query = if cfg!(target_os = "macos") { "cmd + l" } else { "ctrl + l" };
        assert_eq!(shortcut_results(&prefs, query), [(Main, Action::Search)]);
        assert_eq!(shortcut_results(&prefs, &format!("({query})")), [(Main, Action::Search)]);
        assert_eq!(shortcut_results(&prefs, "control+right"), [(Main, Action::Next)]);
        assert_eq!(shortcut_results(&prefs, "ctrl + right"), [(Main, Action::Next)]);
        prefs.main_shortcuts.insert("search".into(), SEARCH.default_binding());
        assert_eq!(find_shortcut(Main, &alternate, &prefs), Action::Search);
        prefs.main_shortcuts.insert("nextTrack".into(), alternate.clone());
        assert_eq!(find_shortcut(Main, &alternate, &prefs), Action::Next);
        assert_eq!(shortcut_results(&prefs, query), [(Main, Action::Next)]);
        assert!(shortcut_results(&prefs, "control+right").is_empty());
        prefs.main_shortcuts.remove("nextTrack");
        prefs.main_shortcuts.insert("search".into(), ShortcutBinding {
            key: "Ь".into(),
            modifiers: ALT | SHIFT,
        });
        assert_eq!(find_shortcut(Main, &alternate, &prefs), Action::None);
        assert!(shortcut_results(&prefs, query).is_empty());
        assert_eq!(shortcut_results(&prefs, "alt+shift+m"), [(Main, Action::Search)]);
    }

    #[test]
    fn shortcut_labels_distinguish_recording_text_from_platform_keycaps() {
        let binding = ShortcutBinding {
            key: char::from(Key::PageDown).to_string(),
            modifiers: CONTROL | ALT | SHIFT | META,
        };
        let caps = shortcut_parts(&binding, ShortcutFormat::Keycap);
        let display = shortcut_parts(&binding, ShortcutFormat::Display);
        if cfg!(target_os = "macos") {
            assert_eq!(caps, ["Ctrl", "⌥", "⇧", "⌘", "PageDown"]);
            assert_eq!(display, ["Ctrl", "Opt", "Shift", "Cmd", "PageDown"]);
        } else {
            assert_eq!(caps, ["Ctrl", "Alt", "Shift", "Win", "PageDown"]);
            assert_eq!(caps, display);
        }
        assert!(binding_matches(&binding, "control+alt+shift+command+pagedown"));
        assert_eq!(key_label(&char::from(Key::F24).to_string()), "F24");
        assert_eq!(key_label(&shortcut_key(&char::from(Key::Backtab).to_string())), "Tab");
        assert_eq!(key_label("+"), "Plus");
        assert_eq!(shortcut_key("ґ"), "\\");
        assert_eq!(shortcut_key("Ь"), "m");
    }
}
