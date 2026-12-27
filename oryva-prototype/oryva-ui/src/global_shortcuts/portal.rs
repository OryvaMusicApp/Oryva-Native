//! One private bus connection per registration. Closing it also cancels pending
//! permission requests, including when a profile is locked during a dialog.
use super::*;
use futures_lite::{StreamExt, future};
use std::sync::mpsc;
use zbus::{
    Connection, Proxy, Result,
    OwnedObjectPath, OwnedVariant as OwnedValue, Variant as Value,
};

const BUS: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const CONFLICT: &str = "Some shortcuts are unavailable. Change the key combinations.";
const DENIED: &str = "Access denied. Check app permissions.";
type Properties = HashMap<String, OwnedValue>;
type Shortcuts = Vec<(String, Properties)>;

#[derive(Clone, PartialEq)]
struct Binding {
    action: ShortcutAction,
    id: &'static str,
    title: &'static str,
    trigger: String,
}

enum Event {
    Status(&'static str),
    Bound(Shortcuts),
    Key(String, bool, Option<String>),
    Disconnected,
}

struct Session {
    _cancel: async_channel::Sender<()>,
    configure: async_channel::Sender<()>,
    events: mpsc::Receiver<Event>,
}

impl Session {
    fn start(bindings: Vec<Binding>) -> Self {
        let (tx, events) = mpsc::channel();
        let (cancel, stop) = async_channel::bounded(1);
        let (configure, requests) = async_channel::bounded(1);
        std::thread::spawn(move || {
            zbus::block_on(async {
                let run = async {
                    let bus = Connection::session().await?;
                    let cancelled = async {
                        let _ = stop.recv().await;
                        Ok(())
                    };
                    let result =
                        future::or(cancelled, listen(&bus, &bindings, &tx, requests)).await;
                    let _ = bus.close().await;
                    result
                };
                if let Err(error) = run.await {
                    let status = match &error {
                        zbus::Error::Failure(s) if s == "Cancelled" => "Cancelled",
                        zbus::Error::MethodError(name, ..)
                            if name.ends_with("NotAllowed") || name.ends_with("AccessDenied") =>
                        {
                            DENIED
                        }
                        _ => "Shortcut unavailable",
                    };
                    eprintln!("GlobalShortcuts: {error}");
                    let _ = tx.send(Event::Status(status));
                }
            });
        });
        Self {
            _cancel: cancel,
            configure,
            events,
        }
    }
}

// Subscribe before sending the request: the response may precede the method reply.
async fn request<B: serde::Serialize + zbus::DynamicType>(
    proxy: &Proxy<'_>,
    token: &str,
    method: &str,
    body: &B,
) -> Result<Properties> {
    let bus = proxy.connection();
    let sender = bus.unique_name().unwrap().as_str()[1..].replace('.', "_");
    let path = format!("{PATH}/request/{sender}/{token}");
    let request = Proxy::new(bus, BUS, path.as_str(), "org.freedesktop.portal.Request").await?;
    let mut replies = request.receive_signal("Response").await?;
    let handle: OwnedObjectPath = proxy.call(method, body).await?;
    if handle.as_str() != path {
        return Err(zbus::Error::Failure("Unexpected request handle".into()));
    }
    let response = replies
        .next()
        .await
        .ok_or_else(|| zbus::Error::Failure("Request closed".into()))?;
    let (code, results): (u32, Properties) = response.body().deserialize()?;
    match code {
        0 => Ok(results),
        1 => Err(zbus::Error::Failure("Cancelled".into())),
        _ => Err(zbus::Error::Failure("Portal rejected request".into())),
    }
}

fn options(token: &str) -> HashMap<&str, Value<'_>> {
    HashMap::from([("handle_token", Value::from(token))])
}

fn shortcuts(mut results: Properties) -> Result<Shortcuts> {
    results
        .remove("shortcuts")
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| zbus::Error::Failure("Invalid shortcut list".into()))
}

async fn listen(
    bus: &Connection,
    bindings: &[Binding],
    tx: &mpsc::Sender<Event>,
    configure: async_channel::Receiver<()>,
) -> Result<()> {
    // Let unsandboxed launches be identified by the installed desktop file.
    // Register must be the first call, before even reading portal properties.
    // Older portals and sandboxed clients use automatic identification.
    let _ = bus
        .call_method(
            Some(BUS),
            PATH,
            Some("org.freedesktop.host.portal.Registry"),
            "Register",
            &("oryva-native", Properties::new()),
        )
        .await;
    let proxy = Proxy::new(bus, BUS, PATH, INTERFACE).await?;
    if proxy.get_property::<u32>("version").await? < 2 {
        return Err(zbus::Error::Failure("GlobalShortcuts v2 required".into()));
    }
    let mut owner = proxy.receive_owner_changed().await?;
    let disconnected = async {
        owner.next().await;
        let _ = tx.send(Event::Disconnected);
        Ok(())
    };
    let session = async {
        let mut opts = options("create");
        opts.insert("session_handle_token", Value::from("oryva"));
        let mut result = request(&proxy, "create", "CreateSession", &(opts,)).await?;
        let path = result
            .remove("session_handle")
            .and_then(|v| String::try_from(v).ok())
            .ok_or_else(|| zbus::Error::Failure("Missing session handle".into()))?;
        let handle = OwnedObjectPath::try_from(path)?;
        let session =
            Proxy::new(bus, BUS, handle.clone(), "org.freedesktop.portal.Session").await?;
        let mut closed = session.receive_signal("Closed").await?;
        let ended = async {
            closed.next().await;
            let _ = tx.send(Event::Disconnected);
            Ok(())
        };
        let active = async {
            let mut signals = proxy.receive_all_signals().await?;
            // List describes the previous session. Bind once per new session,
            // even when all IDs are known: only Bind activates those IDs.
            let previous = shortcuts(
                request(&proxy, "list", "ListShortcuts", &(&handle, options("list"))).await?,
            )?;
            let requested: Vec<_> = bindings
                .iter()
                .map(|b| {
                    (
                        b.id,
                        HashMap::from([
                            ("description", Value::from(b.title)),
                            ("preferred_trigger", Value::from(b.trigger.as_str())),
                        ]),
                    )
                })
                .collect();
            if bindings
                .iter()
                .any(|b| !previous.iter().any(|(id, _)| id == b.id))
            {
                let _ = tx.send(Event::Status("Allow shortcuts in the system dialog."));
            }
            let result = request(
                &proxy,
                "bind",
                "BindShortcuts",
                &(&handle, requested, "", options("bind")),
            )
            .await?;
            let _ = tx.send(Event::Bound(shortcuts(result)?));
            loop {
                let next = future::or(async { Some(signals.next().await) }, async {
                    let _ = configure.recv().await;
                    None
                })
                .await;
                let Some(message) = next else {
                    if let Err(e) = proxy
                        .call::<_, _, ()>("ConfigureShortcuts", &(&handle, "", Properties::new()))
                        .await
                    {
                        eprintln!("ConfigureShortcuts: {e}");
                        let _ = tx.send(Event::Status("Shortcut unavailable"));
                    }
                    continue;
                };
                let Some(message) = message else {
                    let _ = tx.send(Event::Disconnected);
                    break;
                };
                let header = message.header();
                match header.member().map(|m| m.as_str()) {
                    Some("ShortcutsChanged") => {
                        let (session, list): (OwnedObjectPath, Shortcuts) =
                            message.body().deserialize()?;
                        if session == handle {
                            let _ = tx.send(Event::Bound(list));
                        }
                    }
                    Some(name @ ("Activated" | "Deactivated")) => {
                        let (session, id, _, mut opts): (OwnedObjectPath, String, u64, Properties) =
                            message.body().deserialize()?;
                        if session == handle {
                            let token = opts
                                .remove("activation_token")
                                .and_then(|t| t.try_into().ok());
                            let _ = tx.send(Event::Key(id, name == "Activated", token));
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        };
        future::or(ended, active).await
    };
    future::or(disconnected, session).await
}

// winit's focus_window is a no-op on Wayland. Redeem the compositor's
// one-use activation token on the existing Slint surface.
pub(super) fn activate_window(ui: &MainWindow, token: String) {
    use slint::winit_030::{WinitWindowAccessor, winit::raw_window_handle::*};
    use wayland_client::{
        Connection, Dispatch, Proxy, QueueHandle,
        backend::{Backend, ObjectId},
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_registry, wl_surface::WlSurface},
    };
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;
    struct Activation;
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Activation {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    wayland_client::delegate_noop!(Activation: ignore XdgActivationV1);
    ui.window().with_winit_window(|window| {
        let Ok(display) = window.display_handle() else {
            return;
        };
        let Ok(surface) = window.window_handle() else {
            return;
        };
        let (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) =
            (display.as_raw(), surface.as_raw())
        else {
            return;
        };
        // SAFETY: both handles are borrowed from this live winit window.
        // The foreign backend and all proxies are dropped before returning.
        let conn = Connection::from_backend(unsafe {
            Backend::from_foreign_display(d.display.as_ptr().cast())
        });
        let Ok(id) =
            (unsafe { ObjectId::from_ptr(WlSurface::interface(), w.surface.as_ptr().cast()) })
        else {
            return;
        };
        let Ok(surface) = WlSurface::from_id(&conn, id) else {
            return;
        };
        let Ok((globals, queue)) = registry_queue_init::<Activation>(&conn) else {
            return;
        };
        if let Ok(activation) = globals.bind::<XdgActivationV1, _, _>(&queue.handle(), 1..=1, ()) {
            activation.activate(token, &surface);
            activation.destroy();
            let _ = conn.flush();
        }
    });
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) -> Timer {
    let settings = ui.global::<Settings>();
    settings.set_global_available(true);
    settings.set_global_status("Disabled".into());
    let session = Rc::new(RefCell::new(None::<Session>));
    let control = session.clone();
    settings.on_configure_portal(move || {
        if let Some(s) = control.borrow().as_ref() {
            let _ = s.configure.try_send(());
        }
    });
    let weak = ui.as_weak();
    let mut desired = Vec::new();
    let mut registered = HashMap::new();
    let mut held = HashMap::new();
    let mut retry = None;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        let enabled = settings.get_global_enabled()
            && !ui.global::<Auth>().get_locked()
            && settings.get_recording() == ShortcutAction::None;
        let wanted = if enabled {
            let state = state.borrow();
            crate::settings::portal_shortcuts(
                &state.desktop.player.preferences,
                settings.get_shortcut_language() as usize,
            )
            .filter_map(|(action, id, title, key)| {
                Some(Binding {
                    action,
                    id,
                    title,
                    trigger: accelerator(&key, true)?,
                })
            })
            .collect()
        } else {
            Vec::new()
        };
        if desired != wanted || retry.is_some_and(|t| Instant::now() >= t) {
            retry = None;
            desired = wanted;
            *session.borrow_mut() = None;
            held.clear();
            registered.clear();
            settings.set_global_failed(Default::default());
            settings.set_portal_keys(Default::default());
            settings.set_portal_configurable(false);
            settings.set_global_status(
                if desired.is_empty() {
                    "Disabled"
                } else {
                    "Checking…"
                }
                .into(),
            );
            settings.invoke_refresh_shortcuts();
            if !desired.is_empty() {
                *session.borrow_mut() = Some(Session::start(desired.clone()));
            }
        }
        let session = session.borrow();
        let Some(s) = session.as_ref() else { return };
        for event in s.events.try_iter().take(128) {
            match event {
                Event::Status(label) => {
                    held.clear();
                    settings.set_global_status(label.into());
                }
                Event::Disconnected => {
                    held.clear();
                    settings.set_portal_configurable(false);
                    settings.set_global_status("Shortcut unavailable".into());
                    retry = Some(Instant::now() + Duration::from_secs(2));
                }
                Event::Bound(list) => {
                    held.clear();
                    registered.clear();
                    let mut keys = Vec::new();
                    let mut failed = Vec::new();
                    for b in &desired {
                        let label = list
                            .iter()
                            .find(|(id, _)| id == b.id)
                            .and_then(|(_, props)| props.get("trigger_description"))
                            .and_then(|v| <&str>::try_from(v).ok())
                            .filter(|s| !s.trim().is_empty());
                        if let Some(label) = label {
                            registered.insert(b.id, b.action);
                            keys.push((b.action, label.into()));
                        } else {
                            failed.push(b.action);
                        }
                    }
                    settings.set_global_status(
                        if failed.is_empty() { "Ready" } else { CONFLICT }.into(),
                    );
                    settings.set_portal_configurable(true);
                    settings.set_portal_keys(slint::ModelRc::new(slint::VecModel::from(keys)));
                    settings.set_global_failed(slint::ModelRc::new(slint::VecModel::from(failed)));
                    settings.invoke_refresh_shortcuts();
                }
                Event::Key(id, true, token) => {
                    if let Some(&action) = registered.get(id.as_str())
                        && !held.contains_key(&id)
                    {
                        held.insert(id, (action, Instant::now()));
                        dispatch(&ui, action, token);
                    }
                }
                Event::Key(id, false, _) => {
                    held.remove(&id);
                }
            }
        }
        repeat_volume(&ui, held.values());
    });
    timer
}
