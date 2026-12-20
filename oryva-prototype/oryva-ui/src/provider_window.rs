//! Short-lived native login window. Tao/GTK and Slint each need their own main
//! thread and event loop. Only the parent has access to the Oryva account worker.
use crate::imports::Action;
use oryva_platform::integrations::{Access, ProviderProfile, yandex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, IsTerminal, Read, Write},
    process::{Command, Stdio},
    sync::{Weak, mpsc},
    time::{Duration, Instant},
};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    platform::run_return::EventLoopExtRunReturn,
    window::WindowBuilder,
};
use url::Url;
use wry::{WebContext, WebView, WebViewBuilder};
use zeroize::Zeroizing;

mod collection;
use collection::{SpotifyCollection, valid_spotify_page};

const SPOTIFY: &str = "https://open.spotify.com/";
const LOGIN: &str = "https://accounts.spotify.com/login?continue=https%3A%2F%2Fopen.spotify.com%2F";
const FAILED: &str = "Could not update your Spotify sign-in. Try again.";

#[derive(Serialize, Deserialize)]
enum Request {
    Yandex,
    Spotify {
        partition: [u8; 32],
        action: Action,
        page: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Cancelled,
    Yandex(String),
    Spotify(Option<Identity>),
    Tracks(String, Vec<(String, String)>),
}

#[derive(Default, Deserialize, Serialize)]
struct Identity {
    name: String,
    avatar: Option<String>,
    subtitle: String,
}

pub fn yandex_login(alive: &Weak<()>) -> Result<Option<Access>, &'static str> {
    const ERROR: &str = "Could not sign in to Yandex. Try again.";
    match launch(Request::Yandex, alive).map_err(|_| ERROR)? {
        Reply::Cancelled => Ok(None),
        Reply::Yandex(token) => yandex::access(Zeroizing::new(token)).map(Some).ok_or(ERROR),
        _ => Err(ERROR),
    }
}

pub fn spotify(
    owner: &str,
    action: Action,
    alive: &Weak<()>,
) -> Result<Option<ProviderProfile>, &'static str> {
    let partition = Sha256::digest(owner.as_bytes()).into();
    match launch(
        Request::Spotify {
            partition,
            action,
            page: None,
        },
        alive,
    )
    .map_err(|_| FAILED)?
    {
        Reply::Spotify(profile) => Ok(profile.map(|p| ProviderProfile {
            name: p.name,
            avatar: p.avatar,
            subtitle: p.subtitle,
        })),
        Reply::Cancelled => Ok(None),
        _ => Err(FAILED),
    }
}

pub fn spotify_tracks(
    owner: &str,
    page: String,
    alive: &Weak<()>,
) -> Result<(String, Vec<(String, String)>), &'static str> {
    let partition = Sha256::digest(owner.as_bytes()).into();
    let request = Request::Spotify {
        partition,
        action: Action::Check,
        page: Some(page),
    };
    match launch(request, alive) {
        Ok(Reply::Tracks(title, tracks)) if !tracks.is_empty() => Ok((title, tracks)),
        Ok(Reply::Spotify(None)) => Err("Sign in to Spotify"),
        _ => Err("Failed to import playlist"),
    }
}

fn launch(request: Request, alive: &Weak<()>) -> std::io::Result<Reply> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--provider-window")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut operation = || {
        let input = child.stdin.as_mut().unwrap();
        serde_json::to_writer(&mut *input, &request)?;
        input.write_all(b"\n")?;
        // A collection is larger than an OS pipe. Drain while the child writes.
        let stdout = child.stdout.take().unwrap();
        let reader = std::thread::Builder::new()
            .name("oryva-provider-reply".into())
            .spawn(move || {
                let mut bytes = Zeroizing::new(Vec::new());
                stdout.take(16 * 1024 * 1024).read_to_end(&mut bytes)?;
                Ok::<_, std::io::Error>(bytes)
            })?;
        let deadline = Instant::now()
            + Duration::from_secs(match request {
                Request::Spotify { page: Some(_), .. } => 600,
                Request::Spotify {
                    action: Action::Check | Action::Disconnect,
                    ..
                } => 25,
                _ => 600,
            });
        while alive.upgrade().is_some() && Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    break;
                }
                let bytes = reader
                    .join()
                    .map_err(|_| std::io::Error::other("Provider reply failed"))??;
                return Ok(serde_json::from_slice(&bytes)?);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(std::io::ErrorKind::TimedOut.into())
    };
    let result = operation();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    // The only channel for an OAuth result is the parent's private pipe.
    if std::io::stdin().is_terminal() || std::io::stdout().is_terminal() {
        return Err("Missing parent".into());
    }
    let mut line = String::new();
    std::io::stdin().lock().take(1024).read_line(&mut line)?;
    let request: Request = serde_json::from_str(&line)?;
    std::thread::spawn(|| {
        // Parent exit also closes a pending login window.
        let _ = std::io::stdin().read(&mut [0]);
        std::process::exit(1);
    });
    let result = window(request)?;
    serde_json::to_writer(std::io::stdout().lock(), &result)?;
    std::io::stdout().flush()?;
    Ok(())
}

fn window(request: Request) -> Result<Reply, Box<dyn std::error::Error>> {
    let (title, size, action, directory) = match request {
        Request::Yandex => ("Yandex ID", (520, 680), Action::Connect, None),
        Request::Spotify {
            partition,
            action,
            ref page,
        } => {
            if let Some(page) = page
                && !valid_spotify_page(page)
            {
                return Err(FAILED.into());
            }
            let folder = partition
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            let path = crate::desktop::profile_dir()?.join("spotify").join(folder);
            if action != Action::Connect && page.is_none() && !path.try_exists()? {
                return Ok(Reply::Spotify(None));
            }
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.recursive(true).create(&path)?;
            ("Spotify", (480, 720), action, Some(path))
        }
    };
    #[cfg(target_os = "linux")]
    {
        glib::set_prgname(Some("oryva-native"));
        glib::set_application_name("Oryva Native");
    }
    let mut events = EventLoop::new();
    let icon = image::load_from_memory(include_bytes!("../ui/icons/oryva.png"))
        .ok()
        .and_then(|image| {
            let rgba = image.to_rgba8();
            let (width, height) = rgba.dimensions();
            tao::window::Icon::from_rgba(rgba.into_raw(), width, height).ok()
        });
    let window = WindowBuilder::new()
        .with_window_icon(icon)
        .with_title(title)
        .with_visible(action == Action::Connect)
        .with_inner_size(LogicalSize::new(size.0, size.1))
        .build(&events)?;
    let mut context = WebContext::new(directory);
    let builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_devtools(false)
        .with_permission_handler(|_| wry::PermissionResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny);
    let (send, receive) = mpsc::channel();
    let state = yandex::state();
    let builder = match request {
        Request::Yandex => {
            let expected = state.clone();
            builder
                .with_incognito(true)
                .with_url(yandex::authorize(&state))
                .with_navigation_handler(move |raw| {
                    use yandex::Navigation::*;
                    match yandex::navigation(&raw, &expected) {
                        Allow => return true,
                        Block => return false,
                        Failed => {
                            let _ = send.send(Err("OAuth failed"));
                        }
                        Complete(token) => {
                            let _ = send.send(Ok(token));
                        }
                    }
                    false
                })
        }
        Request::Spotify { ref page, .. } => {
            #[cfg(target_os = "macos")]
            let builder = {
                use wry::WebViewBuilderExtDarwin;
                if !objc2::available!(macos = 14.0) {
                    return Err("Isolated WebKit storage unavailable".into());
                }
                let Request::Spotify { partition, .. } = request else {
                    unreachable!()
                };
                builder.with_data_store_identifier(partition[..16].try_into()?)
            };
            let builder = builder.with_navigation_handler(|raw| spotify_navigation(&raw));
            if let Some(page) = page {
                builder.with_url(page)
            } else if action == Action::Connect {
                builder.with_url(LOGIN)
            } else {
                builder
            }
        }
    };
    #[cfg(target_os = "linux")]
    let view = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().ok_or("Missing container")?)?
    };
    #[cfg(not(target_os = "linux"))]
    let view = builder.build(&window)?;

    let mut spotify = Spotify::default();
    let mut collection = SpotifyCollection::default();
    if action == Action::Disconnect {
        view.clear_all_browsing_data()?;
    }
    let mut result = None;
    let mut next = Instant::now();
    events.run_return(|event, _, flow| {
        if matches!(
            event,
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            }
        ) {
            result = Some(Ok(Reply::Cancelled));
        }
        if result.is_none() && matches!(event, Event::MainEventsCleared) && Instant::now() >= next {
            next = Instant::now() + Duration::from_millis(250);
            result = match request {
                Request::Yandex => {
                    // Same-document fragment changes can bypass navigation handlers.
                    let reply = receive.try_recv().ok().or_else(|| {
                        match yandex::navigation(&view.url().ok()?, &state) {
                            yandex::Navigation::Complete(token) => Some(Ok(token)),
                            yandex::Navigation::Failed => Some(Err("OAuth failed")),
                            _ => None,
                        }
                    });
                    reply.map(|r| r.map(|mut token| Reply::Yandex(std::mem::take(&mut *token))))
                }
                Request::Spotify {
                    page: Some(ref page),
                    ..
                } => match collection.step(&view, page) {
                    Ok(reply) => reply.map(Ok),
                    Err(_) => Some(Err(FAILED)),
                },
                Request::Spotify { .. } => match spotify.step(&view, &window, action) {
                    Ok(reply) => reply.map(Ok),
                    Err(_) => Some(Err(FAILED)),
                },
            };
        }
        *flow = if result.is_some() {
            ControlFlow::Exit
        } else {
            ControlFlow::WaitUntil(next)
        };
    });
    Ok(result.ok_or("Window closed")??)
}

fn spotify_navigation(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.host_str().is_some_and(|host| {
            host == "spotify.com"
                || host.ends_with(".spotify.com")
                || matches!(
                    host,
                    "accounts.google.com"
                        | "appleid.apple.com"
                        | "account.apple.com"
                        | "www.facebook.com"
                        | "m.facebook.com"
                        | "www.google.com"
                        | "www.recaptcha.net"
                )
        })
}

#[test]
fn spotify_login_is_restricted_to_https_provider_origins() {
    assert!(spotify_navigation(LOGIN));
    assert!(spotify_navigation(SPOTIFY));
    for url in [
        "http://accounts.spotify.com/",
        "https://accounts.spotify.com.example.org/",
        "https://evilspotify.com/",
        "https://user@open.spotify.com/",
        "https://open.spotify.com:8443/",
        "file:///etc/hosts",
    ] {
        assert!(!spotify_navigation(url));
    }
}

#[derive(Default)]
struct Spotify {
    since: Option<Instant>,
    identity: Option<mpsc::Receiver<Identity>>,
}

impl Spotify {
    fn step(
        &mut self,
        view: &WebView,
        window: &tao::window::Window,
        action: Action,
    ) -> wry::Result<Option<Reply>> {
        if let Some(rx) = &self.identity
            && let Ok(profile) = rx.try_recv()
        {
            return Ok(Some(Reply::Spotify(Some(profile))));
        }
        if self.since.is_none() {
            // Only check presence in this WebView's partition. No cookies are
            // returned to Oryva, serialized, or injected into page scripts.
            let signed_in = view
                .cookies_for_url(SPOTIFY)?
                .iter()
                .any(|c| c.name() == "sp_dc");
            if action == Action::Disconnect || !signed_in {
                return Ok(
                    (!signed_in && action != Action::Connect).then_some(Reply::Spotify(None))
                );
            }
            self.since = Some(Instant::now());
            window.set_visible(false);
            if action == Action::Check {
                view.load_url(SPOTIFY)?;
            }
        }
        // Profile decoration is optional. Use only the visible player widget;
        // never request a private Web Player token or inspect the login form.
        if self.since.unwrap().elapsed() >= Duration::from_secs(5) {
            // A stale partition cookie alone cannot confirm an account.
            return Err(std::io::Error::other("Spotify identity unavailable").into());
        }
        if view.url()?.starts_with(SPOTIFY) {
            let (send, receive) = mpsc::channel();
            self.identity = Some(receive);
            view.evaluate_script_with_callback(r#"(() => {
                if (location.origin !== 'https://open.spotify.com') return null;
                const widget = document.querySelector('[data-testid="user-widget-link"],[data-testid="user-widget-avatar"]');
                if (!widget) return null;
                const image = widget.querySelector('img');
                const link = widget.closest('a') || widget.querySelector('a');
                const subtitle = link?.pathname?.match(/^\/user\/([a-zA-Z0-9._-]{1,100})\/?$/)?.[1] || '';
                return {name: image?.alt || widget.title || widget.textContent.trim(), avatar: image?.src, subtitle};
            })()"#, move |json| {
                if let Ok(mut profile) = serde_json::from_str::<Identity>(&json) {
                    profile.name = profile.name.trim().chars().filter(|c| !c.is_control()).take(100).collect();
                    profile.avatar = profile.avatar.filter(|url| url.len() < 512 &&
                        ["https://i.scdn.co/", "https://image-cdn-ak.spotifycdn.com/"]
                            .iter().any(|prefix| url.starts_with(prefix)) && !url.contains(['?', '#']));
                    let _ = send.send(profile);
                }
            })?;
        }
        Ok(None)
    }
}
