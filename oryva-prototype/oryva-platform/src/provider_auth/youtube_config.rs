//! Application registration belongs to the distributor. Never ask a listener
//! for a client secret or accept OAuth endpoints from configuration.
//!
//! Like Electron, a default build resolves the public TV OAuth client from the
//! script served by `youtube.com/tv` at runtime. Explicit distributor
//! configuration still takes precedence over that extraction.
use super::{Attempt, Error, Registration, youtube::TV_AGENT};
use regex::Regex;
use reqwest::{StatusCode, blocking::Client, redirect::Policy};
use std::{
    env,
    io::Read,
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::Duration,
};

const TV_PAGE: &str = "https://www.youtube.com/tv";
// Same two patterns as Electron `tvOauthClient.ts`.
const BASE_SCRIPT_PATTERN: &str = r#"/s/_/kabuki/_/js/[^'"\\]+?m=base"#;
const CREDENTIALS_PATTERN: &str = r#"clientId:"([^"]+)",[^"]*?:"([^"]+)""#;
const MAX_TV_PAGE: u64 = 1 << 20;
const MAX_TV_SCRIPT: u64 = 8 << 20;
const MAX_CREDENTIAL: usize = 512;

// RFC 8252 §8.5: these are distributable public-client parameters. They
// cannot authenticate an installation. Never embed a server credential.
const PUBLIC_TV_ID: Option<&str> = option_env!("ORYVA_PUBLIC_YOUTUBE_TV_ID");
const PUBLIC_TV_PARAMETER: Option<&str> = option_env!("ORYVA_PUBLIC_YOUTUBE_TV_PARAMETER");

static BASE_SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(BASE_SCRIPT_PATTERN).expect("static base script pattern"));
static CREDENTIALS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(CREDENTIALS_PATTERN).expect("static credentials pattern"));
static TV_CLIENT: LazyLock<Mutex<Option<(String, String)>>> = LazyLock::new(|| Mutex::new(None));

fn public_tv(id: Option<&str>, parameter: Option<&str>) -> Result<Registration, Error> {
    let id = id.ok_or(Error::Configuration)?;
    let parameter = parameter.ok_or(Error::Configuration)?;
    if !id
        .strip_suffix(".apps.googleusercontent.com")
        .is_some_and(|prefix| {
            !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        || parameter.trim().is_empty()
    {
        return Err(Error::Configuration);
    }
    Ok(Registration {
        client_id: id.into(),
        client_secret: parameter.into(),
    })
}

fn desktop_path() -> Option<PathBuf> {
    env::var_os("ORYVA_YOUTUBE_CLIENT_JSON")
        .map(PathBuf::from)
        .or_else(|| {
            let home = env::var_os(if cfg!(windows) {
                "LOCALAPPDATA"
            } else {
                "HOME"
            })?;
            let file = PathBuf::from(home).join(".oryva-native/youtube-client.json");
            file.is_file().then_some(file)
        })
}

fn tv_env_configured() -> bool {
    PUBLIC_TV_ID.is_some()
        || PUBLIC_TV_PARAMETER.is_some()
        || env::var_os("ORYVA_YOUTUBE_TV_CLIENT_JSON").is_some()
        || env::var_os("ORYVA_YOUTUBE_TV_CLIENT_ID").is_some()
        || env::var_os("ORYVA_YOUTUBE_TV_CLIENT_SECRET").is_some()
}

// Extraction is the active source exactly when no distributor registration
// overrides it. A legacy desktop JSON keeps its PKCE sign-in.
fn runtime_tv_selected() -> bool {
    !tv_env_configured() && desktop_path().is_none()
}

fn valid_credential(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CREDENTIAL
        && !value.bytes().any(|c| c.is_ascii_control())
}

fn parse_base_script_url(tv_page: &str, page_url: &str) -> Option<String> {
    let path = BASE_SCRIPT.find(tv_page)?.as_str();
    Some(reqwest::Url::parse(page_url).ok()?.join(path).ok()?.to_string())
}

fn parse_tv_oauth_client(base_script: &str) -> Option<Registration> {
    let captures = CREDENTIALS.captures(base_script)?;
    let client_id = captures.get(1)?.as_str();
    let client_secret = captures.get(2)?.as_str();
    (valid_credential(client_id) && valid_credential(client_secret)).then(|| Registration {
        client_id: client_id.to_owned(),
        client_secret: client_secret.to_owned(),
    })
}

fn fetch_text(http: &Client, url: &str, limit: u64) -> Result<String, Error> {
    let response = http
        .get(url)
        .header("User-Agent", TV_AGENT)
        .send()
        .map_err(|_| Error::Network)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::FORBIDDEN => return Err(Error::Forbidden),
        status if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS => {
            return Err(Error::Network);
        }
        _ => return Err(Error::Failed),
    }
    let mut body = String::new();
    response
        .take(limit + 1)
        .read_to_string(&mut body)
        .map_err(|_| Error::Failed)?;
    if body.len() as u64 > limit {
        return Err(Error::Failed);
    }
    Ok(body)
}

fn load_uncached(http: &Client, page_url: &str) -> Result<Registration, Error> {
    let page = fetch_text(http, page_url, MAX_TV_PAGE)?;
    let script = parse_base_script_url(&page, page_url).ok_or(Error::Failed)?;
    let base = fetch_text(http, &script, MAX_TV_SCRIPT)?;
    parse_tv_oauth_client(&base).ok_or(Error::Failed)
}

fn tv_http() -> Result<Client, Error> {
    Client::builder()
        .https_only(true)
        .redirect(Policy::limited(3))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| Error::Network)
}

// A successful lookup is reused for the life of the process, including
// refresh requests. Failures are retried on the next attempt.
fn load_tv_oauth_client(http: &Client) -> Result<Registration, Error> {
    let mut cached = TV_CLIENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((client_id, client_secret)) = cached.as_ref() {
        return Ok(Registration {
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
        });
    }
    let client = load_uncached(http, TV_PAGE)?;
    *cached = Some((client.client_id.clone(), client.client_secret.clone()));
    Ok(client)
}

impl Attempt {
    // The shared wire format has no client_id. Only enable writes for a
    // distribution explicitly using the same public client as Electron, or
    // when the client is extracted from the same source as Electron.
    pub fn shared_tv_enabled() -> bool {
        option_env!("ORYVA_YOUTUBE_TV_SHARED_CLIENT_ID").is_some_and(|id| {
            Some(id) == PUBLIC_TV_ID && public_tv(PUBLIC_TV_ID, PUBLIC_TV_PARAMETER).is_ok()
        }) || runtime_tv_selected()
    }

    pub fn youtube_device_flow() -> bool {
        tv_env_configured() || desktop_path().is_none()
    }
}

impl Registration {
    pub fn youtube_desktop() -> Result<Self, Error> {
        Self::youtube(&desktop_path().ok_or(Error::Configuration)?)
    }

    // Electron resolves this pair at runtime for every process. Refreshing
    // with the current pair keeps a rotated TV client working without another
    // sign-in. None means the stored registration remains the active source
    // or the lookup failed.
    pub(super) fn youtube_tv_runtime(http: &Client) -> Option<Self> {
        runtime_tv_selected()
            .then(|| load_tv_oauth_client(http).ok())
            .flatten()
    }

    pub(super) fn youtube_device() -> Result<(Self, bool), Error> {
        if PUBLIC_TV_ID.is_some() || PUBLIC_TV_PARAMETER.is_some() {
            return public_tv(PUBLIC_TV_ID, PUBLIC_TV_PARAMETER).map(|client| (client, true));
        }
        // Only a registration explicitly provisioned for YouTube TV may use
        // its TV-specific grant. Existing Google device clients keep RFC 8628.
        if let Some(path) = env::var_os("ORYVA_YOUTUBE_TV_CLIENT_JSON") {
            return Self::youtube(&PathBuf::from(path)).map(|client| (client, true));
        }
        if env::var_os("ORYVA_YOUTUBE_TV_CLIENT_ID").is_some()
            || env::var_os("ORYVA_YOUTUBE_TV_CLIENT_SECRET").is_some()
        {
            let client = Self {
                client_id: env::var("ORYVA_YOUTUBE_TV_CLIENT_ID")
                    .map_err(|_| Error::Configuration)?,
                client_secret: env::var("ORYVA_YOUTUBE_TV_CLIENT_SECRET")
                    .map_err(|_| Error::Configuration)?,
            };
            if !client.client_id.ends_with(".apps.googleusercontent.com")
                || client.client_secret.trim().is_empty()
            {
                return Err(Error::Configuration);
            }
            return Ok((client, false));
        }
        if !runtime_tv_selected() {
            return Err(Error::Configuration);
        }
        load_tv_oauth_client(&tv_http()?).map(|client| (client, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_registration_must_be_complete() {
        let id = Some("fixture.apps.googleusercontent.com");
        assert!(public_tv(id, Some("synthetic")).is_ok());
        assert!(public_tv(id, None).is_err());
        assert!(public_tv(None, Some("synthetic")).is_err());
        assert!(public_tv(Some("invalid"), Some("synthetic")).is_err());
    }

    #[test]
    fn tv_page_script_url_matches_electron() {
        let page = r#"<script src="/s/_/kabuki/_/js/k=kabuki.base.en_US.fixture/m=base"></script>"#;
        assert_eq!(
            parse_base_script_url(page, TV_PAGE).as_deref(),
            Some("https://www.youtube.com/s/_/kabuki/_/js/k=kabuki.base.en_US.fixture/m=base")
        );
        assert!(parse_base_script_url("<html></html>", TV_PAGE).is_none());
        assert!(parse_base_script_url(page, "not a url").is_none());
    }

    #[test]
    fn tv_oauth_client_requires_both_public_values() {
        let script =
            r#"var cfg={clientId:"fixture.apps.googleusercontent.com",clientSecret:"synthetic"};"#;
        let client = parse_tv_oauth_client(script).unwrap();
        assert_eq!(client.client_id, "fixture.apps.googleusercontent.com");
        assert_eq!(client.client_secret, "synthetic");
        assert!(parse_tv_oauth_client(r#"clientId:"fixture""#).is_none());
        assert!(parse_tv_oauth_client(r#"clientId:"",clientSecret:"synthetic""#).is_none());
        assert!(parse_tv_oauth_client(r#"clientId:"fixture",clientSecret:"""#).is_none());
        assert!(
            parse_tv_oauth_client("clientId:\"fixture\",clientSecret:\"line\nbreak\"").is_none()
        );
    }

    #[test]
    fn tv_client_is_loaded_from_the_public_page_and_script() {
        use std::{
            io::Write,
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let page = r#"<html><script src="/s/_/kabuki/_/js/k=kabuki.base.fixture/m=base"></script></html>"#;
        let script =
            r#"var cfg={clientId:"fixture.apps.googleusercontent.com",clientSecret:"synthetic"};"#;
        let server = std::thread::spawn(move || {
            for body in [page, script] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut data = Vec::new();
                let mut chunk = [0; 1024];
                loop {
                    let n = socket.read(&mut chunk).unwrap();
                    assert!(n > 0 && data.len() < 8192);
                    data.extend_from_slice(&chunk[..n]);
                    if data.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8(data).unwrap().to_ascii_lowercase();
                assert!(request.contains("user-agent: mozilla/5.0 (chromiumstyleplatform)"));
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(4))
            .build()
            .unwrap();
        let client = load_uncached(&http, &format!("http://{addr}/tv")).unwrap();
        server.join().unwrap();
        assert_eq!(client.client_id, "fixture.apps.googleusercontent.com");
        assert_eq!(client.client_secret, "synthetic");
    }
}
