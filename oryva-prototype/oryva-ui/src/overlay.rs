use std::{cell::RefCell, rc::Rc, time::Duration};

use slint::{ComponentHandle, Model, Timer, TimerMode};
use slint::winit_030::{WinitWindowAccessor, winit::monitor::MonitorHandle};
use oryva_core::player_state::OverlayLocation;

use crate::{App, Auth, Language, MainWindow, OverlayWindow, Settings, ShortcutAction};

pub(super) fn minimize(ui: &MainWindow, needs_restore: bool) {
    let settings = ui.global::<Settings>();
    if (settings.get_overlay_auto_show() || needs_restore || settings.get_overlay_open()) && unlocked(ui) {
        if !settings.get_overlay_open() { settings.invoke_show_overlay(); }
        settings.set_overlay_auto_opened(settings.get_overlay_open());
    }
}

pub(super) fn restore(ui: &MainWindow) {
    let settings = ui.global::<Settings>();
    if settings.get_overlay_auto_opened() && settings.get_overlay_open() {
        settings.invoke_show_overlay();
    }
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<crate::State>>) -> Timer {
    let active = Rc::new(RefCell::new(None::<OverlayWindow>));
    ui.global::<Settings>().on_align_overlay({
        let weak = ui.as_weak();
        let active = active.clone();
        move || {
            if let Some(ui) = weak.upgrade()
                && let Some(window) = active.borrow().as_ref().filter(|w| w.window().is_visible())
            {
                place(&ui, window, None);
            }
        }
    });
    ui.global::<Settings>().set_overlay_available(true);
    ui.global::<Settings>().on_show_overlay({
        let weak = ui.as_weak();
        let active = active.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            let mut active = active.borrow_mut();
            if let Some(window) = active
                .as_ref()
                .filter(|window| window.window().is_visible())
            {
                window.invoke_save_location();
                let _ = window.hide();
                closed(&ui);
                return;
            }
            if !settings.get_overlay_enabled() || ui.global::<Auth>().get_locked() {
                return;
            }
            let result = (|| {
                if active.is_none() {
                    let window = create(&ui)?;
                    let weak = window.as_weak();
                    let main = ui.as_weak();
                    let state = state.clone();
                    window.on_save_location(move || {
                        if let (Some(ui), Some(window)) = (main.upgrade(), weak.upgrade())
                            && window.get_moved_by_user() && unlocked(&ui)
                            && ui.global::<Settings>().get_overlay_remember()
                            && let Some(location) = location(&window)
                            && let Ok(mut state) = state.try_borrow_mut()
                        {
                            let prefs = &mut state.desktop.player.preferences.overlay;
                            if prefs.remember_position && prefs.saved_position.as_ref() != Some(&location) {
                                prefs.saved_position = Some(location);
                                state.save_playback_preferences(&ui);
                            }
                        }
                    });
                    *active = Some(window);
                }
                let overlay = active.as_ref().expect("overlay was created");
                publish(&ui, overlay);
                overlay.show()?;
                overlay.invoke_activate();
                let restore_position = {
                    let state = state.clone();
                    let main = ui.as_weak();
                    let weak = overlay.as_weak();
                    move || {
                        if let (Some(ui), Some(window)) = (main.upgrade(), weak.upgrade())
                            && window.window().is_visible() && !window.get_moved_by_user()
                        {
                            // Win32 can retain the decorated client size after removing the frame.
                            #[cfg(windows)]
                            window.window().set_size(slint::LogicalSize::new(380., 64.));
                            let saved = state.try_borrow().ok().and_then(|state| {
                                let prefs = &state.desktop.player.preferences.overlay;
                                prefs.saved_position.clone().filter(|_| prefs.remember_position)
                            });
                            place(&ui, &window, saved.as_ref());
                        }
                    }
                };
                overlay.set_moved_by_user(false);
                restore_position();
                // Mapping and a monitor DPI change can both resize the native
                // window asynchronously. Correct once using its settled size.
                Timer::single_shot(Duration::from_millis(120), restore_position);
                Ok::<_, slint::PlatformError>(())
            })();
            settings.set_overlay_open(result.is_ok());
            settings.set_overlay_message(if result.is_ok() {
                "".into()
            } else {
                "Could not open the overlay.".into()
            });
        }
    });

    let weak = ui.as_weak();
    let mut minimized = false;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let now_minimized = !ui.window().is_visible() || ui.window().is_minimized();
        if now_minimized != minimized {
            minimized = now_minimized;
            if minimized { minimize(&ui, false); } else { restore(&ui); }
        }
        let active = active.borrow();
        let Some(overlay) = active
            .as_ref()
            .filter(|window| window.window().is_visible())
        else {
            return;
        };
        if !settings.get_overlay_enabled() || ui.global::<Auth>().get_locked() {
            let _ = overlay.hide();
            closed(&ui);
            return;
        }
        overlay.invoke_save_location();
        publish(&ui, overlay);
    });
    timer
}

fn closed(ui: &MainWindow) {
    ui.global::<Settings>().set_overlay_auto_opened(false);
    ui.global::<Settings>().set_overlay_open(false);
    if !ui.window().is_visible() { let _ = ui.show(); }
}

pub(super) fn create(ui: &MainWindow) -> Result<OverlayWindow, slint::PlatformError> {
    use slint::winit_030::WinitWindowAccessor;

    let overlay = OverlayWindow::new()?;
    overlay.global::<Language>().on_translate(|i, source, _| {
        crate::locale::lookup(i as usize, &source).into()
    });
    let settings = overlay.global::<Settings>();
    settings.set_macos(cfg!(target_os = "macos"));
    let main = ui.as_weak();
    settings.on_find_shortcut(move |scope, key, modifiers| {
        let Some(ui) = main.upgrade().filter(unlocked) else {
            return ShortcutAction::None;
        };
        ui.global::<Settings>().invoke_find_shortcut(scope, key, modifiers)
    });
    let main = ui.as_weak();
    let weak = overlay.as_weak();
    overlay.on_close_overlay(move || {
        if let Some(overlay) = weak.upgrade() {
            overlay.invoke_save_location();
            let _ = overlay.hide();
        }
        if let Some(ui) = main.upgrade() {
            closed(&ui);
        }
    });
    let main = ui.as_weak();
    let weak = overlay.as_weak();
    overlay.window().on_close_requested(move || {
        if let Some(window) = weak.upgrade() { window.invoke_save_location(); }
        if let Some(ui) = main.upgrade() {
            closed(&ui);
        }
        slint::CloseRequestResponse::HideWindow
    });
    let main = ui.as_weak();
    overlay.on_restore_main(move || {
        if let Some(ui) = main.upgrade() {
            ui.window().set_minimized(false);
            let _ = ui.show();
            ui.window().with_winit_window(|window| {
                window.set_minimized(false);
                window.focus_window();
            });
            if ui.global::<Settings>().get_overlay_open() {
                ui.global::<Settings>().invoke_show_overlay();
            }
        }
    });
    let weak = overlay.as_weak();
    overlay.on_drag_overlay(move || {
        if let Some(overlay) = weak.upgrade() {
            overlay.set_moved_by_user(true);
            overlay.window().with_winit_window(|window| { let _ = window.drag_window(); });
        }
    });
    let main = ui.as_weak();
    overlay.on_previous(move || {
        if let Some(ui) = main.upgrade().filter(unlocked) {
            ui.global::<App>().invoke_prev_track();
        }
    });
    let main = ui.as_weak();
    overlay.on_play_pause(move || {
        if let Some(ui) = main.upgrade().filter(unlocked) {
            ui.global::<App>().invoke_play_pause();
        }
    });
    let main = ui.as_weak();
    overlay.on_next(move || {
        if let Some(ui) = main.upgrade().filter(unlocked) {
            ui.global::<App>().invoke_next_track();
        }
    });
    let main = ui.as_weak();
    overlay.on_seek(move |progress| {
        if let Some(ui) = main.upgrade().filter(unlocked) {
            ui.global::<App>().invoke_seek(progress);
        }
    });
    let main = ui.as_weak();
    overlay.on_volume_key(move |raise| {
        if let Some(ui) = main.upgrade().filter(unlocked) {
            let app = ui.global::<App>();
            let step = ui.global::<Settings>().get_volume_step() as f32;
            let signed_step = if raise { step } else { -step };
            let value =
                ((app.get_volume().sqrt() * 100.0).round() + signed_step).clamp(0.0, 100.0) / 100.0;
            app.invoke_set_volume(value * value);
        }
    });
    let main = ui.as_weak();
    overlay.on_like(move || {
        if let Some(ui) = main.upgrade().filter(unlocked) {
            let app = ui.global::<App>();
            app.invoke_toggle_like(app.get_now_index());
        }
    });
    Ok(overlay)
}

fn unlocked(ui: &MainWindow) -> bool {
    !ui.global::<Auth>().get_locked() && ui.global::<Settings>().get_overlay_enabled()
}

fn publish(ui: &MainWindow, overlay: &OverlayWindow) {
    let app = ui.global::<App>();
    let settings = ui.global::<Settings>();
    overlay.global::<Language>().set_selected(ui.global::<Language>().get_selected());
    overlay.set_topmost(settings.get_overlay_topmost());
    overlay.set_track_title(app.get_now_title());
    overlay.set_artist(app.get_now_artists());
    overlay.set_track_origin(app.get_now_origin());
    overlay.set_playing(app.get_playing());
    overlay.set_progress(app.get_progress());
    overlay.set_duration_seconds(app.get_duration_seconds());
    overlay.set_volume_repeats(settings.get_volume_repeats());
    overlay.set_can_seek(app.get_duration_seconds() > 0.0);
    let index = app.get_now_index();
    overlay.set_liked(app.get_now_liked());
    overlay.set_can_like(index >= 0 && app.get_likes_ready() && !ui.global::<Auth>().get_busy());
    let slot = usize::try_from(index)
        .ok()
        .and_then(|index| app.get_track_cover_slots().row_data(index))
        .unwrap_or(0);
    overlay.set_artwork(if slot > 0 {
        let epoch = app
            .get_cover_epochs()
            .row_data(slot as usize)
            .unwrap_or_default();
        app.invoke_cover_for(slot, 36.0, 7.0, false, epoch, app.get_cover_retry_epoch())
    } else {
        slint::Image::default()
    });
}

fn travel(monitor: &MonitorHandle, size: slint::PhysicalSize) -> [u32; 2] {
    let screen = monitor.size();
    [screen.width.saturating_sub(size.width), screen.height.saturating_sub(size.height)]
}

fn fraction(delta: i32, span: u32) -> u32 {
    ((delta.max(0) as u64 * 1_000_000 + span as u64 / 2) / span.max(1) as u64).min(1_000_000) as u32
}

fn location(overlay: &OverlayWindow) -> Option<OverlayLocation> {
    overlay.window().with_winit_window(|window| {
        let pos = window.outer_position().ok()?;
        let monitor = window.current_monitor()?;
        let origin = monitor.position();
        let [x, y] = travel(&monitor, overlay.window().size());
        Some(OverlayLocation {
            monitor: monitor.name(),
            origin: [origin.x, origin.y],
            offset: [fraction(pos.x - origin.x, x), fraction(pos.y - origin.y, y)],
        })
    }).flatten()
}

fn offsets([x, y]: [u32; 2], margin: u32, edge: i32, saved: Option<[u32; 2]>) -> [u32; 2] {
    if let Some([a, b]) = saved {
        let restore = |span: u32, f: u32| ((span as u64 * f.min(1_000_000) as u64 + 500_000) / 1_000_000) as u32;
        return [restore(x, a), restore(y, b)];
    }
    let inset = margin.min(x / 2);
    [match edge { 0 => inset, 2 => x - inset, _ => x / 2 }, margin.min(y)]
}

fn place(ui: &MainWindow, overlay: &OverlayWindow, saved: Option<&OverlayLocation>) {
    overlay.set_moved_by_user(false);
    // The main window can be hidden on minimize. Enumerate from the overlay.
    let current = ui.window().with_winit_window(|w| w.current_monitor()).flatten();
    let Some((monitor, offset)) = overlay.window().with_winit_window(|w| {
        if let Some(saved) = saved
            && let Some(monitor) = w.available_monitors().filter(|m| m.name() == saved.monitor)
                .max_by_key(|m| [m.position().x, m.position().y] == saved.origin)
        {
            return Some((monitor, Some(saved.offset)));
        }
        Some((current.or_else(|| w.primary_monitor()).or_else(|| w.current_monitor())?, None))
    }).flatten() else { return };
    let margin = (24.0 * monitor.scale_factor()).round() as u32;
    let edge = ui.global::<Settings>().get_overlay_position();
    let [x, y] = offsets(travel(&monitor, overlay.window().size()), margin, edge, offset);
    let origin = monitor.position();
    overlay.window().set_position(slint::PhysicalPosition::new(origin.x + x as i32, origin.y + y as i32));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_edges_and_small_displays() {
        assert_eq!(offsets([1540, 1016], 24, 0, None), [24, 24]);
        assert_eq!(offsets([1540, 1016], 24, 1, None), [770, 24]);
        assert_eq!(offsets([1540, 1016], 24, 2, None), [1516, 24]);
        assert_eq!(offsets([0, 8], 36, 2, None), [0, 8]);
    }

    #[test]
    fn remember_drag_and_clamp_on_resize() {
        let saved = Some([fraction(791, 1540), fraction(900, 1016)]);
        assert_eq!(offsets([1540, 1016], 24, 1, saved), [791, 900]);
        assert_eq!(offsets([770, 508], 12, 1, saved)[1], 450);
        assert_eq!(offsets([40, 50], 24, 1, Some([fraction(-1, 100), u32::MAX])), [0, 50]);
    }
}
