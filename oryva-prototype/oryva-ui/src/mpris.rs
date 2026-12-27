//! Linux desktop media controls. Only publish decoded artwork, never provider
//! URLs, account identifiers, or paths to the user's original files.
use crate::{App, Auth, CoverKey, MainWindow, State};
use slint::{ComponentHandle, Model, Timer, TimerMode};
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use zbus::{
    block_on, connection::Builder, ObjectPath, Variant as Value,
};

const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const NAME: &str = "org.mpris.MediaPlayer2.oryva_native";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Command {
    Raise,
    Play,
    Pause,
    Toggle,
    Previous,
    Next,
}

struct Identity(mpsc::SyncSender<Command>);

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Identity {
    fn raise(&self) {
        let _ = self.0.try_send(Command::Raise);
    }
    #[zbus(property)]
    fn identity(&self) -> &str {
        "Oryva"
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "oryva-native"
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec![]
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        vec![]
    }
}

#[derive(Clone, Default, PartialEq)]
struct Song {
    serial: u64,
    title: String,
    artists: Vec<String>,
    playing: bool,
    art: Option<String>,
}

impl Song {
    fn status(&self) -> &'static str {
        if self.playing { "Playing" } else { "Paused" }
    }

    fn metadata(&self) -> HashMap<&'static str, Value<'static>> {
        let path = ObjectPath::try_from(format!("/app/oryva/track/{}", self.serial)).unwrap();
        let mut fields = HashMap::from([
            ("mpris:trackid", Value::new(path)),
            ("xesam:title", Value::new(self.title.clone())),
            ("xesam:artist", Value::new(self.artists.clone())),
        ]);
        if let Some(art) = &self.art {
            fields.insert("mpris:artUrl", Value::new(art.clone()));
        }
        fields
    }
}

struct Player {
    song: Arc<Mutex<Song>>,
    commands: mpsc::SyncSender<Command>,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn play(&self) {
        let _ = self.commands.try_send(Command::Play);
    }
    fn pause(&self) {
        let _ = self.commands.try_send(Command::Pause);
    }
    fn stop(&self) {
        self.pause();
    }
    fn play_pause(&self) {
        let _ = self.commands.try_send(Command::Toggle);
    }
    fn next(&self) {
        let _ = self.commands.try_send(Command::Next);
    }
    fn previous(&self) {
        let _ = self.commands.try_send(Command::Previous);
    }
    #[zbus(property)]
    fn playback_status(&self) -> &str {
        self.song.lock().unwrap().status()
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<&'static str, Value<'static>> {
        self.song.lock().unwrap().metadata()
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        false
    }
}

struct Update {
    song: Song,
    pixels: Option<Vec<u8>>,
}

fn serve(
    rx: mpsc::Receiver<Update>,
    commands: mpsc::SyncSender<Command>,
    ready: impl FnOnce(),
) -> zbus::Result<()> {
    let first = match rx.recv() {
        Ok(update) => update,
        Err(_) => return Ok(()),
    };
    let song = Arc::new(Mutex::new(first.song.clone()));
    let bus = block_on(Builder::session()
        .serve_at(PATH, Identity(commands.clone()))
        .serve_at(
            PATH,
            Player {
                song: song.clone(),
                commands,
            },
        )
        .name(NAME)
        .build())?;
    let mut image: Option<tempfile::NamedTempFile> = None;
    let mut ready = Some(ready);
    for mut update in std::iter::once(first).chain(rx) {
        if update.song.serial != song.lock().unwrap().serial {
            image = None;
        }
        if let Some(bytes) = update.pixels
            && bytes.len() == 128 * 128 * 4
            && let Ok(file) = tempfile::Builder::new().suffix(".png").tempfile()
            && image::save_buffer(file.path(), &bytes, 128, 128, image::ColorType::Rgba8).is_ok()
        {
            image = Some(file);
        }
        update.song.art = image
            .as_ref()
            .and_then(|f| url::Url::from_file_path(f.path()).ok())
            .map(String::from);
        let metadata = update.song.metadata();
        let status = update.song.status();
        *song.lock().unwrap() = update.song;
        let changed = HashMap::from([
            ("Metadata", Value::new(metadata)),
            ("PlaybackStatus", Value::new(status)),
        ]);
        block_on(bus.emit_signal(
            None::<&str>,
            PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(PLAYER, changed, Vec::<String>::new()),
        ))?;
        if let Some(notify) = ready.take() {
            notify();
        }
    }
    Ok(())
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut session = None;
    let mut previous = Song::default();
    let mut identity: Option<(Option<String>, i32, slint::SharedString, i32)> = None;
    let mut sent_art = false;
    let mut retry = std::time::Instant::now();
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let index = app.get_now_index();
        if ui.global::<Auth>().get_locked() || index < 0 || app.get_now_title().is_empty() {
            session = None;
            identity = None;
            return;
        }
        let key = {
            let state = state.borrow();
            (
                state.desktop.account_owner().map(str::to_owned),
                index,
                app.get_now_title(),
                state
                    .track_cover_slots
                    .row_data(index as usize)
                    .unwrap_or_default(),
            )
        };
        if identity.as_ref() != Some(&key) {
            if identity.as_ref().is_some_and(|old| old.0 != key.0) {
                session = None;
            }
            identity = Some(key.clone());
            previous.serial = previous.serial.wrapping_add(1);
            previous.title.clear();
            sent_art = false;
        }
        if session.is_none() {
            if !app.get_playing() || std::time::Instant::now() < retry {
                return;
            }
            let (send, rx) = mpsc::sync_channel(2);
            let (commands, events) = mpsc::sync_channel(16);
            let _ = std::thread::Builder::new()
                .name("oryva-mpris".into())
                .spawn(move || {
                    let _ = serve(rx, commands, || {});
                });
            session = Some((send, events));
            previous.title.clear();
            sent_art = false;
        }
        let (send, events) = session.as_ref().unwrap();
        if let Ok(command) = events.try_recv() {
            match command {
                Command::Raise => {
                    use slint::winit_030::WinitWindowAccessor;
                    let _ = ui.show();
                    ui.window().with_winit_window(|w| {
                        w.set_minimized(false);
                        w.focus_window();
                    });
                }
                Command::Next => app.invoke_next_track(),
                Command::Previous => app.invoke_prev_track(),
                Command::Toggle => app.invoke_play_pause(),
                Command::Play if !app.get_playing() && !app.get_player_loading() => {
                    app.invoke_play_pause()
                }
                Command::Pause if app.get_playing() || app.get_player_loading() => {
                    app.invoke_play_pause()
                }
                _ => {}
            }
            return;
        }
        let mut state = state.borrow_mut();
        let mut artists: Vec<_> = app
            .get_now_credits()
            .iter()
            .map(|c| c.title.to_string())
            .collect();
        if artists.is_empty() {
            artists.push(app.get_now_artists().to_string());
        }
        let song = Song {
            serial: previous.serial,
            title: key.2.to_string(),
            artists,
            playing: app.get_playing(),
            art: None,
        };
        let pixels = if !sent_art && key.3 > 0 {
            let cover = CoverKey {
                cover: key.3 as usize - 1,
                size: 128,
                corner_radius: 0,
                blurred: false,
            };
            if let Some(data) = state.covers.pixels(cover) {
                Some(data.as_bytes().to_vec())
            } else {
                state.cover_image(cover);
                None
            }
        } else {
            None
        };
        if song == previous && pixels.is_none() {
            return;
        }
        let has_art = pixels.is_some();
        match send.try_send(Update {
            song: song.clone(),
            pixels,
        }) {
            Ok(()) => {
                previous = song;
                sent_art |= has_art;
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                session = None;
                retry = std::time::Instant::now() + Duration::from_secs(15);
            }
            Err(mpsc::TrySendError::Full(_)) => {}
        }
    });
    timer
}

#[test]
#[ignore = "requires an isolated dbus-run-session"]
fn desktop_card_round_trip() {
    use zbus::{Connection, Proxy, OwnedVariant};
    let (send, rx) = mpsc::sync_channel(2);
    let (commands, events) = mpsc::sync_channel(16);
    let (ready, wait) = mpsc::channel();
    let worker = std::thread::spawn(move || serve(rx, commands, || ready.send(()).unwrap()));
    send.send(Update {
        song: Song {
            serial: 1,
            title: "Test song".into(),
            artists: vec!["First".into(), "Second".into()],
            playing: true,
            art: None,
        },
        pixels: Some(vec![255; 128 * 128 * 4]),
    })
    .unwrap();
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    let bus = block_on(Connection::session()).unwrap();
    let root = block_on(Proxy::new(&bus, NAME, PATH, "org.mpris.MediaPlayer2")).unwrap();
    assert_eq!(
        block_on(root.get_property::<String>("DesktopEntry")).unwrap(),
        "oryva-native"
    );
    let player = block_on(Proxy::new(&bus, NAME, PATH, PLAYER)).unwrap();
    assert_eq!(
        block_on(player.get_property::<String>("PlaybackStatus")).unwrap(),
        "Playing"
    );
    let mut data = block_on(player
        .get_property::<HashMap<String, OwnedVariant>>("Metadata"))
        .unwrap();
    assert_eq!(
        String::try_from(data.remove("xesam:title").unwrap()).unwrap(),
        "Test song"
    );
    assert_eq!(
        Vec::<String>::try_from(data.remove("xesam:artist").unwrap()).unwrap(),
        ["First", "Second"]
    );
    let art = String::try_from(data.remove("mpris:artUrl").unwrap()).unwrap();
    let path = url::Url::parse(&art).unwrap().to_file_path().unwrap();
    assert_eq!(image::image_dimensions(&path).unwrap(), (128, 128));
    for (name, expected) in [
        ("Previous", Command::Previous),
        ("PlayPause", Command::Toggle),
        ("Next", Command::Next),
    ] {
        block_on(player.call_method(name, &())).unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            expected
        );
    }
    drop(send);
    worker.join().unwrap().unwrap();
    assert!(!path.exists());
}
