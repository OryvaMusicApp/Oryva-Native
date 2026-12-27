use crate::{App, Auth, Language, MainWindow, Settings, locale};
use slint::{ComponentHandle, Timer, TimerMode, winit_030::WinitWindowAccessor};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Open,
    Previous,
    Toggle,
    Next,
    Quit,
}

const MENU: [(Action, &str); 5] = [
    (Action::Open, "Open"),
    (Action::Previous, "Previous track"),
    (Action::Toggle, "Play / Pause"),
    (Action::Next, "Next track"),
    (Action::Quit, "Quit Oryva"),
];

fn dispatch(ui: &MainWindow, action: Action) {
    let app = ui.global::<App>();
    match action {
        Action::Open => {
            if ui.show().is_ok() {
                ui.window().with_winit_window(|w| {
                    w.set_minimized(false);
                    w.focus_window();
                });
            }
        }
        Action::Quit => {
            let _ = slint::quit_event_loop();
        }
        _ if ui.global::<Auth>().get_locked() => {}
        Action::Previous => app.invoke_prev_track(),
        Action::Toggle => app.invoke_play_pause(),
        Action::Next => app.invoke_next_track(),
    }
}

fn icon() -> Vec<u8> {
    image::load_from_memory(include_bytes!("../ui/icons/oryva.png"))
        .expect("bundled Oryva icon")
        .resize_exact(32, 32, image::imageops::FilterType::Lanczos3)
        .into_rgba8()
        .into_raw()
}

pub(super) fn install(ui: &MainWindow) -> Timer {
    install_with(
        ui,
        platform::start(ui.global::<Language>().get_selected() as usize),
    )
}

pub(super) fn install_with(
    ui: &MainWindow,
    mut poll: impl FnMut(&MainWindow, usize) -> bool + 'static,
) -> Timer {
    let settings = ui.global::<Settings>();
    let weak = ui.as_weak();
    settings.on_close_main_window(move || {
        let Some(ui) = weak.upgrade() else {
            return false;
        };
        let settings = ui.global::<Settings>();
        if settings.get_overlay_open() {
            settings.invoke_show_overlay();
        }
        if settings.get_close_to_tray() && settings.get_tray_available() {
            let _ = ui.hide();
        } else {
            dispatch(&ui, Action::Quit);
        }
        true
    });
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<Settings>().invoke_close_main_window();
        }
        slint::CloseRequestResponse::KeepWindowShown
    });

    let weak = ui.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
        let Some(ui) = weak.upgrade() else { return };
        let available = poll(&ui, ui.global::<Language>().get_selected() as usize);
        let settings = ui.global::<Settings>();
        if settings.get_tray_available() != available {
            settings.set_tray_available(available);
            // A panel restart must not strand a hidden player.
            if !available && !ui.window().is_visible() {
                dispatch(&ui, Action::Open);
            }
        }
    });
    timer
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use ksni::{blocking::TrayMethods, menu::StandardItem};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct Item {
        language: usize,
        icon: ksni::Icon,
        events: mpsc::Sender<Action>,
        online: Arc<AtomicBool>,
    }

    impl ksni::Tray for Item {
        fn id(&self) -> String {
            "oryva-native".into()
        }
        fn title(&self) -> String {
            "Oryva".into()
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![self.icon.clone()]
        }
        fn activate(&mut self, _: i32, _: i32, _: Option<String>) {
            let _ = self.events.send(Action::Open);
        }
        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            MENU.into_iter()
                .map(|(action, key)| {
                    StandardItem {
                        label: locale::lookup(self.language, key).into(),
                        activate: Box::new(move |item: &mut Self, _| {
                            let _ = item.events.send(action);
                        }),
                        ..Default::default()
                    }
                    .into()
                })
                .collect()
        }
        fn tray_unavailable(&self, _: ksni::Error) -> bool {
            self.online.store(false, Ordering::Release);
            true
        }
        fn tray_available(&self) {
            self.online.store(true, Ordering::Release);
        }
    }

    pub(super) fn start(mut language: usize) -> impl FnMut(&MainWindow, usize) -> bool {
        let (events, rx) = mpsc::channel();
        let (send, ready) = mpsc::channel();
        let online = Arc::new(AtomicBool::new(true));
        let status = online.clone();
        // D-Bus registration can block while a desktop session starts.
        std::thread::spawn(move || {
            let mut data = icon();
            for rgba in data.chunks_exact_mut(4) {
                rgba.rotate_right(1);
            }
            let icon = ksni::Icon {
                width: 32,
                height: 32,
                data,
            };
            if let Ok(handle) = (Item {
                language,
                icon,
                events,
                online: status,
            })
            .spawn()
            {
                let _ = send.send(handle);
            }
        });
        let mut handle = None;
        move |ui, selected| {
            if handle.is_none() {
                handle = ready.try_recv().ok();
            }
            let Some(handle) = &handle else { return false };
            for action in rx.try_iter() {
                dispatch(ui, action);
            }
            if language != selected {
                language = selected;
                handle.update(|item| item.language = selected);
            }
            online.load(Ordering::Acquire) && !handle.is_stopped()
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem},
    };

    fn create(language: usize) -> Result<(TrayIcon, Vec<MenuItem>), Box<dyn std::error::Error>> {
        let menu = Menu::new();
        let mut items = Vec::new();
        for (_, key) in MENU {
            let item = MenuItem::new(locale::lookup(language, key), true, None);
            menu.append(&item)?;
            items.push(item);
        }
        let tray = TrayIconBuilder::new()
            .with_tooltip("Oryva")
            .with_icon(Icon::from_rgba(icon(), 32, 32)?)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;
        Ok((tray, items))
    }

    pub(super) fn start(mut language: usize) -> impl FnMut(&MainWindow, usize) -> bool {
        let tray = create(language).ok();
        move |ui, selected| {
            let Some((_icon, items)) = &tray else {
                return false;
            };
            if language != selected {
                language = selected;
                for (item, (_, key)) in items.iter().zip(MENU) {
                    item.set_text(locale::lookup(language, key));
                }
            }
            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                if matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                ) {
                    dispatch(ui, Action::Open);
                }
            }
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if let Some(index) = items.iter().position(|item| item.id() == &event.id) {
                    dispatch(ui, MENU[index].0);
                }
            }
            true
        }
    }
}
