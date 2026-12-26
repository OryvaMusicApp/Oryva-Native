//! Short-lived native login window. Tao/GTK and Slint each need their own main
//! thread and event loop. Only the parent has access to the Oryva account worker.
use crate::imports::Action;
use oryva_platform::integrations::{Access, yandex};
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

const SPOTIFY: &str = "https://open.spotify.com/";
const LOGIN: &str = "https://accounts.spotify.com/login?continue=https%3A%2F%2Fopen.spotify.com%2F";
const FAILED: &str = "Could not update your Spotify sign-in. Try again.";

#[derive(Serialize, Deserialize)]
enum Request {
    Yandex,
    Spotify {
        partition: [u8; 32],
        action: Action,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Cancelled,
    Yandex(String),
    /// The Spotify web session cookie (`sp_dc`), consumed by provider_auth.
    Spotify(Option<String>),
}

pub fn yandex_login(alive: &Weak<()>) -> Result<Option<Access>, &'static str> {
    const ERROR: &str = "Could not sign in to Yandex. Try again.";
    match launch(Request::Yandex, alive).map_err(|_| ERROR)? {
        Reply::Cancelled => Ok(None),
        Reply::Yandex(token) => yandex::access(Zeroizing::new(token)).map(Some).ok_or(ERROR),
        _ => Err(ERROR),
    }
}

/// In-app login window that yields the Spotify web session cookie (`sp_dc`).
/// This mirrors Electron: no OAuth app or account allowlist is involved, and
/// Oryva then derives the web player token and API session itself.
pub fn spotify_login(owner: &str, alive: &Weak<()>) -> Result<Option<String>, &'static str> {
    let partition = Sha256::digest(owner.as_bytes()).into();
    match launch(
        Request::Spotify {
            partition,
            action: Action::Connect,
        },
        alive,
    )
    .map_err(|_| FAILED)?
    {
        Reply::Spotify(cookie) => Ok(cookie),
        Reply::Cancelled => Ok(None),
        _ => Err(FAILED),
    }
}

/// Drops the sign-in WebView storage for this Oryva account.
pub fn spotify_disconnect(owner: &str, alive: &Weak<()>) -> Result<(), &'static str> {
    let partition = Sha256::digest(owner.as_bytes()).into();
    match launch(
        Request::Spotify {
            partition,
            action: Action::Disconnect,
        },
        alive,
    )
    .map_err(|_| FAILED)?
    {
        Reply::Spotify(_) | Reply::Cancelled => Ok(()),
        _ => Err(FAILED),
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
                Request::Spotify {
                    action: Action::Connect,
                    ..
                } => 600,
                _ => 25,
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
        Request::Spotify { partition, action } => {
            let folder = partition
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            let path = crate::desktop::profile_dir()?.join("spotify").join(folder);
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
        Request::Spotify { .. } => {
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
            builder.with_navigation_handler(|raw| spotify_navigation(&raw))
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

    if matches!(request, Request::Spotify { .. }) {
        // The session lives in the account vault, so every sign-in starts
        // from a clean login window, as Electron does with its partition.
        view.clear_all_browsing_data()?;
        if action != Action::Connect {
            return Ok(Reply::Spotify(None));
        }
        view.load_url(LOGIN)?;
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
            // Like Electron, closing the login window still accepts a session
            // cookie stored by the final navigation.
            result = Some(if matches!(&request, Request::Spotify { .. }) {
                match spotify_cookie(&view) {
                    Ok(Some(reply)) => Ok(reply),
                    Ok(None) => Ok(Reply::Cancelled),
                    Err(_) => Err(FAILED),
                }
            } else {
                Ok(Reply::Cancelled)
            });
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
                Request::Spotify { .. } => match spotify_cookie(&view) {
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

/// Reads the web player session cookies from this window's own partition.
/// Electron's session attaches every Spotify cookie to its token request, so
/// keep the browser's whole Cookie header once `sp_dc` is present.
fn spotify_cookie(view: &WebView) -> wry::Result<Option<Reply>> {
    let cookies = view.cookies_for_url(SPOTIFY)?;
    if !cookies
        .iter()
        .any(|cookie| cookie.name() == "sp_dc" && !cookie.value().is_empty())
    {
        return Ok(None);
    }
    let header = cookies
        .iter()
        .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
        .collect::<Vec<_>>()
        .join("; ");
    Ok(Some(Reply::Spotify(Some(header))))
}
