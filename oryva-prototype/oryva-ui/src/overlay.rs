use std::{cell::RefCell, rc::Rc, time::Duration};

use slint::{ComponentHandle, Model, Timer, TimerMode};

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

pub(super) fn install(ui: &MainWindow) -> Timer {
    let active = Rc::new(RefCell::new(None::<OverlayWindow>));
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
                let _ = window.hide();
                closed(&ui);
                return;
            }
            if !settings.get_overlay_enabled() || ui.global::<Auth>().get_locked() {
                return;
            }
            let result = (|| {
                if active.is_none() {
                    *active = Some(create(&ui)?);
                }
                let overlay = active.as_ref().expect("overlay was created");
                publish(&ui, overlay);
                overlay.show()?;
                overlay.invoke_activate();
                place(&ui, overlay);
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
    let mut placed = None;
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
            placed = None;
            return;
        };
        if !settings.get_overlay_enabled() || ui.global::<Auth>().get_locked() {
            let _ = overlay.hide();
            closed(&ui);
            return;
        }
        let position = settings.get_overlay_position();
        if placed
            .replace(position)
            .is_some_and(|previous| previous != position)
        {
            place(&ui, overlay);
        }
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
            let _ = overlay.hide();
        }
        if let Some(ui) = main.upgrade() {
            closed(&ui);
        }
    });
    let main = ui.as_weak();
    overlay.window().on_close_requested(move || {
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
            overlay.window().with_winit_window(|window| {
                let _ = window.drag_window();
            });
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

fn place(ui: &MainWindow, overlay: &OverlayWindow) {
    use slint::winit_030::WinitWindowAccessor;
    let Some(monitor) = ui
        .window()
        .with_winit_window(|window| window.current_monitor())
        .flatten()
    else {
        return;
    };
    let scale = monitor.scale_factor();
    let margin = (24.0 * scale).round() as i32;
    let available = (monitor.size().width as i32 - overlay.window().size().width as i32).max(0);
    let offset = match ui.global::<Settings>().get_overlay_position() {
        0 => margin.min(available),
        2 => (available - margin).max(0),
        _ => available / 2,
    };
    overlay.window().set_position(slint::PhysicalPosition::new(
        monitor.position().x + offset,
        monitor.position().y + margin,
    ));
}
