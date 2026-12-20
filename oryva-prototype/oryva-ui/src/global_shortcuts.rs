use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};
use oryva_core::player_state::ShortcutBinding;
use slint::{ComponentHandle, Timer, TimerMode, platform::Key};

use crate::{App, Auth, MainWindow, Settings, ShortcutAction, State};

#[cfg(target_os = "linux")]
mod portal;

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) -> Option<Timer> {
    let settings = ui.global::<Settings>();
    settings.on_supported_global_key(|key, modifiers| {
        hotkey(&ShortcutBinding {
            key: key.to_string(),
            modifiers,
        })
        .is_some()
    });
    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
    {
        return Some(portal::install(ui, state));
    }

    let manager = GlobalHotKeyManager::new().ok()?;
    settings.set_global_available(true);
    settings.set_global_status("Disabled".into());

    let weak = ui.as_weak();
    let mut desired = Vec::new();
    let mut registered = Vec::new();
    let mut held = HashMap::new();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let unlocked = !ui.global::<Auth>().get_locked();
        let recording = settings.get_recording() != ShortcutAction::None;
        let wanted = if settings.get_global_enabled() && unlocked && !recording {
            let state = state.borrow();
            let prefs = &state.desktop.player.preferences;
            crate::settings::system_shortcuts(prefs)
                .into_iter()
                .filter(|(action, _)| {
                    *action != ShortcutAction::ToggleOverlay || prefs.overlay.enabled
                })
                .filter_map(|(action, binding)| hotkey(&binding).map(|key| (action, key)))
                .collect()
        } else {
            Vec::new()
        };

        if wanted != desired {
            desired = wanted;
            for (_, key) in registered.drain(..) {
                let _ = manager.unregister(key);
            }
            held.clear();
            let mut failed = Vec::new();
            for _ in GlobalHotKeyEvent::receiver().try_iter().take(32) {}
            for &(action, key) in &desired {
                if manager.register(key).is_ok() {
                    registered.push((action, key));
                } else {
                    failed.push(action);
                }
            }
            settings.set_global_failed(slint::ModelRc::new(slint::VecModel::from(failed)));
            settings.invoke_refresh_shortcuts();
            let label = if desired.is_empty() {
                "Disabled"
            } else if desired.len() != registered.len() {
                "Some shortcuts are unavailable. Change the key combinations."
            } else {
                "Ready"
            };
            settings.set_global_status(label.into());
        }

        for event in GlobalHotKeyEvent::receiver().try_iter().take(32) {
            match event.state {
                HotKeyState::Released => {
                    held.remove(&event.id);
                }
                HotKeyState::Pressed if !held.contains_key(&event.id) => {
                    let Some(&(action, _)) =
                        registered.iter().find(|(_, key)| key.id() == event.id)
                    else {
                        continue;
                    };
                    held.insert(event.id, (action, Instant::now()));
                    dispatch(&ui, action, None);
                }
                HotKeyState::Pressed => {}
            }
        }
        repeat_volume(&ui, held.values());
    });
    Some(timer)
}

fn dispatch(ui: &MainWindow, action: ShortcutAction, _token: Option<String>) {
    let app = ui.global::<App>();
    let settings = ui.global::<Settings>();
    let playing_track = app.get_now_index() >= 0;
    match action {
        ShortcutAction::FocusMain => {
            use slint::winit_030::WinitWindowAccessor;
            ui.window().set_minimized(false);
            let _ = ui.show();
            crate::overlay::restore(ui);
            #[cfg(target_os = "linux")]
            if let Some(token) = _token {
                portal::activate_window(ui, token);
            }
            ui.window()
                .with_winit_window(|window| window.focus_window());
        }
        ShortcutAction::PlayPause if playing_track => app.invoke_play_pause(),
        ShortcutAction::Previous if playing_track => app.invoke_prev_track(),
        ShortcutAction::Next if playing_track => app.invoke_next_track(),
        ShortcutAction::Mute => app.invoke_toggle_mute(),
        ShortcutAction::VolumeUp | ShortcutAction::VolumeDown => {
            change_volume(&app, action, settings.get_volume_step());
        }
        ShortcutAction::SeekForward | ShortcutAction::SeekBackward
            if playing_track && app.get_duration_seconds() > 0.0 =>
        {
            let delta = if action == ShortcutAction::SeekForward {
                5.0
            } else {
                -5.0
            };
            app.invoke_seek(
                (app.get_progress() + delta / app.get_duration_seconds()).clamp(0.0, 1.0),
            );
        }
        ShortcutAction::ToggleOverlay => settings.invoke_show_overlay(),
        ShortcutAction::QuickLike
            if app.get_now_index() >= 0
                && app.get_likes_ready()
                && !ui.global::<Auth>().get_busy() =>
        {
            app.invoke_toggle_like(app.get_now_index());
        }
        _ => {}
    }
}

fn repeat_volume<'a>(ui: &MainWindow, held: impl Iterator<Item = &'a (ShortcutAction, Instant)>) {
    let settings = ui.global::<Settings>();
    if settings.get_volume_repeats() {
        for &(action, start) in held {
            if matches!(
                action,
                ShortcutAction::VolumeUp | ShortcutAction::VolumeDown
            ) && start.elapsed() >= Duration::from_millis(400)
            {
                change_volume(&ui.global::<App>(), action, settings.get_volume_step());
            }
        }
    }
}

fn change_volume(app: &App, action: ShortcutAction, step: i32) {
    let delta = if action == ShortcutAction::VolumeUp {
        step
    } else {
        -step
    };
    let level = ((app.get_volume().sqrt() * 100.0).round() + delta as f32).clamp(0.0, 100.0);
    app.invoke_set_volume((level / 100.0).powi(2));
}

fn hotkey(binding: &ShortcutBinding) -> Option<HotKey> {
    accelerator(binding, false)?.parse().ok()
}

fn accelerator(binding: &ShortcutBinding, xdg: bool) -> Option<String> {
    let key = binding
        .key
        .chars()
        .next()
        .filter(|_| binding.key.chars().count() == 1)?;
    let function_key = (char::from(Key::F1)..=char::from(Key::F12)).contains(&key);
    if !(0..=15).contains(&binding.modifiers) || binding.modifiers == 0 && !function_key {
        return None;
    }
    let mut parts = Vec::new();
    let names = if xdg {
        ["CTRL", "ALT", "SHIFT", "LOGO"]
    } else {
        ["Control", "Alt", "Shift", "Super"]
    };
    for (flag, label) in [1, 2, 4, 8].into_iter().zip(names) {
        if binding.modifiers & flag != 0 {
            parts.push(label);
        }
    }
    let key = match key {
        key if key.is_ascii_alphanumeric() => key.to_string(),
        ' ' => "Space".into(),
        key if key == char::from(Key::LeftArrow) => "ArrowLeft".into(),
        key if key == char::from(Key::RightArrow) => "ArrowRight".into(),
        key if key == char::from(Key::UpArrow) => "ArrowUp".into(),
        key if key == char::from(Key::DownArrow) => "ArrowDown".into(),
        key if function_key => {
            format!("F{}", u32::from(key) - u32::from(char::from(Key::F1)) + 1)
        }
        _ => return None,
    };
    let key = if xdg {
        match key.as_str() {
            "Space" => "space".into(),
            k if k.starts_with("Arrow") => k[5..].to_string(),
            k if k.len() == 1 => k.to_ascii_lowercase(),
            _ => key,
        }
    } else {
        key
    };
    parts.push(&key);
    Some(parts.join("+"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_uses_base_keysyms_and_xkb_modifiers() {
        for (key, modifiers, expected) in [
            ('O', 6, "ALT+SHIFT+o"),
            (' ', 9, "CTRL+LOGO+space"),
            (char::from(Key::LeftArrow), 1, "CTRL+Left"),
            (char::from(Key::F12), 0, "F12"),
            ('5', 15, "CTRL+ALT+SHIFT+LOGO+5"),
        ] {
            let binding = ShortcutBinding {
                key: key.to_string(),
                modifiers,
            };
            assert_eq!(accelerator(&binding, true).as_deref(), Some(expected));
        }
    }

    #[test]
    fn validates_global_modifiers_and_allows_unmodified_function_keys() {
        let prefs = oryva_core::player_state::Preferences::default();
        let keys = crate::settings::system_shortcuts(&prefs);
        assert_eq!(hotkey(&keys[0].1), "Alt+Shift+O".parse().ok());
        assert_eq!(hotkey(&keys[1].1), "Alt+Shift+L".parse().ok());
        assert_eq!(keys.len(), 11);
        assert!(
            keys[2..]
                .iter()
                .all(|(_, binding)| hotkey(binding).is_none())
        );
        assert_eq!(
            hotkey(&ShortcutBinding {
                key: char::from(Key::F8).to_string(),
                modifiers: 0
            }),
            Some("F8".parse().expect("supported function key"))
        );
        assert!(
            hotkey(&ShortcutBinding {
                key: "l".into(),
                modifiers: 0
            })
            .is_none()
        );
    }
}
