//! Drives the real Slint window through public pointer/key events.
use std::{cell::{Cell, RefCell}, rc::Rc, time::{Duration, Instant}};

use slint::{
    ComponentHandle, LogicalPosition, Model, PhysicalSize, Timer, TimerMode, Window,
    platform::{Key, PointerEventButton, WindowEvent},
};

use crate::{App, Auth, MainWindow, Shell, ShortcutAction, ShortcutScope, State};

/// Exercise both layouts without a session or calls to the account service.
pub fn seed_profile(ui: &MainWindow, state: &State, own: bool) {
    let app = ui.global::<App>();
    let mut card = crate::ProfileCard {
        owner: "liner:fixture".into(), display_name: "Test listener".into(),
        username: "test_listener".into(), bio: "Music for a rainy afternoon.".into(),
        can_share: true, can_follow: !own,
        avatar_slot: state.track_cover_slots.row_data(0).unwrap_or_default(),
        banner_slot: state.track_cover_slots.row_data(1).unwrap_or_default(),
        tracks: slint::ModelRc::new(slint::VecModel::from(state.liked_rows().take(1)
            .map(|index| state.track_row(index)).collect::<Vec<_>>())),
        ..Default::default()
    };
    crate::profile::stats(&mut card, &oryva_core::account::Profile {
        listened_duration_ms: Some(5_400_000.0), liked_tracks_count: Some(112),
        followers_count: Some(12), following_count: Some(9), ..Default::default()
    });
    if own {
        let auth = ui.global::<Auth>();
        auth.set_enabled(true);
        auth.set_name(card.display_name.clone());
        auth.set_username(card.username.clone());
        auth.set_privacy(slint::ModelRc::new(slint::VecModel::from(vec![crate::PrivacyOption {
            key: 0, title: "Public profile".into(), description: "Allow others to search for your profile and view your public information.".into(), checked: true,
        }])));
        app.set_account_profile(card);
        app.invoke_nav(4);
        ui.global::<crate::Settings>().invoke_select_page(crate::SettingsPage::Profile);
    } else {
        let link = crate::CollectionRow {
            kind: crate::collections::USER, id: "liner:friend".into(),
            title: "Test friend".into(), cover_slot: card.avatar_slot, ..Default::default()
        };
        card.bio_lines = slint::ModelRc::new(slint::VecModel::from([1, 2, 3, 1].map(|count| {
            slint::ModelRc::new(slint::VecModel::from(vec![link.clone(); count]))
        }).to_vec()));
        app.set_detail(crate::CollectionRow { kind: crate::collections::USER, ..Default::default() });
        app.set_public_profile(card);
        app.set_detail_ready(true);
        app.invoke_nav(9);
    }
}

pub fn seed_followers(ui: &MainWindow, state: &State) {
    let rows = (0..7).map(|i| {
        let person = serde_json::from_value(serde_json::json!({
            "id": format!("fixture-{i}"),
            "username": if i == 6 { String::new() } else { format!("listener_{i}") },
            "displayName": if i == 6 { "Скрытый профиль".to_owned() } else { format!("Listener {i}") },
            "authBackend": "liner"
        })).unwrap();
        let mut row = crate::profile::follow_row(&person);
        if (1..6).contains(&i) {
            row.profile.cover_slot = state.track_cover_slots.row_data(i).unwrap_or_default();
        }
        row
    }).collect::<Vec<_>>();
    let dialog = ui.global::<crate::FollowList>();
    dialog.set_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
    dialog.set_open(true);
}

pub fn start_settings(ui: &MainWindow, state: Rc<RefCell<State>>, assets: std::path::PathBuf) -> Timer {
    #[cfg(target_os = "linux")]
    if std::env::var("ORYVA_UI_GLOBAL_SHORTCUT_SMOKE").as_deref() == Ok("portal") {
        return start_portal_smoke(ui);
    }
    // On slow renderers the first popup frame and the next smoke tick
    // can coincide. Exercise the same controls with fully revealed rows.
    #[cfg(target_os = "macos")]
    ui.global::<App>().set_reduced_motion(true);
    let weak = ui.as_weak();
    let mut step = 0;
    let global_smoke = std::env::var_os("ORYVA_UI_GLOBAL_SHORTCUT_SMOKE").is_some();
    let mut global_wait = None;
    let mut entrance_frame = None;
    let mut reveal_wait = None;
    let mut remote_theme_checked = false;
    let snapshot_start = Instant::now();
    let mut popup_phase = 0;
    let timer = Timer::default();
    // Let the modal's 280 ms entrance settle before clicking fixed coordinates.
    timer.start(TimerMode::Repeated, Duration::from_millis(340), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<crate::Settings>();
        if settings.get_revealing() {
            let started = reveal_wait.get_or_insert_with(Instant::now);
            assert!(started.elapsed() < Duration::from_secs(5), "theme reveal stuck at step {step}");
            return;
        }
        reveal_wait = None;
        let app = ui.global::<App>();
        let shell = ui.global::<Shell>();
        let window = ui.window();
        let scale = window.scale_factor();
        let size = window.size();
        let width = size.width as f32 / scale;
        let height = size.height as f32 / scale;
        let dialog_width = 900.0_f32.min(width - 32.0);
        let left = (width - dialog_width) / 2.0;
        let top = (height - 700.0_f32.min(height * 0.92)) / 2.0;
        let right = left + dialog_width;
        let scroll_backdrop = || window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(right + 20.0, top + 110.0),
            delta_x: 0.0, delta_y: -120.0,
        });
        // Every opening (including re-opening after Escape) starts the
        // entrance animation on its first frame, not at click dispatch.
        if matches!(step, 1 | 9 | 13 | 15) && entrance_frame != Some(step) {
            assert!(shell.get_settings_open(), "settings did not open at step {step}");
            entrance_frame = Some(step);
            return;
        }
        match step {
            0 => {
                if !remote_theme_checked && !app.get_reduced_motion() {
                    // The timer starts before the window is shown; Xvfb can still be initializing.
                    match window.take_snapshot() {
                        Ok(frame) if size.width > 0 && size.height > 0
                            && frame.width() == size.width && frame.height() == size.height => {}
                        _ if snapshot_start.elapsed() < Duration::from_secs(5) => return,
                        Err(error) => panic!("initial theme snapshot failed: {error}"),
                        Ok(frame) => panic!("initial theme snapshot {}x{} for window {size:?}",
                            frame.width(), frame.height()),
                    }
                    remote_theme_checked = true;
                    let original = state.borrow().desktop.player.preferences.theme_preset.clone();
                    state.borrow_mut().desktop.player.preferences.theme_preset =
                        if settings.get_theme() == 8 { "dark" } else { "light" }.into();
                    crate::settings::apply_theme(&ui, &state, true);
                    assert!(!shell.get_settings_open() && settings.get_revealing());
                    assert!(settings.get_previous_theme().size().width > 0);
                    assert!(settings.get_next_theme().size().width > 0);
                    assert!((settings.get_reveal_x() - width / 2.).abs() < 1.);
                    state.borrow_mut().desktop.player.preferences.theme_preset = original;
                    return;
                }
                if remote_theme_checked {
                    assert!(ui.get_theme_intermediate_frame(), "remote theme switched instantly");
                    crate::settings::publish(&ui, &state.borrow().desktop.player.preferences);
                }
                ui.global::<crate::Language>().invoke_select(0);
                click(window, 35.0, height - 40.0);
            }
            1 => {
                assert!(shell.get_settings_open());
                assert_eq!(settings.get_page(), crate::SettingsPage::Playback);
                drag(window, right + 20.0, top + 110.0, top + 140.0);
                assert!(shell.get_settings_open(), "dragging the backdrop must not dismiss settings");
                scroll_backdrop();
                assert!(settings.get_autoplay());
                click(window, right - 64.0, top + 150.0);
                assert!(!settings.get_autoplay(), "autoplay switch did not receive the click");
            }
            2 => {
                assert_eq!(app.get_scroll_offset(), 0.0, "scrolling the backdrop moved Home");
                assert!(!settings.get_playback_entries().iter().any(|e| e.id == crate::SettingId::TrackClick));
                click(window, right - 85.0, top + 202.0);
                assert!(!settings.get_resume(), "startup mode did not change");
            }
            3 => {
                click(window, left + 106.0, top + 34.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "Overall appearance".into() });
                assert_eq!(settings.get_page(), crate::SettingsPage::Appearance);
                assert_eq!(settings.get_groups().row_count(), 1);
                assert_eq!(settings.get_theme_entries().row_count(), 1);
                assert_eq!(settings.get_library_entries().row_count(), 0);
            }
            4 => {
                // LibraryPopup reveals the rows after the opening click.
                if popup_phase == 0 {
                    click(window, right - 110.0, top + 98.0);
                    popup_phase = 1;
                    return;
                }
                popup_phase = 0;
                click(window, right - 110.0, top + 368.0);
                assert_eq!(settings.get_theme(), 2, "theme menu did not select Violet");
            }
            5 => {
                if !app.get_reduced_motion() {
                    assert!(ui.get_theme_intermediate_frame(), "theme switched without a circular transition");
                }
                // Choose another row in the same popup, restore Violet, then dismiss explicitly.
                if popup_phase == 0 {
                    click(window, right - 110.0, top + 325.0);
                    assert_eq!(settings.get_theme(), 0, "theme menu closed after selection");
                    popup_phase = 1;
                    return;
                }
                if popup_phase == 1 {
                    click(window, right - 110.0, top + 368.0);
                    assert_eq!(settings.get_theme(), 2);
                    popup_phase = 2;
                    return;
                }
                if popup_phase == 2 {
                    window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                    assert!(shell.get_settings_open(), "Escape should close only the theme menu");
                    popup_phase = 3;
                    return;
                }
                popup_phase = 0;
                #[cfg(any(target_os = "linux", windows))]
                {
                    click(window, left + 222.0, top + 34.0);
                    assert!(settings.get_query().is_empty(), "theme menu blocked the search clear button");
                    window.dispatch_event(WindowEvent::KeyPressed { text: "Minimize to tray".into() });
                    assert_eq!(settings.get_page(), crate::SettingsPage::Playback);
                    assert!(!settings.get_tray_available());
                    #[cfg(target_os = "linux")]
                    {
                        let clicked = Rc::new(std::cell::Cell::new(false));
                        let seen = clicked.clone();
                        settings.on_open_tray_help(move || seen.set(true));
                        settings.set_gnome_tray(true);
                        click(window, right - 110.0, top + 161.0);
                        assert!(clicked.get(), "GNOME extension link must receive pointer clicks");
                        settings.set_gnome_tray(false);
                        clicked.set(false);
                        click(window, right - 110.0, top + 161.0);
                        assert!(!clicked.get(), "GNOME help must be hidden on other desktops");
                    }
                    assert!(settings.get_close_to_tray());
                    click(window, right - 64.0, top + 101.0);
                    assert!(settings.get_close_to_tray(), "unavailable tray must preserve the preference");
                    settings.set_tray_available(true);
                    click(window, right - 64.0, top + 98.0);
                    assert!(!settings.get_close_to_tray(), "available tray must allow disabling");
                    settings.set_tray_available(false);
                    click(window, right - 64.0, top + 101.0);
                    assert!(!settings.get_close_to_tray(), "cannot enable an unavailable tray");
                }
                click(window, left + 222.0, top + 34.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "Liked Songs".into() });
                assert_eq!(settings.get_theme_entries().row_count(), 0);
                assert_eq!(settings.get_library_entries().row_count(), 1);
                click(window, right - 64.0, top + 126.0);
                assert!(!settings.get_show_liked(), "Library visibility switch did not change");
                assert!(!app.get_library_rows().iter().any(|row| row.kind == 0));
                click(window, left + 222.0, top + 34.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "Equalizer".into() });
                assert_eq!(settings.get_page(), crate::SettingsPage::Audio);
            }
            6 => {
                assert!(!settings.get_show_quality() && !settings.get_show_diagnostics());
                click(window, right - 60.0, top + 102.0);
                assert!(app.get_eq_enabled(), "equalizer switch did not change");
                click(window, left + 222.0, top + 34.0);
                click(window, left + 102.0, top + 282.0);
                assert_eq!(settings.get_page(), crate::SettingsPage::Shortcuts);
                assert_eq!(settings.get_shortcut_counts().iter().collect::<Vec<_>>(), [12, 9, 11]);
                assert_eq!(settings.get_shortcut_rows().row_count(), 6);
                settings.invoke_set_logout_downloads(0);
                settings.invoke_change_option(crate::IntegrationOption::LogoutYoutube, true);
                settings.invoke_bind_shortcut(ShortcutScope::System, ShortcutAction::Mute, Key::F9.into(), 0);
                assert_eq!(settings.invoke_find_shortcut(ShortcutScope::System, Key::F9.into(), 0), ShortcutAction::Mute);
                settings.invoke_reset_shortcut(ShortcutScope::System, ShortcutAction::Mute);
                assert_eq!(settings.invoke_find_shortcut(ShortcutScope::System, Key::F9.into(), 0), ShortcutAction::None);
                click(window, left + 585.0, top + 96.0);
                assert_eq!(settings.get_shortcut_scope(), ShortcutScope::Overlay);
                assert_eq!(settings.get_shortcut_rows().iter().map(|row| row.entries.row_count()).collect::<Vec<_>>(), [2, 2, 2, 2, 1]);
                assert_eq!(settings.get_shortcut_rows().iter().map(|row| row.entries.row_count()).sum::<usize>(), 9);
            }
            7 => {
                click(window, right - 80.0, top + 578.0);
                click(window, right - 65.0, top + 628.0);
                assert!(!settings.get_volume_repeats(), "repeat mode did not change");
                assert_eq!(settings.get_volume_step(), 10, "volume step did not change");
                window.dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(left + 100.0, top + 400.0),
                    delta_x: 0.0, delta_y: -360.0,
                });
            }
            8 => {
                assert_eq!(app.get_scroll_offset(), 0.0, "scrolling settings moved Home");
                click(window, left + 100.0, height - top - 40.0);
                assert_eq!(settings.get_page(), crate::SettingsPage::About, "settings navigation did not scroll");
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(!shell.get_settings_open());
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::DownArrow.into() });
                assert!((app.get_volume() - 0.81).abs() < 0.0001, "volume key did not use the 10% step");
                window.dispatch_event(WindowEvent::KeyPressRepeated { text: Key::DownArrow.into() });
                assert!((app.get_volume() - 0.81).abs() < 0.0001, "holding the volume key repeated when disabled");
                window.dispatch_event(WindowEvent::KeyReleased { text: Key::DownArrow.into() });
                window.dispatch_event(WindowEvent::KeyPressed { text: "m".into() });
                assert_eq!(app.get_volume(), 0.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "m".into() });
                assert!((app.get_volume() - 0.81).abs() < 0.0001, "unmute did not restore volume");
                click(window, 35.0, height - 40.0);
            }
            9 => {
                click(window, left + 106.0, top + 34.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "Download quality".into() });
                assert_eq!(settings.get_page(), crate::SettingsPage::Audio);
                assert!(settings.get_show_quality() && !settings.get_show_diagnostics());
                settings.invoke_change_mix(true, 2, true, -35);
                assert!(settings.get_normalize_volume() && settings.get_mono_audio());
                assert_eq!(settings.get_channel_balance(), -35);
            }
            10 => {
                match popup_phase {
                    0 => click(window, right - 110.0, top + 101.0),
                    1 => {
                        window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                        assert!(shell.get_settings_open(), "Escape should close only the quality menu");
                        window.dispatch_event(WindowEvent::KeyPressed { text: Key::Return.into() });
                    }
                    2 => {
                        for key in [Key::DownArrow, Key::DownArrow, Key::Return] {
                            window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                        }
                    }
                    _ => {}
                }
                if popup_phase < 3 {
                    popup_phase += 1;
                    return;
                }
                popup_phase = 0;
                assert_eq!((settings.get_quality(), settings.get_download_quality()), (2, 0));
                settings.invoke_set_quality(true, 1);
                settings.invoke_set_quality(true, 2);
                assert_eq!((settings.get_quality(), settings.get_download_quality()), (2, 1));
                click(window, left + 222.0, top + 34.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "Pause on device change".into() });
                assert!(settings.get_pause_on_device_change());
                click(window, right - 64.0, top + 98.0);
                assert!(!settings.get_pause_on_device_change());
            }
            11 => {
                let restored = crate::desktop::Desktop::open(&assets, None, true, None, true)
                    .expect("reopen fixture before a playback checkpoint");
                let prefs = &restored.player.preferences;
                assert!(!prefs.autoplay_similar);
                assert!(prefs.normalize_volume && prefs.mono_audio);
                assert_eq!((prefs.normalization_level, prefs.channel_balance), (2, -35));
                assert_eq!(prefs.track_double_click_behavior, "play");
                assert_eq!(prefs.default_playback_context, oryva_core::player_state::DefaultPlaybackContext::Empty);
                assert!(!prefs.pause_on_device_change);
                assert_eq!(
                    prefs.audio_quality,
                    oryva_core::player_state::AudioQuality::Low,
                    "quality selection was not written to the scoped snapshot",
                );
                assert_eq!(prefs.download_quality, oryva_core::player_state::AudioQuality::Standard);
                click(window, left + 222.0, top + 34.0);
                click(window, left + 102.0, top + 282.0);
                assert_eq!(settings.get_page(), crate::SettingsPage::Shortcuts);
                click(window, left + 420.0, top + 140.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "Toggle audio mute".into() });
                assert_eq!(settings.get_shortcut_rows().row_count(), 1);
                click(window, left + 350.0, top + 194.0);
                assert_eq!(settings.get_recording(), crate::ShortcutAction::Mute);
                window.dispatch_event(WindowEvent::KeyPressed { text: "q".into() });
                assert!(settings.get_shortcut_message().contains("Already used"));
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(shell.get_settings_open());
                assert_eq!(settings.get_recording(), ShortcutAction::None);
                click(window, left + 350.0, top + 194.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "u".into() });
                assert_eq!(settings.get_recording(), crate::ShortcutAction::None);
                assert_eq!(settings.get_shortcut_rows().row_data(0).unwrap().entries.row_data(0).unwrap().keys.row_data(0).unwrap(), "U");
                assert!(settings.get_shortcut_rows().row_data(0).unwrap().entries.row_data(0).unwrap().customized);
                let restored = crate::desktop::Desktop::open(&assets, None, true, None, true)
                    .expect("reopen fixture after binding");
                assert_eq!(restored.player.preferences.main_shortcuts.get("toggleMute").map(|binding| binding.key.as_str()), Some("u"));
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(!shell.get_settings_open());
                window.dispatch_event(WindowEvent::KeyPressed { text: "m".into() });
                assert!((app.get_volume() - 0.81).abs() < 0.0001, "old binding remained active");
                window.dispatch_event(WindowEvent::KeyPressed { text: "u".into() });
                assert_eq!(app.get_volume(), 0.0, "new shortcut did not mute");
                window.dispatch_event(WindowEvent::KeyPressed { text: "u".into() });
                scroll_backdrop();
            }
            12 => {
                assert!(app.get_scroll_offset() < 0.0, "Home should scroll again after closing settings");
                click(window, 35.0, height - 40.0);
            }
            13 => {
                click(window, left + 106.0, top + 34.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: "Switch to main window".into() });
                assert_eq!(settings.get_page(), crate::SettingsPage::Shortcuts);
                assert_eq!(settings.get_shortcut_rows().row_count(), 1);
                click(window, left + 350.0, top + 194.0);
                assert_eq!(settings.get_recording_scope(), ShortcutScope::Overlay);
                assert_eq!(settings.get_recording(), ShortcutAction::FocusMain);
                window.dispatch_event(WindowEvent::KeyPressed { text: "l".into() });
                assert!(settings.get_shortcut_message().contains("Already used"));
                window.dispatch_event(WindowEvent::KeyPressed { text: "q".into() });
                assert_eq!(settings.get_recording(), ShortcutAction::None);
                assert_eq!(settings.get_shortcut_rows().row_data(0).unwrap().entries.row_data(0).unwrap().keys.row_data(0).unwrap(), "Q");
                assert_eq!(settings.invoke_find_shortcut(ShortcutScope::Main, "q".into(), 0), ShortcutAction::Queue);
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
            }
            14 => {
                settings.invoke_set_theme(8);
                assert!(ui.global::<crate::Theme>().get_light());
                settings.invoke_set_theme(10);
                assert!(!settings.invoke_set_custom_color("invalid".into(), 0));
                assert!(settings.invoke_set_custom_color("#1234ab".into(), 0));
                assert_eq!(settings.get_custom_color(), "#1234AB");
                let theme = ui.global::<crate::Theme>();
                let neutral = theme.get_canvas();
                assert!(settings.invoke_set_custom_color("#1234ab".into(), 100));
                assert_ne!(neutral, theme.get_canvas());
                assert!(!theme.get_switching());
                crate::connection_issue(&ui, crate::NetworkIssue::Home);
                ui.set_network_muted(true);
                crate::connection_issue(&ui, crate::NetworkIssue::Updates);
                crate::connection_restored(&ui, crate::NetworkIssue::Updates);
                assert!(ui.get_network_muted());
                crate::connection_restored(&ui, crate::NetworkIssue::Home);
                assert!(!ui.get_network_muted());
                assert_eq!(ui.get_network_issue(), crate::NetworkIssue::Idle);
                settings.invoke_set_theme(2);
                #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
                {
                    settings.invoke_set_toggle(crate::SettingsToggle::OverlayRemember, true);
                    settings.invoke_set_overlay_position(2);
                    settings.invoke_show_overlay();
                    assert!(settings.get_overlay_open(), "overlay window did not open");
                    settings.invoke_set_overlay_position(0);
                    settings.invoke_show_overlay();
                    assert!(!settings.get_overlay_open());

                    let overlay = crate::overlay::create(&ui).expect("create overlay for key events");
                    settings.invoke_bind_shortcut(ShortcutScope::Overlay, ShortcutAction::VolumeDown, "u".into(), 0);
                    overlay.show().expect("show overlay for key events");
                    overlay.invoke_activate();
                    overlay.window().dispatch_event(WindowEvent::KeyPressed { text: Key::DownArrow.into() });
                    assert!((app.get_volume() - 0.81).abs() < 0.0001, "old overlay binding remained active");
                    overlay.window().dispatch_event(WindowEvent::KeyPressed { text: "u".into() });
                    assert!((app.get_volume() - 0.64).abs() < 0.0001, "new overlay binding did not change volume");
                    overlay.hide().expect("hide overlay after key events");
                    settings.invoke_reset_shortcut(ShortcutScope::Overlay, ShortcutAction::VolumeDown);
                    assert_eq!(settings.invoke_find_shortcut(ShortcutScope::Overlay, Key::DownArrow.into(), 0), ShortcutAction::VolumeDown);
                }
                let mut state = state.borrow_mut();
                state.desktop.save_session(shell.get_expanded()).expect("save fixture settings");
                let restored = crate::desktop::Desktop::open(&assets, None, true, None, true)
                    .expect("reopen fixture settings");
                let prefs = &restored.player.preferences;
                assert!(!prefs.autoplay_similar);
                assert_eq!(prefs.track_double_click_behavior, "play");
                assert!(prefs.overlay.remember_position);
                assert_eq!(prefs.overlay.position, 0);
                assert_eq!(prefs.default_playback_context, oryva_core::player_state::DefaultPlaybackContext::Empty);
                assert_eq!(prefs.theme_preset, "violet");
                assert_eq!(prefs.custom_color, "#1234ab");
                assert!(!prefs.pause_on_device_change);
                assert_eq!(prefs.audio_quality, oryva_core::player_state::AudioQuality::Low);
                assert_eq!(prefs.main_shortcuts["toggleMute"].key, "u");
                assert_eq!(prefs.logout_downloads, oryva_core::player_state::LogoutDownloads::Ask);
                assert!(prefs.logout_youtube);
                assert_eq!(prefs.overlay_shortcuts["focusMainWindow"].key, "q");
                assert!(!prefs.show_liked_collection);
                #[cfg(any(target_os = "linux", windows))]
                assert!(!prefs.close_to_tray);
                assert!(prefs.is_eq_enabled);
                assert_eq!(prefs.volume_shortcut_step, 10);
                assert!(!prefs.volume_shortcut_repeats);
                drop(state);
                click(window, 35.0, height - 40.0);
            }
            15 => {
                click(window, right - 44.0, top + 141.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(shell.get_settings_open());
                assert_eq!(settings.invoke_find_shortcut(ShortcutScope::Overlay, "q".into(), 0), ShortcutAction::FocusMain);
                click(window, right - 44.0, top + 141.0);
                click(window, width / 2.0 + 65.0, height / 2.0 + 38.0);
                assert_eq!(settings.invoke_find_shortcut(ShortcutScope::Overlay, "f".into(), 0), ShortcutAction::FocusMain);
                assert_eq!(settings.invoke_find_shortcut(ShortcutScope::Main, "m".into(), 0), ShortcutAction::Mute);
                assert_eq!(settings.get_volume_step(), 5);
                assert!(settings.get_volume_repeats());
                let restored = crate::desktop::Desktop::open(&assets, None, true, None, true)
                    .expect("reopen fixture immediately after resetting shortcuts");
                assert!(restored.player.preferences.main_shortcuts.is_empty());
                assert!(restored.player.preferences.overlay_shortcuts.is_empty());
                assert_eq!(restored.player.preferences.volume_shortcut_step, 5);
                assert!(restored.player.preferences.volume_shortcut_repeats);
                settings.invoke_search("Volume step".into());
                assert!(settings.get_groups().iter().any(|group|
                    group.tabs.iter().any(|tab| tab.page == crate::SettingsPage::Shortcuts)));
                assert!(settings.get_show_volume_keys());
                settings.invoke_search("".into());
                settings.invoke_search("глобальное сочетание".into());
                assert_eq!(settings.get_page(), crate::SettingsPage::Overlay);
                assert_eq!(settings.get_overlay_entries().row_count(), 1);
            }
            16 => {
                click(window, right - 94.0, top + 98.0);
                assert_eq!(settings.get_recording(), ShortcutAction::ToggleOverlay);
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(shell.get_settings_open());
                click(window, right - 94.0, top + 98.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::F8.into() });
                assert!(settings.get_overlay_shortcut_customized());
                assert_eq!(settings.get_overlay_shortcut(), "F8");
                assert_eq!(settings.invoke_find_shortcut(ShortcutScope::System, Key::F8.into(), 0), ShortcutAction::ToggleOverlay);
                click(window, right - 200.0, top + 98.0);
                assert!(!settings.get_overlay_shortcut_customized());
                settings.invoke_search("".into());
                let mut state = state.borrow_mut();
                for source in ["spotify", "yandex", "unmarked"] {
                    state.playlists.push(serde_json::from_value(serde_json::json!({
                        "id":source, "title":source, "description":format!("\u{2063}oryva-source:{source}"),
                        "revision":1, "isPublic":false, "createdAt":"", "updatedAt":""
                    })).unwrap());
                }
                crate::collections::library_rows(&ui, &state);
                settings.invoke_select_page(crate::SettingsPage::Spotify);
            }
            17 => {
                click(window, right - 64.0, top + 370.0);
                assert!(settings.get_hide_spotify_imports());
                assert!(!app.get_library_rows().iter().any(|r| r.id == "spotify"));
                assert!(app.get_library_rows().iter().any(|r| r.id == "yandex"));
                settings.invoke_select_page(crate::SettingsPage::Yandex);
            }
            18 => {
                click(window, right - 64.0, top + 308.0);
                assert!(settings.get_hide_yandex_imports());
                assert!(!app.get_library_rows().iter().any(|r| r.id == "yandex"));
                assert!(app.get_library_rows().iter().any(|r| r.id == "unmarked"));
                let restored = crate::desktop::Desktop::open(&assets, None, true, None, true).unwrap();
                assert!(restored.player.preferences.hide_yandex_imports && restored.player.preferences.hide_spotify_imports);
                click(window, right - 64.0, top + 308.0);
                assert!(app.get_library_rows().iter().any(|r| r.id == "yandex"));
                settings.invoke_set_theme(10);
                settings.invoke_search("Custom color".into());
                assert!(settings.get_show_custom_color());
            }
            19 => {
                click(window, right - 94.0, top + 98.0);
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(shell.get_settings_open());
                assert_eq!(settings.get_custom_color(), "#1234AB");
                click(window, right - 94.0, top + 98.0);
                // Select the second suggested color, then save the draft.
                click(window, width / 2.0 - 108.0, height / 2.0 - 84.0);
                assert_eq!(settings.get_custom_color(), "#1234AB");
                click(window, width / 2.0 + 145.0, height / 2.0 + 272.0);
                assert_eq!(settings.get_custom_color(), "#567DA4");
                settings.invoke_search("язык".into());
            }
            20 => {
                let language = ui.global::<crate::Language>();
                assert_eq!(settings.get_theme_entries().row_count(), 1);
                // Open each language menu on a separate frame so the list
                // receives focus and the previous popup can finish closing.
                if popup_phase == 0 || popup_phase == 2 {
                    click(window, right - 110.0, top + 98.0);
                    popup_phase += 1;
                    return;
                }
                if popup_phase == 1 {
                    for key in [Key::DownArrow, Key::DownArrow, Key::Return] {
                        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
                    }
                    popup_phase = 2;
                    return;
                }
                assert_eq!(language.get_selected(), 2);
                assert_eq!(language.invoke_translate(2, "Language".into(), "".into()), "Язык");
                assert_eq!(language.invoke_translate(2, "Clear {size}?".into(), "2 MB".into()), "Очистить 2 MB?");
                let locale_path = crate::desktop::profile_dir().unwrap().join("locale");
                assert_eq!(std::fs::read_to_string(&locale_path).unwrap(), "ru");
                click(window, right - 110.0, top + 154.0);
                assert_eq!(language.get_selected(), 0);
                assert_eq!(std::fs::read_to_string(locale_path).unwrap(), "en");
                let restored = crate::desktop::Desktop::open(&assets, None, true, None, true).unwrap();
                assert_eq!(restored.player.preferences.custom_color, "#567da4");
                assert_eq!(restored.player.preferences.custom_tint, 100);
                settings.invoke_search("Максимальный размер кэша".into());
                assert_eq!(settings.get_page(), crate::SettingsPage::Storage);
                assert_eq!(settings.get_storage_entries().row_count(), 1);
                let profile = crate::desktop::profile_dir().unwrap();
                state.borrow_mut().desktop.audio_cache = Some(
                    oryva_platform::audio_cache::AudioCache::new(&profile, "storage-smoke", 1 << 30)
                );
                settings.invoke_set_cache_limit(255);
                assert_eq!(settings.get_cache_limit(), 255);
            }
            21 => {
                if settings.get_cache_busy() { return; }
                let restored = crate::desktop::Desktop::open(&assets, None, true, None, true).unwrap();
                assert_eq!(restored.player.preferences.audio_cache_limit_gb, crate::desktop::UNLIMITED_CACHE);
                settings.invoke_search("Playback Timeline".into());
                assert_eq!(settings.get_page(), crate::SettingsPage::Discord);
                assert_eq!(settings.get_discord_display().row_count(), 1);
                assert_eq!(settings.get_discord_buttons().row_count(), 0);
                settings.invoke_change_option(crate::IntegrationOption::Timeline, false);
                settings.invoke_set_discord_format(4);
                settings.invoke_rename_device("  Fixture  ".into());
                settings.invoke_search("Listen on Oryva".into());
                assert_eq!(settings.get_page(), crate::SettingsPage::Discord);
                assert_eq!(settings.get_discord_buttons().row_count(), 1);
                settings.invoke_pair("invalid".into());
                assert!(settings.get_pairing_code().is_empty());
                assert!(!settings.get_pairing_status().is_empty());
                settings.invoke_set_download_limit(20);
                settings.invoke_change_option(crate::IntegrationOption::AlsoLike, true);
                settings.invoke_change_option(crate::IntegrationOption::SyncLibrary, false);
                settings.invoke_search("".into());
                settings.invoke_set_cache_limit(0);
                assert_eq!(settings.get_cache_limit(), 0);
            }
            22 => {
                if settings.get_cache_busy() { return; }
                let restored = crate::desktop::Desktop::open(&assets, None, true, None, true).unwrap();
                assert_eq!(restored.player.preferences.audio_cache_limit_gb, 0);
                let prefs = &restored.player.preferences;
                assert!(!prefs.discord.timeline && prefs.discord.artwork);
                assert_eq!(prefs.discord.format, 4);
                assert_eq!(prefs.device_name, "Fixture");
                assert_eq!(prefs.download_limit_gb, 20);
                assert!(prefs.yandex_also_like && !prefs.youtube_library);
                settings.invoke_search("сменить почту".into());
                assert_eq!(settings.get_page(), crate::SettingsPage::Profile);
                settings.invoke_search("скрыто из рекомендаций".into());
                assert_eq!(settings.get_page(), crate::SettingsPage::Playback);
                let track = state.borrow().track(0).expect("fixture track").clone();
                state.borrow_mut().desktop.toggle_recommendation(&track, false);
                state.borrow_mut().desktop.toggle_recommendation(&track, true);
                settings.invoke_manage_hidden("".into(), false);
                let hidden = settings.get_hidden_tracks().row_data(0).unwrap();
                assert_eq!(hidden.title.as_str(), track.title);
                assert_eq!(hidden.primary_name.as_str(), crate::vibe_session::primary(&track));
                settings.invoke_manage_hidden(hidden.key, false);
                assert_eq!(settings.get_hidden_tracks().row_count(), 0);
                assert_eq!(settings.get_hidden_artists().row_count(), 1);
                settings.invoke_manage_hidden(settings.get_hidden_artists().row_data(0).unwrap().key, true);
                assert!(state.borrow().desktop.player.preferences.can_recommend(&track));
                settings.invoke_search("".into());
                println!("SETTINGS_SMOKE_OK account=true exclusions=true playback=true search=true theme_menu=true theme_color=true library=true equalizer=true shortcuts=true nav_scroll=true persistence=true quality=true overlay=true overlay_shortcuts=true language=true cache_limit=true");
                if global_smoke {
                    assert!(settings.get_global_available(), "no global shortcut backend");
                    settings.invoke_set_toggle(crate::SettingsToggle::GlobalShortcuts, true);
                } else {
                    let _ = slint::quit_event_loop();
                }
            }
            23 if global_smoke => {
                if matches!(settings.get_global_status().as_str(), "Checking…" | "Allow shortcuts in the system dialog.") { return; }
                assert_eq!(settings.get_global_status(), "Ready");
                println!("GLOBAL_SHORTCUT_READY");
                global_wait = Some(Instant::now());
            }
            24 if global_smoke => {
                assert!(global_wait.unwrap().elapsed() < Duration::from_secs(8), "global overlay hotkey did not reach the application");
                if !settings.get_overlay_open() { return; }
                println!("GLOBAL_SHORTCUT_SMOKE_OK");
                let _ = slint::quit_event_loop();
            }
            _ => {}
        }
        step += 1;
    });
    timer
}

/// Interactive acceptance only. Never synthesizes keyboard events or grants consent.
#[cfg(target_os = "linux")]
fn start_portal_smoke(ui: &MainWindow) -> Timer {
    use crate::{Settings, SettingsToggle, ShortcutAction, ShortcutScope};
    use slint::{Model, winit_030::WinitWindowAccessor};
    let settings = ui.global::<Settings>();
    settings.invoke_bind_shortcut(ShortcutScope::System, ShortcutAction::VolumeUp, "u".into(), 7);
    settings.invoke_set_volume_step(2);
    settings.invoke_set_toggle(SettingsToggle::VolumeRepeats, true);
    settings.invoke_set_toggle(SettingsToggle::GlobalShortcuts, true);
    ui.global::<App>().invoke_set_volume(0.04);
    let weak = ui.as_weak();
    let timer = Timer::default();
    let mut last = String::new();
    let mut minimized = false;
    let mut level = 20;
    let mut changed = Instant::now();
    let mut changes = 0;
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let status = settings.get_global_status().to_string();
        if status != last {
            println!("PORTAL {status} {:?}", settings.get_portal_keys().iter().collect::<Vec<_>>());
            last = status;
        }
        let focused = ui.window().with_winit_window(|w| w.has_focus()).unwrap_or(true);
        let current = (ui.global::<App>().get_volume().sqrt() * 100.).round() as i32;
        if current != level {
            println!("PORTAL volume={current} focused={focused} minimize_requested={minimized}");
            if !focused && current == level + 2 { changes += 1; }
            level = current;
            changed = Instant::now();
        }
        if changes >= 3 && changed.elapsed() > Duration::from_secs(1) && level < 100 {
            if minimized {
                println!("PORTAL_SMOKE_OK");
                let _ = slint::quit_event_loop();
            } else {
                ui.window().set_minimized(true);
                minimized = true;
                println!("PORTAL minimize requested; hold shortcut again");
                changes = 0;
            }
        }
    });
    timer
}

pub fn start(ui: &MainWindow) -> Timer {
    let weak = ui.as_weak();
    let mut step = 0;
    let started = Instant::now();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(650), move || {
        let Some(ui) = weak.upgrade() else { return };
        if step == 7 && ui.global::<App>().get_player_loading() && started.elapsed() < Duration::from_secs(15) { return; }
        if let Err(message) = exercise(&ui, step) {
            eprintln!("VISIBLE_SMOKE_FAIL step={step}: {message}");
            std::process::exit(1);
        }
        step += 1;
    });
    timer
}

pub fn start_likes(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    ui.global::<App>().invoke_nav(1);
    let weak = ui.as_weak();
    let mut step = 0;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(380), move || {
        let Some(ui) = weak.upgrade() else { return };
        if let Err(message) = exercise_likes(&ui, &state, step) {
            eprintln!("LIKED_SONGS_SMOKE_FAIL step={step}: {message}");
            std::process::exit(1);
        }
        step += 1;
    });
    timer
}

// The first row starts below the artwork, its margins and the column labels.
// Aim inside both the list row and the first grid cover, relative to the page.
fn first_liked_track(ui: &MainWindow) -> (f32, f32) {
    (ui.get_content_left() + 75.0, ui.get_content_top() + 262.0)
}

/// Unlike the callback-only layout smoke, this requires submitted PCM from the
/// actual StreamingPlayer. The CI device is an isolated ALSA null PCM.
pub fn start_audio_transport(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    ui.global::<App>().invoke_nav(1);
    let weak = ui.as_weak();
    let started = Instant::now();
    let mut step = 0;
    let mut paused_ms = 0;
    let mut resumed_ms = 0;
    let mut before_reorder = None;
    let mut opened_at = Instant::now();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(220), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let window = ui.window();
        let width = window.size().width as f32 / window.scale_factor();
        let main_left = ui.get_content_left();
        let center = main_left + ui.get_content_width() / 2.0;
        let player_y = ui.get_player_top() + 32.0;
        let (playing, position, submitted, failed) = {
            let state = state.borrow();
            state.desktop.audio.as_ref().map(|audio| (
                audio.is_playing(), audio.position().as_millis() as u64,
                audio.submitted_ms(), audio.failed()
            )).unwrap_or_default()
        };
        if failed || started.elapsed() > Duration::from_secs(20) {
            eprintln!("AUDIO_TRANSPORT_SMOKE_FAIL step={step} position={position} submitted={submitted} error={}", app.get_player_error());
            std::process::exit(1);
        }
        match step {
            0 => {
                assert_eq!(app.get_page(), 1);
                oryva_platform::catalog::playback_debug(format_args!("stage=fixture_play"));
                let (x, y) = first_liked_track(&ui);
                click(window, x, y);
            }
            1 if app.get_now_index() == 0 && app.get_playing() && playing && submitted >= 400 => {
                app.invoke_inspect_stream();
                let rows = app.get_stream_choices();
                let current = slint::Model::row_data(&rows, 1).unwrap();
                let details = current.detail;
                assert!(details.contains("128 kbps") && details.contains("16 bit") && details.contains("8 kHz"), "{details}");
                assert!(!current.title.contains("Lossless"));
                assert_eq!(current.index, -1);
                click(window, center, player_y);
                assert!(!app.get_playing());
            }
            2 if !playing => { paused_ms = position; }
            3 if !playing => {
                assert!(position.abs_diff(paused_ms) <= 100, "paused PCM clock advanced");
                click(window, main_left + ui.get_content_width() * 0.3, player_y);
                assert!((app.get_progress() - 0.3).abs() < 0.03);
            }
            4 if !playing && position >= 4000 && position <= 5000 => {
                resumed_ms = position;
                click(window, center, player_y);
            }
            5 if playing && position >= resumed_ms + 300 => {
                oryva_platform::catalog::playback_debug(format_args!("stage=fixture_next"));
                click(window, center + 40.0, player_y);
                assert_eq!(app.get_now_index(), 1);
            }
            6 if app.get_now_index() == 1 && playing && submitted >= 400 => {
                assert_eq!(app.get_queue_position(), 1);
                let first = state.borrow().desktop.audio.as_ref().unwrap().first_output_at().unwrap();
                before_reorder = Some((first, submitted));
                app.invoke_reorder_queue(1, 0);
                assert_eq!(app.get_queue_position(), 0);
                assert_eq!(app.get_now_index(), 1);
                let shuffle = app.get_shuffle();
                click(window, width - 277.0, player_y);
                assert_ne!(app.get_shuffle(), shuffle, "mini shuffle");
                click(window, width - 277.0, player_y);
                assert_eq!(app.get_shuffle(), shuffle);
                let repeat = app.get_repeat();
                for i in 1..=3 {
                    click(window, width - 245.0, player_y);
                    assert_eq!(app.get_repeat(), (repeat + i) % 3, "mini repeat");
                }
                click(window, width - 213.0, player_y);
                assert!(app.get_effects_open(), "mini EQ");
                click(window, 450., 320.);
                assert!(!app.get_effects_open());
                click(window, width - 42., player_y);
                assert!(ui.global::<Shell>().get_queue_open());
                click(window, width - 42., player_y);
                assert!(!ui.global::<Shell>().get_queue_open());
                click(window, width - 83.0, player_y);
                assert!(app.get_fullscreen_player());
                opened_at = Instant::now();
            }
            7 if opened_at.elapsed() > Duration::from_millis(350) && playing => {
                let (first, prior_pcm) = before_reorder.unwrap();
                assert_eq!(state.borrow().desktop.audio.as_ref().unwrap().first_output_at(), Some(first));
                assert!(submitted > prior_pcm, "PCM stopped on active queue reorder");
                assert_eq!(app.get_now_index(), 1);
                app.invoke_reorder_queue(0, 1);
                assert_eq!(app.get_queue_position(), 1);
                println!("QUEUE_TRANSPORT_SMOKE_OK same_output=true pcm_advanced=true");
                let cover: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
                let bounds: Vec<_> = ui.get_fullscreen_player_bounds().iter().collect();
                let x = bounds[0] + cover[0] + cover[2] + (bounds[2] * 0.04).clamp(24., 56.);
                let y = bounds[1] + cover[1] + (cover[3] - 197.) / 2.;
                let controls = (bounds[2] * 0.46).min(544.);
                click(window, x + controls / 2., y + 66.);
                assert!((app.get_progress() - 0.5).abs() < 0.03, "fullscreen seek");
                click(window, width / 2. - if app.get_audio_codec().is_empty() { 0. } else { 39. }, 17.);
                assert!(app.get_quality_open());
                window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(!app.get_quality_open() && app.get_fullscreen_player());
                click(window, width - 112., 16.);
                assert!(!app.get_devices_open() && app.get_fullscreen_player());
            }
            // The audio thread may have consumed the first post-seek PCM
            // before the UI has observed the Loading → Playing transition.
            8 if playing && (7000..10000).contains(&position)
                && state.borrow().desktop.player.status == oryva_core::player_state::Status::Playing => {
                click(window, 20.0, 18.0);
                assert!(!app.get_fullscreen_player());
                crate::connect::exercise_transport(&ui, &mut state.borrow_mut());
            }
            9 if !playing && position.abs_diff(3000) < 120 => {
                app.invoke_play_pause();
            }
            10 if playing && app.get_playing() => {
                app.invoke_sleep_timer(-1);
                assert_eq!(app.get_sleep_remaining(), "End of track");
                app.invoke_sleep_timer(0);
                assert!(app.get_sleep_remaining().is_empty() && app.get_playing());
                app.invoke_sleep_timer(30);
                assert_eq!(app.get_sleep_remaining(), "00:30:00");
                state.borrow_mut().update_sleep_timer(&ui, Instant::now() + Duration::from_secs(1801));
                assert!(app.get_sleep_remaining().is_empty() && !app.get_playing());
                println!("SLEEP_TIMER_SMOKE_OK cancel=true expiry=true");
                println!("PLAYER_TOOLS_SMOKE_OK shuffle=true repeat=true eq=true queue=true fullscreen_seek=true quality_escape=true devices_escape=true");
                println!("CONNECT_TRANSPORT_SMOKE_OK targeted=true stale_rejected=true pause=true volume=true seek=true pcm=true");
                println!("AUDIO_TRANSPORT_SMOKE_OK play=true pause=true seek=true resume=true next=true fullscreen=true pcm=true");
                let _ = slint::quit_event_loop();
            }
            _ => return,
        }
        step += 1;
    });
    timer
}

pub fn start_catalog(ui: &MainWindow) -> Timer {
    let weak = ui.as_weak();
    let started = Instant::now();
    let mut step = 0;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let shell = ui.global::<Shell>();
        if started.elapsed() > Duration::from_secs(12) {
            eprintln!("CATALOG_SMOKE_FAIL step={step} home={} search={} player={}",
                app.get_home_status(), ui.get_search_status(), app.get_player_error());
            std::process::exit(1);
        }
        match step {
            0 => {
                shell.invoke_open_search();
                shell.invoke_search("Daft Punk".into(), false);
                step += 1;
            }
            1 if app.get_popular_model().row_count() > 0 && app.get_trending_model().row_count() > 0 => {
                let Some(row) = ui.get_search_model().iter().find(|row| row.title.contains("Daft Punk")) else { return };
                let slot = app.get_track_cover_slots().row_data(row.index as usize).unwrap_or_default();
                let epoch = app.get_cover_epochs().row_data(slot as usize).unwrap_or_default();
                if app.invoke_cover_for(slot, 48.0, 8.0, false, epoch, 0).size().width == 0 {
                    return;
                }
                app.invoke_play_index(row.index);
                step += 1;
            }
            2 if app.get_playing() && app.get_progress() > 0.0 => {
                app.invoke_play_pause();
                assert!(!app.get_playing());
                println!("CATALOG_SMOKE_OK popular={} trending={} progress={:.4}",
                    app.get_popular_model().row_count(), app.get_trending_model().row_count(), app.get_progress());
                let _ = slint::quit_event_loop();
                step += 1;
            }
            _ => {}
        }
    });
    timer
}

pub fn start_account(ui: &MainWindow) -> Timer {
    let weak = ui.as_weak();
    let started = Instant::now();
    let timer = Timer::default();
    let mut submitted = false;
    timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
        let Some(ui) = weak.upgrade() else { return };
        let auth = ui.global::<Auth>();
        if started.elapsed() > Duration::from_secs(8) {
            eprintln!("ACCOUNT_SMOKE_FAIL: expected an empty, unlocked credential store and form validation");
            std::process::exit(1);
        }
        if !auth.get_locked() || auth.get_busy() || auth.get_recoverable() { return; }
        if submitted {
            assert_eq!(auth.get_message().as_str(), "Enter a valid email address.");
            assert_eq!(auth.get_step(), crate::AuthStep::Login);
            assert!(!ui.global::<Shell>().get_search_open());
            assert_eq!(ui.global::<App>().get_track_count(), 0);
            println!("ACCOUNT_SMOKE_OK");
            let _ = slint::quit_event_loop();
            return;
        }
        let window = ui.window();
        let scale = window.scale_factor();
        let size = window.size();
        click(window, size.width as f32 / scale / 2.0 + 150.0, size.height as f32 / scale / 2.0 + 121.0);
        submitted = true;
    });
    timer
}

fn exercise(ui: &MainWindow, step: i32) -> Result<(), &'static str> {
    let app = ui.global::<App>();
    let shell = ui.global::<Shell>();
    let window = ui.window();
    let width = window.size().width as f32 / window.scale_factor();
    let main_left = ui.get_content_left();
    let center = main_left + ui.get_content_width() / 2.0;
    let player_y = ui.get_player_top() + 32.0;
    match step {
        0 => {
            require(window.is_visible() && width == 1200.0, "window did not open at 1200 px")?;
            require(app.get_now_index() == -1, "idle player must be hidden")?;
            click(window, 35.0, 40.0);
        }
        1 => {
            require(ui.get_sidebar_width() == 200.0, "sidebar did not expand")?;
            click(window, 35.0, 40.0);
        }
        2 => {
            require(ui.get_sidebar_width() == 64.0, "sidebar did not collapse")?;
            click(window, 35.0, 152.0);
        }
        3 => {
            require(shell.get_search_open(), "Search did not open")?;
            window.dispatch_event(WindowEvent::KeyPressed { text: "Окей".into() });
            require(ui.get_search_model().row_count() > 0, "Search did not find the fixture track")?;
            window.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        }
        4 => {
            require(!shell.get_search_open(), "Escape did not close Search")?;
            click(window, 35.0, 200.0);
        }
        5 => {
            require(app.get_page() == 3, "Library did not open")?;
            let x = main_left + 66.0;
            click(window, x, smoke_target_y(ui, x, 120..400, "likes", -1));
        }
        6 => {
            require(app.get_page() == 1, "Liked Songs did not open")?;
            let (x, y) = first_liked_track(ui);
            click(window, x, y);
        }
        7 => {
            require(app.get_now_index() == 0, "first track was not selected")?;
            require(app.get_playing(), "audio fixture did not play")?;
            click(window, center, player_y);
        }
        8 => {
            require(!app.get_playing(), "Pause did not update Core")?;
            click(window, main_left + ui.get_content_width() * 0.3, player_y);
            require((app.get_progress() - 0.3).abs() < 0.02, "player did not seek")?;
            click(window, center + 40.0, player_y);
        }
        9 => {
            require(app.get_now_index() == 1, "Next did not advance Core queue")?;
            click(window, width - 243.0, player_y);
            require(app.get_repeat() == 1, "repeat mode did not change")?;
            click(window, width - 274.0, player_y);
            require(app.get_shuffle(), "shuffle did not change")?;
            click(window, width - 42.0, player_y);
        }
        10 => {
            require(shell.get_queue_open(), "queue drawer did not open")?;
            click(window, width - 83.0, player_y);
        }
        11 => {
            require(app.get_fullscreen_player(), "fullscreen player did not open")?;
            let cover: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
            require((cover[2] - 218.4).abs() < 1.0, "fullscreen cover does not follow viewport height")?;
            click(window, 818.0, 369.0);
            require((app.get_progress() - 0.656).abs() < 0.02, "fullscreen timeline did not seek")?;
            click(window, 733.0, 489.0);
            require((app.get_volume() - 0.25).abs() < 0.02, "fullscreen volume did not update Core")?;
            click(window, 847.0, 429.0);
            require(app.get_repeat() == 2, "fullscreen repeat did not change")?;
            click(window, 619.0, 429.0);
            require(!app.get_shuffle(), "fullscreen shuffle did not change")?;
            click(window, 793.0, 429.0);
            require(app.get_now_index() == 2, "fullscreen next did not advance Core queue")?;
            click(window, 674.0, 429.0);
            require(app.get_now_index() == 1, "fullscreen previous did not rewind Core queue")?;
            click(window, 20.0, 18.0);
            require(!app.get_fullscreen_player(), "fullscreen close button did not close the player")?;
        }
        12 => {
            require(ui.get_queue_model().row_data(1).is_some_and(|row| row.current), "queue omitted the active row")?;
            // The desktop drawer omits the fullscreen Back row.
            let second_row = ui.get_content_top() + 59.0 + 1.5 * 68.0;
            drag(window, 1114.0, second_row, second_row + 68.0);
            require(ui.get_queue_model().row_data(2).is_some_and(|row| row.index == 1 && row.current),
                "queue reorder did not keep the active occurrence")?;
            click(window, 820.0, second_row);
            require(app.get_now_index() == 2 && app.get_queue_position() == 1, "queue row did not select its track")?;
            app.invoke_remove_queue_row(1);
            require(app.get_now_index() == 1 && ui.get_queue_model().row_data(1).is_some_and(|row| row.current),
                "removing the current queue row did not select its successor")?;
        }
        13 => {
            let scale = window.scale_factor();
            window.set_size(PhysicalSize::new((1280.0 * scale) as u32, (820.0 * scale) as u32));
        }
        14 => {
            require(width == 1280.0 && ui.get_content_width() == 1204.0, "window did not reflow to 1280 px")?;
            click(window, width - 33.0, 33.0);
            require(!window.is_visible(), "window Close button did not hide the window")?;
            println!("VISIBLE_SMOKE_OK");
            let _ = slint::quit_event_loop();
        }
        _ => {}
    }
    Ok(())
}

fn exercise_likes(ui: &MainWindow, state: &RefCell<State>, step: i32) -> Result<(), &'static str> {
    let app = ui.global::<App>();
    match step {
        0 => {
            require(app.get_visible_liked_count() == 1850, "fixture did not load all 1850 likes")?;
            require(ui.get_grid_model().iter().map(|row| row.tracks.row_count()).sum::<usize>() == 1850, "grid omitted fixture tracks")?;
            app.set_liked_query("Окей".into());
            app.invoke_filter_likes();
            require((1..1850).contains(&app.get_visible_liked_count()), "liked search did not filter the collection")?;
            require(app.get_playable_liked_count() == 1850, "liked text search changed playback context")?;
            app.set_liked_query("".into());
            app.set_liked_sort(1);
            app.invoke_filter_likes();
            let last = ui.get_list_model().row_data(0).expect("first row in reversed list");
            require(last.index == 1849, "liked sort did not reverse the collection")?;
            app.invoke_toggle_like(last.index);
            require(app.get_track_count() == 1849, "removing a fixture like did not refresh the collection")?;
            app.invoke_toggle_like(last.index);
            require(app.get_track_count() == 1850, "adding a fixture like did not refresh the collection")?;
        }
        1 => {
            use oryva_core::{client_track::TrackDate, library::{LikedLibrary, PageResult}};
            let mut state = state.borrow_mut();
            let tracks: Vec<_> = (0..state.library.len()).filter_map(|index| state.track(index).cloned())
                .map(|mut track| {
                    if state.cover_id(&track.cover_url).is_none() { track.cover_url.clear(); }
                    track
                }).collect();
            let mut library = LikedLibrary::default();
            library.set_owner("test:synthetic".into());
            let token = library.begin_refresh(Some("smoke".into()));
            let mut cursor = None::<String>;
            for (page, chunk) in tracks.chunks(100).enumerate() {
                let next = (page + 1 < tracks.len().div_ceil(100)).then(|| format!("page-{}", page + 1));
                let items = chunk.iter().cloned().map(|track| (track, TrackDate::Number(1.0)));
                let result = library.push_page(token, cursor.as_deref(), next.clone(), items);
                require(result == if next.is_some() { PageResult::Progress } else { PageResult::Complete },
                    "account pagination ended on the wrong page")?;
                cursor = next;
            }
            app.set_liked_sort(0);
            crate::account::publish_likes(ui, &mut state, library.visible());
            require(app.get_track_count() == 1850 && ui.get_list_model().row_count() == 1850,
                "account synchronization did not publish all pages")?;
            let first = ui.get_list_model().row_data(0).expect("first account track");
            require(first.index >= 1850, "account row resolved to fixture index")?;
            require(ui.get_grid_model().row_data(0).and_then(|row| row.tracks.row_data(0)).is_some_and(|track| track.index == first.index),
                "grid did not refresh its account indices")?;
            let covers = app.get_track_cover_slots();
            let first_cover = covers.row_data(first.index as usize).unwrap_or_default();
            require(first_cover > 0 && covers.row_data(0) == Some(first_cover),
                "account row did not reuse the matching artwork slot")?;
            let mut track = tracks[0].clone();
            track.id = "synthetic-remote-only".into();
            track.title = "Remote-only smoke track".into();
            library.confirm_like(track, Some(TrackDate::Number(2.0)));
            library.confirm_like(tracks[1850 - 1].clone(), None);
            crate::account::publish_likes(ui, &mut state, library.visible());
        }
        2 => {
            app.invoke_nav(1);
            app.invoke_set_view(1);
            app.set_liked_query("Remote-only smoke track".into());
            app.invoke_filter_likes();
            require(app.get_visible_liked_count() == 1, "search did not find the account-only track")?;
            let row = ui.get_list_model().row_data(0).expect("remote-only account row");
            app.invoke_play_index(row.index);
            require(state.borrow().desktop.player.queue().current().is_some_and(|track| track.id == "synthetic-remote-only"),
                "Liked Songs played a different track for the account-only row")?;
            app.set_liked_query("".into());
            app.invoke_filter_likes();
            app.invoke_liked_action(1);
            require(app.get_shuffle() && ui.get_queue_model().row_count() == 1850, "shuffle lost tracks from the account queue")?;
            // A background autoplay refill must be visible before advancing.
            {
                use oryva_core::{client_track::Track, playback_queue::PlaybackAction};
                let mut state = state.borrow_mut();
                let session = state.desktop.player.queue().session();
                let request = state.desktop.player.queue().refill_request(true).expect("refill seed");
                let _ = state.desktop.player.edit_queue(0.0, |queue| {
                    let added = queue.finish_refill(request, vec![Track {
                        id: "synthetic-prefetch-only".into(),
                        title: "Synthetic prefetch".into(),
                        ..Track::default()
                    }], true, |_| true);
                    assert_eq!(added, 1);
                    PlaybackAction::Unchanged
                });
                assert_eq!(state.desktop.player.queue().session(), session);
                crate::publish_player(ui, &mut state);
                let rows = ui.get_queue_model();
                require(rows.row_count() == 1851, "prefetched track is missing from queue UI")?;
                let row = rows.row_data(1850).expect("prefetched track row");
                require(row.index >= 0 && row.title.as_str() == "Synthetic prefetch",
                    "prefetched track did not register a playable UI index")?;
            }
            app.invoke_play_queue_row(1850);
            require(app.get_queue_position() == 1850, "could not select last queue row")?;
            ui.global::<Shell>().set_queue_open(true);
        }
        3 | 4 => {
            let window = ui.window();
            let width = window.size().to_logical(window.scale_factor()).width;
            window.dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(width - 230.0, ui.get_player_top() - 34.0),
                delta_x: 0.0, delta_y: 340.0,
            });
        }
        5 => {
            let window = ui.window();
            let width = window.size().to_logical(window.scale_factor()).width;
            click(window, width - 230.0, ui.get_player_top() - 34.0);
            require((1820..1850).contains(&app.get_queue_position()), "queue snapped back or lost its scroll position")?;
            println!("LIKED_SONGS_SMOKE_OK tracks=1850 pages=19 remote_indices=true queue_scroll=true");
            let _ = slint::quit_event_loop();
        }
        _ => {}
    }
    Ok(())
}

fn require(condition: bool, message: &'static str) -> Result<(), &'static str> {
    if condition { Ok(()) } else { Err(message) }
}

pub(super) fn player_pointer(ui: &MainWindow, scenario: &str) {
    let window = ui.window();
    let width = window.size().to_logical(window.scale_factor()).width;
    let right = ui.get_content_left() + ui.get_content_width();
    let y = ui.get_player_top() + 32.0;
    match scenario {
        "mini-cover" | "mini-volume" => {
            let x = if scenario == "mini-cover" { right - ui.get_content_width() + 37.0 } else { right - 141.0 };
            window.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
        }
        "mini-speed" => click(window, right - 173.0, y),
        "mini-eq" => click(window, right - 205.0, y),
        "mini-devices" => click(window, right - 109.0, y),
        "fullscreen-quality" => click(window, width / 2.0 - if ui.global::<App>().get_audio_codec().is_empty() { 0. } else { 39. }, 17.0),
        "fullscreen-hover" | "fullscreen-seek" => {
            let bounds: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
            let x = width - bounds[0] - (width * 0.46).min(544.0) / 2.0;
            let y = bounds[1] + bounds[3] / 2.0;
            if scenario == "fullscreen-hover" {
                window.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y + 27.0) });
            } else {
                click(window, x, y - 33.0);
            }
        }
        _ => {}
    }
}

fn click(window: &Window, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
}

// Locate a real visible hit target with pointer moves instead of assuming
// variable-height ListView rows have identical pixel offsets on every OS.
// No callbacks are invoked and no data are mutated by the probe.
fn find_smoke_target_y(
    ui: &MainWindow,
    x: f32,
    range: std::ops::Range<i32>,
    collection: &str,
    track: i32,
) -> Option<f32> {
    let app = ui.global::<App>();
    app.set_smoke_collection_target(collection.into());
    app.set_smoke_track_target(track);
    let mut first = None;
    let mut last = None;
    for y in range.step_by(4) {
        app.set_smoke_target_hit(false);
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y as f32),
        });
        if app.get_smoke_target_hit() {
            first.get_or_insert(y);
            last = Some(y);
        } else if first.is_some() {
            break;
        }
    }
    app.set_smoke_collection_target("".into());
    app.set_smoke_track_target(-1);
    app.set_smoke_target_hit(false);
    match (first, last) {
        (Some(first), Some(last)) => {
            let y = (first + last) as f32 / 2.0;
            eprintln!("visible hit target: collection={collection:?} track={track} x={x} y={y}");
            Some(y)
        },
        _ => None,
    }
}

fn smoke_target_y(ui: &MainWindow, x: f32, range: std::ops::Range<i32>, collection: &str, track: i32) -> f32 {
    find_smoke_target_y(ui, x, range, collection, track)
        .unwrap_or_else(|| panic!("missing visible hit target: collection={collection:?} track={track} x={x}"))
}

// Scroll within the actual search panel and let the next timer tick
// observe the settled viewport instead of assuming every row is visible.
fn scroll_search_smoke(ui: &MainWindow, attempts: &mut usize, down: bool) {
    *attempts += 1;
    assert!(*attempts <= 8, "search result did not become visible after scrolling");
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(450.0, 450.0),
        delta_x: 0.0,
        delta_y: if down { -192.0 } else { 192.0 },
    });
}

fn double_click(window: &Window, x: f32, y: f32) {
    // Keep the synthetic gesture in one event loop turn. A timer can be delivered
    // after Winit's platform double-click interval on a busy runner.
    click(window, x, y);
    click(window, x, y);
}

// Winit's simulated WindowEvent is delivered to the main component. Real
// X11 pointer events also reach its independently rendered PopupWindow.
#[cfg(target_os = "linux")]
fn native_pointer_move(ui: &MainWindow, x: i32, y: i32, focus_main: bool) {
    use slint::winit_030::{WinitWindowAccessor, winit::raw_window_handle::{HasWindowHandle, RawWindowHandle}};
    // Target this window directly, even when Xvfb reports a different
    // physical fixture size or the popup is another client of the same PID.
    let id = ui.window().with_winit_window(|window| {
        match window.window_handle().expect("native smoke handle").as_raw() {
            RawWindowHandle::Xlib(handle) => handle.window.to_string(),
            RawWindowHandle::Xcb(handle) => handle.window.get().to_string(),
            _ => panic!("native pointer smoke requires X11"),
        }
    }).expect("native smoke window");
    let scale = ui.window().scale_factor();
    let x = (x as f32 * scale).round() as i32;
    let y = (y as f32 * scale).round() as i32;
    if focus_main {
        let status = std::process::Command::new("xdotool")
            .args(["windowfocus", &id]).status().expect("xdotool focus");
        assert!(status.success(), "native smoke window focus failed");
    }
    let status = std::process::Command::new("xdotool")
        .args(["mousemove", "--window", &id, &x.to_string(), &y.to_string()])
        .status().expect("xdotool move");
    assert!(status.success(), "native pointer move failed");
    let location = std::process::Command::new("xdotool")
        .args(["getmouselocation", "--shell"]).output().expect("xdotool pointer location");
    eprintln!("HOME_NATIVE_POINTER target={id} x={x} y={y} {}", String::from_utf8_lossy(&location.stdout).trim().replace('\n', " "));
}

#[cfg(target_os = "linux")]
fn native_pointer_button(button: u8, down: bool) {
    let status = std::process::Command::new("xdotool")
        .args([if down { "mousedown" } else { "mouseup" }, &button.to_string()])
        .status().expect("xdotool button");
    assert!(status.success(), "native pointer button {button} down={down} failed");
}

fn right_click(window: &Window, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Right;
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
}

fn drag(window: &Window, x: f32, start_y: f32, end_y: f32) {
    let start = LogicalPosition::new(x, start_y);
    let end = LogicalPosition::new(x, end_y);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerMoved { position: start });
    window.dispatch_event(WindowEvent::PointerPressed { position: start, button });
    window.dispatch_event(WindowEvent::PointerMoved { position: end });
    window.dispatch_event(WindowEvent::PointerReleased { position: end, button });
}

/// Run OS pointer input in a fresh process, without any injected Slint
/// WindowEvents in the same event stream. This keeps the actual X11 context
/// menu acceptance separate from the cross-platform synthetic Home tests.
#[cfg(target_os = "linux")]
pub fn start_home_native_pointer(ui: &MainWindow) -> Timer {
    use slint::winit_030::WinitWindowAccessor;
    let started = Instant::now();
    let weak = ui.as_weak();
    let queued = Rc::new(Cell::new(0));
    let played = Rc::new(Cell::new(0));
    let opened = Rc::new(Cell::new(0));
    let mut step = 0;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(350), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        // The timer is installed before run(), so the first tick can
        // precede Winit's Resumed event and creation of the X11 client.
        if step == 0 && !ui.window().has_winit_window() {
            assert!(started.elapsed() < Duration::from_secs(10), "native smoke window was not created");
            return;
        }
        match step {
            0 => {
                assert_eq!(app.get_page(), 0);
                assert!(app.get_mix_model().row_count() > 0);
                app.on_enqueue_mix({ let queued = queued.clone(); move |mix| queued.set(mix) });
                app.on_play_mix({ let played = played.clone(); move |mix, _| played.set(mix) });
                app.on_open_mix({ let opened = opened.clone(); move |mix| opened.set(mix) });
                native_pointer_move(&ui, 165, 620, true);
            }
            1 => native_pointer_button(3, true),
            2 => native_pointer_button(3, false),
            3 => {
                assert_eq!(app.get_daily_context_mix(), 1, "native right click must open the selected mix menu");
                assert_eq!(queued.get(), 0);
                assert_eq!(played.get(), 0);
                assert_eq!(opened.get(), 0);
                native_pointer_move(&ui, 205, 673, false);
            }
            4 => native_pointer_button(1, true),
            5 => native_pointer_button(1, false),
            6 => {
                assert_eq!(queued.get(), 1, "native Daily Mix menu must queue selected mix");
                assert_eq!(played.get(), 0);
                assert_eq!(opened.get(), 0);
                assert_eq!(app.get_daily_context_mix(), -1);
                println!("DAILY_MIX_CONTEXT_SMOKE_OK");
                slint::quit_event_loop().expect("quit native pointer smoke");
            }
            _ => {}
        }
        step += 1;
    });
    timer
}

pub fn seed_global_search_screenshot(ui: &MainWindow, results: bool) {
    let light = std::env::var_os("ORYVA_UI_SEARCH_FIXTURE_LIGHT").is_some();
    let cyrillic = std::env::var_os("ORYVA_UI_SEARCH_FIXTURE_CYRILLIC").is_some();
    ui.global::<crate::Theme>().set_preset(if light { 8 } else { 1 });
    let app = ui.global::<App>();
    app.set_search_text(if !results { "missing" } else if cyrillic { "Кино" } else { "fixture" }.into());
    ui.set_search_status("No results".into());
    if results {
        ui.set_search_model(slint::ModelRc::new(slint::VecModel::from(vec![
            crate::TrackRow { index: -11, title: "fixture first song".into(), artists: "Synthetic Artist".into(), duration: "2:43".into(), ..Default::default() },
            crate::TrackRow { index: -12, title: if cyrillic { "Группа крови" } else { "fixture second song" }.into(),
                artists: if cyrillic { "Кино" } else { "Synthetic Artist" }.into(), duration: "2:22".into(), ..Default::default() },
        ])));
        app.set_search_collections(slint::ModelRc::new(slint::VecModel::from(vec![crate::CollectionRow {
            kind: crate::collections::ALBUM, id: "fixture-album".into(),
            title: "fixture album".into(), subtitle: "3 tracks".into(), ..Default::default()
        }])));
        let weak = ui.as_weak();
        Timer::single_shot(Duration::from_millis(450), move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(450.0, 242.0) });
            }
        });
    }
    ui.global::<Shell>().set_search_open(true);
}

pub fn start_global_search(ui: &MainWindow) -> Timer {
    let weak = ui.as_weak();
    let query = ui.get_list_model().row_data(0).expect("fixture search track").title;
    let mut step = 0;
    let mut expected_index = -1;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(350), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let shell = ui.global::<Shell>();
        let window = ui.window();
        let press = |text: slint::SharedString| window.dispatch_event(WindowEvent::KeyPressed { text });
        match step {
            0 => {
                app.invoke_nav(3);
                app.set_library_query("liked songs".into());
                app.invoke_filter_library();
                assert!(!app.get_library_rows().iter().any(|row| row.id == "likes"),
                    "built-in tiles are shortcuts, not matching playlists");
                app.invoke_select_library_tab(2);
                assert!(app.get_library_query().is_empty(), "category inherited the All query");
                app.set_library_query("album".into());
                app.invoke_select_library_tab(0);
                assert_eq!(app.get_library_query(), "liked songs");
                app.invoke_select_library_tab(2);
                assert_eq!(app.get_library_query(), "album");
                app.invoke_nav(0);
                app.invoke_nav(3);
                assert_eq!(app.get_library_tab(), 0);
                assert!(app.get_library_query().is_empty());
                app.invoke_nav(2);
            }
            1 => {
                assert!(shell.get_search_open());
                app.invoke_select_search_filter(2);
                shell.invoke_search("tr".into(), false);
                shell.invoke_search("tra".into(), false);
                assert_eq!(app.get_search_history().row_count(), 0, "typing must not save prefixes");
                shell.invoke_search("".into(), false);
                app.invoke_select_search_filter(0);
                press(query.clone());
                press(Key::Return.into());
            }
            2 => {
                assert_eq!(app.get_search_text(), query);
                assert_eq!(app.get_search_history().row_count(), 1);
                assert_eq!(app.get_search_history().row_data(0).unwrap().title, query);
                let result = ui.get_search_model().row_data(0).expect("offline music result");
                assert!(result.title.to_lowercase().contains(&query.to_lowercase()));
                app.invoke_start_selection();
                app.invoke_select_range(0, i32::MAX, true);
                assert_eq!(app.get_selected_count() as usize, ui.get_search_model().row_count(), "skip group headers");
                app.invoke_end_selection();
                expected_index = result.index;
                assert_eq!(app.get_search_collections().row_count(), 0);
                let y = smoke_target_y(&ui, 450.0, 185..635, "", expected_index);
                click(window, 450.0, y);
                press(Key::Return.into());
                assert_eq!(app.get_now_index(), expected_index, "Return on a result must play immediately");
                assert_eq!(ui.get_queue_model().row_count(), 1850, "a Library hit must play the full likes list");
                assert_eq!(app.get_playing_context(), "likes");
            }
            3 => {
                assert!(shell.get_search_open(), "playing keeps the search results open");
                assert_eq!(app.get_now_index(), expected_index);
                press(Key::Escape.into());
                assert!(!shell.get_search_open());
                app.invoke_nav(2);
            }
            4 => {
                // Slint normalizes the macOS Command key to Control, including
                // the synthetic keyboard events used by the playlist smoke.
                let select_modifier = Key::Control;
                press(select_modifier.into());
                press("a".into());
                window.dispatch_event(WindowEvent::KeyReleased { text: "a".into() });
                window.dispatch_event(WindowEvent::KeyReleased { text: select_modifier.into() });
                press("zzz-synthetic-no-match".into());
                assert_eq!(app.get_search_text(), "zzz-synthetic-no-match");
                assert_eq!(ui.get_search_model().row_count(), 0, "editing must immediately discard old rows");
                assert_eq!(app.get_search_collections().row_count(), 0);
                assert_eq!(app.get_now_index(), expected_index);
                assert_eq!(app.get_search_history().row_count(), 2, "one submitted query and one track");
                println!("GLOBAL_SEARCH_SMOKE_OK focus=true submit=true play=true stays_open=true escape=true stale=false library_queue=true history=true category_queries=true");
                slint::quit_event_loop().expect("quit global search smoke");
            }
            _ => {}
        }
        step += 1;
    });
    timer
}

pub fn start_home(ui: &MainWindow) -> Timer {
    let weak = ui.as_weak();
    let mut step = -3;
    let queued_mix = Rc::new(Cell::new(0));
    let played_mix = Rc::new(Cell::new(0));
    let opened_mix = Rc::new(Cell::new(0));
    let unpinned = Rc::new(Cell::new(-1));
    let playlist_position = Rc::new(Cell::new(-1));
    let history_position = Rc::new(Cell::new(-1));
    let played_search_track = Rc::new(Cell::new(0));
    let queued_search_track = Rc::new(Cell::new(0));
    let opened_collection = Rc::new(RefCell::new(String::new()));
    let mut search_phase = 0;
    let mut search_scroll_attempts = 0;
    let pinned_collection = Rc::new(Cell::new(false));
    let collection_enqueues = Rc::new(Cell::new(0));
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(650), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        match step {
            -3 => {
                app.on_collection_enqueue({
                    let enqueues = collection_enqueues.clone();
                    move || enqueues.set(enqueues.get() + 1)
                });
                app.invoke_open_mix(1);
                assert_eq!(app.get_page(), 6);
                assert_eq!(app.get_mix_context(), "playlist:daily-mix-1");
                assert!(app.get_mix_duration() > 0);
            }
            -2 => {
                let tracks = app.get_mix_tracks();
                let last = tracks.row_count().checked_sub(1).expect("daily mix tracks");
                let row = tracks.row_data(last).unwrap();
                let matches = app.invoke_collection_matches(tracks.clone(), row.title);
                assert!(matches.iter().any(|position| position == last as i32));
                let liked = row.liked;
                app.invoke_toggle_like(row.index);
                assert_eq!(tracks.row_data(last).unwrap().liked, !liked);
                app.invoke_toggle_like(row.index);
                click(ui.window(), 165.0, 495.0);
                assert_eq!(collection_enqueues.get(), 1, "Daily Mix queue action");
                app.invoke_nav(0);
                app.invoke_open_collection(crate::CollectionRow {
                    kind: crate::collections::COUNTRY, id: "RU".into(), title: "Top 25 · Russia".into(),
                    ..Default::default()
                });
            }
            -1 => {
                assert_eq!(app.get_page(), 9);
                assert_eq!(app.get_detail_context(), "playlist:country-mix-RU");
                assert_eq!(app.get_detail_country(), "Russia");
                assert_eq!(app.get_detail_tracks().row_count(), oryva_platform::catalog::COUNTRY_TRACKS);
                click(ui.window(), 165.0, 495.0);
                assert_eq!(collection_enqueues.get(), 2, "Country Mix queue action");
                app.invoke_detail_back();
            }
            0 => {
                assert_eq!(app.get_page(), 0);
                assert_eq!(app.get_track_count(), 1850);
                assert_eq!(app.get_trends_russia().row_count(), oryva_platform::catalog::TREND_TRACKS);
                assert_eq!(app.get_trends_world().row_count(), 30);
                assert_eq!(app.get_release_model().row_count(), 12);
                assert_eq!(app.get_weekly_chart().row_count(), 12);
                assert_eq!(app.get_all_time_chart().row_count(), 12);
                assert_eq!(ui.get_history_thumbs().row_count(), 3);
                assert!(!ui.get_history_artists().is_empty());
                let days = app.get_history_days();
                assert!(days.row_count() >= 1);
                assert_eq!(days.iter().map(|day| day.groups.iter().map(|group| group.tracks.row_count()).sum::<usize>()).sum::<usize>(), 6);
                // This fixture has no account-backed Vibe profile.
                app.on_set_vibe_character({
                    let weak = ui.as_weak();
                    move |index| if let Some(ui) = weak.upgrade() { ui.global::<App>().set_vibe_character(index); }
                });
                app.on_set_vibe_mood({
                    let weak = ui.as_weak();
                    move |index| if let Some(ui) = weak.upgrade() { ui.global::<App>().set_vibe_mood(index); }
                });
                app.on_set_vibe_language({
                    let weak = ui.as_weak();
                    move |index| if let Some(ui) = weak.upgrade() { ui.global::<App>().set_vibe_language(index); }
                });
                app.set_vibe_character(0);
                app.set_vibe_mood(0);
                app.set_vibe_settings_open(true);
            }
            1 => {
                assert!(app.get_vibe_settings_open());
                // Click the far-right character and mood cells. The old
                // layouts packed all the hit areas at the left of the panel.
                click(ui.window(), 1100.0, 130.0);
                assert_eq!(app.get_vibe_character(), 3);
                click(ui.window(), 1115.0, 260.0);
                assert_eq!(app.get_vibe_mood(), 4);
                // The compact language row moved up and now has two trailing
                // buttons. Click the center of the Other languages segment,
                // not its former bottom edge.
                click(ui.window(), 1025.0, 386.0);
            }
            2 => {
                assert!(app.get_vibe_language_picker_open());
                click(ui.window(), 242.0, 205.0);
                assert_eq!(app.get_vibe_language(), 7, "first European flag selects German");
                assert!(!app.get_vibe_language_picker_open());
                click(ui.window(), 1025.0, 386.0);
                assert!(app.get_vibe_language_picker_open());
                ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(!app.get_vibe_language_picker_open());
                assert!(app.get_vibe_settings_open());
                ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert!(!app.get_vibe_settings_open());
                app.set_vibe_character(0);
                app.set_vibe_mood(0);
                app.set_vibe_language(0);
                app.set_trends_worldwide(true);
                app.set_trends_expanded(true);
            }
            3 => {
                assert!(app.get_trends_worldwide() && app.get_trends_expanded());
                app.set_scroll_offset(-180.0);
                app.invoke_nav(1);
                assert_eq!(app.get_page(), 1);
                assert!((app.get_return_home_offset() + 180.0).abs() < 1.0);
                app.invoke_nav(0);
                assert_eq!(app.get_page(), 0);
                assert!((app.get_scroll_offset() + 180.0).abs() < 1.0);
                // Intercept only this isolated fixture's playback callbacks.
                // Drive the real Daily Mix card with clicks rather than calling
                // the callback directly: no audio/network or account mutation.
                app.on_enqueue_mix({ let queued = queued_mix.clone(); move |mix| queued.set(mix) });
                app.on_play_mix({ let played = played_mix.clone(); move |mix, _| played.set(mix) });
                app.on_open_mix({ let opened = opened_mix.clone(); move |mix| opened.set(mix) });
                app.set_scroll_offset(0.0);
                app.invoke_set_double_click_queues(true);
                assert!(app.get_double_click_queues());
            }
            4 => {
                click(ui.window(), 165.0, 620.0);
                click(ui.window(), 165.0, 620.0);
            }
            5 => {
                assert_eq!(queued_mix.get(), 1);
                assert_eq!(played_mix.get(), 0);
                assert_eq!(opened_mix.get(), 0);
                app.invoke_set_double_click_queues(false);
                assert!(!app.get_double_click_queues());
            }
            6 => {}
            7 => {
                click(ui.window(), 165.0, 620.0);
                click(ui.window(), 165.0, 620.0);
            }
            8 => {
                assert_eq!(played_mix.get(), 1);
                assert_eq!(opened_mix.get(), 0);
                queued_mix.set(0);
                played_mix.set(0);
                right_click(ui.window(), 165.0, 620.0);
            }
            9 => {
                assert_eq!(app.get_daily_context_mix(), 1, "right click must open the selected mix menu");
                assert_eq!(queued_mix.get(), 0);
                assert_eq!(played_mix.get(), 0);
                assert_eq!(opened_mix.get(), 0);
            }
            10 => click(ui.window(), 205.0, 673.0),
            11 => {
                assert_eq!(queued_mix.get(), 1, "context menu must queue selected mix");
                assert_eq!(played_mix.get(), 0);
                assert_eq!(opened_mix.get(), 0);
                assert_eq!(app.get_daily_context_mix(), -1);
                right_click(ui.window(), 165.0, 620.0);
            }
            12 => {
                assert_eq!(app.get_daily_context_mix(), 1);
                ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                assert_eq!(app.get_daily_context_mix(), -1, "Escape must dismiss Daily Mix menu");
                right_click(ui.window(), 165.0, 620.0);
            }
            13 => {
                click(ui.window(), 500.0, 500.0);
                assert_eq!(app.get_daily_context_mix(), -1, "outside click must dismiss menu");
                assert_eq!(queued_mix.get(), 1);
            }
            14 => {
                ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
                ui.on_unpin({ let action = unpinned.clone(); move |index| action.set(index) });
                right_click(ui.window(), 34.0, 352.0);
            }
            15 => {
                click(ui.window(), 105.0, 372.0);
                assert_eq!(unpinned.get(), 1, "sidebar context menu must target the clicked pin");
                ui.on_play_playlist_position({
                    let action = playlist_position.clone();
                    move |position| action.set(position)
                });
                ui.set_playlist_title("Fixture playlist".into());
                ui.set_playlist_tracks(slint::ModelRc::new(slint::VecModel::from(
                    ui.get_list_model().iter().take(2).collect::<Vec<_>>(),
                )));
                ui.set_playlist_first_playable(0);
                ui.set_playlist_matches(slint::ModelRc::new(slint::VecModel::from(vec![0, 1])));
                app.set_view_mode(1);
                app.set_page(8);
            }
            16 => {
                let top = ui.get_content_top();
                click(ui.window(), ui.get_content_left() + 240.0, top + 132.0);
                assert_eq!(playlist_position.get(), 0, "Play must be in the hero toolbar");
                click(ui.window(), ui.get_content_left() + 180.0, top + 292.0);
            }
            17 => {
                assert_eq!(playlist_position.get(), 1, "toolbar must not cover the playlist rows");
                // A history row must reflect likes immediately while the
                // account/offline callback is mutating the shared State.
                let first = app.get_history_days().row_data(0).unwrap().groups.row_data(0).unwrap().tracks;
                let index = first.row_data(0).unwrap().index;
                assert!(first.row_data(0).unwrap().liked);
                app.invoke_toggle_like(index);
                assert!(!first.row_data(0).unwrap().liked);
                app.invoke_toggle_like(index);
                assert!(first.row_data(0).unwrap().liked);
                let mut day = app.get_history_days().row_data(0).expect("fixture history day");
                let mut group = app.get_history_days().iter().flat_map(|day| day.groups.iter().collect::<Vec<_>>())
                    .find(|group| group.tracks.row_count() > 1).expect("fixture history group");
                group.tracks = slint::ModelRc::new(slint::VecModel::from(ui.get_list_model().iter().take(12).collect::<Vec<_>>()));
                day.groups = slint::ModelRc::new(slint::VecModel::from(vec![group]));
                app.set_history_days(slint::ModelRc::new(slint::VecModel::from(vec![day])));
                app.on_play_history({ let action = history_position.clone(); move |_, _, position| action.set(position) });
                app.set_page(5);
            }
            18 => {
                click(ui.window(), 120.0, 192.0);
                assert!(app.get_history_days().row_data(0).unwrap().groups.row_data(0).unwrap().expanded);
                assert_eq!(history_position.get(), -1, "opening a group must not start playback");
            }
            19 => {
                click(ui.window(), 450.0, 260.0);
            }
            20 => {
                assert_eq!(history_position.get(), 0, "expanded history header must stay above the first track");
                ui.window().dispatch_event(WindowEvent::PointerScrolled {
                    position: slint::LogicalPosition::new(450.0, 260.0),
                    delta_x: 0.0,
                    delta_y: -192.0,
                });
            }
            21 => {
                click(ui.window(), 450.0, 260.0);
            }
            22 => {
                assert_eq!(history_position.get(), 3, "wheel scrolling must move the tracks inside the history group");
                click(ui.window(), 120.0, 192.0);
                assert!(!app.get_history_days().row_data(0).unwrap().groups.row_data(0).unwrap().expanded);
            }
            23 => {
                let track = ui.get_list_model().row_data(0).expect("fixture search track");
                let expected_track = track.index;
                let collection = |id: &str| crate::CollectionRow {
                    kind: crate::collections::ALBUM, id: id.into(), title: "Fixture album".into(),
                    ..Default::default()
                };
                app.set_search_filter(0);
                app.set_search_active_filter(0);
                app.set_search_prefix(Default::default());
                app.set_search_collections(slint::ModelRc::new(slint::VecModel::from(
                    vec![collection("first"), collection("second")],
                )));
                app.set_library_rows(slint::ModelRc::new(slint::VecModel::from(vec![collection("first")])));
                ui.set_search_model(slint::ModelRc::new(slint::VecModel::from(vec![track])));
                app.on_open_collection({
                    let action = opened_collection.clone();
                    move |entry| *action.borrow_mut() = entry.id.to_string()
                });
                app.on_play_index({
                    let played = played_search_track.clone();
                    move |index| {
                        assert_eq!(index, expected_track);
                        played.set(played.get() + 1);
                    }
                });
                app.on_enqueue_track({
                    let queued = queued_search_track.clone();
                    move |index, next| {
                        assert_eq!(index, expected_track);
                        assert!(!next);
                        queued.set(queued.get() + 1);
                    }
                });
                app.set_search_text("fixture".into());
                ui.global::<Shell>().set_search_open(true);
            }
            24 => {
                let visible = ui.invoke_search_display_rows(ui.get_search_model(), app.get_search_collections(),
                    app.get_search_active_filter(), ui.global::<crate::Language>().get_selected(), app.get_search_prefix(), app.get_search_text(), ui.get_mobile());
                let ids: Vec<_> = visible.iter().filter(|row| row.kind == crate::SearchDisplayKind::Collection)
                    .map(|row| row.collection.id.to_string()).collect();
                assert_eq!(ids, ["first", "second"], "grouped collections must have distinct rows in catalog order");
                if search_phase == 0 {
                    eprintln!("grouped search: {} tracks, {} display rows, window={:?}",
                        ui.get_search_model().row_count(), visible.row_count(), ui.window().size());
                    let Some(first_y) = find_smoke_target_y(&ui, 385.0, 185..635, "first", -1) else {
                        scroll_search_smoke(&ui, &mut search_scroll_attempts, true);
                        return;
                    };
                    if let Some(second_y) = find_smoke_target_y(&ui, 385.0, 185..635, "second", -1) {
                        assert!(first_y < second_y, "collection rows must be vertically distinct");
                    }
                    click(ui.window(), 385.0, first_y);
                    assert_eq!(&*opened_collection.borrow(), "first", "first collection must open itself");
                    search_phase = 1;
                    search_scroll_attempts = 0;
                }
                if search_phase == 1 {
                    let Some(second_y) = find_smoke_target_y(&ui, 385.0, 185..635, "second", -1) else {
                        scroll_search_smoke(&ui, &mut search_scroll_attempts, true);
                        return;
                    };
                    click(ui.window(), 385.0, second_y);
                    assert_eq!(&*opened_collection.borrow(), "second", "second collection must open itself");
                    search_phase = 2;
                    search_scroll_attempts = 0;
                }
                let track = ui.get_search_model().row_data(0).expect("fixture search track").index;
                let Some(y) = find_smoke_target_y(&ui, 385.0, 185..635, "", track) else {
                    scroll_search_smoke(&ui, &mut search_scroll_attempts, false);
                    return;
                };
                click(ui.window(), 385.0, y);
                assert_eq!(played_search_track.get(), 1, "play mode must start on first release");
                click(ui.window(), 385.0, y);
            }
            25 => {
                assert_eq!(played_search_track.get(), 1, "double-click in play mode must start exactly once");
                assert_eq!(queued_search_track.get(), 0);
                app.invoke_set_double_click_queues(true);
            }
            26 => {
                let track = ui.get_search_model().row_data(0).expect("fixture search track").index;
                let y = smoke_target_y(&ui, 430.0, 185..635, "", track);
                double_click(ui.window(), 430.0, y);
            }
            27 => {
                assert_eq!(queued_search_track.get(), 1, "double-click must queue one occurrence");
                assert_eq!(played_search_track.get(), 1, "double-click to queue must not start playback");
                let track = ui.get_search_model().row_data(0).expect("fixture search track").index;
                let y = smoke_target_y(&ui, 475.0, 185..635, "", track);
                click(ui.window(), 475.0, y);
            }
            28 => {
                assert_eq!(played_search_track.get(), 2, "single click must still play in queue mode");
                assert_eq!(queued_search_track.get(), 1, "single click must not enqueue");
                app.invoke_set_double_click_queues(false);
                ui.global::<Shell>().set_search_open(false);
                app.set_page(3);
                app.on_pin_collection({
                    let action = pinned_collection.clone();
                    move |entry| action.set(entry.id.as_str() == "first")
                });
            }
            29 => {
                let y = smoke_target_y(&ui, 145.0, 120..350, "first", -1);
                right_click(ui.window(), 145.0, y);
                assert!(app.get_library_context_open(), "Library right-click must open its window-level menu");
                assert_eq!(app.get_library_context_entry().id, "first");
            }
            30 => {
                assert!(app.get_library_context_open());
                click(ui.window(), app.get_library_context_x() + 60.0, app.get_library_context_y() + 22.0);
                assert!(pinned_collection.get(), "Library context menu must pin the selected collection");
                assert!(!app.get_library_context_open(), "Library context menu must dismiss after pinning");
                app.invoke_nav(1);
                app.invoke_set_view(0);
                app.invoke_set_double_click_queues(true);
                let expected = ui.get_grid_model().row_data(0).unwrap().tracks.row_data(0).unwrap().index;
                app.on_enqueue_track({
                    let queued = queued_search_track.clone();
                    move |index, next| {
                        assert_eq!(index, expected);
                        assert!(!next);
                        queued.set(queued.get() + 1);
                    }
                });
                app.on_play_index({
                    let played = played_search_track.clone();
                    move |index| { assert_eq!(index, expected); played.set(played.get() + 1); }
                });
            }
            31 => {
                let (x, y) = first_liked_track(&ui);
                double_click(ui.window(), x, y);
            }
            32 => {
                assert_eq!(queued_search_track.get(), 2, "liked grid must enqueue once");
                assert_eq!(played_search_track.get(), 2, "liked grid double-click must not play");
                app.invoke_set_double_click_queues(false);
                println!("HOME_SMOKE_OK library=1850 charts=60 releases=12 popular=24 settings=true language_picker=true navigation=true history=true scroll_restore=true double_click=true mix_double_click=true");
                let _ = slint::quit_event_loop();
            }
            _ => {}
        }
        step += 1;
    });
    timer
}

/// Synthetic owned playlist using the same model and callbacks as an account playlist.
pub fn start_playlist(ui: &MainWindow, state: Rc<RefCell<State>>, smoke: bool) -> Option<Timer> {
    use oryva_core::{catalog::AlbumCredit, client_track::Track};

    let repeated = Track {
        id: "playlist-fixture-beacon".into(),
        title: "Béacon — reprise".into(),
        artists: "Juniper".into(),
        album: Some(AlbumCredit { id: "fixture-album".into(), title: "Blue Hour".into() }),
        duration_ms: 214_000.0,
        ..Track::default()
    };
    let tracks = [
        ("fixture-0", Track { id: "local:playlist-fixture-daybreak".into(), title: "Daybreak".into(), artists: "Copper Harbor".into(), duration_ms: 180_000.0, ..Track::default() }),
        ("fixture-1", Track { id: "local:playlist-fixture-demo".into(), title: "Beacon demo".into(), artists: "Room Tape".into(), only_on_device: Some("Studio laptop".into()), ..Track::default() }),
        ("fixture-2", repeated.clone()),
        ("fixture-3", Track { id: "playlist-fixture-crossing".into(), title: "Crossing".into(), artists: "Mallow".into(), duration_ms: 245_000.0, ..Track::default() }),
        ("fixture-4", repeated),
    ];
    let tracks = tracks.into_iter().map(|(id, track)| (id.to_owned(), track)).collect();
    ui.global::<App>().set_view_mode(1);
    ui.set_playlist_identity("playlist-fixture".into());
    ui.set_playlist_title("Late Night Routes".into());
    ui.set_playlist_description("A synthetic playlist for desktop testing.".into());
    ui.set_playlist_editable(true);
    {
        let mut state = state.borrow_mut();
        state.playlist_id = "playlist-fixture".into();
        state.playlist_context = "playlist:playlist-fixture".into();
        crate::account::publish_playlist_tracks(ui, &mut state, tracks);
    }
    ui.global::<App>().invoke_nav(8);
    if !smoke {
        let theme = match std::env::var("ORYVA_UI_PLAYLIST_FIXTURE_THEME").as_deref() {
            Ok("light") => 8,
            Ok("system") => 9,
            _ => 1,
        };
        ui.global::<crate::Theme>().set_preset(theme);
        ui.set_sidebar_pins(slint::ModelRc::default());
        if let Ok(query) = std::env::var("ORYVA_UI_PLAYLIST_FIXTURE_QUERY") {
            ui.set_playlist_query(query.into());
            ui.invoke_filter_playlist();
        }
        if std::env::var_os("ORYVA_UI_PLAYLIST_FIXTURE_SELECTION").is_some() {
            // Keep a checked row and a hovered, unchecked row in the same capture.
            let app = ui.global::<App>();
            app.invoke_start_selection();
            app.invoke_select_range(0, 0, true);
            let weak = ui.as_weak();
            Timer::single_shot(Duration::from_millis(450), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.window().dispatch_event(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(380.0, 360.0),
                    });
                }
            });
        }
        return None;
    }

    let weak = ui.as_weak();
    let mut step = 0;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(650), move || {
        let Some(ui) = weak.upgrade() else { return };
        let window = ui.window();
        let key = |text: slint::SharedString| {
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        };
        let control = |text: &str| {
            // Slint presents Command as Control on macOS.
            window.dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
            key(text.into());
            window.dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
        };
        match step {
            0 => {
                assert!(ui.get_playlist_query().is_empty());
                assert_eq!(ui.get_playlist_tracks().row_count(), 5);
                assert_eq!(ui.get_playlist_track_matches().row_count(), 0);
                key("beacon".into());
                assert!(ui.get_playlist_query().is_empty(), "a new playlist must leave the search unfocused");
                ui.global::<App>().set_home_download_open(true);
            }
            1 => {
                control("f");
                key("beacon".into());
                assert!(ui.get_playlist_query().is_empty(), "the download dialog must block in-page Find");
                ui.global::<App>().set_home_download_open(false);
                control("f");
            }
            2 => {
                key("beacon".into());
                assert_eq!(ui.get_playlist_matches().iter().collect::<Vec<_>>(), [1, 2, 4]);
                let marked = ui.get_playlist_track_matches().row_data(1).unwrap().title.row_data(0).unwrap();
                assert_eq!(marked.leading.as_str(), "");
                assert_eq!(marked.through_match.as_str(), "Béacon");
                assert_eq!(ui.get_playlist_first_match(), 2, "Enter skips the unavailable local match");
                key(Key::Return.into());
                let state = state.borrow();
                let queue = state.desktop.player.queue();
                assert_eq!(queue.context(), Some("playlist:playlist-fixture"));
                assert_eq!(queue.current().unwrap().playlist_item_id.as_deref(), Some("fixture-2"));
                let items: Vec<_> = queue.entries().iter().map(|track| track.playlist_item_id.as_deref().unwrap()).collect();
                assert_eq!(items, ["fixture-0", "fixture-2", "fixture-3", "fixture-4"]);
                drop(state);
                let app = ui.global::<App>();
                app.invoke_start_selection();
                assert_eq!(app.get_selection_loaded_count(), 2);
                assert_eq!(app.get_selection_collection_count(), 4);
                app.invoke_select_collection();
                assert_eq!(app.get_selected_count(), 4);
                app.invoke_start_selection();
                app.invoke_select_range(0, 2, true);
                assert_eq!(app.get_selected_count(), 2, "skip the unavailable match");
                ui.set_playlist_sort(6);
                ui.invoke_filter_playlist();
                assert_eq!(ui.get_playlist_matches().iter().collect::<Vec<_>>(), [4, 2, 1]);
            }
            3 => {
                control("a");
                key("daybreak".into());
                assert_eq!(ui.get_playlist_query().as_str(), "daybreak", "the normal select-all shortcut must still work");
                let app = ui.global::<App>();
                app.invoke_apply_selection(0, -1);
                assert!(!app.get_selecting());
                let queued: Vec<_> = state.borrow().desktop.player.queue().entries().iter()
                    .filter(|t| t.queued_by_user == Some(true))
                    .map(|t| t.playlist_item_id.clone().unwrap()).collect();
                assert_eq!(queued, ["fixture-4", "fixture-2"]);
                ui.set_playlist_sort(0);
                ui.invoke_filter_playlist();
                assert_eq!(ui.get_playlist_first_match(), 0);
                assert_eq!(ui.get_playlist_first_playable(), 0);
                let mut state = state.borrow_mut();
                let local = state.index_of("local:playlist-fixture-daybreak").unwrap();
                state.remote_tracks.get_mut(&local).unwrap().only_on_device = Some("the original device".into());
                crate::account::refresh_playlist_availability(&ui, &state);
                assert_eq!(ui.get_playlist_matches().iter().collect::<Vec<_>>(), [0]);
                assert_eq!(ui.get_playlist_first_match(), -1, "a removed local result must stay visible without being playable");
                assert_eq!(ui.get_playlist_first_playable(), 2, "Play must fall through to the first remaining playable row");
            }
            4 => {
                control("a");
                key("absent".into());
                assert_eq!(ui.get_playlist_query().as_str(), "absent");
                assert!(ui.get_playlist_filter_active());
                assert_eq!(ui.get_playlist_matches().row_count(), 0);
                assert_eq!(ui.get_playlist_first_match(), -1);
                key(Key::Escape.into());
                assert!(!ui.get_playlist_filter_active());
                key(Key::Escape.into());
                assert_eq!(ui.global::<App>().get_page(), 8, "Escape in the empty field blurs without leaving the playlist");
                println!("PLAYLIST_SEARCH_SMOKE_OK matches=3 queue=4 keyboard=true");
                let _ = slint::quit_event_loop();
            }
            _ => {}
        }
        step += 1;
    });
    Some(timer)
}

// Dedicated fixed-size offline lower-Home interaction test. Synthetic release
// IDs exist only in this test, and action callbacks never touch the account.
pub fn start_home_lower(ui: &MainWindow) -> Timer {
    let app = ui.global::<App>();
    let mut releases: Vec<_> = app.get_release_model().iter().collect();
    let targets: Vec<_> = releases.iter_mut().enumerate().map(|(index, row)| {
        row.index = index as i32;
        crate::CollectionRow {
            kind: crate::collections::ALBUM,
            id: format!("fixture-release-{index}").into(),
            title: row.title.clone(),
            subtitle: row.subtitle.clone(),
            cover_slot: row.cover_slot,
            ..Default::default()
        }
    }).collect();
    app.set_release_model(slint::ModelRc::new(slint::VecModel::from(releases)));
    app.set_release_targets(slint::ModelRc::new(slint::VecModel::from(targets)));
    let chart_index = app.get_weekly_chart().row_data(0).expect("weekly chart").index;
    assert!(chart_index >= 0);
    let release = Rc::new(Cell::new(-1));
    let album_opened = Rc::new(Cell::new(false));
    app.on_open_collection({
        let opened = album_opened.clone();
        move |album| opened.set(album.id == "fixture-release-0")
    });
    let artist = Rc::new(Cell::new(-1));
    let play = Rc::new(Cell::new(-1));
    let queue = Rc::new(Cell::new(-1));
    let menu = Rc::new(Cell::new(-1));
    app.on_prepare_chart_menu({ let action = menu.clone(); move |index| action.set(index) });
    app.on_open_release({ let action = release.clone(); move |index| action.set(index) });
    app.on_open_chart_artist({ let action = artist.clone(); move |index| action.set(index) });
    app.on_play_chart({ let action = play.clone(); move |index, weekly| {
        assert!(weekly);
        action.set(index);
    } });
    app.on_enqueue_track({ let action = queue.clone(); move |index, _| action.set(index) });
    let weak = ui.as_weak();
    let mut step = 0;
    // At the fixed viewport and scroll offset below, the first cover starts at
    // y=211. Keep menu clicks relative to the same card that opened the menu.
    let release_y = 211.0 + 80.0;
    let chart_y = release_y + 304.0;
    let artist_y = chart_y - 80.0 + 214.0;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(650), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        match step {
            0 => {
                let size = ui.window().size();
                assert_eq!((size.width, size.height), (1920, 1164));
                app.set_scroll_offset(-1400.0);
            }
            1 => {
                assert!((-app.get_scroll_offset() - 1400.0).abs() < 5.0);
                click(ui.window(), 170.0, release_y);
            }
            2 => {
                assert_eq!(release.get(), 0, "release card must open selected release");
                click(ui.window(), 140.0, artist_y);
            }
            3 => {
                assert_eq!(artist.get(), chart_index, "artist must open the selected track's artist");
                assert_eq!(play.get(), -1, "artist link must not start playback");
                app.invoke_set_double_click_queues(true);
            }
            4 => {
                double_click(ui.window(), 170.0, chart_y);
            }
            5 => {
                assert_eq!(queue.get(), chart_index, "double-click queues selected chart track");
                assert_eq!(play.get(), -1, "queued track must not replace playback");
                app.invoke_set_double_click_queues(false);
            }
            6 => { click(ui.window(), 170.0, chart_y); }
            7 => {
                assert_eq!(play.get(), chart_index, "single click plays selected chart track");
                play.set(-1);
                queue.set(-1);
                right_click(ui.window(), 140.0, artist_y);
            }
            8 => {
                assert_eq!(menu.get(), chart_index, "right click must open the selected chart track menu");
                assert_eq!(play.get(), -1, "right click must not start playback");
                assert_eq!(queue.get(), -1, "right click must not enqueue a track");
                // Third 30 px row, including surface padding and row spacing.
                click(ui.window(), 185.0, artist_y + 83.0);
            }
            9 => {
                assert_eq!(queue.get(), chart_index, "menu item must enqueue the chart track that opened the menu");
                assert_eq!(play.get(), -1, "selecting a menu item must not click the track underneath");
                right_click(ui.window(), 170.0, release_y);
            }
            10 => {
                // New network results can reorder the shelf while its menu is open.
                let mut cards = app.get_release_model().iter().collect::<Vec<_>>();
                let mut targets = app.get_release_targets().iter().collect::<Vec<_>>();
                cards.swap(0, 1);
                targets.swap(0, 1);
                cards[0].index = 0;
                cards[1].index = 1;
                app.set_release_model(slint::ModelRc::new(slint::VecModel::from(cards)));
                app.set_release_targets(slint::ModelRc::new(slint::VecModel::from(targets)));
            }
            11 => click(ui.window(), 210.0, release_y + 23.0),
            12 => {
                assert!(album_opened.get(), "the original release menu must survive a shelf refresh");
                println!("HOME_LOWER_SMOKE_OK release=true artist=true queue=true play=true chart_context_menu=true");
                let _ = slint::quit_event_loop();
            }
            _ => {}
        }
        step += 1;
    });
    timer
}

fn isolated_local_root() -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    // Never write test media into someone's normal library.
    if std::env::var_os("ORYVA_SLINT_DATA_DIR").is_none() {
        return Err("The local media fixture requires an isolated ORYVA_SLINT_DATA_DIR".into());
    }
    let root = crate::local_media::root().ok_or("local media root unavailable")?;
    if root.exists() { return Err("The local media fixture requires a new media directory".into()); }
    std::fs::create_dir_all(root.parent().ok_or("invalid profile directory")?)?;
    Ok(root)
}

fn write_local_wav(path: &std::path::Path) -> std::io::Result<()> {
    let mut wav = Vec::new();
    let data_size = 16_000u32;
    wav.extend(b"RIFF"); wav.extend((36 + data_size).to_le_bytes()); wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes()); wav.extend(1u16.to_le_bytes()); wav.extend(1u16.to_le_bytes());
    wav.extend(8000u32.to_le_bytes()); wav.extend(16000u32.to_le_bytes()); wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes()); wav.extend(b"data"); wav.extend(data_size.to_le_bytes());
    wav.resize(wav.len() + data_size as usize, 0);
    std::fs::write(path, wav)
}

pub fn start_local_screenshot(
    ui: &MainWindow, state: Rc<RefCell<State>>, lyrics_editor: bool, import: bool,
) -> Result<Timer, Box<dyn std::error::Error>> {
    let root = isolated_local_root()?;
    let app = ui.global::<App>();
    ui.global::<crate::Theme>().set_preset(1); // Dark is the reference capture theme.
    ui.set_sidebar_pins(slint::ModelRc::default());
    app.invoke_nav(10);
    let timer = Timer::default();
    if !import { return Ok(timer); }

    let source = root.with_file_name("Fixture Artist - Fixture Song.wav");
    let other = root.with_file_name("Second Artist - Second Song.wav");
    write_local_wav(&source)?;
    write_local_wav(&other)?;
    {
        let mut state = state.borrow_mut();
        if lyrics_editor {
            let owner = "fixture:my-tracks";
            let player = crate::desktop::AccountPlayer::load(owner)?;
            state.desktop.restore_account_player(owner.into(), Some(Ok(player)))?;
        }
        state.local_media.start(root, vec![source, other]);
    }
    let weak = ui.as_weak();
    let mut prepared = false;
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        if prepared || app.get_local_busy() || app.get_local_count() != 2 { return; }
        let row = app.get_local_tracks().iter().find(|row| row.title.as_str() == "Fixture Song").expect("fixture title");
        app.set_local_status("".into());
        if lyrics_editor {
            app.invoke_edit_track_lyrics(row.index);
            assert!(app.get_lyrics_editor_open() && app.get_lyrics_editor_ready());
            assert!(app.get_lyrics_editor_text().is_empty());
        }
        prepared = true;
    });
    Ok(timer)
}

pub fn start_local(ui: &MainWindow, state: Rc<RefCell<State>>) -> Result<Timer, Box<dyn std::error::Error>> {
    let root = isolated_local_root()?;
    let source = root.with_file_name("Smoke Artist - Smoke Track.wav");
    let other = root.with_file_name("Second Artist - Other Track.wav");
    write_local_wav(&source)?;
    write_local_wav(&other)?;
    let app = ui.global::<App>();
    app.invoke_nav(3);
    let tile = app.get_library_rows().iter().find(|row| row.id.as_str() == "local").ok_or("My tracks tile missing")?;
    app.invoke_open_collection(tile);
    #[cfg(not(target_os = "android"))]
    {
        use slint::winit_030::winit::event::WindowEvent;
        let mut state = state.borrow_mut();
        let mut event = |event| crate::local_media::drop_event(ui, &mut state, &event);
        assert!(event(WindowEvent::HoveredFile(source.clone())));
        assert!(app.get_local_dragging());
        assert!(event(WindowEvent::HoveredFileCancelled));
        assert!(!app.get_local_dragging());
        assert!(event(WindowEvent::DroppedFile(source.clone())));
        assert!(event(WindowEvent::DroppedFile(source.clone())));
        assert!(event(WindowEvent::DroppedFile(other.clone())));
    }
    #[cfg(target_os = "android")]
    state.borrow_mut().local_media.start(root.clone(), vec![source.clone(), other.clone()]);
    let weak = ui.as_weak();
    let mut started = Instant::now();
    let stage_timeout = Duration::from_secs(if cfg!(target_os = "macos") { 45 } else { 20 });
    let timer = Timer::default();
    let mut step = 0;
    let mut removed_id = String::new();
    timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        if started.elapsed() > stage_timeout {
            eprintln!("LOCAL_MEDIA_SMOKE_FAIL step={step} page={} status={}", app.get_page(), app.get_local_status());
            std::process::exit(1);
        }
        if app.get_page() != 10 || app.get_local_busy() { return; }
        if step == 0 {
            if app.get_local_count() != 2 { return; }
            assert_eq!(app.get_local_added(), 2);
            assert_eq!(app.get_local_duplicates(), if cfg!(target_os = "android") { 0 } else { 1 });
            assert!(app.get_local_status().is_empty());
            let row = app.get_local_tracks().iter().find(|row| row.title.as_str() == "Smoke Track").expect("local row");
            assert_eq!(row.artists.as_str(), "Smoke Artist");
            let records = oryva_platform::local_media::records(&root);
            assert_eq!(records.len(), 2);
            removed_id = records.iter().find(|record| record.track.title == "Smoke Track").unwrap().track.id.clone();
            assert!(oryva_platform::local_media::audio_path(&root, &removed_id).is_some());
            app.invoke_nav(3);
            let tile = app.get_library_rows().iter().find(|row| row.id.as_str() == "local").expect("My tracks tile");
            app.invoke_open_collection(tile);
            // The account-scoped cached model must be immediately usable on
            // reopen, without a redundant scan or a loading spinner.
            assert!(!app.get_local_busy());
            let reopened = app.get_local_tracks();
            assert_eq!(reopened.row_count(), 2);
            let reopened_row = reopened.iter().find(|row| row.title.as_str() == "Smoke Track").expect("cached local row");
            assert_eq!(reopened_row.index, row.index);
            assert_eq!(reopened_row.title, row.title);
            assert_eq!(reopened_row.artists, row.artists);
            app.invoke_pick(0, false, true);
            app.invoke_pick(1, true, true);
            assert_eq!(app.get_selected_count(), 2);
            app.invoke_pick(0, false, false);
            assert_eq!(app.get_selected_count(), 1);
            app.invoke_end_selection();
            app.set_local_query("smoke artist smoke track".into());
            app.invoke_filter_local();
            assert_eq!(app.get_local_tracks().row_count(), 1);
            assert_eq!(app.get_local_count(), 2);
            app.invoke_start_selection();
            assert_eq!(app.get_selection_loaded_count(), 1);
            assert_eq!(app.get_selection_collection_count(), 2);
            app.invoke_select_collection();
            assert_eq!(app.get_selected_count(), 2);
            app.invoke_start_selection();
            app.invoke_select_range(0, i32::MAX, true);
            assert_eq!(app.get_selected_count(), 1);
            app.invoke_apply_selection(0, -1);
            assert_eq!(state.borrow().desktop.player.queue().entries().len(), 1);
            assert_eq!(state.borrow().desktop.player.queue().entries()[0].id, removed_id);
            app.invoke_play_local();
            assert_eq!(state.borrow().desktop.player.queue().entries().len(), 2);
            app.invoke_shuffle_local();
            assert_eq!(state.borrow().desktop.player.queue().entries().len(), 2);
            app.invoke_play_index(row.index);
            assert_eq!(state.borrow().desktop.player.queue().current().unwrap().id, removed_id);
            assert_eq!(state.borrow().desktop.player.queue().entries().len(), 2);
            let shell = ui.global::<Shell>();
            shell.invoke_open_search();
            app.invoke_select_search_filter(2);
            shell.invoke_search("track artist smoke".into(), false);
            assert_eq!(ui.get_search_model().row_count(), 1);
            assert_eq!(ui.get_search_model().row_data(0).unwrap().index, row.index);
            app.invoke_play_index(row.index);
            assert_eq!(state.borrow().desktop.player.queue().entries().len(), 2);
            assert_eq!(app.get_playing_context(), "local");
            shell.set_search_open(false);
            app.invoke_remove_local(-1);
            app.invoke_remove_local(i32::MAX);
            assert!(!app.get_local_busy());
            assert!(oryva_platform::local_media::audio_path(&root, &removed_id).is_some());
            app.invoke_remove_local(row.index);
            assert!(app.get_local_busy());
            // Removal is asynchronous and needs its own event-loop budget.
            started = Instant::now();
            step = 1;
        } else if step == 1 {
            assert_eq!(app.get_local_count(), 1);
            assert_eq!(app.get_local_tracks().row_count(), 0);
            assert_eq!(ui.get_search_model().row_count(), 0, "deleted track remained in search");
            assert!(!app.get_search_history().iter().any(|item| item.key == format!("track:{removed_id}").as_str()));
            assert!(oryva_platform::local_media::audio_path(&root, &removed_id).is_none());
            assert!(source.is_file() && other.is_file());
            assert!(state.borrow().desktop.player.queue().entries().iter().all(|track| track.id != removed_id));
            assert!(state.borrow().desktop.player.queue().current().is_none_or(|track| track.id != removed_id));
            assert_eq!(oryva_platform::local_media::records(&root).len(), 1);
            println!("LOCAL_MEDIA_SMOKE_OK imported=2 metadata=true reopen=true search=true queue=true remove=true");
            let _ = slint::quit_event_loop();
            step = 2;
        }
    });
    Ok(timer)
}

/// macOS regression: native maximize/restore must not create an endless
/// NSWindow event loop or prevent the next UI timer from running.
pub fn start_window_state(ui: &MainWindow) -> Timer {
    let weak = ui.as_weak();
    let started = Instant::now();
    let timer = Timer::default();
    let mut step = 0;
    timer.start(TimerMode::Repeated, Duration::from_millis(300), move || {
        let Some(ui) = weak.upgrade() else { return };
        let shell = ui.global::<Shell>();
        let window = ui.window();
        if started.elapsed() > Duration::from_secs(30) {
            eprintln!("WINDOW_STATE_SMOKE_FAIL step={step} maximized={}", window.is_maximized());
            std::process::exit(1);
        }
        match step {
            0 if window.is_visible() && window.size().width > 0 => {
                #[cfg(target_os = "linux")]
                {
                    use slint::winit_030::WinitWindowAccessor;
                    // X11 can report a visible window before the window manager takes control.
                    if window.with_winit_window(|w| w.has_focus()) != Some(true) { return; }
                }
                #[cfg(windows)]
                assert_window_corners(window);
                shell.invoke_window_action(1);
                step = 1;
            }
            1 if window.is_maximized() && shell.get_maximized() && shell.get_edge_to_edge() => {
                shell.invoke_window_action(1);
                step = 2;
            }
            2 if !window.is_maximized() && !shell.get_maximized() && !shell.get_edge_to_edge() && window.is_visible() => {
                #[cfg(windows)]
                assert_window_corners(window);
                println!("WINDOW_STATE_SMOKE_OK maximize=true restore=true event_loop=true");
                let _ = slint::quit_event_loop();
                step = 3;
            }
            _ => {}
        }
    });
    timer
}


#[cfg(windows)]
fn assert_window_corners(window: &Window) {
    use slint::winit_030::WinitWindowAccessor;
    if window.with_winit_window(crate::window_region::frameless_and_clipped) != Some(true) {
        eprintln!("WINDOW_STATE_SMOKE_FAIL missing frame handler or invalid native corners");
        std::process::exit(1);
    }
}

/// Read-only production account smoke. Never print credentials or account data.
/// A dedicated runner profile is mandatory; no playback, likes or shares are written.
pub fn start_home_account(ui: &MainWindow, settings_only: bool) -> Result<Timer, Box<dyn std::error::Error>> {
    if std::env::var_os("ORYVA_SLINT_DATA_DIR").is_none() {
        return Err("home-account-smoke requires an isolated data directory".into());
    }
    let expected_security = match std::env::var("ORYVA_TEST_SECURITY").as_deref() {
        Ok("1") => Some(true),
        Ok("0") => Some(false),
        Ok(_) => return Err("ORYVA_TEST_SECURITY must be 0 or 1".into()),
        Err(_) => None,
    };
    let mut panel_requested = false;
    let restore = std::env::var("ORYVA_TEST_RESTORE").as_deref() == Ok("1");
    let mut credentials = if restore {
        None
    } else {
        let email = std::env::var("ORYVA_NATIVE_TEST_EMAIL")?;
        let password = zeroize::Zeroizing::new(std::env::var("ORYVA_NATIVE_TEST_PASSWORD")?);
        if email.is_empty() || password.is_empty() {
            return Err("home-account-smoke requires test credentials".into());
        }
        Some((email, password))
    };
    let weak = ui.as_weak();
    let started = Instant::now();
    let timer = Timer::default();
    let mut logged_in = false;
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(ui) = weak.upgrade() else { return };
        let auth = ui.global::<Auth>();
        let app = ui.global::<App>();
        if started.elapsed() > Duration::from_secs(180) {
            eprintln!("HOME_ACCOUNT_SMOKE_FAIL timeout login={} sync={} likes={} history={} feeds={}",
                logged_in, !auth.get_busy(), app.get_likes_ready(),
                !app.get_history_loading(), !app.get_home_loading());
            std::process::exit(1);
        }
        if credentials.is_some() {
            if auth.get_busy() { return; }
            if !auth.get_locked() {
                eprintln!("HOME_ACCOUNT_SMOKE_FAIL isolated login state");
                std::process::exit(1);
            }
            println!("HOME_ACCOUNT_STAGE empty_session=true vault_warning={}", auth.get_recoverable());
            let (email, password) = credentials.take().unwrap();
            auth.invoke_login(email.as_str().into(), password.as_str().into());
            return;
        }
        if auth.get_locked() {
            if !auth.get_busy() {
                // Only fixed labels may reach the public CI log.
                let reason = match auth.get_message().as_str() {
                    "Email or password is incorrect." => "credentials",
                    "Unable to reach the server. Please check your connection." => "network",
                    "The system credential store is unavailable. Unlock it and try again." => "vault",
                    "The sign-in check could not be completed. Try again." => "proof",
                    "The Oryva server refused the request." => "denied",
                    "Too many requests. Wait a bit and try again." => "rate-limit",
                    "The Oryva server returned an unexpected response." => "response",
                    message if message.contains("Older accounts need browser verification") => "legacy-browser-verification",
                    message if message.contains("browser verification") => "browser-verification",
                    _ => "other",
                };
                eprintln!("HOME_ACCOUNT_SMOKE_FAIL sign-in restore={restore} reason={reason}");
                std::process::exit(1);
            }
            return;
        }
        if !logged_in {
            logged_in = true;
            println!("HOME_ACCOUNT_STAGE login=true");
        }
        if settings_only {
            let settings = ui.global::<crate::Settings>();
            if !panel_requested {
                assert!(!auth.get_name().is_empty());
                app.invoke_nav(4);
                assert!(ui.global::<Shell>().get_settings_open());
                settings.invoke_search("privacy".into());
                assert_eq!(settings.get_page(), crate::SettingsPage::Profile);
                assert!(auth.get_privacy().row_count() > 0);
                if expected_security.is_some() {
                    assert!(auth.get_can_reset() && !auth.get_joined().is_empty());
                    settings.invoke_search("change email".into());
                    assert_eq!(settings.get_page(), crate::SettingsPage::Profile);
                    // The view may initialize on the next frame. The callback
                    // coalesces this read with any already pending panel load.
                    auth.invoke_manage_sessions("".into());
                    assert!(auth.get_loading_sessions());
                    panel_requested = true;
                    return;
                }
            }
            if let Some(enabled) = expected_security {
                if auth.get_loading_sessions() { return; }
                assert!(auth.get_session_error().is_empty());
                assert_eq!(auth.get_can_delete(), enabled);
                assert_eq!(auth.get_can_change_email(), enabled);
                let sessions = auth.get_sessions();
                if enabled {
                    let current = sessions.row_data(0).expect("current session");
                    assert!(current.current && current.online);
                    assert!(!current.time.is_empty() && !current.seen_date.is_empty() && !current.seen_time.is_empty());
                    assert!(current.platform.eq_ignore_ascii_case(std::env::consts::OS));
                    assert!(current.title.contains("Oryva Native"));
                    assert_eq!(sessions.iter().filter(|row| row.current).count(), 1);
                } else {
                    assert_eq!(sessions.row_count(), 0);
                }
                println!("SETTINGS_SECURITY_SMOKE_OK enabled={enabled} devices={enabled}");
            }
            println!("SETTINGS_ACCOUNT_SMOKE_OK login=true profile=true privacy=true");
            let _ = slint::quit_event_loop();
            return;
        }
        if auth.get_busy() { return; }
        if !auth.get_message().is_empty() || !app.get_likes_error().is_empty() || !app.get_history_error().is_empty() {
            eprintln!("HOME_ACCOUNT_SMOKE_FAIL account sync");
            std::process::exit(1);
        }
        if !app.get_likes_ready() || app.get_history_loading() { return; }
        if app.get_home_loading() || app.get_weekly_loading() || app.get_all_time_loading() || app.get_trends_loading() { return; }
        if app.get_weekly_chart().row_count() == 0 || app.get_all_time_chart().row_count() == 0 {
            eprintln!("HOME_ACCOUNT_SMOKE_FAIL empty chart feeds");
            std::process::exit(1);
        }
        app.invoke_nav(1);
        assert_eq!(app.get_page(), 1);
        app.invoke_nav(5);
        assert_eq!(app.get_page(), 5);
        app.invoke_nav(0);
        assert_eq!(app.get_page(), 0);
        let owner = app.get_account_profile().owner;
        if owner.is_empty() || auth.get_name().is_empty() {
            eprintln!("HOME_ACCOUNT_SMOKE_FAIL account sync profile");
            std::process::exit(1);
        }
        // A private runner-only marker, never included in the logs or artifacts.
        let marker = std::path::PathBuf::from(std::env::var_os("ORYVA_SLINT_DATA_DIR").unwrap())
            .join("smoke-owner");
        if restore {
            if std::fs::read_to_string(&marker).as_deref().ok() != Some(owner.as_str()) {
                eprintln!("HOME_ACCOUNT_SMOKE_FAIL account sync owner mismatch");
                std::process::exit(1);
            }
            println!("HOME_ACCOUNT_SMOKE_OK restore=true same_owner=true sync=true profile=true");
        } else {
            std::fs::write(marker, owner.as_bytes()).expect("write isolated smoke marker");
            println!("HOME_ACCOUNT_SMOKE_OK login=true sync=true likes=true history=true charts=true navigation=true");
        }
        let _ = slint::quit_event_loop();
    });
    Ok(timer)
}

#[cfg(all(test, not(target_os = "android")))]
mod menu_tests {
    mod audio_quality;
    use super::*;
    use slint::platform::{Platform, PlatformError, WindowAdapter, software_renderer::MinimalSoftwareWindow};

    struct Headless(Rc<MinimalSoftwareWindow>);
    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(self.0.clone())
        }
    }

    #[derive(Clone, Default)]
    struct SnapshotClock(Rc<Cell<Duration>>, Rc<std::cell::RefCell<String>>);

    impl Platform for SnapshotClock {
        fn set_clipboard_text(&self, text: &str, clipboard: slint::platform::Clipboard) {
            if matches!(clipboard, slint::platform::Clipboard::DefaultClipboard) {
                self.1.replace(text.to_owned());
            }
        }

        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(MinimalSoftwareWindow::new(Default::default()))
        }

        fn duration_since_start(&self) -> Duration {
            self.0.get()
        }
    }

    impl SnapshotClock {
        fn install() -> Self {
            let clock = Self::default();
            slint::platform::set_platform(Box::new(clock.clone())).unwrap();
            clock
        }

        fn settled_frame(&self, ui: &MainWindow) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
            // Render the initial state, fire the 16 ms timer, then finish the 220 ms reveal.
            let frame = |ms| {
                self.0.set(self.0.get() + Duration::from_millis(ms));
                slint::platform::update_timers_and_animations();
                ui.window().take_snapshot().unwrap()
            };
            frame(0);
            frame(32);
            frame(300)
        }
    }

    #[test]
    fn mobile_cover_likes_once_and_commits_swipe_after_animation() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.set_likes_ready(true);
        app.set_now_liked(false);
        app.set_queue_position(0);
        app.set_track_cover_slots(slint::ModelRc::new(slint::VecModel::from(vec![0, 0])));
        app.set_cover_epochs(slint::ModelRc::new(slint::VecModel::from(vec![0])));
        ui.set_queue_model(slint::ModelRc::new(slint::VecModel::from(vec![
            crate::QueueRow { index: 0, current: true, ..Default::default() },
            crate::QueueRow { index: 1, ..Default::default() },
        ])));
        let likes = Rc::new(Cell::new(0));
        let skips = Rc::new(Cell::new(0));
        app.on_toggle_like({ let likes = likes.clone(); move |_| likes.set(likes.get() + 1) });
        app.on_next_track({ let skips = skips.clone(); move || skips.set(skips.get() + 1) });
        ui.show().unwrap();
        clock.settled_frame(&ui);
        let button = PointerEventButton::Left;
        let y = ui.get_player_top() + 28.;
        let position = LogicalPosition::new(162., y);
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        let position = LogicalPosition::new(40., y);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert_eq!(skips.get(), 0, "mini player should finish the slide before switching");
        clock.settled_frame(&ui);
        assert_eq!(skips.replace(0), 1);
        app.set_queue_position(1);
        app.set_now_index(1);
        clock.settled_frame(&ui);
        app.set_queue_position(0);
        app.set_now_index(0);
        clock.settled_frame(&ui);
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        let cover: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
        let x = cover[0] + cover[2] / 2.;
        let y = cover[1] + cover[3] / 2.;
        click(window, x, y);
        assert_eq!(likes.get(), 0);
        click(window, x, y);
        assert_eq!(likes.get(), 1);
        app.set_now_liked(true);
        click(window, x, y);
        click(window, x, y);
        assert_eq!(likes.get(), 1, "double tapping must never remove a like");
        let button = PointerEventButton::Left;
        let position = LogicalPosition::new(x, y);
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        let position = LogicalPosition::new(x - 100., y);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert_eq!(skips.get(), 0);
        clock.settled_frame(&ui);
        assert_eq!(skips.get(), 1, "the preview must advance playback");
        // The queue can acknowledge the swipe a frame before the track.
        // A second fade from the outgoing artwork would flash the old cover.
        app.set_queue_position(1);
        clock.0.set(clock.0.get() + Duration::from_millis(16));
        slint::platform::update_timers_and_animations();
        window.take_snapshot().unwrap();
        app.set_outgoing_cover(1);
        app.set_crossfade_progress(1.);
        app.set_now_index(1);
        for _ in 0..6 {
            clock.0.set(clock.0.get() + Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
            window.take_snapshot().unwrap();
            assert!(!ui.get_fullscreen_outgoing(), "old artwork returned after a swipe");
        }
        app.set_outgoing_cover(0);
        clock.settled_frame(&ui);
        assert_eq!(skips.get(), 1);
        assert!((ui.get_fullscreen_cover_bounds().row_data(0).unwrap() - cover[0]).abs() < 1.);

        // The mobile sheets keep their content mounted during the exit.
        // Tapping the dimmed area should close only the topmost sheet.
        app.set_speed_open(true);
        clock.settled_frame(&ui);
        click(window, 120., 150.);
        assert!(!app.get_speed_open());
        clock.settled_frame(&ui);
        app.set_effects_open(true);
        clock.settled_frame(&ui);
        click(window, 120., 150.);
        assert!(!app.get_effects_open());
        clock.settled_frame(&ui);
        app.set_fullscreen_queue_open(true);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        assert!(app.get_player_details());
        click(window, 120., 145.);
        assert!(!app.get_fullscreen_queue_open());
        clock.settled_frame(&ui);
        assert!(app.get_fullscreen_player());
        assert_eq!(skips.get(), 1);
    }

    #[test]
    fn mobile_history_continued_swipe_removes_only_on_release() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 800));
        let app = ui.global::<App>();
        app.set_search_history(slint::ModelRc::new(slint::VecModel::from(vec![crate::SearchHistoryRow {
            key: "query:fixture".into(), title: "fixture".into(), ..Default::default()
        }])));
        app.set_search_history_height(46.0);
        let removed = Rc::new(RefCell::new(Vec::new()));
        app.on_remove_search_item({
            let removed = removed.clone();
            move |key| removed.borrow_mut().push(key.to_string())
        });
        ui.show().unwrap();
        ui.global::<Shell>().set_search_open(true);
        clock.settled_frame(&ui);
        let swipe = |distance: f32| {
            let button = PointerEventButton::Left;
            let position = LogicalPosition::new(260., 180.);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            let position = LogicalPosition::new(260. - distance, 180.);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            assert!(removed.borrow().is_empty());
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
            assert!(removed.borrow().is_empty());
            clock.settled_frame(&ui);
        };
        swipe(60.);
        assert!(removed.borrow().is_empty());
        swipe(100.);
        assert_eq!(&*removed.borrow(), &["query:fixture"]);
        removed.borrow_mut().clear();
        swipe(180.);
        assert_eq!(&*removed.borrow(), &["query:fixture"]);
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn tray_close_hides_and_panel_loss_restores_the_window() {
        let clock = SnapshotClock::default();
        slint::platform::set_platform(Box::new(clock.clone())).unwrap();
        let ui = MainWindow::new().unwrap();
        let settings = ui.global::<crate::Settings>();
        settings.set_close_to_tray(true);
        let online = Rc::new(Cell::new(true));
        let _timer = crate::tray::install_with(&ui, {
            let online = online.clone();
            move |_, _| online.get()
        });
        let tick = || {
            clock.0.set(clock.0.get() + Duration::from_millis(200));
            slint::platform::update_timers_and_animations();
        };
        ui.show().unwrap();
        tick();
        assert!(settings.get_tray_available());
        assert!(settings.invoke_close_main_window());
        assert!(!ui.window().is_visible());
        online.set(false);
        tick();
        assert!(ui.window().is_visible());
        assert!(!settings.get_tray_available());
        online.set(true);
        tick();
        ui.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
        assert!(!ui.window().is_visible());
    }

    #[test]
    fn overlay_pointer_targets_restore_transport_drag_and_seek() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let overlay = crate::OverlayWindow::new().unwrap();
        overlay.window().set_size(PhysicalSize::new(380, 64));
        overlay.set_track_title("Fixture".into());
        overlay.set_artist("Artist".into());
        overlay.set_can_like(true);
        overlay.set_can_seek(true);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let record = |name: &'static str| {
            let calls = calls.clone();
            move || calls.borrow_mut().push(name)
        };
        overlay.on_restore_main(record("restore"));
        overlay.on_drag_overlay(record("drag"));
        overlay.on_like(record("like"));
        overlay.on_previous(record("prev"));
        overlay.on_play_pause(record("play"));
        overlay.on_next(record("next"));
        overlay.on_close_overlay(record("close"));
        overlay.on_seek({ let calls = calls.clone(); move |_| calls.borrow_mut().push("seek") });
        overlay.show().unwrap();
        slint::platform::update_timers_and_animations();
        for x in [32., 100., 237., 265., 294., 323., 352.] { click(overlay.window(), x, 32.); }
        click(overlay.window(), 100., 57.);
        drag(overlay.window(), 100., 32., 45.);
        assert_eq!(&*calls.borrow(), &["restore", "restore", "like", "prev", "play", "next", "close", "seek", "drag"]);
        overlay.hide().unwrap();
    }

    #[test]
    fn login_title_bar_preserves_the_background_and_window_actions() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_enabled(true);
        ui.global::<Auth>().set_locked(true);
        let shell = ui.global::<Shell>();
        let actions = Rc::new(RefCell::new(Vec::new()));
        shell.on_window_action({
            let actions = actions.clone();
            move |action| actions.borrow_mut().push(action)
        });
        let double_clicked = Rc::new(Cell::new(false));
        ui.on_drag_window({
            let double_clicked = double_clicked.clone();
            move |double| double_clicked.set(double)
        });

        // Use the same login artwork without desktop chrome as a reference.
        ui.set_mobile(true);
        ui.show().unwrap();
        let artwork = ui.window().take_snapshot().unwrap();
        ui.set_mobile(false);
        for (maximized, theme) in [(false, 0), (true, 8)] {
            shell.set_maximized(maximized);
            shell.set_edge_to_edge(maximized);
            ui.global::<crate::Theme>().set_preset(theme);
            slint::platform::update_timers_and_animations();
            let frame = ui.window().take_snapshot().unwrap();
            let width = frame.width() as usize;
            let bounds: Vec<_> = ui.get_window_controls_bounds().iter().collect();
            let [x, y, w, h] = bounds[..] else { panic!("missing window controls") };
            for row in 0..60 {
                let area = row * width + 32..row * width + x as usize;
                assert!(frame.as_slice()[area.clone()] == artwork.as_slice()[area],
                    "login background covered at row {row}, maximized={maximized}");
            }
            assert_eq!(frame.as_slice()[0].a == 255, maximized);
            double_click(ui.window(), 510., y + h / 2.);
            assert!(double_clicked.take());
            for center in [x + 15., x + w / 2., x + w - 15.] {
                let has_white_icon = (y as usize..(y + h) as usize).any(|row| {
                    let i = row * width + center as usize;
                    frame.as_slice()[i - 8..i + 8].iter().any(|p| p.r > 150 && p.g > 150 && p.b > 150)
                });
                assert!(has_white_icon, "window control at x={center}, theme={theme}");
                click(ui.window(), center, y + h / 2.);
            }
            assert_eq!(actions.take(), [0, 1, 2]);
        }
        ui.hide().unwrap();
    }

    #[test]
    fn desktop_title_bar_navigates_except_in_fullscreen_player() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        let direction = Rc::new(Cell::new(None));
        let pixels = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(
            &[24u8, 205, 92, 24, 205, 92, 24, 205, 92, 24, 205, 92], 2, 2);
        app.set_vibe_soft_image(slint::Image::from_rgb8(pixels));
        app.on_navigate_history({
            let direction = direction.clone();
            move |forward| direction.set(Some(forward))
        });
        app.set_can_back(true);
        app.set_can_forward(true);
        let maximize = Rc::new(Cell::new(false));
        ui.on_drag_window({
            let maximize = maximize.clone();
            move |double| maximize.set(double)
        });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let frame = ui.window().take_snapshot().unwrap();
        for y in [26, 60] {
            let pixel = frame.as_slice()[y * frame.width() as usize + 510];
            assert!(pixel.g > 180 && pixel.r < 50, "missing wave at y={y}: {pixel:?}");
        }
        click(ui.window(), 91., 26.);
        assert_eq!(direction.take(), Some(false));
        click(ui.window(), 125., 26.);
        assert_eq!(direction.take(), Some(true));
        double_click(ui.window(), 510., 26.);
        assert!(maximize.get());
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            ui.global::<crate::Theme>().set_preset(8);
            ui.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(34., 39.),
            });
            for name in ["sidebar", "settings"] {
                if name == "settings" {
                    ui.global::<crate::Shell>().set_settings_open(true);
                    ui.global::<crate::Settings>().set_page(crate::SettingsPage::Youtube);
                    ui.global::<crate::Settings>().set_local_youtube_available(true);
                    crate::settings::publish(&ui, &Default::default());
                }
                for ms in [0, 250, 320] {
                    std::thread::sleep(Duration::from_millis(ms));
                    slint::platform::update_timers_and_animations();
                    ui.window().take_snapshot().unwrap();
                }
                let frame = ui.window().take_snapshot().unwrap();
                image::RgbaImage::from_raw(frame.width(), frame.height(),
                    frame.as_slice().iter().flat_map(|p| [p.r, p.g, p.b, p.a]).collect())
                    .unwrap().save(std::path::PathBuf::from(&dir).join(format!("title-{name}.png"))).unwrap();
            }
            ui.global::<crate::Shell>().set_settings_open(false);
        }
        app.set_fullscreen_player(true);
        slint::platform::update_timers_and_animations();
        click(ui.window(), 91., 26.);
        assert_eq!(direction.take(), None);
        ui.hide().unwrap();
    }

    #[test]
    fn element_settings_render_in_desktop_and_mobile_layouts() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        let settings = ui.global::<crate::Settings>();
        ui.global::<Auth>().set_locked(false);
        ui.global::<crate::Shell>().set_settings_open(true);
        settings.set_page(crate::SettingsPage::Element);
        settings.set_title("Element".into());
        ui.global::<crate::Language>().on_translate(|i, source, _|
            crate::locale::lookup(i as usize, &source).into());
        for (width, height) in [(1000,720), (390,844)] {
            ui.window().set_size(PhysicalSize::new(width,height));
            ui.set_mobile(width < 500);
            ui.show().unwrap();
            for (verify, connected) in [(false,false),(true,false),(false,true)] {
                settings.set_element_verify(verify);
                settings.set_element_connected(connected);
                slint::platform::update_timers_and_animations();
                let frame = ui.window().take_snapshot().unwrap();
                assert_eq!((frame.width(), frame.height()), (width,height));
            }
        }
        ui.hide().unwrap();
    }

    #[test]
    fn youtube_account_switch_tracks_logout_preference() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        let settings = ui.global::<crate::Settings>();
        let mut prefs = oryva_core::player_state::Preferences::default();
        for checked in [false, true, false] {
            prefs.logout_youtube = checked;
            crate::settings::publish(&ui, &prefs);
            let rows = settings.get_youtube_account_rows();
            assert_eq!(rows.row_count(), 1);
            let row = rows.row_data(0).unwrap();
            assert_eq!(row.option, crate::IntegrationOption::LogoutYoutube);
            assert_eq!(row.checked, checked);
            assert_eq!(settings.get_logout_youtube(), checked);
        }
    }

    #[test]
    fn youtube_likes_and_russian_activation_notice() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        let shell = ui.global::<crate::Shell>();
        assert!(shell.get_youtube_liked_cover().size().width > 0);
        for id in ["LM", "VLLM"] {
            assert!(shell.invoke_youtube_liked(crate::collections::PLAYLIST, id.into()));
            assert!(!shell.invoke_youtube_liked(crate::collections::OWNED, id.into()));
        }
        assert!(!shell.invoke_youtube_liked(crate::collections::PLAYLIST, "PL_test".into()));
        let ru = include_str!("../assets/interface.tsv").lines().next().unwrap()
            .split('\t').position(|code| code == "ru").unwrap();
        ui.global::<crate::Language>().set_selected(ru as i32);
        ui.global::<crate::Language>().on_translate(|i, source, _|
            crate::locale::lookup(i as usize, &source).into());
        ui.global::<Auth>().set_locked(false);
        let settings = ui.global::<crate::Settings>();
        settings.set_youtube_busy(true);
        settings.set_youtube_notice(true);
        settings.set_activation_code("ABC-DEF-GHI".into());
        let opened = Rc::new(std::cell::Cell::new(false));
        settings.on_open_provider_setup({
            let opened = opened.clone();
            move || opened.set(true)
        });
        ui.window().set_size(PhysicalSize::new(1000, 720));
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let frame = ui.window().take_snapshot().unwrap();
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::RgbaImage::from_raw(frame.width(), frame.height(),
                frame.as_slice().iter().flat_map(|p| [p.r, p.g, p.b, p.a]).collect())
                .unwrap().save(std::path::PathBuf::from(dir).join("youtube-ru.png")).unwrap();
        }
        // The Russian activation link wraps below the code, aligned to the left.
        let y = (180..430).find(|&y| {
            let line = &frame.as_slice()[y * 1000..][..1000];
            line[280..475].iter().all(|p| p.r > 200 && p.g > 200 && p.b > 200)
        }).expect("full-width activation button below code");
        click(ui.window(), 350., y as f32 + 15.);
        assert!(opened.get());
        ui.hide().unwrap();
    }

    #[test]
    fn image_editor_drags_zooms_and_cancels_without_upload() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        let auth = ui.global::<Auth>();
        auth.set_enabled(true);
        auth.set_locked(false);
        let frame = std::rc::Rc::new(std::cell::Cell::new(None));
        auth.on_save_crop({
            let frame = frame.clone();
            move |x, y, w, h| frame.set(Some([x, y, w, h]))
        });
        ui.show().unwrap();
        for (banner, cover) in [(false, false), (true, false), (false, true)] {
            auth.set_crop_banner(banner);
            auth.set_crop_cover(cover);
            let fixture = image::RgbImage::from_fn(600, 400, |x, y| {
                image::Rgb([(x * 255 / 600) as u8, (y * 255 / 400) as u8, 145])
            });
            auth.set_crop(crate::profile_media::display(&image::DynamicImage::ImageRgb8(fixture)));
            slint::platform::update_timers_and_animations();
            ui.window().take_snapshot().unwrap();
            let point = LogicalPosition::new(560., 360.);
            let shifted = LogicalPosition::new(590., 390.);
            let button = PointerEventButton::Left;
            ui.window().dispatch_event(WindowEvent::PointerMoved { position: point });
            ui.window().dispatch_event(WindowEvent::PointerPressed { position: point, button });
            ui.window().dispatch_event(WindowEvent::PointerMoved { position: shifted });
            ui.window().dispatch_event(WindowEvent::PointerReleased { position: shifted, button });
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: "+".into() });
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Return.into() });
            let [x,y,w,h] = frame.take().expect("save routed to crop callback");
            assert!((w/h - if banner { 3. } else { 1. }).abs() < 0.001);
            assert!(if banner { w < 600. && y + h/2. < 200. } else { w < 400. && x + w/2. < 300. });
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
            slint::platform::update_timers_and_animations();
            ui.window().take_snapshot().unwrap();
            assert_eq!(auth.get_crop().size().width, 0);
            assert!(frame.take().is_none());
        }
        ui.hide().unwrap();
    }

    #[test]
    fn copying_the_same_link_renews_confirmation() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        crate::locale::install(&ui);
        ui.show().unwrap();
        let url = "https://example.invalid/track/1";
        ui.global::<Auth>().set_locked(true);
        ui.invoke_copy_share_link(url.into());
        ui.global::<Auth>().set_locked(false);
        ui.invoke_copy_share_link("".into());
        assert!(clock.1.borrow().is_empty() && !ui.get_link_copied());
        for _ in 0..2 {
            ui.invoke_copy_share_link(url.into());
            let frame = clock.settled_frame(&ui);
            assert_eq!(clock.1.take(), url);
            assert!(ui.get_link_copied());
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::save_buffer(std::path::PathBuf::from(dir).join("link-copied.png"),
                    frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
            }
            clock.0.set(clock.0.get() + Duration::from_millis(1100));
            slint::platform::update_timers_and_animations();
            assert!(ui.get_link_copied());
        }
        clock.0.set(clock.0.get() + Duration::from_secs(1));
        slint::platform::update_timers_and_animations();
        assert!(!ui.get_link_copied());
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_connect_and_about_actions_fit_narrow_screen() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(360, 900));
        ui.global::<Auth>().set_locked(false);
        crate::locale::install(&ui);
        ui.global::<crate::Language>().set_selected(2);
        let settings = ui.global::<crate::Settings>();
        settings.set_groups(slint::ModelRc::new(slint::VecModel::from(vec![crate::SettingsGroup {
            title: "Application".into(),
            tabs: slint::ModelRc::new(slint::VecModel::from(vec![crate::SettingsTab {
                title: "Oryva Connect".into(), page: crate::SettingsPage::Connect,
            }])),
        }])));
        settings.set_page(crate::SettingsPage::Connect);
        settings.set_title("Oryva Connect".into());
        crate::settings::publish(&ui, &Default::default());
        assert_eq!(settings.get_connect_audio().row_count(), 5);
        assert_eq!(settings.get_connect_audio().row_data(0).unwrap().title, "Sync interface language");
        settings.set_device_name("Android".into());
        settings.set_connect_channel("fixture".into());
        settings.set_pairing_code("TEST-CODE-ABCD-EFGH".into());
        let action = Rc::new(Cell::new(-1));
        settings.on_open_about_link({ let action = action.clone(); move |id| action.set(id) });
        settings.on_pair({ let action = action.clone(); move |code| if code.is_empty() { action.set(9); } });
        ui.global::<Shell>().set_settings_open(true);
        ui.show().unwrap();
        clock.settled_frame(&ui);
        click(ui.window(), 112., 158.);
        for label in ["connect", "about"] {
            if label == "connect" {
                clock.settled_frame(&ui);
                ui.window().dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(175., 335.), delta_x: 0., delta_y: -1200.,
                });
            }
            if label == "about" {
                settings.set_title("About".into());
                settings.set_version("v2.0.0.219-local".into());
                settings.set_page(crate::SettingsPage::About);
                settings.set_description("Music player with synced lyrics, offline listening and Oryva Connect.".into());
            }
            let frame = clock.settled_frame(&ui);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::save_buffer(std::path::PathBuf::from(dir).join(format!("mobile-{label}.png")),
                    frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
            }
            if label == "connect" {
                click(ui.window(), 180., 795.);
                assert_eq!(action.get(), 9);
            } else {
                for (x, y, expected) in [(100., 305., 4), (100., 370., 0), (250., 370., 1), (100., 416., 2)] {
                    click(ui.window(), x, y);
                    assert_eq!(action.get(), expected, "{label} at {x},{y}");
                }
                click(ui.window(), 250., 416.);
                clock.settled_frame(&ui);
                click(ui.window(), 180., 415.);
                assert_eq!(action.get(), 5);
            }
        }
        ui.hide().unwrap();
    }

    #[test]
    fn donations_are_modal_and_escape_returns_to_about() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        crate::locale::install(&ui);
        let settings = ui.global::<crate::Settings>();
        settings.set_about_links_available(true);
        settings.set_page(crate::SettingsPage::About);
        let shell = ui.global::<Shell>();
        shell.set_settings_open(true);
        let link = Rc::new(Cell::new(-1));
        settings.on_open_about_link({ let link = link.clone(); move |id| link.set(id) });
        ui.show().unwrap();
        let snapshot = |label: &str| {
            let frame = clock.settled_frame(&ui);
            if matches!(label, "networks" | "copied" | "reset") {
                // Compare rendered glyph and button bounds, including the confirmation state.
                for network in 0..4 {
                    let cy = 315 + 77 * network;
                    let bounds = |threshold: u8| {
                        let (mut left, mut top, mut right, mut bottom) = (1200, 780, 0, 0);
                        for y in cy - 25..cy + 25 {
                            for x in 776..826 {
                                let p = frame.as_slice()[y * frame.width() as usize + x];
                                if p.r.max(p.g).max(p.b) >= threshold {
                                    left = left.min(x);
                                    top = top.min(y);
                                    right = right.max(x + 1);
                                    bottom = bottom.max(y + 1);
                                }
                            }
                        }
                        assert!(left < right && top < bottom, "missing icon or button: {label} {network}");
                        (left + right, top + bottom)
                    };
                    let button = bounds(22);
                    let glyph = bounds(110);
                    assert!(button.1.abs_diff(2 * cy) <= 2, "button off center: {label} {network}");
                    assert!(glyph.0.abs_diff(button.0) <= 1 && glyph.1.abs_diff(button.1) <= 1,
                        "off-center icon: {label} {network}, doubled centers {glyph:?} vs {button:?}");
                }
                let green = frame.as_slice().chunks_exact(frame.width() as usize)
                    .skip(298).take(34).flat_map(|row| &row[784..818])
                    .any(|p| p.g > 110 && p.r < 80 && p.b < p.g);
                assert_eq!(green, label == "copied", "copy confirmation: {label}");
            }
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::RgbaImage::from_raw(frame.width(), frame.height(),
                    frame.as_slice().iter().flat_map(|p| [p.r, p.g, p.b, p.a]).collect())
                    .unwrap().save(std::path::PathBuf::from(dir).join(format!("{label}.png"))).unwrap();
            }
        };
        snapshot("about");
        click(ui.window(), 925., 430.);
        snapshot("donate");
        click(ui.window(), 600., 414.);
        snapshot("networks");
        click(ui.window(), 801., 315.);
        snapshot("copied");
        assert_eq!(clock.1.borrow().as_str(), "TRDoWdRHhc1b7XFjXX2WRKrk6DnyPaJJoC");
        clock.0.set(clock.0.get() + Duration::from_secs(2));
        snapshot("reset");
        assert_eq!(link.get(), -1);
        let escape = || ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        escape();
        clock.settled_frame(&ui);
        click(ui.window(), 600., 355.);
        assert_eq!(link.get(), 5);
        clock.settled_frame(&ui);
        click(ui.window(), 925., 430.);
        clock.settled_frame(&ui);
        escape();
        assert!(shell.get_settings_open());
        assert_eq!(settings.get_page(), crate::SettingsPage::About);
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_equalizer_keeps_touch_when_sheet_can_scroll() {
        use i_slint_core::{input::TouchPhase::*, lengths::LogicalPoint, platform::InternalEvent};
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 350));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_fullscreen_player(true);
        app.set_eq_enabled(true);
        app.set_eq_gains(slint::ModelRc::new(slint::VecModel::from(vec![0.; 10])));
        let band = Rc::new(Cell::new((-1, 0.)));
        app.on_set_eq_band({ let band = band.clone(); move |i, gain| band.set((i, gain)) });
        ui.show().unwrap();
        clock.settled_frame(&ui);
        app.set_effects_open(true);
        clock.settled_frame(&ui);
        let touch = |phase, y| ui.window().dispatch_event(WindowEvent::internal(InternalEvent::Touch {
            id: 0, position: LogicalPoint::new(34., y), phase,
            event_time: None, history: Default::default(),
        }));
        touch(Started, 285.);
        touch(Moved, 225.);
        assert_eq!(band.get(), (0, 12.));
        touch(Moved, 345.);
        touch(Ended, 345.);
        assert_eq!(band.get(), (0, -12.));
    }

    #[test]
    fn sleep_wheels_follow_touch_and_accept_scroll_without_moving_settings() {
        use i_slint_core::{input::TouchPhase::*, lengths::LogicalPoint, platform::InternalEvent};
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 390));
        ui.global::<Auth>().set_locked(false);
        let settings = ui.global::<crate::Settings>();
        settings.set_page(crate::SettingsPage::Audio);
        settings.set_show_quality(false);
        let selected = Rc::new(Cell::new(-1));
        ui.global::<App>().on_sleep_timer({ let value = selected.clone(); move |n| value.set(n) });
        ui.global::<Shell>().set_settings_open(true);
        ui.show().unwrap();
        clock.settled_frame(&ui);
        settings.set_mobile_detail(true);
        clock.settled_frame(&ui);
        let window = ui.window();
        ui.global::<App>().set_mirroring(true);
        clock.settled_frame(&ui);
        click(window, 255., 283.);
        assert_eq!(selected.get(), -1);
        ui.global::<App>().set_mirroring(false);
        clock.settled_frame(&ui);
        let touch = |phase, y| window.dispatch_event(WindowEvent::internal(InternalEvent::Touch {
            id: 0, position: LogicalPoint::new(252., y), phase,
            event_time: None, history: Default::default(),
        }));
        touch(Started, 198.);
        touch(Moved, 181.);
        touch(Moved, 132.);
        touch(Ended, 132.);
        clock.settled_frame(&ui);
        click(window, 255., 283.);
        assert_eq!(selected.get(), 32);
        window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(122., 198.), delta_x: 0., delta_y: -40.,
        });
        clock.settled_frame(&ui);
        click(window, 255., 283.);
        assert_eq!(selected.get(), 92);
    }

    #[test]
    fn mobile_balance_tracks_drag_and_locks_in_mono() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        let settings = ui.global::<crate::Settings>();
        settings.set_page(crate::SettingsPage::Audio);
        settings.set_show_quality(false);
        settings.set_audio_entries(slint::ModelRc::new(slint::VecModel::from(vec![crate::SettingEntry {
            id: crate::SettingId::Balance, title: "Channel balance".into(), ..Default::default()
        }])));
        let weak = ui.as_weak();
        settings.on_preview_balance(move |value| weak.upgrade().unwrap().global::<crate::Settings>().set_channel_balance(value));
        let commits = Rc::new(Cell::new(0));
        let weak = ui.as_weak();
        settings.on_change_mix({ let n = commits.clone(); move |_, _, _, balance| {
            n.set(n.get() + 1);
            weak.upgrade().unwrap().global::<crate::Settings>().set_channel_balance(balance);
        } });
        ui.global::<Shell>().set_settings_open(true);
        ui.show().unwrap();
        clock.settled_frame(&ui);
        settings.set_mobile_detail(true);
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::save_buffer(std::path::PathBuf::from(dir).join("balance.png"),
                frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
        }
        let window = ui.window();
        let button = PointerEventButton::Left;
        let position = LogicalPosition::new(195., 112.);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        for x in [65., 325.] {
            window.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, 112.) });
            let balance = settings.get_channel_balance();
            assert!((balance as f32 - (x - 195.) / 1.62).abs() < 3., "x={x} balance={balance}");
            assert_eq!(commits.get(), 0);
        }
        window.dispatch_event(WindowEvent::PointerReleased { position: LogicalPosition::new(325., 112.), button });
        let saved = settings.get_channel_balance();
        settings.set_mono_audio(true);
        clock.settled_frame(&ui);
        click(window, 65., 112.);
        settings.set_mono_audio(false);
        assert_eq!(settings.get_channel_balance(), saved);
        assert_eq!(commits.get(), 1);

        // A scrollable page must not steal a finger that started on the slider.
        use i_slint_core::{input::TouchPhase::*, lengths::LogicalPoint, platform::InternalEvent};
        let mut rows = vec![crate::SettingEntry { id: crate::SettingId::Balance, ..Default::default() }];
        rows.extend((0..20).map(|_| crate::SettingEntry { id: crate::SettingId::Mono, ..Default::default() }));
        settings.set_audio_entries(slint::ModelRc::new(slint::VecModel::from(rows)));
        clock.settled_frame(&ui);
        let touch = |phase, x, y| window.dispatch_event(WindowEvent::internal(InternalEvent::Touch {
            id: 0, position: LogicalPoint::new(x, y), phase,
            event_time: None, history: Default::default(),
        }));
        touch(Started, 195., 112.);
        touch(Moved, 180., 74.);
        touch(Moved, 65., 65.);
        assert!(settings.get_channel_balance() < -75);
        assert_eq!(commits.get(), 1);
        touch(Ended, 65., 65.);
        assert_eq!(commits.get(), 2);
        for value in [-35, 6] {
            settings.set_channel_balance(value);
            clock.settled_frame(&ui);
            click(window, 344., 80.);
            assert_eq!(settings.get_channel_balance(), 0);
        }
        assert_eq!(commits.get(), 4);
    }

    #[test]
    fn mobile_profile_opens_sessions_and_music_in_reduced_viewport() {
        use crate::{Settings, SettingsPage};
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 844));
        let auth = ui.global::<Auth>();
        auth.set_enabled(true);
        auth.set_locked(false);
        auth.set_can_reset(true);
        auth.set_name("Alex".into());
        auth.set_username("alex".into());
        auth.set_joined("2025-03-10".into());
        ui.global::<Settings>().set_account_model("Redmi Note 12S".into());
        ui.global::<Settings>().set_account_platform("Android".into());
        let language = ui.global::<crate::Language>();
        language.set_selected(2);
        language.on_translate(|i, source, _| crate::locale::lookup(i as usize, &source).into());
        language.on_member_since(|_, _| "В Oryva с марта 2025 г.".into());
        ui.global::<App>().set_account_profile(crate::ProfileCard {
            display_name: auth.get_name(), username: auth.get_username(), ..Default::default()
        });
        let settings = ui.global::<Settings>();
        settings.on_initial(|_| "A".into());
        settings.set_groups(slint::ModelRc::new(slint::VecModel::from(
            crate::settings::groups("", false))));
        settings.set_page(SettingsPage::Profile);
        settings.set_title("Profile".into());
        ui.global::<Shell>().set_settings_open(true);
        ui.show().unwrap();
        let render = |name: &str| {
            let frame = clock.settled_frame(&ui);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::RgbaImage::from_raw(frame.width(), frame.height(), frame.as_bytes().to_vec())
                    .unwrap().save(std::path::PathBuf::from(dir).join(format!("{name}.png"))).unwrap();
            }
        };
        render("mobile-settings");
        assert!(!settings.get_account_open());
        let scroll = |dy| ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(175., 335.), delta_x: 0., delta_y: dy,
        });
        scroll(-50.);
        render("mobile-settings-scrolled");
        scroll(400.);
        clock.settled_frame(&ui);
        click(ui.window(), 170., 175.);
        render("mobile-profile");
        assert!(settings.get_account_open());
        let app = ui.global::<App>();
        app.set_favorite_open(true);
        app.set_favorite_results(slint::ModelRc::new(slint::VecModel::from(
            (1..=12).map(|i| crate::CollectionRow {
                title: format!("Track {i}").into(), subtitle: "Artist".into(), ..Default::default()
            }).collect::<Vec<_>>())));
        ui.window().set_size(PhysicalSize::new(390, 510));
        render("mobile-music");
        click(ui.window(), 265., 125.);
        assert!(app.get_favorite_artists());
        render("mobile-music-artists");
        ui.window().set_size(PhysicalSize::new(390, 360));
        render("mobile-music-compact");
        click(ui.window(), 120., 77.);
        assert!(!app.get_favorite_artists());
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        assert!(!app.get_favorite_open());
        assert!(settings.get_account_open());
        ui.window().set_size(PhysicalSize::new(390, 844));
        clock.settled_frame(&ui);
        scroll(-1400.);
        render("mobile-profile-actions");
        scroll(1400.);
        clock.settled_frame(&ui);
        settings.set_mobile_detail(false);
        ui.set_mobile(false);
        ui.window().set_size(PhysicalSize::new(1200, 780));
        render("desktop-profile");
        assert!(settings.get_account_open());
    }

    #[test]
    fn profile_music_picker_switches_tabs_and_escape_preserves_settings() {
        use crate::{Settings, SettingsPage};
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_enabled(true);
        ui.global::<Auth>().set_locked(false);
        ui.global::<Settings>().set_page(SettingsPage::Profile);
        ui.global::<Shell>().set_settings_open(true);
        let app = ui.global::<App>();
        app.set_favorite_open(true);
        ui.show().unwrap();
        clock.settled_frame(&ui);
        click(ui.window(), 710., 223.);
        clock.settled_frame(&ui);
        assert!(app.get_favorite_artists());
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        assert!(!app.get_favorite_open());
        assert!(ui.global::<Shell>().get_settings_open());
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            let frame = clock.settled_frame(&ui);
            image::RgbaImage::from_raw(frame.width(), frame.height(), frame.as_bytes().to_vec())
                .unwrap().save(std::path::PathBuf::from(dir).join("profile-empty.png")).unwrap();
        }
    }

    #[test]
    fn account_dialogs_open_and_escape_keeps_settings_open() {
        use crate::{AccountDialog, Settings, SettingsPage};
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        let auth = ui.global::<Auth>();
        auth.set_enabled(true);
        auth.set_locked(false);
        auth.set_can_reset(true);
        auth.set_can_delete(true);
        auth.set_can_change_email(true);
        auth.set_email("listener@example.invalid".into());
        let requested = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        auth.on_manage_sessions({
            let requested = requested.clone();
            move |id| {
                requested.borrow_mut().push(id.to_string());
            }
        });
        auth.set_sessions(slint::ModelRc::new(slint::VecModel::from(vec![
            crate::SessionRow { id: "desktop".into(), current: true, online: true,
                title: "Linux · Oryva".into(), platform: "Linux".into(), ..Default::default() },
            crate::SessionRow { id: "phone".into(), current: false, online: true,
                title: "Android · Oryva".into(), platform: "Android".into(), ..Default::default() },
        ])));
        let settings = ui.global::<Settings>();
        settings.set_about_links_available(true);
        settings.set_title("Account".into());
        settings.set_description("Email, password and devices.".into());
        settings.set_page(SettingsPage::Account);
        let shell = ui.global::<Shell>();
        shell.set_settings_open(true);
        ui.show().unwrap();
        clock.settled_frame(&ui);
        assert_eq!(&*requested.borrow(), &[""]);
        assert_eq!(settings.get_page(), SettingsPage::Account);
        for (x, y, dialog) in [(950., 258., AccountDialog::Email), (950., 310., AccountDialog::Password),
            (710., 586., AccountDialog::Delete)] {
            click(ui.window(), x, y);
            slint::platform::update_timers_and_animations();
            assert_eq!(settings.get_account_dialog(), dialog);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                let frame = ui.window().take_snapshot().unwrap();
                image::RgbaImage::from_raw(frame.width(), frame.height(),
                    frame.as_slice().iter().flat_map(|p| [p.r, p.g, p.b, p.a]).collect())
                    .unwrap().save(std::path::PathBuf::from(dir).join(format!("account-{dialog:?}.png"))).unwrap();
            }
            if dialog == AccountDialog::Password {
                auth.set_password_challenge("fixture".into());
                slint::platform::update_timers_and_animations();
            }
            if dialog == AccountDialog::Email {
                auth.set_pending_email("new@example.invalid".into());
                slint::platform::update_timers_and_animations();
            }
            if dialog == AccountDialog::Delete {
                auth.set_deletion_challenge("fixture".into());
                slint::platform::update_timers_and_animations();
            }
            ui.window().take_snapshot().unwrap();
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
            assert_eq!(settings.get_account_dialog(), AccountDialog::Closed);
            assert!(shell.get_settings_open());
        }
        // A server without deletion must never offer an OTP even when password reset works.
        auth.set_can_delete(false);
        auth.set_deletion_challenge("".into());
        auth.on_request_deletion(|| panic!("unsupported server must not request deletion"));
        auth.set_can_change_email(false);
        auth.set_pending_email("".into());
        settings.on_open_about_link(|_| panic!("account actions must stay in the app"));
        for (x, y, dialog) in [(710., 586., AccountDialog::Delete), (950., 258., AccountDialog::Email)] {
            requested.borrow_mut().clear();
            click(ui.window(), x, y);
            slint::platform::update_timers_and_animations();
            let frame = ui.window().take_snapshot().unwrap();
            assert_eq!(settings.get_account_dialog(), dialog);
            assert_eq!(&*requested.borrow(), &[""]);
            let y = (390..570).find(|y| frame.as_slice()[y * 1200 + 690].r > 225).expect("retry button");
            click(ui.window(), 690., y as f32 + 10.);
            assert_eq!(&*requested.borrow(), &["", ""]);
            assert_eq!(settings.get_account_dialog(), dialog);
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        }
        requested.borrow_mut().clear();
        auth.invoke_manage_sessions("".into());
        // The current device has no action. The other row requires confirmation.
        click(ui.window(), 950., 433.);
        click(ui.window(), 950., 433.);
        assert_eq!(&*requested.borrow(), &[""]);
        click(ui.window(), 990., 528.);
        assert_eq!(&*requested.borrow(), &[""]);
        click(ui.window(), 990., 528.);
        assert_eq!(&*requested.borrow(), &["", "phone"]);
        // The header action also requires a second click.
        click(ui.window(), 960., 473.);
        assert_eq!(&*requested.borrow(), &["", "phone"]);
        click(ui.window(), 960., 473.);
        assert_eq!(&*requested.borrow(), &["", "phone", "revoke-others"]);
        let advance = |seconds| {
            clock.0.set(clock.0.get() + Duration::from_secs(seconds));
            slint::platform::update_timers_and_animations();
            ui.window().take_snapshot().unwrap();
        };
        advance(29);
        assert_eq!(requested.borrow().len(), 3);
        advance(1);
        assert_eq!(&*requested.borrow(), &["", "phone", "revoke-others", ""]);
        assert_eq!(settings.get_page(), SettingsPage::Account);
        shell.set_settings_open(false);
        advance(0);
        advance(30);
        assert_eq!(requested.borrow().len(), 4);
        ui.hide().unwrap();
    }

    #[test]
    fn pending_deletion_requires_a_separate_restore_click_and_cancel_returns_to_login() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        crate::locale::install(&ui);
        let language = ui.global::<crate::Language>();
        language.set_selected(2);
        let auth = ui.global::<Auth>();
        auth.set_enabled(true);
        auth.set_locked(true);
        ui.show().unwrap();
        clock.settled_frame(&ui);
        for (y, text) in [(337., "listener@example.invalid"), (418., "fixture-only")] {
            click(ui.window(), 715., y);
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.into() });
        }
        auth.set_delete_date("2026-12-26".into());
        auth.set_delete_time("15:12 (UTC+01:00)".into());
        assert_eq!(language.invoke_release_date(language.get_selected(), auth.get_delete_date()), "26 дек 2026");
        auth.set_step(crate::AuthStep::RestoreAccount);
        let requests = Rc::new(RefCell::new(Vec::new()));
        auth.on_restore_account({
            let requests = requests.clone();
            move |email, password| {
                requests.borrow_mut().push(email == "listener@example.invalid" && password == "fixture-only");
            }
        });
        let login_password_empty = Rc::new(Cell::new(None));
        auth.on_login({
            let empty = login_password_empty.clone();
            move |_, password| empty.set(Some(password.is_empty()))
        });
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::RgbaImage::from_raw(frame.width(), frame.height(),
                frame.as_slice().iter().flat_map(|p| [p.r, p.g, p.b, p.a]).collect())
                .unwrap().save(std::path::PathBuf::from(dir).join("account-restore.png")).unwrap();
        }
        let y = (350..580).find(|y| (780..930).all(|x| frame.as_slice()[y * 1200 + x].r > 210))
            .expect("visible restore button");
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Return.into() });
        assert_eq!(login_password_empty.get(), None);
        assert!(requests.borrow().is_empty());
        click(ui.window(), 810., y as f32 + 16.);
        assert_eq!(&*requests.borrow(), &[true], "restore must use the original login fields once");
        click(ui.window(), 606., y as f32 + 16.);
        clock.settled_frame(&ui);
        assert_eq!(auth.get_step(), crate::AuthStep::Login);
        assert!(auth.get_delete_date().is_empty() && auth.get_delete_time().is_empty());
        assert_eq!(login_password_empty.get(), None);
        click(ui.window(), 750., 510.);
        assert_eq!(login_password_empty.get(), Some(true), "cancel must clear the previous password");
        assert_eq!(requests.borrow().len(), 1);
        ui.hide().unwrap();
    }

    #[test]
    fn uppercase_bio_reaches_worker_and_rejects_late_profile_result() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        let app = ui.global::<App>();
        let (sent, received) = std::sync::mpsc::channel();
        crate::profile::install_bio_with(&ui, |_| None, move |token| {
            sent.send(token.to_string()).unwrap();
            serde_json::from_str(r#"{"kind":"profile","target":"liner:fixture","title":"fixture","subtitle":"@fixture"}"#).ok()
        }, |_| 0);
        let bio = "https://ORYVA.INK/s/abcdefghijklmnopqrst-_?from=bio";
        let mut card = crate::ProfileCard { owner: "liner:first".into(), bio: bio.into(), ..Default::default() };
        app.set_public_profile(card.clone());
        app.invoke_resolve_bio(false, card.owner.clone(), bio.into());
        assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), "abcdefghijklmnopqrst-_");
        card.owner = "liner:second".into();
        app.set_public_profile(card.clone());
        app.invoke_bio_ready();
        assert_eq!(app.get_public_profile().bio_lines.row_count(), 0);
        app.invoke_resolve_bio(false, card.owner, bio.into());
        received.recv_timeout(Duration::from_secs(2)).unwrap();
        let start = Instant::now();
        while app.get_public_profile().bio_lines.row_data(0).unwrap().row_data(0).unwrap().title == "…" {
            assert!(start.elapsed() < Duration::from_secs(2));
            app.invoke_bio_ready();
            std::thread::yield_now();
        }
        assert_eq!(app.get_public_profile().bio_lines.row_data(0).unwrap().row_data(0).unwrap().title, "fixture");
        let mut reopened = app.get_public_profile();
        reopened.bio_lines = Default::default();
        app.set_public_profile(reopened.clone());
        app.invoke_resolve_bio(false, reopened.owner.clone(), bio.into());
        assert_eq!(app.get_public_profile().bio_lines.row_data(0).unwrap().row_data(0).unwrap().title, "fixture");
        app.invoke_clear_bio_cache();
        app.set_public_profile(reopened.clone());
        app.invoke_resolve_bio(false, reopened.owner, bio.into());
        assert_eq!(app.get_public_profile().bio_lines.row_data(0).unwrap().row_data(0).unwrap().title, "…");
        assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), "abcdefghijklmnopqrst-_");
    }

    #[test]
    fn filtered_playlist_never_paints_the_first_tracks_art_while_another_is_loading() {
        fn model<T: Clone + 'static>(rows: Vec<T>) -> slint::ModelRc<T> {
            slint::ModelRc::new(slint::VecModel::from(rows))
        }
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter.clone()))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(8);
        app.set_track_cover_slots(model(vec![1, 2]));
        app.set_cover_epochs(model(vec![0, 0, 0]));
        ui.set_playlist_artwork(model(vec![1]));
        ui.set_playlist_tracks(model(vec![
            crate::TrackRow { index: 0, ..Default::default() },
            crate::TrackRow { index: 1, ..Default::default() },
        ]));
        ui.set_playlist_matches(model(vec![1]));
        let requested = Rc::new(RefCell::new(Vec::new()));
        app.on_cover_for({
            let requested = requested.clone();
            move |slot, size, radius, _, _, _| {
                requested.borrow_mut().push((slot, size, radius));
                slint::Image::default()
            }
        });
        ui.show().unwrap();
        for mode in [0, 1] {
            if mode != 0 { requested.borrow_mut().clear(); }
            app.set_view_mode(mode);
            for frame in 0..3 {
                if frame > 0 { std::thread::sleep(Duration::from_millis(55)); }
                slint::platform::update_timers_and_animations();
                ui.window().request_redraw();
                adapter.draw_if_needed(|renderer| {
                    renderer.render(&mut vec![slint::Rgb8Pixel::default(); 1200 * 780], 1200);
                });
            }
            let calls = requested.borrow();
            let (_, size, radius) = calls.iter().find(|call| call.0 == 2)
                .unwrap_or_else(|| panic!("missing track request in mode {mode}: {calls:?}"));
            // The header can request slot 1, but not at the row's geometry.
            assert!(!calls.contains(&(1, *size, *radius)), "borrowed a different cover in mode {mode}: {calls:?}");
        }
        ui.hide().unwrap();
    }

    #[test]
    fn public_announcement_dismisses_without_unlocking_or_navigating() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1100, 705));
        ui.global::<Auth>().set_locked(true);
        ui.global::<App>().set_page(3);
        ui.show().unwrap();
        ui.set_announcement_title("Service".into());
        ui.set_announcement_text("Synthetic notice".into());
        ui.set_announcement_visible(true);
        slint::platform::update_timers_and_animations();
        click(ui.window(), 1053., 94.);
        assert!(!ui.get_announcement_visible());
        assert!(ui.global::<Auth>().get_locked());
        assert_eq!(ui.global::<App>().get_page(), 3);
        ui.hide().unwrap();
    }

    #[test]
    fn import_review_keeps_rows_and_footer_clickable_on_small_and_large_windows() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.global::<Auth>().set_locked(false);
        ui.global::<Auth>().set_enabled(true);
        let language = ui.global::<crate::Language>();
        language.on_translate(|i, source, _| crate::locale::lookup(i as usize, &source).into());
        language.on_track_count(|i, count| crate::locale::media_count(i as usize, count, true));
        let settings = ui.global::<crate::Settings>();
        settings.set_import_from_link(true);
        settings.set_import_ready(true);
        settings.set_import_total(12);
        settings.set_import_exact(5);
        settings.set_import_selected(6);
        settings.set_accepted_count(1);
        settings.set_import_missing(1);
        settings.set_import_source("Spotify".into());
        settings.set_import_title("A long playlist title ".repeat(10).into());
        let row = crate::ImportChoice {
            original: "Song ".repeat(30).into(), artist: "Artist".into(), candidate: "Recording".into(),
            detail: "Artist · 3:19".into(), score: 65, ..Default::default()
        };
        let mut choices = vec![row.clone(); 6];
        choices[0].accepted = true;
        settings.set_import_choices(slint::ModelRc::new(slint::VecModel::from(choices)));
        settings.set_missing_tracks(slint::ModelRc::new(slint::VecModel::from(vec![row])));
        let chosen = Rc::new(Cell::new(-2));
        settings.on_choose_match({ let chosen = chosen.clone(); move |i, _| chosen.set(i) });
        let submitted = Rc::new(Cell::new(false));
        settings.on_confirm_import({ let submitted = submitted.clone(); move || submitted.set(true) });
        let searched = Rc::new(Cell::new(-1));
        settings.on_search_replacement({ let searched = searched.clone(); move |i, _| searched.set(i) });
        ui.show().unwrap();
        for (w, h, locale, preset) in [(1200, 780, 2, 1), (320, 568, 13, 8), (390, 800, 0, 0)] {
            ui.set_mobile(w < 600);
            ui.window().set_size(PhysicalSize::new(w, h));
            language.set_selected(locale);
            ui.global::<crate::Theme>().set_preset(preset);
            ui.global::<App>().set_creating_playlist(true);
            let frame = clock.settled_frame(&ui);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::save_buffer(std::path::PathBuf::from(dir).join(format!("review-{w}.png")),
                    frame.as_bytes(), w, h, image::ColorType::Rgba8).unwrap();
            }
            let center = w as f32 / 2.;
            let top = (h as f32 - 732.).max(24.) / 2. + 16.;
            let bottom = h as f32 - top;
            let right = center + (center - 32.).min(284.);
            click(ui.window(), right - 22., top + 199.);
            assert!(settings.get_import_also_like(), "favorites at {w}");
            settings.set_import_also_like(false);
            click(ui.window(), center, top + 314.);
            assert_eq!(chosen.replace(-2), 0, "row at {w}");
            click(ui.window(), right - 54., top + 247.);
            assert_eq!(chosen.replace(-2), -1, "select all at {w}");
            click(ui.window(), right - 64., bottom - 25.);
            assert!(submitted.replace(false), "footer at {w}");
            click(ui.window(), w as f32 - right + 56., bottom - 84.);
            clock.settled_frame(&ui);
            click(ui.window(), center, top + 302.);
            assert_eq!(searched.replace(-1), 0, "missing at {w}");
            ui.global::<App>().set_creating_playlist(false);
            clock.settled_frame(&ui);
        }
        ui.hide().unwrap();
    }

    #[test]
    fn import_playlist_modal_submits_pasted_link_from_compact_footer() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        let app = ui.global::<App>();
        let serbian = include_str!("../assets/interface.tsv").lines().next().unwrap()
            .split('\t').position(|code| code == "sr").unwrap();
        ui.global::<crate::Language>().set_selected(serbian as i32);
        ui.global::<crate::Language>().on_translate(|i, source, _|
            crate::locale::lookup(i as usize, &source).into());
        ui.global::<Auth>().set_enabled(true);
        ui.global::<Auth>().set_locked(false);
        app.on_limit_text(|s, _| s);
        let submitted = Rc::new(RefCell::new(Vec::new()));
        app.on_open_public_playlist({
            let submitted = submitted.clone();
            move |link| submitted.borrow_mut().push(link.to_string())
        });
        ui.show().unwrap();
        app.set_creating_playlist(true);
        let settle = || {
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(250));
            slint::platform::update_timers_and_animations();
        };
        settle();
        click(ui.window(), 700., 280.);
        settle();
        for (preset, name) in [(0, "amoled"), (1, "dark"), (8, "light")] {
            ui.global::<crate::Theme>().set_preset(preset);
            slint::platform::update_timers_and_animations();
            let frame = ui.window().take_snapshot().unwrap();
            let pixels = frame.as_slice();
            let background = pixels[290 * frame.width() as usize + 600].r;
            assert!(if preset == 8 { background > 180 } else { background < 75 },
                "{name} dialog background: {background}");
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                let path = std::path::PathBuf::from(dir).join(format!("import-sr-{name}.png"));
                image::RgbaImage::from_raw(frame.width(), frame.height(),
                    pixels.iter().flat_map(|p| [p.r, p.g, p.b, p.a]).collect())
                    .unwrap().save(path).unwrap();
            }
        }
        click(ui.window(), 500., 436.);
        let link = "https://music.youtube.com/playlist?list=PL_test";
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: link.into() });
        click(ui.window(), 763., 486.);
        assert_eq!(&*submitted.borrow(), &[link]);
        ui.hide().unwrap();
    }

    #[test]
    fn create_playlist_modal_handles_submit_busy_and_escape_without_navigation() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        let app = ui.global::<App>();
        let auth = ui.global::<Auth>();
        auth.set_enabled(true);
        auth.set_locked(false);
        app.set_page(3);
        app.on_has_query(|s| !s.trim().is_empty());
        app.on_limit_text(|s, _| s);
        let submissions = Rc::new(RefCell::new(Vec::new()));
        ui.on_save_playlist_title({
            let submissions = submissions.clone();
            let weak = ui.as_weak();
            move |title, description| {
                submissions.borrow_mut().push((title.to_string(), description.to_string()));
                weak.unwrap().global::<Auth>().set_busy(true);
            }
        });
        ui.show().unwrap();
        auth.set_busy(true);
        app.set_creating_playlist(true);
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(220));
        slint::platform::update_timers_and_animations();
        click(ui.window(), 504., 431.);
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: "Mix".into() });
        click(ui.window(), 504., 493.);
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: "Demo".into() });
        click(ui.window(), 720., 560.);
        assert!(submissions.borrow().is_empty());
        auth.set_busy(false);
        click(ui.window(), 720., 560.);
        click(ui.window(), 720., 560.);
        assert_eq!(&*submissions.borrow(), &[("Mix".to_owned(), "Demo".to_owned())]);
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        assert!(app.get_creating_playlist());
        auth.set_busy(false);
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        assert!(!app.get_creating_playlist());
        assert_eq!(app.get_page(), 3);
        ui.hide().unwrap();
    }

    #[test]
    fn fullscreen_shuffle_and_repeat_receive_taps() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        let window = ui.window();
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_now_index(0);
        use oryva_core::{playback_queue::PlaybackQueue, models::RepeatMode};
        window.set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        for (classic, (w, h)) in [true, false].into_iter().flat_map(|classic|
            [(390, 800), (320, 620), (410, 728), (430, 932), (360, 500)].map(|size| (classic, size))) {
            ui.global::<crate::Settings>().set_classic_cover(classic);
            window.set_size(PhysicalSize::new(w, h));
            clock.settled_frame(&ui);
            clock.settled_frame(&ui);
            let bounds: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
            let y = bounds[1] + bounds[3] - (if classic { 0. } else { 92. }) + 24. + 97. + 28.;
            let center = w as f32 / 2.;
            let footer = (h as f32 - 334.).clamp(44., 108.);
            let size = (w as f32 * 0.8).min(h as f32 - footer - 264.);
            if classic {
                assert!((bounds[2] - size).abs() < 1. && bounds[2] == bounds[3], "{bounds:?}");
                assert!((bounds[0] + size / 2. - center).abs() < 1.);
                assert!(bounds[1] >= 50.);
            } else {
                assert!(bounds[0].abs() < 1. && bounds[1].abs() < 1.);
                assert_eq!(bounds[2], w as f32);
                assert_eq!(bounds[3], h as f32 - footer - 113.);
            }
            assert!(y + 28. <= h as f32 - footer, "{bounds:?}");
            let queue = Rc::new(RefCell::new(PlaybackQueue::default()));
            app.set_shuffle(false);
            app.set_repeat(0);
            app.on_toggle_shuffle({
                let weak = ui.as_weak();
                let queue = queue.clone();
                move || {
                    let mut q = queue.borrow_mut();
                    let enabled = !q.is_shuffled();
                    q.set_shuffle(enabled, |_| 0);
                    weak.upgrade().unwrap().global::<App>().set_shuffle(q.is_shuffled());
                }
            });
            app.on_cycle_repeat({
                let weak = ui.as_weak();
                move || {
                    let mode = queue.borrow_mut().cycle_repeat();
                    weak.upgrade().unwrap().global::<App>().set_repeat(match mode {
                        RepeatMode::Off => 0, RepeatMode::All => 1, RepeatMode::One => 2,
                    });
                }
            });
            for i in 1..=3 {
                click(window, center - 114., y);
                click(window, center + 114., y);
                assert_eq!((app.get_shuffle(), app.get_repeat()), (i % 2 == 1, i % 3), "{w}x{h} at y={y}");
                let frame = clock.settled_frame(&ui);
                for (x, active) in [(center - 114., i % 2 == 1), (center + 114., i % 3 != 0)] {
                    let pixels = frame.as_slice();
                    let at = |dx: i32, dy: i32| pixels[((y as i32 + dy) * w as i32 + x as i32 + dx) as usize].r;
                    assert!(at(0, -17) < 128, "unexpected white disc");
                    let bright = (-13..=13).any(|dy| (-13..=13).any(|dx| at(dx, dy) > 180));
                    assert_eq!(bright, active, "{w}x{h} x={x} y={y}");
                }
            }
        }
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_player_side_covers_fade_in_together() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.global::<Auth>().set_locked(false);
        let settings = ui.global::<crate::Settings>();
        settings.set_classic_cover(false);
        let app = ui.global::<App>();
        app.set_now_index(1);
        app.set_queue_position(1);
        ui.set_queue_model(slint::ModelRc::new(slint::VecModel::from((0..3).map(|index| {
            crate::QueueRow { index, current: index == 1, ..Default::default() }
        }).collect::<Vec<_>>())));
        app.set_track_cover_slots(slint::ModelRc::new(slint::VecModel::from(vec![2, 1, 2])));
        app.set_cover_epochs(slint::ModelRc::new(slint::VecModel::from(vec![0, 0, 0])));
        app.on_cover_for(|slot, _, _, _, _, _| {
            let rgb = if slot == 2 { [0u8, 255, 0] } else { [0u8, 0, 0] };
            slint::Image::from_rgb8(slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(&rgb, 1, 1))
        });
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        let sample = |ms| {
            clock.0.set(clock.0.get() + Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
            let frame = ui.window().take_snapshot().unwrap();
            [3, 386].map(|x| frame.as_bytes()[(270 * 390 + x) * 4 + 1])
        };
        settings.set_classic_cover(true);
        let before = sample(0);
        let during = sample(235);
        let after = sample(240);
        for i in 0..2 {
            assert!(before[i] < during[i] && during[i] < after[i], "{before:?} {during:?} {after:?}");
        }
        settings.set_classic_cover(false);
        sample(0);
        assert_eq!(sample(480), before);
        // A ready replacement must blend even when no audio crossfade is active.
        app.set_outgoing_cover(1);
        app.set_now_index(2);
        sample(0);
        sample(20);
        let middle = sample(170);
        let end = sample(200);
        assert!(before[0] < middle[0] && middle[0] < end[0], "{before:?} {middle:?} {end:?}");
        assert!(!ui.get_fullscreen_outgoing());
        for _ in 0..2 {
            app.set_fullscreen_player(false);
            clock.settled_frame(&ui);
            app.set_fullscreen_player(true);
            for ms in [0, 40, 80, 120, 180] {
                sample(ms);
                assert!(!ui.get_fullscreen_outgoing(), "reopening flashed the previous track");
            }
            assert_eq!(sample(480), end);
        }
        app.set_outgoing_cover(2);
        app.set_upcoming_cover(1);
        app.set_crossfade_progress(0.5);
        sample(0);
        let mixed = sample(280);
        assert!(before[0] < mixed[0] && mixed[0] < end[0], "{mixed:?}");
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_player_fade_covers_last_artwork_pixel() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.global::<Auth>().set_locked(false);
        ui.global::<crate::Settings>().set_classic_cover(false);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.set_track_cover_slots(slint::ModelRc::new(slint::VecModel::from(vec![1])));
        app.set_cover_epochs(slint::ModelRc::new(slint::VecModel::from(vec![0, 0])));
        let requested = Rc::new(Cell::new(0f32));
        app.on_cover_for({
            let size = requested.clone();
            move |_, side, _, blurred, _, _| {
                if !blurred { size.set(size.get().max(side)); }
                slint::Image::from_rgb8(slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(&[255u8, 90, 0], 1, 1))
            }
        });
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        let frame = clock.settled_frame(&ui);
        let bounds: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
        let edge = (bounds[1] + bounds[3]).round() as usize;
        assert!(requested.get() >= bounds[3] - 1., "portrait artwork must cover its longest edge");
        let red = |y: usize| frame.as_bytes()[(y * 390 + 4) * 4];
        assert!(red(edge / 2) > 180);
        for y in edge - 2..=edge + 2 {
            assert!(red(y) < 8, "visible cover edge at {y}: {}", red(y));
        }
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_player_swipe_has_no_header_or_details_seam() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.global::<Auth>().set_locked(false);
        ui.global::<crate::Settings>().set_classic_cover(true);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.set_backdrop_frame(slint::Image::from_rgb8(
            slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(&[120u8, 24, 240], 1, 1)
        ));
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        let start = LogicalPosition::new(120., 760.);
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerMoved { position: start });
        window.dispatch_event(WindowEvent::PointerPressed { position: start, button });
        for travel in [188, 376, 564, 376, 188] {
            let position = LogicalPosition::new(120., (760 - travel) as f32);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            let frame = clock.settled_frame(&ui);
            assert!((ui.get_player_details_reveal() - travel as f32 / 752.).abs() < 0.01);
            // Sample the unobstructed left margin across both former hard edges.
            let blue = |y: usize| frame.as_bytes()[(y * 390 + 4) * 4 + 2];
            for edge in [48, 800 - travel] {
                assert!(blue(edge - 1).abs_diff(blue(edge + 1)) < 10, "seam at y={edge}");
            }
            assert!(blue(800 - travel + 1) > 5);
        }
        window.dispatch_event(WindowEvent::PointerReleased { position: LogicalPosition::new(120., 572.), button });
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_player_light_speed_controls() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.global::<crate::Theme>().set_preset(8);
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.set_playback_rate(1.0);
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        click(ui.window(), 360., 27.);
        clock.settled_frame(&ui);
        click(ui.window(), 310., 58.);
        clock.settled_frame(&ui);
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::save_buffer(std::path::PathBuf::from(dir).join("speed-light.png"),
                frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
        }
        // The unselected first preset must have dark text against its light fill.
        let preset = (66..90).flat_map(|y| &frame.as_slice()[y*390+45..y*390+94]);
        assert!(preset.clone().any(|p| p.r < 90) && preset.clone().any(|p| p.r > 150));
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_back_keeps_playing_track_open() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(0);
        app.set_now_index(0);
        app.set_playing(true);
        let weak = ui.as_weak();
        app.on_close_fullscreen(move || weak.upgrade().unwrap().global::<App>().set_fullscreen_player(false));
        let background = Rc::new(Cell::new(false));
        let called = background.clone();
        ui.on_background_task(move || called.set(true));
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        let back = || {
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::Back.into() });
            ui.window().dispatch_event(WindowEvent::KeyReleased { text: slint::platform::Key::Back.into() });
        };
        back();
        assert!(!app.get_fullscreen_player());
        back();
        assert!(app.get_playing() && !background.get());
        app.set_playing(false);
        back();
        assert!(background.get());
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_player_footer_details_and_menu() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.set_now_title("Track".into());
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        click(window, 195., 714.);
        assert!(app.get_mobile_lyrics());
        app.set_mobile_lyrics(false);
        clock.settled_frame(&ui);
        let start = LogicalPosition::new(120., 760.);
        let part = LogicalPosition::new(120., 660.);
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerMoved { position: start });
        window.dispatch_event(WindowEvent::PointerPressed { position: start, button });
        window.dispatch_event(WindowEvent::PointerMoved { position: part });
        clock.settled_frame(&ui);
        assert!((ui.get_player_details_reveal() - 0.125).abs() < 0.02);
        window.dispatch_event(WindowEvent::PointerReleased { position: part, button });
        clock.settled_frame(&ui);
        assert!(!app.get_player_details());
        click(window, 195., 775.);
        clock.settled_frame(&ui);
        assert!(app.get_player_details());
        drag(window, 115., 170., 520.);
        clock.settled_frame(&ui);
        assert!(!app.get_player_details());
        drag(window, 120., 760., 400.);
        clock.settled_frame(&ui);
        assert!(app.get_player_details());
        click(window, 360., 27.);
        clock.settled_frame(&ui);
        assert!(app.get_player_menu());
        // The player popup is anchored to the top-right like Library.
        click(window, 195., 600.);
        clock.settled_frame(&ui);
        assert!(!app.get_player_menu() && app.get_player_details());
        ui.global::<Auth>().set_enabled(true);
        let weak = ui.as_weak();
        app.on_close_fullscreen(move || weak.upgrade().unwrap().global::<App>().set_fullscreen_player(false));
        click(window, 360., 27.);
        clock.settled_frame(&ui);
        click(window, 195., 240.);
        clock.settled_frame(&ui);
        assert_eq!(app.get_playlist_picker_track(), 0);
        assert!(app.get_fullscreen_player() && app.get_player_details());
        window.dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::Back.into() });
        clock.settled_frame(&ui);
        assert_eq!(app.get_playlist_picker_track(), -1);
        assert!(app.get_fullscreen_player() && app.get_player_details());
        app.set_chart_can_share(true);
        ui.set_system_clipboard_feedback(true);
        let shared = Rc::new(Cell::new(-1));
        app.on_share_chart_track({ let shared = shared.clone(); move |index| shared.set(index) });
        click(window, 360., 27.);
        clock.settled_frame(&ui);
        click(window, 195., 346.);
        clock.settled_frame(&ui);
        assert_eq!(shared.get(), 0);
        ui.invoke_copy_share_link("https://example.invalid/track".into());
        assert_eq!(clock.1.take(), "https://example.invalid/track");
        assert!(!ui.get_link_copied());
        assert!(app.get_fullscreen_player() && app.get_player_details());
        app.set_chart_can_download(true);
        let weak = ui.as_weak();
        app.on_download_chart_track(move |index, action| {
            assert_eq!((index, action), (0, 0));
            weak.upgrade().unwrap().global::<App>().set_home_download_open(true);
        });
        click(window, 360., 27.);
        clock.settled_frame(&ui);
        click(window, 195., 292.);
        clock.settled_frame(&ui);
        assert!(app.get_home_download_open() && app.get_fullscreen_player());
        window.dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::Back.into() });
        clock.settled_frame(&ui);
        assert!(!app.get_home_download_open() && app.get_fullscreen_player() && app.get_player_details());
        let settings = ui.global::<crate::Settings>();
        settings.set_classic_cover(false);
        let weak = ui.as_weak();
        settings.on_set_toggle(move |key, value| {
            assert!(matches!(key, crate::SettingsToggle::ClassicCover));
            weak.upgrade().unwrap().global::<crate::Settings>().set_classic_cover(value);
        });
        for (width, square) in [(320u32, true), (390, false)] {
            window.set_size(PhysicalSize::new(width, 800));
            clock.settled_frame(&ui);
            click(window, width as f32 - 30., 27.);
            clock.settled_frame(&ui);
            click(window, width as f32 / 2., 58.);
            clock.settled_frame(&ui);
            clock.settled_frame(&ui);
            assert_eq!(settings.get_classic_cover(), square);
            assert!(!app.get_player_menu() && !app.get_player_details());
        }
        click(window, 360., 27.);
        clock.settled_frame(&ui);
        app.set_audio_codec("AAC".into());
        app.set_audio_kbps(138);
        let inspections = Rc::new(Cell::new(0));
        app.on_inspect_stream({ let n = inspections.clone(); move || n.set(n.get() + 1) });
        clock.settled_frame(&ui);
        for (x, side) in [(95., -1), (195., 2), (315., 1), (95., -1)] {
            click(window, x, if side == 2 { 132. } else { 58. });
            clock.settled_frame(&ui);
            assert_eq!(ui.get_player_audio_page(), side);
            assert!(app.get_player_menu() && !app.get_speed_open() && !app.get_effects_open());
            if side < 0 {
                click(window, 342., 42.);
            } else {
                window.dispatch_event(WindowEvent::KeyPressed { text: slint::platform::Key::Back.into() });
            }
            clock.settled_frame(&ui);
            assert_eq!(ui.get_player_audio_page(), 0);
            assert!(app.get_player_menu());
        }
        assert_eq!(inspections.get(), 1);
        click(window, 195., 600.);
        clock.settled_frame(&ui);
        assert!(!app.get_player_menu());
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_plain_lyrics_keep_scroll_when_reopened() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.on_lyrics_active_line(crate::lyrics::active_line_at);
        let text = (0..30).map(|i| format!("Verse {i}")).collect::<Vec<_>>().join("\n");
        app.set_lyrics_lines(slint::ModelRc::new(slint::VecModel::from(crate::lyrics::flow_rows(
            &oryva_platform::lyrics::Lyrics::from_text(&text), 0.,
        ))));
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        app.set_mobile_lyrics(true);
        let verses = || {
            clock.settled_frame(&ui);
            let frame = clock.settled_frame(&ui);
            frame.as_bytes()[150 * 390 * 4..400 * 390 * 4].to_vec()
        };
        let top = verses();
        drag(window, 155., 420., 170.);
        let scrolled = verses();
        assert!(scrolled != top, "lyrics must scroll");
        app.set_mobile_lyrics(false);
        clock.settled_frame(&ui);
        app.set_mobile_lyrics(true);
        assert!(verses() == scrolled, "reopening lyrics reset the reading position");
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_player_release_cache_rejects_late_dates() {
        let _clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        crate::collections::check_release_cache(&ui);
    }

    #[test]
    fn mobile_artist_sheet_opens_selected_artist_and_back_dismisses() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        crate::locale::install(&ui);
        ui.global::<crate::Language>().set_selected(13);
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        let opened = Rc::new(RefCell::new(String::new()));
        app.on_open_collection({ let opened = opened.clone(); move |row| *opened.borrow_mut() = row.id.to_string() });
        let show = || {
            app.set_sheet_artists(slint::ModelRc::new(slint::VecModel::from(vec![
                crate::CollectionRow { id: "a".into(), title: "Main".into(), ..Default::default() },
                crate::CollectionRow { id: "b".into(), title: "Guest".into(), ..Default::default() },
            ])));
            let first = ui.window().take_snapshot().unwrap();
            clock.0.set(clock.0.get() + Duration::from_millis(32));
            slint::platform::update_timers_and_animations();
            ui.window().take_snapshot().unwrap();
            clock.0.set(clock.0.get() + Duration::from_millis(80));
            slint::platform::update_timers_and_animations();
            let moving = ui.window().take_snapshot().unwrap();
            let last = clock.settled_frame(&ui);
            assert!(first.as_bytes() != moving.as_bytes() && moving.as_bytes() != last.as_bytes());
            let caption = (660..690).flat_map(|y| &last.as_slice()[390*y+98..390*y+270]);
            assert!(caption.filter(|p| p.r < 80 && p.g < 80 && p.b < 80).count() > 40);
        };
        ui.show().unwrap();
        show();
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Back.into() });
        assert_eq!(app.get_sheet_artists().row_count(), 0);
        assert!(opened.borrow().is_empty());
        show();
        click(ui.window(), 190., 677.);
        assert_eq!(&*opened.borrow(), "a");
        show();
        click(ui.window(), 120., 750.);
        assert_eq!(&*opened.borrow(), "b");
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_player_artist_portrait_in_fullscreen() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.set_now_credits(slint::ModelRc::new(slint::VecModel::from(vec![crate::CollectionRow {
            title: "Artist".into(), cover_slot: 1, ..Default::default()
        }])));
        app.set_cover_epochs(slint::ModelRc::new(slint::VecModel::from(vec![0, 0])));
        app.on_cover_for(|slot, size, radius, _, _, _| {
            if slot != 1 || size != 18. || radius != 9. { return Default::default(); }
            slint::Image::from_rgb8(slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(&[0u8, 255, 0], 1, 1))
        });
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        let frame = clock.settled_frame(&ui);
        assert!(frame.as_slice()[390*320..390*650].iter().filter(|p| p.g > 200 && p.r < 15 && p.b < 15).count() > 100);
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_player_release_preview() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        crate::locale::install(&ui);
        ui.global::<crate::Language>().set_selected(2);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.set_now_title("Полярное сияние".into());
        app.on_release_palette(crate::vibe::release_palette);
        app.set_now_artists("Север".into());
        app.set_source_kind("Liked songs".into());
        app.set_now_credits(slint::ModelRc::new(slint::VecModel::from(vec![crate::CollectionRow {
            title: "Север".into(), subtitle: "1,87 млн слушателей в месяц".into(), cover_slot: 4, ..Default::default()
        }])));
        app.set_track_cover_slots(slint::ModelRc::new(slint::VecModel::from(vec![1, 2, 3])));
        app.set_cover_epochs(slint::ModelRc::new(slint::VecModel::from(vec![0; 5])));
        app.on_cover_for(|slot, _, _, blur, _, _| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("assets/visible-covers/cover-{slot}.png"));
            let Ok(image) = image::open(path) else { return Default::default() };
            let mut rgb = image.thumbnail(128, 128).to_rgb8();
            if blur { rgb = image::imageops::blur(&rgb, 16.); }
            slint::Image::from_rgb8(slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(rgb.as_raw(), rgb.width(), rgb.height()))
        });
        app.set_queue_position(0);
        let rows = [("Полярное сияние", "Север"), ("Огни", "Маяк"), ("Ночь", "Орбита")];
        ui.set_queue_model(slint::ModelRc::new(slint::VecModel::from(rows.into_iter().enumerate().map(|(i, (title, artists))| {
            crate::QueueRow { index: i as i32, current: i == 0, title: title.into(), artists: artists.into(), ..Default::default() }
        }).collect::<Vec<_>>())));
        ui.global::<crate::Comments>().set_supported(true);
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        app.set_player_details(true);
        clock.settled_frame(&ui);
        let before = clock.settled_frame(&ui);
        let (year, day) = crate::locale::player_release(2, "2024-02-29");
        app.set_now_release_year(year);
        app.set_now_release_day(day);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        let frame = clock.settled_frame(&ui);
        assert!(frame.as_bytes()[505*390*4..515*390*4] == before.as_bytes()[505*390*4..515*390*4]);
        assert!(frame.as_bytes()[530*390*4..] != before.as_bytes()[530*390*4..]);
        if let Some(path) = std::env::var_os("ORYVA_RELEASE_PREVIEW") {
            image::save_buffer(path, frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
        }
        ui.hide().unwrap();
    }

    #[test]
    fn desktop_artist_radio_opens_beside_the_track_menu() {
        let clock = SnapshotClock::install();
        for (x, submenu) in [(400., 705.), (875., 690.)] {
            check_radio_menu(&clock, x, submenu);
        }
    }

    fn check_radio_menu(clock: &SnapshotClock, x: f32, submenu: f32) {
        let ui = MainWindow::new().unwrap();
        let window = ui.window();
        window.set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(8);
        ui.set_playlist_identity("fixture".into());
        ui.set_playlist_first_playable(0);
        ui.set_playlist_tracks(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow::default(); 12])));
        ui.set_playlist_matches(slint::ModelRc::new(slint::VecModel::from((0..12).collect::<Vec<i32>>())));
        app.set_menu_credits(slint::ModelRc::new(slint::VecModel::from(
            ["One", "Two"].map(|title| crate::CollectionRow { title: title.into(), ..Default::default() }).to_vec()
        )));
        let selected = Rc::new(RefCell::new(String::new()));
        app.on_artist_vibe({ let selected = selected.clone(); move |name| *selected.borrow_mut() = name.to_string() });
        ui.show().unwrap();
        clock.settled_frame(&ui);
        right_click(window, x, 310.);
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::save_buffer(std::path::PathBuf::from(dir).join(format!("before-{x}.png")),
                frame.as_bytes(), 1200, 780, image::ColorType::Rgba8).unwrap();
        }
        click(window, x + 40., 330.);
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::save_buffer(std::path::PathBuf::from(dir).join(format!("radio-{x}.png")),
                frame.as_bytes(), 1200, 780, image::ColorType::Rgba8).unwrap();
        }
        assert!(selected.borrow().is_empty());
        click(window, submenu, 388.);
        assert_eq!(&*selected.borrow(), "Two", "menu at {x}");
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_artist_radio_waits_for_the_selected_credit() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 1280));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_now_index(0);
        app.set_now_artists("One, Two, Three, Four".into());
        app.set_now_credits(slint::ModelRc::new(slint::VecModel::from(
            ["One", "Two", "Three", "Four"].map(|title| crate::CollectionRow {
                title: title.into(), ..Default::default()
            }).to_vec()
        )));
        let selected = Rc::new(RefCell::new(String::new()));
        app.on_artist_vibe({ let selected = selected.clone(); move |name| *selected.borrow_mut() = name.to_string() });
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        app.set_player_details(true);
        clock.settled_frame(&ui);
        click(window, 140., 650.);
        clock.settled_frame(&ui);
        assert!(selected.borrow().is_empty());
        assert!(app.get_radio_picker_open());
        click(window, 140., 145.);
        clock.settled_frame(&ui);
        assert!(app.get_fullscreen_queue_open() && !app.get_radio_picker_open());
        click(window, 140., 650.);
        clock.settled_frame(&ui);
        assert!(app.get_radio_picker_open() && !app.get_fullscreen_queue_open());
        click(window, 140., 856.);
        assert_eq!(&*selected.borrow(), "Four");
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_queue_keeps_playing_row_fixed() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_now_index(1);
        app.set_now_release_year("2024".into());
        app.set_now_release_day("29 февраля".into());
        app.set_queue_position(1);
        ui.set_queue_model(slint::ModelRc::new(slint::VecModel::from((0..12).map(|index| {
            crate::QueueRow { index, current: index == 1, ..Default::default() }
        }).collect::<Vec<_>>())));
        let moved = Rc::new(Cell::new((-1, -1)));
        app.on_reorder_queue({ let moved = moved.clone(); move |from, to| moved.set((from, to)) });
        ui.show().unwrap();
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        app.set_player_details(true);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        click(window, 140., 145.);
        clock.settled_frame(&ui);
        assert!(app.get_fullscreen_queue_open() && !app.get_open_comments());
        let grip = 390. - 16. - 6. - 24.;
        let playing = 82.;
        let next = 124. + 42. + 28.;
        let selected = Rc::new(Cell::new(-1));
        app.on_play_queue_row({ let selected = selected.clone(); move |pos| selected.set(pos) });
        click(window, 110., playing);
        assert_eq!(selected.get(), -1, "summary must not restart the playing track");
        click(window, 110., next);
        assert_eq!(selected.get(), 2);
        assert_eq!(app.get_queue_context_position(), -1);
        drag(window, grip, next, playing - 68.);
        assert_eq!(moved.get(), (-1, -1));
        drag(window, grip, next, next + 56.);
        assert_eq!(moved.get(), (2, 3));
        drag(window, grip, next + 112., next);
        assert_eq!(moved.get(), (4, 2));
        window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(110., next), delta_x: 0., delta_y: -112.,
        });
        clock.settled_frame(&ui);
        click(window, 110., next);
        assert_eq!(selected.get(), 4);
        drag(window, grip, next, next + 56.);
        assert_eq!(moved.get(), (4, 5));
        click(window, 140., 145.);
        clock.settled_frame(&ui);
        assert!(!app.get_fullscreen_queue_open() && app.get_player_details());
        ui.global::<crate::Comments>().set_supported(true);
        clock.settled_frame(&ui);
        click(window, 140., 430.);
        clock.settled_frame(&ui);
        assert!(app.get_open_comments() && app.get_fullscreen_queue_open());
        assert!(ui.global::<crate::Comments>().get_active());
        app.on_limit_text(|text, _| text);
        let panel = ui.global::<crate::Comments>();
        window.dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
        assert!(panel.get_draft().is_empty(), "opening comments must not focus the composer");
        click(window, 140., 748.);
        window.dispatch_event(WindowEvent::KeyPressed { text: "Привет".into() });
        assert_eq!(panel.get_draft(), "Привет");
        panel.set_available(true);
        panel.set_preview(slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(80, 160)));
        panel.set_attached(true);
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::save_buffer(std::path::PathBuf::from(dir).join("comment-preview.png"),
                frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
        }
        assert_eq!(panel.get_draft(), "Привет");
        panel.set_attached(false);
        panel.set_rows(slint::ModelRc::new(slint::VecModel::from(vec![crate::CommentRow {
            id: "1".into(), author: "Test".into(), relative: "2 ч назад".into(),
            date: "31.12.2026 04:11".into(), body: "Комментарий".into(), ..Default::default()
        }])));
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::save_buffer(std::path::PathBuf::from(dir).join("comment-date.png"),
                frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
        }
        assert!(!panel.get_exact_dates());
        panel.set_exact_dates(true);
        clock.settled_frame(&ui);
        assert_eq!(panel.get_draft(), "Привет");
        click(window, 140., 145.);
        clock.settled_frame(&ui);
        assert!(app.get_fullscreen_queue_open() && !app.get_open_comments());
        ui.hide().unwrap();
    }

    #[test]
    fn long_queue_scrolls_independently_in_both_drawers() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(0);
        app.set_now_index(0);
        app.set_queue_position(0);
        ui.set_queue_model(slint::ModelRc::new(slint::VecModel::from((0..100).map(|index| crate::QueueRow {
            origin: crate::TrackOrigin::SoundCloud,
            index, title: format!("Track {index}").into(), artists: "Fixture".into(), current: index == 0,
        }).collect::<Vec<_>>())));
        let played = Rc::new(Cell::new(-1));
        app.on_play_queue_row({ let played = played.clone(); move |row| played.set(row) });
        let moved = Rc::new(Cell::new((-1, -1)));
        app.on_reorder_queue({ let moved = moved.clone(); move |from, to| moved.set((from, to)) });
        ui.show().unwrap();
        for fullscreen in [false, true] {
            app.set_fullscreen_player(fullscreen);
            ui.global::<Shell>().set_queue_open(!fullscreen);
            app.set_fullscreen_queue_open(fullscreen);
            clock.settled_frame(&ui);
            clock.settled_frame(&ui);
            // Aim near the fourth row's center in both drawers, clear of the gaps.
            let row_height = 68.;
            let row_y = 103. + 3.5 * row_height;
            let row_at_pointer = || {
                played.set(-1);
                click(ui.window(), 900., row_y);
                assert!(played.get() >= 0, "queue click missed, fullscreen={fullscreen}, y={row_y}");
                played.get()
            };
            let first = row_at_pointer();
            ui.window().dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(900., row_y), delta_x: 0., delta_y: -5. * row_height,
            });
            clock.settled_frame(&ui);
            let after_wheel = row_at_pointer();
            assert!(after_wheel > first, "wheel, fullscreen={fullscreen}");
            drag(ui.window(), 900., 480., 200.);
            clock.settled_frame(&ui);
            let after_drag = row_at_pointer();
            assert!(after_drag > after_wheel, "drag, fullscreen={fullscreen}");
            assert_eq!(app.get_scroll_offset(), 0.);
            moved.set((-1, -1));
            drag(ui.window(), 1114., row_y, row_y + row_height);
            assert_eq!(moved.get(), (after_drag, after_drag + 1));
        }
        ui.hide().unwrap();
    }

    #[test]
    fn element_collaborators_open_separately_on_rows_and_cards() {
        use oryva_core::client_track::{ArtistCredit, Track};
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 900));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(9);
        app.set_detail(crate::CollectionRow { kind: 3, title: "BRANYA".into(), ..Default::default() });
        app.set_detail_ready(true);
        let song = Track {
            id: "el:10".into(), artists: "BRANYA, MACAN".into(),
            artist_list: Some(vec![ArtistCredit { name: "BRANYA, MACAN".into(), id: Some("el_artist:1".into()) }]),
            ..Default::default()
        };
        let row = crate::TrackRow {
            title: "Пополам".into(), artists: song.artists.as_str().into(), origin: crate::TrackOrigin::Element,
            credits: crate::collections::card_credits(&song), ..Default::default()
        };
        let tracks = slint::ModelRc::new(slint::VecModel::from(vec![row]));
        app.set_detail_tracks(tracks.clone());
        app.set_artist_saved(tracks);
        app.set_detail_matches(slint::ModelRc::new(slint::VecModel::from(vec![0])));
        app.on_preview_artist({
            let weak = ui.as_weak();
            move |index, selected| {
                assert_eq!(index, 0);
                let mut artists = crate::collections::player_credits(&song);
                crate::collections::select_sheet_artist(&mut artists, &selected);
                weak.unwrap().global::<App>().set_sheet_artists(slint::ModelRc::new(slint::VecModel::from(artists)));
            }
        });
        let opened = Rc::new(RefCell::new(Vec::new()));
        app.on_open_collection({ let opened = opened.clone(); move |row| opened.borrow_mut().push(row.title.to_string()) });
        ui.show().unwrap();
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        for (x, y, expected) in [(115.,403., "BRANYA"), (180.,403., "MACAN"), (48.,719., "BRANYA"), (113.,719., "MACAN")] {
            click(ui.window(), x, y);
            clock.settled_frame(&ui);
            assert_eq!(app.get_sheet_artists().row_data(0).unwrap().title, expected);
            click(ui.window(), 190., 777.);
            clock.settled_frame(&ui);
            assert_eq!(app.get_sheet_artists().row_count(), 0);
        }
        assert_eq!(*opened.borrow(), ["BRANYA", "MACAN", "BRANYA", "MACAN"]);
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_liked_list_shows_track_sources() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 900));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(1);
        app.set_view_mode(1);
        app.set_track_count(1);
        app.set_visible_liked_count(1);
        app.set_likes_ready(true);
        app.set_liked_dates(slint::ModelRc::new(slint::VecModel::from(vec!["".into()])));
        ui.show().unwrap();
        let render = |id| {
            ui.set_list_model(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
                origin: crate::track_origin(id), title: "Track".into(), artists: "Artist".into(),
                ..Default::default()
            }])));
            clock.settled_frame(&ui);
            clock.settled_frame(&ui)
        };
        let plain = render("abcdefghijk");
        let cloud = render("sc:123");
        let element = render("el:123");
        assert!(cloud.as_slice().iter().zip(plain.as_slice()).any(|(a, b)|
            a.r > 230 && a.g > 95 && a.g < 150 && a.b < 60 && a != b));
        assert!(element.as_bytes() != plain.as_bytes());
        let y = cloud.as_slice().iter().zip(plain.as_slice()).position(|(a,b)|
            a.r > 230 && a.g > 95 && a.g < 150 && a.b < 60 && a != b).unwrap() / 390;
        let queued = Rc::new(Cell::new(0));
        app.on_enqueue_track({ let count = queued.clone(); move |index, next| {
            assert_eq!((index, next), (0, false));
            count.set(count.get() + 1);
        }});
        app.on_play_index(|_| panic!("swipe started playback"));
        let swipe = |distance: f32| {
            let button = PointerEventButton::Left;
            let position = LogicalPosition::new(240., y as f32);
            ui.window().dispatch_event(WindowEvent::PointerMoved { position });
            ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            let position = LogicalPosition::new(240. - distance, y as f32);
            ui.window().dispatch_event(WindowEvent::PointerMoved { position });
            let before = queued.get();
            ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
            clock.settled_frame(&ui);
            before
        };
        assert_eq!(swipe(65.), 0);
        assert_eq!(queued.get(), 0);
        click(ui.window(), 345., y as f32);
        assert_eq!(queued.get(), 1);
        clock.settled_frame(&ui);
        assert_eq!(swipe(30.), 1);
        click(ui.window(), 345., y as f32);
        assert_eq!(queued.get(), 2);
        clock.settled_frame(&ui);
        assert_eq!(swipe(190.), 2);
        assert_eq!(queued.get(), 3);

        // Android finger zero, with enough vertical drift to start scrolling a long list.
        use i_slint_core::{input::TouchPhase::*, lengths::LogicalPoint, platform::InternalEvent};
        app.set_track_count(24);
        app.set_visible_liked_count(24);
        app.set_liked_dates(slint::ModelRc::new(slint::VecModel::from(vec!["".into(); 24])));
        ui.set_list_model(slint::ModelRc::new(slint::VecModel::from((0..24).map(|index| crate::TrackRow {
            index, title: "Track".into(), artists: "Artist".into(), ..Default::default()
        }).collect::<Vec<_>>())));
        clock.settled_frame(&ui);
        let touch = |phase, x, dy| {
            clock.0.set(clock.0.get() + Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
            ui.window().dispatch_event(WindowEvent::internal(InternalEvent::Touch {
                id: 0, position: LogicalPoint::new(x, y as f32 + dy), phase,
                event_time: None, history: Default::default(),
            }));
        };
        let offset = app.get_scroll_offset();
        touch(Started, 240., 0.);
        touch(Moved, 206., -3.);
        touch(Moved, 175., -16.);
        touch(Ended, 175., -16.);
        clock.settled_frame(&ui);
        assert_eq!(app.get_scroll_offset(), offset, "horizontal swipe moved the page");
        assert_eq!(queued.get(), 3);
        touch(Started, 345., 0.);
        touch(Ended, 345., 0.);
        assert_eq!(queued.get(), 4, "short swipe must keep the queue button tappable");
        clock.settled_frame(&ui);
        touch(Started, 240., 0.);
        touch(Moved, 165., -14.);
        touch(Moved, 45., -20.);
        assert_eq!(queued.get(), 4);
        touch(Ended, 45., -20.);
        assert_eq!(queued.get(), 5, "full swipe must enqueue once on release");
        clock.settled_frame(&ui);
        touch(Started, 240., 0.);
        touch(Moved, 231., -50.);
        touch(Ended, 231., -50.);
        assert!(app.get_scroll_offset() < offset);
        assert_eq!(queued.get(), 5);
        ui.hide().unwrap();
    }

    #[test]
    fn desktop_artist_scrolls_with_wheel_but_not_mouse_drag() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 600));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(9);
        app.set_detail(crate::CollectionRow {
            kind: 3, id: "el_artist:42".into(), title: "Test artist".into(), ..Default::default()
        });
        app.set_detail_ready(true);
        app.set_detail_tracks(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow::default(); 5])));
        app.set_detail_matches(slint::ModelRc::new(slint::VecModel::from(vec![0, 1, 2, 3, 4])));
        ui.show().unwrap();
        // Compare only the title and controls, away from pointer hover and the player.
        let header = || {
            let frame = clock.settled_frame(&ui);
            frame.as_bytes().chunks_exact(1200 * 4).skip(120).take(260)
                .flat_map(|row| row[100 * 4..460 * 4].iter().copied()).collect::<Vec<_>>()
        };
        let initial = header();
        drag(ui.window(), 850., 330., 160.);
        assert!(initial == header(), "mouse drag moved the artist header");
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(850., 260.), delta_x: 0., delta_y: -120.,
        });
        assert!(initial != header(), "wheel did not scroll the artist page");
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_artist_bio_and_selection() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        crate::locale::install(&ui);
        ui.global::<crate::Language>().set_selected(13);
        ui.global::<Auth>().set_locked(false);
        ui.global::<Auth>().set_enabled(true);
        let app = ui.global::<App>();
        app.set_page(9);
        app.set_detail(crate::CollectionRow {
            kind: 3, id: "artist".into(), title: "Север".into(), subtitle: "1,8 млн слушателей".into(), ..Default::default()
        });
        app.set_artist_sources(slint::ModelRc::new(slint::VecModel::from(vec![
            crate::ArtistSource { title: "Источник: Wikipedia".into(), url: "https://ru.wikipedia.org/wiki/Test".into() },
            crate::ArtistSource { title: "Creative Commons BY-SA".into(), ..Default::default() },
        ])));
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        let empty = clock.settled_frame(&ui);
        app.set_artist_loading(true);
        let loading = clock.settled_frame(&ui);
        let tracks = 400 * 390 * 4..600 * 390 * 4;
        assert!(empty.as_bytes()[tracks.clone()] != loading.as_bytes()[tracks.clone()]);
        app.set_detail_description("Группа из Санкт-Петербурга. Первый альбом вышел в 2021 году. Второй альбом записан в 2024 году. В состав группы входят три музыканта.".into());
        app.set_detail_tracks(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
            title: "Огни".into(), artists: "Север".into(), duration: "3:15".into(), ..Default::default()
        }; 8])));
        app.set_detail_matches(slint::ModelRc::new(slint::VecModel::from((0..8).collect::<Vec<i32>>())));
        let populated = clock.settled_frame(&ui);
        app.set_artist_loading(false);
        let ready = clock.settled_frame(&ui);
        assert!(populated.as_bytes()[tracks.clone()] == ready.as_bytes()[tracks]);
        app.set_selection_scope(9);
        app.set_selecting(true);
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::save_buffer(std::path::PathBuf::from(dir).join("artist-selection.png"),
                frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
        }
        app.set_selecting(false);
        app.set_selection_scope(-1);
        app.set_artist_sources_open(true);
        clock.settled_frame(&ui);
        let opened = Rc::new(Cell::new(false));
        app.on_open_artist_source({ let opened = opened.clone(); move |url| {
            opened.set(url == "https://ru.wikipedia.org/wiki/Test");
        }});
        click(ui.window(), 150., 400.);
        assert!(opened.get(), "tap on Wikipedia must open the full source URL");
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Back.into() });
        assert!(!app.get_artist_sources_open() && app.get_page() == 9);
        ui.hide().unwrap();
    }

    #[test]
    fn narrow_artist_header_keeps_queue_pin_and_share_reachable() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        crate::locale::install(&ui);
        ui.global::<crate::Language>().set_selected(2);
        ui.global::<Auth>().set_enabled(true);
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(9);
        app.set_detail(crate::CollectionRow {
            kind: 3, id: "el_artist:42".into(), title: "ДНО".into(), ..Default::default()
        });
        app.set_detail_ready(true);
        app.set_detail_tracks(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
            title: "Улыбается утро".into(), artists: "Дно".into(), duration: "2:41".into(), ..Default::default()
        }])));
        app.set_detail_matches(slint::ModelRc::new(slint::VecModel::from(vec![0])));
        let hit = Rc::new(Cell::new(0));
        app.on_play_collection({ let hit = hit.clone(); move |p| hit.set(p) });
        app.on_pin_collection({ let hit = hit.clone(); move |_| hit.set(1) });
        app.on_share_detail({ let hit = hit.clone(); move || hit.set(2) });
        app.on_save_detail_playlist({ let hit = hit.clone(); move || hit.set(3) });
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        for width in [390, 320, 280] {
            ui.window().set_size(PhysicalSize::new(width, 640));
            let frame = clock.settled_frame(&ui);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::save_buffer(std::path::PathBuf::from(dir).join(format!("artist-{width}.png")),
                    frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
            }
            let w = width as f32;
            for (x, y, expected) in [(w * 0.25, 215., -1), (w * 0.75, 215., 3),
                (w * 0.16, 261., -3), (w / 2., 261., 2), (w * 0.84, 261., 1)] {
                hit.set(0);
                click(ui.window(), x, y);
                assert_eq!(hit.get(), expected, "artist actions at {width}px");
            }
        }
        ui.hide().unwrap();
    }

    #[test]
    fn fullscreen_cover_blocks_clicks_on_artist_tracks_underneath() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 900));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(9);
        app.set_detail(crate::CollectionRow {
            kind: 3, id: "el_artist:42".into(), title: "Test artist".into(), ..Default::default()
        });
        app.set_detail_ready(true);
        app.set_detail_tracks(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow::default(); 5])));
        app.set_detail_matches(slint::ModelRc::new(slint::VecModel::from(vec![0, 1, 2, 3, 4])));
        app.set_double_click_queues(false);
        app.set_now_index(0);
        let hits = Rc::new(Cell::new(0));
        app.on_play_collection({ let hits = hits.clone(); move |_| hits.set(hits.get() + 1) });
        app.on_next_track({ let hits = hits.clone(); move || hits.set(hits.get() + 1) });
        app.on_prev_track({ let hits = hits.clone(); move || hits.set(hits.get() + 1) });
        ui.show().unwrap();
        clock.settled_frame(&ui);
        app.set_fullscreen_player(true);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        let cover: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
        let x = cover[0] + cover[2] * 0.5;
        let y = cover[1] + cover[3] * 0.75;
        click(ui.window(), x, y);
        clock.settled_frame(&ui);
        assert_eq!(hits.get(), 0, "cover activated a background track");
        app.set_fullscreen_player(false);
        clock.settled_frame(&ui);
        clock.settled_frame(&ui);
        click(ui.window(), x, y);
        assert_eq!(hits.get(), 1, "same point should activate a row after closing");
        ui.hide().unwrap();
    }

    #[test]
    fn desktop_history_scrolls_inside_expanded_group() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(5);
        let tracks = (0..40).map(|index| crate::TrackRow {
            index, title: format!("Track {index}").into(), ..Default::default()
        }).collect::<Vec<_>>();
        let group = crate::HistoryGroupRow {
            tracks: slint::ModelRc::new(slint::VecModel::from(tracks)), ..Default::default()
        };
        let day = crate::HistoryDayRow {
            groups: slint::ModelRc::new(slint::VecModel::from(vec![group; 12])), ..Default::default()
        };
        app.set_history_days(slint::ModelRc::new(slint::VecModel::from(vec![day])));
        app.on_toggle_history_group({
            let weak = ui.as_weak();
            move |d, g| crate::history::toggle_group(&weak.upgrade().unwrap(), d, g)
        });
        let played = Rc::new(Cell::new((-1, -1)));
        app.on_play_history({ let played = played.clone(); move |_, g, i| played.set((g, i)) });
        ui.show().unwrap();
        clock.settled_frame(&ui);
        click(ui.window(), 450., 192.);
        clock.settled_frame(&ui);
        let wheel = |delta_y| {
            ui.window().dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(450., 260.), delta_x: 0., delta_y,
            });
            clock.settled_frame(&ui);
        };
        wheel(-192.);
        click(ui.window(), 450., 260.);
        assert_eq!(played.get(), (0, 3));
        wheel(128.);
        click(ui.window(), 450., 260.);
        assert_eq!(played.get(), (0, 1));
        use i_slint_core::{input::TouchPhase::*, lengths::LogicalPoint, platform::InternalEvent};
        for (phase, y) in [(Started, 460.), (Moved, 420.), (Moved, 330.), (Ended, 330.)] {
            ui.window().dispatch_event(WindowEvent::internal(InternalEvent::Touch {
                id: 0, position: LogicalPoint::new(450., y), phase,
                event_time: None, history: Default::default(),
            }));
        }
        clock.settled_frame(&ui);
        click(ui.window(), 450., 260.);
        assert!(played.get().0 == 0 && played.get().1 > 1, "touch: {:?}", played.get());
        wheel(3000.);
        click(ui.window(), 450., 260.);
        assert_eq!(played.get(), (0, 0));
        let button = PointerEventButton::Left;
        let point = |y| LogicalPosition::new(450., y);
        ui.window().dispatch_event(WindowEvent::PointerPressed { position: point(460.), button });
        for y in [430., 380., 320.] {
            ui.window().dispatch_event(WindowEvent::PointerMoved { position: point(y) });
        }
        ui.window().dispatch_event(WindowEvent::PointerReleased { position: point(320.), button });
        clock.settled_frame(&ui);
        assert_eq!(played.get(), (0, 0), "drag must not play a row");
        click(ui.window(), 450., 260.);
        assert!(played.get().0 == 0 && played.get().1 > 1, "{:?}", played.get());
    }

    #[test]
    fn long_artist_chip_keeps_its_clear_button_on_mobile() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(320, 640));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(0);
        app.set_vibe_artist("Long artist name ".repeat(6).into());
        app.set_vibe_mood(1);
        app.set_vibe_language(1);
        app.set_vibe_language_label("English".into());
        let cleared = Rc::new(Cell::new(false));
        app.on_start_vibe({ let cleared = cleared.clone(); move || cleared.set(true) });
        ui.show().unwrap();
        let frame = clock.settled_frame(&ui);
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            image::save_buffer(std::path::PathBuf::from(dir).join("artist-chip.png"),
                frame.as_bytes(), 320, 640, image::ColorType::Rgba8).unwrap();
        }
        click(ui.window(), 285., 225.);
        assert!(cleared.get());
        assert_eq!((app.get_vibe_mood(), app.get_vibe_language()), (1, 1));
        ui.hide().unwrap();
    }

    #[test]
    fn desktop_home_scrolls_with_wheel_but_not_mouse_drag() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(0);
        ui.show().unwrap();
        clock.settled_frame(&ui);
        drag(ui.window(), 850., 330., 160.);
        clock.settled_frame(&ui);
        assert_eq!(app.get_scroll_offset(), 0.);
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(850., 260.), delta_x: 0., delta_y: -120.,
        });
        clock.settled_frame(&ui);
        assert!(app.get_scroll_offset() < 0.);
        ui.hide().unwrap();
    }

    #[test]
    fn daily_mix_menu_selects_and_dismisses_in_window() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        let app = ui.global::<App>();
        app.set_page(0);
        ui.global::<Auth>().set_locked(false);
        app.set_mix_model(slint::ModelRc::new(slint::VecModel::from(vec![crate::MixRow {
            index: 1, title: "Fixture Mix".into(), artists: "Fixture artist".into(),
        }])));
        let queued = Rc::new(Cell::new(0));
        app.on_enqueue_mix({ let queued = queued.clone(); move |mix| queued.set(mix) });
        let played = Rc::new(Cell::new(0));
        app.on_play_mix({ let played = played.clone(); move |mix, _| played.set(mix) });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        right_click(ui.window(), 165.0, 620.0);
        assert_eq!(app.get_daily_context_mix(), 1);
        click(ui.window(), 205.0, 673.0);
        assert_eq!(queued.get(), 1);
        assert_eq!(played.get(), 0);
        assert_eq!(app.get_daily_context_mix(), -1);
        right_click(ui.window(), 165.0, 620.0);
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        assert_eq!(app.get_daily_context_mix(), -1);
        right_click(ui.window(), 165.0, 620.0);
        click(ui.window(), 500.0, 500.0);
        assert_eq!(app.get_daily_context_mix(), -1);
        assert_eq!(queued.get(), 1);
        ui.hide().unwrap();
    }

    #[test]
    fn library_restores_list_after_data_arrives_and_ignores_filtered_scroll() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter.clone()))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(3);
        app.set_library_tab(2);
        app.set_library_list(true);
        app.on_has_query(|s| !s.trim().is_empty());
        let saved = Rc::new(Cell::new(480.0));
        let requested = Rc::new(Cell::new(-1));
        app.on_library_position({
            let saved = saved.clone();
            let requested = requested.clone();
            move |key| { requested.set(key); if key == 6 { saved.get() } else { 0. } }
        });
        app.on_remember_library_position({
            let saved = saved.clone();
            move |key, y| { assert_eq!(key, 6); saved.set(y); }
        });
        ui.show().unwrap();
        let draw = || {
            slint::platform::update_timers_and_animations();
            adapter.draw_if_needed(|renderer| {
                let mut pixels = vec![slint::Rgb8Pixel::default(); 1200 * 780];
                renderer.render(&mut pixels, 1200);
            });
        };
        draw();
        std::thread::sleep(Duration::from_millis(55));
        draw();
        app.set_library_rows(slint::ModelRc::new(slint::VecModel::from((0..60).map(|id|
            crate::CollectionRow { kind: crate::collections::ALBUM, title: format!("Album {id}").into(), ..Default::default() }
        ).collect::<Vec<_>>())));
        draw();
        for _ in 0..2 {
            std::thread::sleep(Duration::from_millis(55));
            draw();
        }
        assert_eq!(requested.get(), 6, "album list was not queried");
        assert!((app.get_library_offset() + 480.).abs() < 2., "offset {}", app.get_library_offset());
        let wheel = || ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(225., 280.), delta_x: 0., delta_y: -120.,
        });
        wheel();
        draw();
        let unfiltered = saved.get();
        assert!(unfiltered > 480.);
        app.set_library_query("album".into());
        wheel();
        draw();
        assert_eq!(saved.get(), unfiltered);
        app.set_library_query("".into());
        app.set_search_text("fixture".into());
        ui.global::<Shell>().set_search_open(true);
        draw();
        let before = app.get_library_offset();
        wheel();
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(610., 380.), delta_x: 0., delta_y: -120.,
        });
        draw();
        assert_eq!(app.get_library_offset(), before, "search leaked scrolling to the library");
        ui.hide().unwrap();
    }

    #[test]
    fn picker_search_preserves_playlist_position_and_accepts_localized_titles() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        crate::account::install_picker_search(&ui);
        ui.global::<crate::Language>().set_selected(2);
        ui.global::<crate::Language>().on_translate(|i, source, _| crate::locale::lookup(i as usize, &source).into());
        let app = ui.global::<App>();
        app.set_playlist_picker_track(7);
        ui.set_playlists(slint::ModelRc::new(slint::VecModel::from(vec![
            crate::CollectionRow { title: "Test".into(), ..Default::default() },
            crate::CollectionRow { title: "Likes Songs | Spotify".into(), position: 1,
                provider: "spotify".into(), count: 15, has_count: true, ..Default::default() },
        ])));
        let added = Rc::new(Cell::new(None));
        ui.on_add_track_to_playlist({ let added = added.clone(); move |track, list| added.set(Some((track, list))) });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        click(ui.window(), 500., 247.);
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: "избранное".into() });
        slint::platform::update_timers_and_animations();
        click(ui.window(), 600., 306.);
        assert_eq!(added.get(), Some((7, 1)));
        assert_eq!(app.get_playlist_picker_track(), -1);
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_home_chart_hold_opens_menu_without_playing() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(0);
        app.set_all_time_chart(slint::ModelRc::new(slint::VecModel::from(vec![crate::ShelfRow {
            index: 7, title: "Червоний мак".into(), subtitle: "Kolibri, Zlata Ko".into(), ..Default::default()
        }])));
        let menu = Rc::new(Cell::new(-1));
        app.on_prepare_chart_menu({ let menu = menu.clone(); move |index| menu.set(index) });
        let played = Rc::new(Cell::new(false));
        app.on_play_chart({ let played = played.clone(); move |_, _| played.set(true) });
        ui.show().unwrap();
        clock.settled_frame(&ui);
        let y = (1..=10).find_map(|step| {
            app.set_scroll_offset(-300. * step as f32);
            clock.settled_frame(&ui);
            find_smoke_target_y(&ui, 100., 100..620, "", 7)
        }).expect("visible home chart card");
        let button = PointerEventButton::Left;
        let position = LogicalPosition::new(100., y);
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        // Both scrollers can defer the press before the card starts its hold timer.
        for _ in 0..45 {
            clock.0.set(clock.0.get() + Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
        }
        assert_eq!(menu.get(), 7);
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        clock.settled_frame(&ui);
        assert!(!played.get());
    }

    #[test]
    fn mobile_library_hold_consumes_release_and_drag_cancels() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        let window = ui.window();
        window.set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(3);
        app.set_library_rows(slint::ModelRc::new(slint::VecModel::from(vec![crate::CollectionRow {
            kind: crate::collections::OWNED, id: "owned".into(), title: "Музыка".into(), ..Default::default()
        }])));
        let opened = Rc::new(Cell::new(0));
        app.on_open_collection({ let opened = opened.clone(); move |_| opened.set(opened.get() + 1) });
        ui.show().unwrap();
        for list in [false, true] {
            app.set_library_list(list);
            clock.settled_frame(&ui);
            let y = smoke_target_y(&ui, 80., 60..600, "owned", -1);
            let position = LogicalPosition::new(80., y);
            let button = PointerEventButton::Left;
            for dx in [20., 0.] {
                window.dispatch_event(WindowEvent::PointerPressed { position, button });
                let position = LogicalPosition::new(80. + dx, y);
                window.dispatch_event(WindowEvent::PointerMoved { position });
                clock.0.set(clock.0.get() + Duration::from_millis(510));
                slint::platform::update_timers_and_animations();
                window.dispatch_event(WindowEvent::PointerReleased { position, button });
                assert_eq!(app.get_library_context_open(), dx == 0.);
                assert_eq!(opened.get(), 0);
            }
            assert_eq!(app.get_library_context_entry().id, "owned");
            let check_motion = || {
                ui.window().take_snapshot().unwrap();
                clock.0.set(clock.0.get() + Duration::from_millis(120));
                slint::platform::update_timers_and_animations();
                assert!(ui.get_library_lift() > 0. && ui.get_library_lift() < 1.);
            };
            check_motion();
            let frame = clock.settled_frame(&ui);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::save_buffer(std::path::PathBuf::from(dir).join(format!("library-hold-{list}.png")),
                    frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
            }
            click(window, 16., 100.);
            assert!(!app.get_library_context_open());
            check_motion();
            clock.settled_frame(&ui);
            assert_eq!(ui.get_library_lift(), 0.);
            click(window, 80., y);
            assert_eq!(opened.replace(0), 1);
        }
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_playlist_toolbar_actions_and_back() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        crate::locale::install(&ui);
        ui.global::<crate::Language>().set_selected(2);
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(8);
        app.set_track_count(2);
        ui.set_playlist_title("Музыка".into());
        ui.set_playlist_identity("demo".into());
        ui.set_playlist_editable(true);
        ui.set_playlist_first_playable(0);
        ui.set_playlist_tracks(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
            title: "Огни".into(), artists: "Север".into(), duration: "3:15".into(), ..Default::default()
        }; 2])));
        ui.set_playlist_matches(slint::ModelRc::new(slint::VecModel::from(vec![0,1])));
        let hit = Rc::new(Cell::new(0));
        ui.on_enqueue_playlist({ let h = hit.clone(); move || h.set(h.get()+1) });
        ui.on_shuffle_playlist({ let h = hit.clone(); move || h.set(4) });
        ui.on_play_playlist_position({ let h = hit.clone(); move |p| h.set(10+p) });
        ui.on_liked_candidates(|query| slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
            index: if query.is_empty() { 42 } else { 77 }, title: "Test".into(), ..Default::default()
        }])));
        ui.on_add_playlist_track({ let h = hit.clone(); move |i| h.set(i) });
        ui.on_move_playlist_item({ let h = hit.clone(); move |a,b| h.set(100 + a*10 + b) });
        let deleted = Rc::new(Cell::new(0));
        ui.on_delete_playlist({ let n = deleted.clone(); move || n.set(n.get() + 1) });
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.show().unwrap();
        for width in [390, 320] {
            ui.window().set_size(PhysicalSize::new(width, 800));
            let before = deleted.get();
            app.set_deleting_playlist(true);
            clock.settled_frame(&ui);
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Back.into() });
            ui.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Back.into() });
            assert!(!app.get_deleting_playlist() && app.get_page() == 8);
            for confirm in [false, true] {
                app.set_deleting_playlist(true);
                let dialog = clock.settled_frame(&ui);
                if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                    image::save_buffer(std::path::PathBuf::from(dir).join(format!("delete-{width}.png")),
                        dialog.as_bytes(), dialog.width(), dialog.height(), image::ColorType::Rgba8).unwrap();
                }
                click(ui.window(), width as f32 * if confirm { 0.72 } else { 0.28 }, 466.);
                assert!(!app.get_deleting_playlist());
                assert_eq!(deleted.get(), before + i32::from(confirm));
            }
            let frame = clock.settled_frame(&ui);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::save_buffer(std::path::PathBuf::from(dir).join(format!("playlist-{width}.png")),
                    frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
            }
            let side = width as f32 * 0.82;
            let end = (width as f32 + side) / 2.;
            let y = side + 126.;
            use i_slint_core::{input::TouchPhase, lengths::LogicalPoint, platform::InternalEvent};
            let touch = |phase| ui.window().dispatch_event(WindowEvent::internal(InternalEvent::Touch {
                id: 0, position: LogicalPoint::new(width as f32 / 2., 120.), phase,
                event_time: None, history: Default::default(),
            }));
            let hold = || {
                touch(TouchPhase::Started);
                clock.0.set(clock.0.get() + Duration::from_millis(510));
                slint::platform::update_timers_and_animations();
                assert!(app.get_playlist_menu_open(), "holding the artwork opens the menu before release");
                touch(TouchPhase::Ended);
            };
            let halfway = |name| {
                ui.window().take_snapshot().unwrap();
                clock.0.set(clock.0.get() + Duration::from_millis(140));
                slint::platform::update_timers_and_animations();
                let frame = ui.window().take_snapshot().unwrap();
                let progress = ui.get_playlist_lift();
                assert!(progress > 0. && progress < 1.);
                assert!(if app.get_playlist_menu_open() { progress > 0.5 } else { progress < 0.5 });
                // At this height the only non-black surface is the placeholder cover.
                let row = &frame.as_slice()[160 * width as usize..161 * width as usize];
                let span = row.iter().filter(|pixel| pixel.r > 5).count() as f32;
                assert!(span > 220f32.min(width as f32 * 0.6) && span < side, "{name}: cover width {span}");
                if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                    image::save_buffer(std::path::PathBuf::from(dir).join(format!("{name}-{width}.png")),
                        frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
                }
            };
            hold();
            halfway("opening");
            let lifted = clock.settled_frame(&ui);
            assert!(app.get_playlist_menu_open() && ui.get_playlist_lift() == 1.);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::save_buffer(std::path::PathBuf::from(dir).join(format!("lifted-{width}.png")),
                    lifted.as_bytes(), lifted.width(), lifted.height(), image::ColorType::Rgba8).unwrap();
            }
            click(ui.window(), 4., 400.);
            assert!(!app.get_playlist_menu_open(), "outside margin dismisses the full-window menu");
            halfway("returning");
            let dismissed = clock.settled_frame(&ui);
            assert_eq!(ui.get_playlist_lift(), 0.);
            if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                image::save_buffer(std::path::PathBuf::from(dir).join(format!("dismissed-{width}.png")),
                    dismissed.as_bytes(), dismissed.width(), dismissed.height(), image::ColorType::Rgba8).unwrap();
            }
            hit.set(0);
            click(ui.window(), end - 72., y);
            assert_eq!(hit.get(), 4);
            click(ui.window(), end - 122., y);
            click(ui.window(), end - 122., y);
            assert_eq!(hit.get(), 5);
            click(ui.window(), 65., y);
            assert_eq!(hit.get(), 10);
            let open_more = || {
                hold();
                let menu = clock.settled_frame(&ui);
                if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                    image::save_buffer(std::path::PathBuf::from(dir).join(format!("more-{width}.png")),
                        menu.as_bytes(), menu.width(), menu.height(), image::ColorType::Rgba8).unwrap();
                }
            };
            open_more();
            assert!(app.get_playlist_menu_open());
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Back.into() });
            ui.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Back.into() });
            assert!(!app.get_playlist_menu_open());
            clock.settled_frame(&ui);
            open_more();
            click(ui.window(), 160., 334.);
            clock.settled_frame(&ui);
            assert!(app.get_adding_liked());
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Back.into() });
            ui.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Back.into() });
            assert!(!app.get_adding_liked() && app.get_page() == 8);
            clock.settled_frame(&ui);
            open_more();
            click(ui.window(), 160., 334.);
            clock.settled_frame(&ui);
            click(ui.window(), 112., 92.);
            clock.settled_frame(&ui);
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: "Test".into() });
            let save_frame = |name| {
                let frame = clock.settled_frame(&ui);
                if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
                    image::save_buffer(std::path::PathBuf::from(dir).join(format!("{name}-{width}.png")),
                        frame.as_bytes(), frame.width(), frame.height(), image::ColorType::Rgba8).unwrap();
                }
            };
            save_frame("candidate");
            click(ui.window(), width as f32 - 36., 162.);
            clock.settled_frame(&ui);
            let added = hit.get();
            assert!(!app.get_adding_liked());
            clock.settled_frame(&ui);
            click(ui.window(), end - 22., y);
            save_frame("sort");
            click(ui.window(), 160., y + 146.);
            clock.settled_frame(&ui);
            let sort = ui.get_playlist_sort();
            app.set_view_mode(0);
            open_more();
            click(ui.window(), 160., 380.);
            save_frame("reorder");
            assert!(app.get_ordering_playlist());
            assert_eq!(ui.get_playlist_sort(), 0);
            drag(ui.window(), 44., 116., 180.);
            assert_eq!((added, sort, hit.get()), (77, 2, 101));
            click(ui.window(), 36., 38.);
            clock.settled_frame(&ui);
            assert!(!app.get_ordering_playlist());
            assert_eq!(ui.get_playlist_sort(), 2);
            ui.set_playlist_sort(0);
            clock.settled_frame(&ui);
        }
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_album_title_uses_the_space_after_the_number() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 920));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(9);
        app.set_detail(crate::CollectionRow {
            kind: crate::collections::ALBUM, title: "Album".into(), subtitle: "Artist".into(), ..Default::default()
        });
        app.set_detail_related(slint::ModelRc::new(slint::VecModel::from(vec![crate::CollectionRow {
            kind: crate::collections::ARTIST, title: "Artist".into(), ..Default::default()
        }])));
        app.on_collection_matches(|_, _| slint::ModelRc::new(slint::VecModel::from(vec![0])));
        ui.show().unwrap();
        let frame = |title: &str| {
            app.set_detail_tracks(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
                title: title.into(), artists: "Artist".into(), ..Default::default()
            }])));
            clock.settled_frame(&ui)
        };
        let blank = frame("");
        let titled = frame("EVERLASTING");
        assert!((600..820).any(|y| {
            let start = y * 390 + 72;
            blank.as_slice()[start..start + 45] != titled.as_slice()[start..start + 45]
        }));
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_device_and_cached_headers_share_playlist_layout() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        crate::locale::install(&ui);
        let app = ui.global::<App>();
        let picked = Rc::new(Cell::new(false));
        app.on_import_local({ let picked = picked.clone(); move |folder| picked.set(!folder) });
        app.set_page(10);
        ui.show().unwrap();
        clock.settled_frame(&ui);
        click(ui.window(), 195., 446.);
        assert!(picked.get());
        let tracks = slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
            title: "Daybreak".into(), ..Default::default()
        }; 12]));
        app.set_local_tracks(tracks.clone());
        app.set_local_count(12);
        let local = clock.settled_frame(&ui);
        app.set_page(9);
        app.set_detail_tracks(tracks);
        app.set_detail_matches(slint::ModelRc::new(slint::VecModel::from((0..12).collect::<Vec<i32>>())));
        app.set_detail(crate::CollectionRow { kind: 8, id: "cached".into(), title: "Cached songs".into(), ..Default::default() });
        for mode in [0, 1] {
            app.set_view_mode(mode);
            let frame = clock.settled_frame(&ui);
            // Only the primary button is identical: upload and sort differ.
            for y in 434..450 {
                let play = y*390+35..y*390+204;
                assert!(local.as_slice()[play.clone()].iter().any(|p| p.r > 210 && p.g > 210));
                assert!(local.as_slice()[play.clone()] == frame.as_slice()[play]);
            }
        }
        ui.hide().unwrap();
    }

    #[test]
    fn cached_and_youtube_grids_align_with_owned_playlists() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(8);
        app.set_view_mode(0);
        let tracks = slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
            title: "Daybreak".into(), ..Default::default()
        }; 12]));
        let positions = slint::ModelRc::new(slint::VecModel::from((0..12).collect::<Vec<i32>>()));
        ui.set_playlist_tracks(tracks.clone());
        ui.set_playlist_matches(positions.clone());
        app.set_detail_tracks(tracks);
        app.set_detail_matches(positions);
        ui.show().unwrap();
        let owned = clock.settled_frame(&ui);
        // Comparing two frames covered by the same transition would pass even with no tiles.
        let grid = |y: usize| y * 1200 + 100..y * 1200 + 1100;
        assert!((250..630).any(|y| owned.as_slice()[grid(y)].iter()
            .any(|p| p.r > 180 && p.g > 180 && p.b > 180)), "missing reference playlist tiles");
        app.set_page(9);
        for (kind, id) in [(1, "LM"), (8, "cached")] {
            app.set_detail(crate::CollectionRow { kind, id: id.into(), ..Default::default() });
            let frame = clock.settled_frame(&ui);
            for y in 250..630 {
                assert!(frame.as_slice()[grid(y)] == owned.as_slice()[grid(y)], "{id} grid differs at y={y}");
            }
            if id == "cached" {
                let orange = frame.as_slice()[60 * 1200..225 * 1200].iter()
                    .filter(|p| p.r > 120 && p.g > 48 && p.b < 60 && p.r > p.g.saturating_add(40)).count();
                assert!(orange > 1000, "missing orange cache artwork");
            }
        }
        ui.hide().unwrap();
    }

    #[test]
    fn playlist_grid_drag_keeps_tiles_and_moves_the_selected_occurrence() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter.clone()))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(8);
        app.set_view_mode(0);
        ui.set_playlist_editable(true);
        ui.set_playlist_identity("fixture".into());
        ui.set_playlist_first_playable(0);
        ui.set_playlist_tracks(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow::default(); 12])));
        ui.set_playlist_matches(slint::ModelRc::new(slint::VecModel::from((0..12).collect::<Vec<i32>>())));
        let moved = Rc::new(Cell::new((-1, -1)));
        ui.on_move_playlist_item({ let moved = moved.clone(); move |a,b| moved.set((a,b)) });
        ui.show().unwrap();
        let draw = || {
            slint::platform::update_timers_and_animations();
            ui.window().request_redraw();
            adapter.draw_if_needed(|renderer| {
                renderer.render(&mut vec![slint::Rgb8Pixel::default(); 1200 * 780], 1200);
            });
        };
        draw();
        click(ui.window(), 766., 178.);
        draw();
        click(ui.window(), 680., 505.);
        std::thread::sleep(Duration::from_millis(140));
        draw();
        drag(ui.window(), 150., 310., 548.);
        assert_eq!(moved.get(), (0, 6));
        assert_eq!(app.get_view_mode(), 0);
        ui.hide().unwrap();
    }

    #[test]
    fn playlist_header_edits_only_the_chosen_field() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(8);
        app.on_has_query(|s| !s.trim().is_empty());
        ui.set_playlist_editable(true);
        ui.set_playlist_identity("fixture".into());
        ui.set_playlist_title("Original".into());
        ui.set_playlist_description("Bio".into());
        ui.set_playlist_public(true);
        let edits = Rc::new(RefCell::new(Vec::new()));
        ui.on_edit_playlist({
            let edits = edits.clone();
            move |title, bio, public| edits.borrow_mut().push((title.to_string(), bio.to_string(), public))
        });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let key = |text: slint::SharedString| {
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            ui.window().dispatch_event(WindowEvent::KeyReleased { text });
        };
        click(ui.window(), 325., 84.);
        key("Discard".into());
        key(slint::platform::Key::Escape.into());
        assert!(edits.borrow().is_empty());
        click(ui.window(), 325., 111.);
        key("Updated".into());
        key(Key::Return.into());
        assert_eq!(*edits.borrow(), vec![("Original".into(), "Updated".into(), true)]);
        ui.hide().unwrap();
    }

    #[test]
    fn sidebar_drag_reorders_without_opening_and_create_button_targets_playlists() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        let app = ui.global::<App>();
        app.set_page(3);
        app.set_library_tab(1);
        app.set_catalog_enabled(true);
        ui.set_sidebar_pins(slint::ModelRc::new(slint::VecModel::from((0..3)
            .map(|n| crate::SidebarPin { title: format!("Pin {n}").into(), ..Default::default() })
            .collect::<Vec<_>>())));
        let moved = Rc::new(Cell::new((-1, -1)));
        ui.on_move_pin({ let moved = moved.clone(); move |a,b| moved.set((a,b)) });
        let opened = Rc::new(Cell::new(-1));
        ui.on_open_pin({ let opened = opened.clone(); move |n| opened.set(n) });
        let nav = Rc::new(Cell::new(-1));
        app.on_nav({ let nav = nav.clone(); move |n| nav.set(n) });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        drag(ui.window(), 34., 307., 399.);
        assert_eq!(moved.get(), (0, 2));
        assert_eq!(opened.get(), -1);
        moved.set((-1, -1));
        drag(ui.window(), 34., 399., 307.);
        assert_eq!(moved.get(), (2, 0));
        assert_eq!(opened.get(), -1);
        click(ui.window(), 34., 307.);
        assert_eq!(opened.get(), 0);
        click(ui.window(), 1148., 731.);
        assert_eq!(nav.get(), 7);
        ui.hide().unwrap();
    }

    #[test]
    fn select_all_in_global_search_with_cyrillic_layout() {
        use slint::platform::{Key, WindowEvent};
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        ui.global::<Auth>().set_locked(false);
        ui.show().unwrap();
        ui.global::<Shell>().set_search_open(true);
        slint::platform::update_timers_and_animations();
        let app = ui.global::<App>();
        for key in ["ф","a","а"] {
            app.set_search_text("запрос".into());
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window().dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            ui.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
            assert_eq!(app.get_search_text(), "x");
        }
        ui.hide().unwrap();
    }

    #[test]
    fn mobile_element_search_heart_follows_player_without_reopening() {
        let clock = SnapshotClock::install();
        let ui = MainWindow::new().unwrap();
        ui.set_mobile(true);
        ui.window().set_size(PhysicalSize::new(390, 800));
        ui.global::<Auth>().set_locked(false);
        ui.global::<Auth>().set_enabled(true);
        let app = ui.global::<App>();
        app.set_likes_ready(true);
        app.set_now_index(42);
        app.set_now_liked(false);
        app.on_has_query(|s| !s.is_empty());
        ui.on_search_display_rows(crate::search_display_rows);
        app.set_search_active_filter(10);
        app.set_search_text("fixture".into());
        ui.set_search_model(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
            index: 42, title: "Fixture".into(), origin: crate::TrackOrigin::Element, ..Default::default()
        }])));
        ui.show().unwrap();
        ui.global::<Shell>().set_search_open(true);
        clock.settled_frame(&ui);
        let heart = || clock.settled_frame(&ui).as_slice().chunks_exact(390).skip(150).take(100)
            .flat_map(|row| &row[245..315]).filter(|p| p.r > 210 && p.g < 100 && p.b < 130).count();
        assert_eq!(heart(), 0);
        app.set_now_liked(true);
        assert!(heart() > 40);
        app.set_now_liked(false);
        assert_eq!(heart(), 0);
    }

    #[test]
    fn grouped_search_pointer_targets_and_library_menu_are_clickable() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        let app = ui.global::<App>();
        let shell = ui.global::<Shell>();
        ui.global::<Auth>().set_locked(false);
        app.set_page(5);
        app.on_has_query(|text| !text.trim().is_empty());
        ui.on_search_display_rows(crate::search_display_rows);
        let collection = |id: &str| crate::CollectionRow {
            kind: crate::collections::ALBUM, id: id.into(), title: "Fixture album".into(),
            ..Default::default()
        };
        app.set_search_collections(slint::ModelRc::new(slint::VecModel::from(vec![
            collection("first"), collection("second"),
        ])));
        ui.set_search_model(slint::ModelRc::new(slint::VecModel::from(vec![crate::TrackRow {
            index: 42, title: "Fixture song".into(), ..Default::default()
        }])));
        app.set_search_text("fixture".into());
        let opened = Rc::new(RefCell::new(String::new()));
        app.on_open_collection({ let opened = opened.clone(); move |row| *opened.borrow_mut() = row.id.to_string() });
        let pinned = Rc::new(RefCell::new(String::new()));
        app.on_pin_collection({ let pinned = pinned.clone(); move |row| *pinned.borrow_mut() = row.id.to_string() });
        ui.show().unwrap();
        shell.set_search_open(true);
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(330));
        slint::platform::update_timers_and_animations();

        let first = smoke_target_y(&ui, 385.0, 185..635, "first", -1);
        let second = smoke_target_y(&ui, 385.0, 185..635, "second", -1);
        let track = smoke_target_y(&ui, 385.0, 185..635, "", 42);
        assert!(track < first && first < second);
        click(ui.window(), 385.0, second);
        assert_eq!(&*opened.borrow(), "second");

        shell.set_search_open(false);
        app.set_page(3);
        app.set_library_list(true);
        app.set_library_rows(slint::ModelRc::new(slint::VecModel::from(vec![collection("first")])));
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(330));
        slint::platform::update_timers_and_animations();
        let y = smoke_target_y(&ui, 145.0, 120..350, "first", -1);
        right_click(ui.window(), 145.0, y);
        assert!(app.get_library_context_open());
        click(ui.window(), app.get_library_context_x() + 60.0, app.get_library_context_y() + 22.0);
        assert_eq!(&*pinned.borrow(), "first");
        assert!(!app.get_library_context_open());
        let playlist = crate::CollectionRow {
            kind: crate::collections::OWNED, id: "owned".into(), title: "Test playlist".into(),
            ..Default::default()
        };
        app.set_library_rows(slint::ModelRc::new(slint::VecModel::from(vec![playlist])));
        let cached = Rc::new(Cell::new(false));
        app.on_cache_playlist({
            let cached = cached.clone();
            move |entry| cached.set(entry.id == "owned")
        });
        let removed = Rc::new(Cell::new(false));
        app.on_update_library({
            let removed = removed.clone();
            move |entry, save| removed.set(entry.id == "owned" && !save)
        });
        right_click(ui.window(), 145.0, y);
        click(ui.window(), 205.0, y + 22.0);
        assert!(cached.get() && !app.get_library_context_open());
        right_click(ui.window(), 145.0, y);
        click(ui.window(), 205.0, y + 94.0);
        assert!(app.get_library_context_open() && !removed.get(), "delete requires confirmation");
        click(ui.window(), 600.0, y);
        assert!(!app.get_library_context_open() && !removed.get());
        right_click(ui.window(), 145.0, y);
        click(ui.window(), 205.0, y + 94.0);
        click(ui.window(), 510., 454.);
        assert!(!app.get_library_context_open() && !removed.get(), "cancel keeps the playlist");
        right_click(ui.window(), 145.0, y);
        click(ui.window(), 205.0, y + 94.0);
        click(ui.window(), 690., 454.);
        assert!(!app.get_library_context_open() && removed.get(), "only the confirmation deletes");
        ui.hide().unwrap();
    }

    #[test]
    fn player_buttons_and_fullscreen_queue_are_clickable() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        let app = ui.global::<App>();
        let shell = ui.global::<Shell>();
        ui.global::<Auth>().set_locked(false);
        app.set_now_index(0);
        app.set_now_title("Fixture track".into());
        use oryva_core::client_track::{ArtistCredit, Track};
        let credits = crate::collections::player_credits(&Track {
            artist_list: Some(vec![
                ArtistCredit { id: Some("first".into()), name: "First".into() },
                ArtistCredit { id: Some("second".into()), name: "Second, Guest".into() },
                ArtistCredit { id: None, name: "guest".into() },
            ]),
            ..Default::default()
        });
        assert_eq!(credits.len(), 3);
        assert!(credits[2].id.is_empty(), "joined artist must not inherit another artist's ID");
        app.set_now_credits(slint::ModelRc::new(slint::VecModel::from(credits)));
        app.set_duration_seconds(120.0);
        app.set_track_cover_slots(slint::ModelRc::new(slint::VecModel::from(vec![0, 0, 0])));
        app.set_cover_epochs(slint::ModelRc::new(slint::VecModel::from(vec![0])));
        app.set_volume(0.49);
        app.set_queue_position(0);
        ui.set_queue_model(slint::ModelRc::new(slint::VecModel::from((0..3).map(|index| crate::QueueRow {
            origin: crate::TrackOrigin::Audius,
            index, title: format!("Fixture track {index}").into(), artists: "Fixture artist".into(), current: index == 0,
        }).collect::<Vec<_>>())));
        let artist = Rc::new(RefCell::new(String::new()));
        app.on_open_collection({ let artist = artist.clone(); move |row| *artist.borrow_mut() = row.id.to_string() });
        let transport = Rc::new(Cell::new(0));
        app.on_play_pause({ let transport = transport.clone(); move || transport.set(1) });
        app.on_next_track({ let transport = transport.clone(); move || transport.set(2) });
        app.on_prev_track({ let transport = transport.clone(); move || transport.set(3) });
        let calls = Rc::new(Cell::new(0));
        app.on_toggle_mute({ let calls = calls.clone(); move || calls.set(calls.get() + 1) });
        let weak = ui.as_weak();
        app.on_open_fullscreen(move || weak.upgrade().unwrap().global::<App>().set_fullscreen_player(true));
        let weak = ui.as_weak();
        app.on_close_fullscreen(move || weak.upgrade().unwrap().global::<App>().set_fullscreen_player(false));
        let seek = Rc::new(Cell::new(-1.0));
        app.on_seek({ let seek = seek.clone(); move |value| seek.set(value) });
        let played = Rc::new(Cell::new(-1));
        app.on_play_queue_row({ let played = played.clone(); move |position| played.set(position) });
        let reordered = Rc::new(Cell::new((-1, -1)));
        app.on_reorder_queue({ let reordered = reordered.clone(); move |from, to| reordered.set((from, to)) });
        let volume = Rc::new(Cell::new(-1.0));
        app.on_set_volume({ let volume = volume.clone(); move |gain| volume.set(gain) });
        let speed = Rc::new(Cell::new(0.0));
        app.on_set_playback_rate({ let speed = speed.clone(); move |rate| speed.set(rate) });
        let pitch = Rc::new(Cell::new(3.9));
        app.on_set_pitch({ let pitch = pitch.clone(); move |value| pitch.set(value) });
        let removed = Rc::new(Cell::new(-1));
        app.on_remove_queue_row({ let removed = removed.clone(); move |position| removed.set(position) });
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        let _ = ui.get_player_top();
        std::thread::sleep(Duration::from_millis(230));
        slint::platform::update_timers_and_animations();
        let player_y = ui.get_player_top() + 32.0;
        assert_eq!(player_y + 32., 780. - ui.get_inset(), "align player and sidebar bottoms");
        app.set_now_index(1);
        slint::platform::update_timers_and_animations();
        assert_eq!(ui.get_player_top() + 32., player_y, "next track replayed the entrance");
        app.set_now_index(0);
        let main_left = 1200.0 - ui.get_content_width() - 6.0;
        let center = main_left + ui.get_content_width() / 2.0;
        let inspections = Rc::new(Cell::new(0));
        app.on_inspect_stream({ let count = inspections.clone(); move || count.set(count.get() + 1) });
        app.set_audio_codec("FLAC".into());
        app.set_stream_choices(slint::ModelRc::new(slint::VecModel::from(vec![
            crate::StreamRow { title: "Automatic".into(), detail: "Best available".into(), index: 0 },
            crate::StreamRow { title: "128 kbps".into(), detail: "AAC".into(), index: -1 },
        ])));
        click(ui.window(), center - 104., player_y);
        assert_eq!(inspections.get(), 0, "mini player must not open audio formats");
        assert!((seek.get() - (0.5 - 104.0 / ui.get_content_width())).abs() < 0.001);
        seek.set(-1.0);
        app.set_audio_codec("".into());
        if let Some(dir) = std::env::var_os("ORYVA_IMPORT_SMOKE_DIR") {
            let frame = ui.window().take_snapshot().unwrap();
            image::RgbaImage::from_raw(frame.width(), frame.height(),
                frame.as_slice().iter().flat_map(|p| [p.r, p.g, p.b, p.a]).collect())
                .unwrap().save(std::path::PathBuf::from(dir).join("mini-player.png")).unwrap();
        }
        click(ui.window(), center, player_y);
        assert_eq!(transport.get(), 1, "mini play/pause button");
        click(ui.window(), center + 40.0, player_y);
        assert_eq!(transport.get(), 2, "mini next button");
        click(ui.window(), center - 40.0, player_y);
        assert_eq!(transport.get(), 3, "mini previous button");
        click(ui.window(), main_left + 80.0, player_y + 12.0);
        assert_eq!(&*artist.borrow(), "first", "mini artist link");
        click(ui.window(), main_left + 120.0, player_y + 12.0);
        assert_eq!(&*artist.borrow(), "second", "second artist link");
        // A portrait arrives after the player was painted, without a track change.
        {
            use slint::Model;
            app.set_cover_epochs(slint::ModelRc::new(slint::VecModel::from(vec![0, 0])));
            app.on_cover_for(|slot, size, radius, _, _, _| {
                if (slot, size, radius) != (1, 18., 9.) { return Default::default(); }
                slint::Image::from_rgb8(slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(
                    &[24u8, 205, 92].repeat(18 * 18), 18, 18))
            });
            let rows = app.get_now_credits();
            let mut first = rows.row_data(0).unwrap();
            first.cover_slot = 1;
            rows.set_row_data(0, first.clone());
            slint::platform::update_timers_and_animations();
            let frame = ui.window().take_snapshot().unwrap();
            let pixel = frame.as_slice()[(player_y + 11.) as usize * 1200 + (main_left + 81.) as usize];
            assert!(pixel.g > 180 && pixel.r < 50, "artist portrait beside credits: {pixel:?}");
            first.cover_slot = 0;
            rows.set_row_data(0, first);
            slint::platform::update_timers_and_animations();
        }
        assert_eq!(seek.get(), -1.0, "mini controls must not scrub the track");
        click(ui.window(), center - 132.0, player_y);
        assert!((seek.get() - (0.5 - 132.0 / ui.get_content_width())).abs() < 0.001);
        click(ui.window(), 1020.0, player_y);
        assert!(app.get_speed_open(), "mini speed button");
        slint::platform::update_timers_and_animations();
        let picker_top = ui.get_picker_top();
        assert!(picker_top > 0.0 && picker_top < ui.get_player_top() - 330.0);
        click(ui.window(), 1089.0, picker_top + 29.0);
        assert!((speed.get() - 1.25).abs() < 0.001, "speed preset click");
        app.set_playback_rate(1.0);
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(1020.0, picker_top + 140.0),
            delta_x: 0.0, delta_y: 120.0,
        });
        assert!((speed.get() - 1.05).abs() < 0.001, "speed wheel step: {}", speed.get());
        app.set_playback_rate(1.25);
        app.set_pitch_semitones(3.9);
        click(ui.window(), 1020.0, picker_top + 182.0);
        assert_eq!(speed.get(), 1.0, "speed value resets to normal");
        click(ui.window(), 1020.0, picker_top + 290.0);
        assert_eq!(pitch.get(), 0.0, "pitch value resets to zero");
        click(ui.window(), 100.0, 100.0);
        assert!(!app.get_speed_open(), "click outside speed panel");
        // Hover the mini volume tool and then click the vertical slider.
        ui.window().dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(1053.0, player_y) });
        slint::platform::update_timers_and_animations();
        assert!(app.get_volume_open(), "volume opens without clicking");
        click(ui.window(), 1053.0, player_y);
        assert_eq!(calls.replace(0), 1, "mini speaker click must toggle mute once");
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(1053.0, player_y), delta_x: 0.0, delta_y: -120.0,
        });
        assert!((volume.get() - 0.66_f32.powi(2)).abs() < 0.001, "volume wheel changes level, not gain");
        // Cross the toolbar padding and pause on the slider beyond the leave delay.
        for offset in [16.0, 13.0, 4.0, -52.0] {
            ui.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(1053.0, ui.get_player_top() + offset),
            });
            slint::platform::update_timers_and_animations();
        }
        std::thread::sleep(Duration::from_millis(170));
        slint::platform::update_timers_and_animations();
        assert!(app.get_volume_open(), "crossing to the volume slider must not dismiss it");
        click(ui.window(), 1053.0, ui.get_player_top() - 52.0);
        assert!((volume.get() - 0.25).abs() < 0.12, "mini volume popup: {}", volume.get());
        drag(ui.window(), 1053.0, ui.get_player_top() - 52.0, ui.get_player_top() - 100.0);
        assert!(volume.get() > 0.75, "mini volume drag: {}", volume.get());
        ui.window().dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(500.0, 360.0) });
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(180));
        slint::platform::update_timers_and_animations();
        assert!(!app.get_volume_open(), "volume must close without another click");
        click(ui.window(), 1085.0, player_y);
        assert!(app.get_devices_open() && !app.get_volume_open());
        let last_device_y = ui.get_player_top() - 32.0;
        click(ui.window(), 1050.0, last_device_y);
        assert!(shell.get_settings_open() && !app.get_devices_open(), "unpaired Connect opens settings");
        click(ui.window(), 40.0, 40.0);
        assert!(!shell.get_settings_open(), "dismiss settings and restore player shortcuts");
        let settings = ui.global::<crate::Settings>();
        // Account discovery does not issue a manual pairing code.
        settings.set_pairing_code("".into());
        settings.set_connect_linked(true);
        settings.set_peer_phones(slint::ModelRc::new(slint::VecModel::from(vec![true])));
        settings.set_peers(slint::ModelRc::new(slint::VecModel::from(vec!["Fixture speaker".into()])));
        let transfer = Rc::new(Cell::new(-1));
        settings.on_transfer({ let transfer = transfer.clone(); move |index| transfer.set(index) });
        click(ui.window(), 1085.0, player_y);
        click(ui.window(), 1050.0, last_device_y);
        assert_eq!(transfer.get(), 0, "linked device uses the existing transfer callback");
        assert!(app.get_devices_open(), "device picker stays open until the target confirms playback");
        settings.set_playing_peer(0);
        app.set_devices_open(false);
        click(ui.window(), 1085.0, player_y);
        click(ui.window(), 1050.0, last_device_y - 59.0);
        assert_eq!(transfer.get(), -1, "local row requests playback back from the peer");
        assert!(!app.get_devices_open());
        click(ui.window(), 1158.0, player_y);
        assert!(shell.get_queue_open(), "mini queue button");
        click(ui.window(), main_left + 36.0, player_y);
        assert!(app.get_fullscreen_player(), "mini cover opens fullscreen");
        app.invoke_close_fullscreen();
        click(ui.window(), 1117.0, player_y);
        assert!(app.get_fullscreen_player(), "mini fullscreen button");
        slint::platform::update_timers_and_animations();
        let _: Vec<_> = ui.get_fullscreen_player_bounds().iter().collect();
        std::thread::sleep(Duration::from_millis(330));
        slint::platform::update_timers_and_animations();
        let cover: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
        let bounds: Vec<_> = ui.get_fullscreen_player_bounds().iter().collect();
        assert!(bounds[1].abs() < 1.0, "fullscreen animation did not settle: {bounds:?}");
        app.set_audio_codec("AAC".into());
        app.set_audio_kbps(128);
        click(ui.window(), 620.0, 17.0);
        assert_eq!(inspections.get(), 1, "fullscreen audio formats");
        std::thread::sleep(Duration::from_millis(32));
        slint::platform::update_timers_and_animations();
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        std::thread::sleep(Duration::from_millis(170));
        slint::platform::update_timers_and_animations();
        click(ui.window(), 561.0, 17.0);
        assert!(app.get_quality_open());
        app.set_audio_codec("".into());
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
        assert!(!app.get_quality_open() && app.get_fullscreen_player(), "Escape dismisses quality first");
        let controls_x = bounds[0] + cover[0] + cover[2] + 48.0;
        let top = bounds[1] + cover[1] + (cover[3] - 198.0) / 2.0;
        let title_menu = Rc::new(Cell::new(false));
        app.on_prepare_chart_menu({ let opened = title_menu.clone(); move |_| opened.set(true) });
        right_click(ui.window(), controls_x + 20., top + 12.);
        click(ui.window(), controls_x + 20., top + 12.);
        assert!(!title_menu.get(), "fullscreen title must not open track actions");
        for (offset, action) in [(0.0, 1), (-60.0, 3), (60.0, 2)] {
            click(ui.window(), controls_x + 272.0 + offset, top + 125.0);
            assert_eq!(transport.get(), action, "fullscreen transport at offset {offset}");
        }
        click(ui.window(), controls_x + 104.0, top + 186.0);
        assert_eq!(calls.get(), 1, "fullscreen mute must be interactive");
        click(ui.window(), controls_x + 272.0, top + 186.0);
        assert!((volume.get() - 0.25).abs() < 0.005, "volume midpoint under Play");
        click(ui.window(), controls_x + 272.0, top + 66.0);
        assert!((seek.get() - 0.5).abs() < 0.02, "fullscreen seek");
        click(ui.window(), controls_x + 17.0, top + 186.0);
        assert!(!app.get_speed_open(), "left margin should be inert");
        click(ui.window(), controls_x + 544.0 - 1.5 * 35.0, top + 186.0);
        assert!(!app.get_fullscreen_queue_open(), "right margin should be inert");
        app.set_fullscreen_queue_open(true);
        assert!(app.get_fullscreen_player(), "opening queue must not close fullscreen");
        // The drawer slides in from the right over 280 ms.
        slint::platform::update_timers_and_animations();
        let _: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
        std::thread::sleep(Duration::from_millis(310));
        slint::platform::update_timers_and_animations();
        click(ui.window(), 820.0, 135.0);
        assert_eq!(played.get(), 0, "fullscreen queue row click");
        drag(ui.window(), 1114.0, 137.0, 205.0);
        assert_eq!(reordered.get(), (0, 1), "queue drag must reorder selected occurrence");
        right_click(ui.window(), 820.0, 135.0);
        assert_eq!(app.get_queue_context_position(), 0, "queue context menu");
        // Five preceding rows, two section dividers and the menu inset.
        click(ui.window(), 860.0, 336.0);
        assert_eq!(removed.get(), 0, "queue context remove must target selected row");
        assert_eq!(app.get_queue_context_position(), -1);
        let queued = Rc::new(Cell::new(-1));
        app.on_enqueue_track({ let queued = queued.clone(); move |index, _| queued.set(index) });
        click(ui.window(), 1156.0, 205.0);
        assert_eq!(app.get_queue_context_position(), 1, "three dots target the second occurrence");
        click(ui.window(), 970.0, 300.0);
        assert_eq!(queued.get(), 1, "queue menu must keep the clicked track after dismissal");
        assert_eq!(app.get_queue_context_position(), -1);
        let album = Rc::new(Cell::new(-1));
        app.on_open_track_album({ let album = album.clone(); move |index| album.set(index) });
        app.set_chart_has_album(true);
        right_click(ui.window(), 820.0, 205.0);
        assert_eq!(app.get_queue_context_position(), 1);
        click(ui.window(), 860.0, 395.0);
        assert_eq!(album.get(), 1, "album action keeps the selected queue track");
        assert!(!app.get_fullscreen_player(), "album navigation dismisses fullscreen");
        app.set_chart_has_album(false);
        app.invoke_open_fullscreen();
        app.set_fullscreen_queue_open(true);
        click(ui.window(), 813.0, 28.0);
        assert!(!app.get_fullscreen_queue_open(), "fullscreen queue back");
        assert!(app.get_fullscreen_player());
        // The cover and credits follow the same drawer transition.
        // Measure the settled row instead of clicking its pre-queue position mid-slide.
        slint::platform::update_timers_and_animations();
        let _: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
        std::thread::sleep(Duration::from_millis(600));
        slint::platform::update_timers_and_animations();
        let cover: Vec<_> = ui.get_fullscreen_cover_bounds().iter().collect();
        let controls_x = bounds[0] + cover[0] + cover[2] + 48.0;
        let top = bounds[1] + cover[1] + (cover[3] - 197.0) / 2.0;
        artist.borrow_mut().clear();
        click(ui.window(), controls_x + 10.0, top + 40.0);
        assert_eq!(&*artist.borrow(), "first", "fullscreen artist link");
        assert!(!app.get_fullscreen_player(), "artist navigation dismisses fullscreen");
        app.set_lyrics_provider("LRCLIB".into());
        app.set_lyrics_flow_index(0);
        app.set_lyrics_providers(slint::ModelRc::new(slint::VecModel::from(vec![
            "LRCLIB".into(), "My lyrics".into(),
        ])));
        let selected_source = Rc::new(Cell::new(-1));
        app.on_select_lyrics_provider({
            let selected_source = selected_source.clone();
            move |index| selected_source.set(index)
        });
        app.on_flow_frame(crate::lyrics::flow_frame);
        app.on_lyrics_active_line(crate::lyrics::active_line_at);
        app.set_progress(0.005);
        app.set_lyrics_synced(true);
        app.set_lyrics_lines(slint::ModelRc::new(slint::VecModel::from(crate::lyrics::flow_rows(
            &oryva_platform::lyrics::Lyrics::from_text("[00:00]Synthetic phrase with a long line that wraps twice in this test\n[00:02]Next"), 0.,
        ))));
        app.set_lyrics_current(0);
        app.invoke_open_fullscreen();
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(350));
        slint::platform::update_timers_and_animations();
        click(ui.window(), 620.0, 17.0);
        assert!(app.get_lyrics_picker() && app.get_lyrics_flow());
        click(ui.window(), 620.0, 105.0);
        assert!(!app.get_lyrics_picker() && !app.get_lyrics_flow(), "select original synced lyrics");
        assert_eq!(selected_source.get(), 0);
        click(ui.window(), 620.0, 17.0);
        click(ui.window(), 620.0, 145.0);
        assert_eq!(selected_source.get(), 1, "second discovered source must be clickable");
        app.set_lyrics_synced(false);
        app.set_lyrics_provider_index(1);
        app.set_lyrics_provider("My lyrics".into());
        click(ui.window(), 620.0, 17.0);
        click(ui.window(), 620.0, 65.0);
        assert_eq!(selected_source.get(), 0, "Flow must switch back to a timed source");
        assert!(app.get_lyrics_flow() && !app.get_lyrics_picker(), "switch back to Oryva Flow");
        click(ui.window(), 20.0, 18.0);
        assert!(!app.get_fullscreen_player(), "fullscreen back");
        assert!(shell.get_queue_open(), "normal queue state was not lost");
        ui.hide().unwrap();
    }

    #[test]
    fn slow_pointer_release_after_opening_devices_must_not_dismiss_it() {
        let adapter = MinimalSoftwareWindow::new(Default::default());
        slint::platform::set_platform(Box::new(Headless(adapter))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 780));
        let app = ui.global::<App>();
        ui.global::<Auth>().set_locked(false);
        app.set_now_index(0);
        app.set_now_title("Fixture track".into());
        app.set_track_cover_slots(slint::ModelRc::new(slint::VecModel::from(vec![0])));
        app.set_cover_epochs(slint::ModelRc::new(slint::VecModel::from(vec![0])));
        ui.show().unwrap();
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(60));
        slint::platform::update_timers_and_animations();
        let y = ui.get_player_top() + 32.0;
        let x = 1200.0 - 6.0 - 109.0;
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
        ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        std::thread::sleep(Duration::from_millis(90));
        slint::platform::update_timers_and_animations();
        ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(300));
        slint::platform::update_timers_and_animations();
        assert!(app.get_devices_open(), "the device picker dismissed itself after the release");
        ui.hide().unwrap();
    }

}
