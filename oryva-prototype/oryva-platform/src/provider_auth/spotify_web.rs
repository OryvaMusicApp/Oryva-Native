//! Spotify web-player session: the native counterpart of the Electron login
//! window. An in-app browser signs in and returns only the `sp_dc` cookie;
//! Oryva then asks the web player for its own token and calls the Web API
//! with it. No OAuth application is registered, so Spotify's per-app account
//! allowlist (the cause of "access denied" on new apps) never applies.

use super::{Error, now, read_json};
use reqwest::{StatusCode, blocking::Client, redirect::Policy};
use serde_json::Value;
use std::{
    io::Read,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

const HOME: &str = "https://open.spotify.com/";
const TOKEN: &str = "https://open.spotify.com/api/token";
const SERVER_TIME: &str = "https://open.spotify.com/api/server-time";
// Electron fetches the web player in its browser session, which receives the
// desktop bundle and tokens. Keep a desktop browser identity instead of
// reqwest's missing User-Agent (which Spotify answers with the mobile build).
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const SCRIPT: &str = concat!(
    r#"src="(https://open\.spotifycdn\.com/cdn/build/(?:mobile-)?web-player/"#,
    r#"(?:mobile-)?web-player\.[a-f0-9]+\.js)""#,
);
// The web player bundle is several megabytes; anything larger is not ours.
const MAX_TEXT: u64 = 32 * 1024 * 1024;

pub(super) struct WebToken {
    pub access: Zeroizing<String>,
    /// Unix seconds at which the web player token expires.
    pub expires: u64,
}

fn client() -> Result<Client, Error> {
    Client::builder()
        .https_only(true)
        .redirect(Policy::limited(3))
        .timeout(Duration::from_secs(30))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|_| Error::Network)
}

fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

const MAX_COOKIE: usize = 4096;

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'
                        | b'_' | b'`' | b'|' | b'~'
                )
        })
}

fn valid_value(value: &str) -> bool {
    value.len() <= 2048
        && value.bytes().all(|b| {
            (0x21..=0x7e).contains(&b) && !matches!(b, b'"' | b',' | b';' | b'\\')
        })
}

/// The browser attaches every Spotify cookie (`sp_dc`, `sp_key`, `sp_t`, …)
/// when it fetches the web player token. Older stored sessions contain only
/// the bare `sp_dc` value, so normalize both forms to a Cookie header.
pub(super) fn cookie_header(stored: &str) -> Option<Zeroizing<String>> {
    let header = if stored.contains(';') || stored.starts_with("sp_dc=") {
        stored.to_owned()
    } else {
        format!("sp_dc={stored}")
    };
    if header.is_empty() || header.len() > MAX_COOKIE {
        return None;
    }
    let mut has_dc = false;
    for part in header.split(';') {
        let part = part.trim();
        let (name, value) = part.split_once('=')?;
        if !valid_name(name) || !valid_value(value) {
            return None;
        }
        if name == "sp_dc" {
            if value.is_empty() {
                return None;
            }
            has_dc = true;
        }
    }
    has_dc.then(|| Zeroizing::new(header))
}

/// How long a Spotify 429 asked us to wait. A header above one minute is not
/// waited out inline; the caller shows a rate-limit message instead.
pub(super) fn retry_delay(value: Option<&str>) -> Option<Duration> {
    const MAX_RETRY: u64 = 60;
    let seconds = value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(1)
        .max(1);
    (seconds <= MAX_RETRY).then(|| Duration::from_secs(seconds))
}

fn sleep_cancellable(wait: Duration, cancelled: &impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + wait;
    loop {
        if cancelled() {
            return true;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return cancelled();
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

/// Signed-in web player token, refreshed from the stored browser cookies.
pub(super) fn token(
    cookie: &str,
    cancelled: impl Fn() -> bool,
) -> Result<WebToken, Error> {
    let header = cookie_header(cookie).ok_or(Error::Expired)?;
    let client = client()?;
    let (secret, version) = secret(&client)?;
    let version = version.to_string();
    let mut retried = false;
    let reply = loop {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        // Recompute the client TOTP for every attempt so a Retry-After wait
        // does not leave a stale time step in the query.
        let now_ms = millis();
        let totp_now = totp(&secret, now_ms);
        let server = server_time(&client).unwrap_or(now_ms / 1000);
        let totp_server = totp(&secret, server * 1000);
        let reply = client
            .get(TOKEN)
            .query(&[
                ("reason", "init"),
                ("productType", "web-player"),
                ("totp", totp_now.as_str()),
                ("totpServer", totp_server.as_str()),
                ("totpVer", version.as_str()),
            ])
            .header("accept", "application/json")
            .header("cookie", header.as_str())
            .send()
            .map_err(|_| Error::Network)?;
        if reply.status() == StatusCode::TOO_MANY_REQUESTS && !retried {
            let Some(wait) = retry_delay(
                reply
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok()),
            ) else {
                return Err(Error::RateLimited);
            };
            retried = true;
            if sleep_cancellable(wait, &cancelled) {
                return Err(Error::Cancelled);
            }
            continue;
        }
        break reply;
    };
    match reply.status() {
        StatusCode::OK => {}
        // The cookie is gone or the account changed: sign in again.
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Error::Expired),
        StatusCode::TOO_MANY_REQUESTS => return Err(Error::RateLimited),
        _ => return Err(Error::Failed),
    }
    let data: Value = read_json(reply)?;
    // An anonymous token means the cookie was not accepted.
    if data["isAnonymous"].as_bool() != Some(false) {
        return Err(Error::Expired);
    }
    let access = data["accessToken"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 8192)
        .ok_or(Error::Failed)?;
    let expires = data["accessTokenExpirationTimestampMs"]
        .as_u64()
        .map(|ms| ms / 1000)
        .filter(|s| *s > now())
        .unwrap_or_else(|| now() + 3000);
    Ok(WebToken {
        access: Zeroizing::new(access.to_owned()),
        expires,
    })
}

fn text(client: &Client, url: &str) -> Result<String, Error> {
    let reply = client
        .get(url)
        .header("accept", "text/html,application/javascript")
        .send()
        .map_err(|_| Error::Network)?;
    if reply.status() == StatusCode::TOO_MANY_REQUESTS {
        return Err(Error::RateLimited);
    }
    if !reply.status().is_success() {
        return Err(Error::Failed);
    }
    let mut body = String::new();
    reply
        .take(MAX_TEXT)
        .read_to_string(&mut body)
        .map_err(|_| Error::Failed)?;
    Ok(body)
}

fn server_time(client: &Client) -> Option<u64> {
    let reply = client
        .get(SERVER_TIME)
        .header("accept", "application/json")
        .send()
        .ok()?;
    if !reply.status().is_success() {
        return None;
    }
    let data: Value = read_json(reply).ok()?;
    data["serverTime"].as_u64().filter(|s| *s > 1_600_000_000)
}

/// The current web player bundle, then the TOTP secret and version inside it.
fn secret(client: &Client) -> Result<(Zeroizing<String>, u32), Error> {
    static SCRIPT_URL: OnceLock<Option<regex::Regex>> = OnceLock::new();
    let pattern = SCRIPT_URL
        .get_or_init(|| regex::Regex::new(SCRIPT).ok())
        .as_ref()
        .ok_or(Error::Failed)?;
    let html = text(client, HOME)?;
    let url = pattern
        .captures(&html)
        .and_then(|capture| capture.get(1))
        .map(|found| found.as_str().to_owned())
        .ok_or(Error::Failed)?;
    let bundle = text(client, &url)?;
    extract(&bundle)
        .map(|(secret, version)| (Zeroizing::new(secret), version))
        .ok_or(Error::Failed)
}

/// Newest `{secret:"…",version:N}` entry in the player bundle.
pub(super) fn extract(js: &str) -> Option<(String, u32)> {
    let mut newest: Option<(String, u32)> = None;
    let mut from = 0;
    while let Some(at) = js[from..].find("secret:") {
        let start = from + at;
        from = start + "secret:".len();
        if !js[..start].ends_with('{') {
            continue;
        }
        let Some((secret, used)) = quoted(&js[start + "secret:".len()..]) else {
            continue;
        };
        let Some(rest) = js[start + "secret:".len() + used..].strip_prefix(",version:") else {
            continue;
        };
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let Ok(version) = rest[..digits].parse::<u32>() else {
            continue;
        };
        if newest.as_ref().is_none_or(|(_, newest)| version > *newest) {
            newest = Some((secret, version));
        }
    }
    newest
}

/// One quoted JavaScript string, unescaped, and the bytes it occupied.
fn quoted(text: &str) -> Option<(String, usize)> {
    let mut chars = text.char_indices();
    let (_, quote) = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut value = String::new();
    let mut escaped = false;
    for (index, c) in chars {
        if escaped {
            value.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return Some((value, index + c.len_utf8()));
        } else {
            value.push(c);
        }
    }
    None
}

/// The web player's six digit TOTP for a 30 second step.
pub(super) fn totp(secret: &str, millis: u64) -> String {
    use std::fmt::Write;

    // The player XORs each UTF-16 code unit with (index % 33) + 9, joins the
    // resulting decimal integers into one string, then UTF-8 encodes it.
    let mut mixed = Zeroizing::new(String::new());
    for (index, unit) in secret.encode_utf16().enumerate() {
        let value = unit ^ (((index % 33) as u16) + 9);
        let _ = write!(&mut *mixed, "{value}");
    }
    let key = ring::hmac::Key::new(
        ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        mixed.as_bytes(),
    );
    let tag = ring::hmac::sign(&key, &(millis / 1000 / 30).to_be_bytes());
    let bytes = tag.as_ref();
    let offset = usize::from(bytes[bytes.len() - 1] & 0xf);
    let code = ((u32::from(bytes[offset]) & 0x7f) << 24)
        | (u32::from(bytes[offset + 1]) << 16)
        | (u32::from(bytes[offset + 2]) << 8)
        | u32::from(bytes[offset + 3]);
    format!("{:06}", code % 1_000_000)
}

#[cfg(target_os = "android")]
mod android {
    use super::{Error, cookie_header};
    use jni::objects::{JObject, JString, JValue};
    use zeroize::Zeroizing;

    fn call(
        name: &str,
        signature: &str,
        arguments: &[JValue],
    ) -> Result<Option<String>, Error> {
        let unavailable = |_| Error::Failed;
        let context = ndk_context::android_context();
        // android-activity stores a process-wide Application global reference,
        // so the helper is reached through it instead of `find_class`.
        let vm = unsafe { jni::JavaVM::from_raw(context.vm().cast()) }.map_err(unavailable)?;
        let mut env = vm.attach_current_thread().map_err(unavailable)?;
        let application = unsafe { JObject::from_raw(context.context().cast()) };
        let result = env.with_local_frame(4, |env| -> jni::errors::Result<_> {
            let reply = env.call_method(&application, name, signature, arguments)?.l()?;
            if reply.is_null() {
                return Ok(None);
            }
            let text: String = env.get_string(&JString::from(reply))?.into();
            Ok(Some(text))
        });
        if result.is_err() {
            let _ = env.exception_clear();
        }
        result.map_err(unavailable)
    }

    /// Cookie from the in-app sign-in, or `None` when it was dismissed.
    pub fn login() -> Result<Option<Zeroizing<String>>, Error> {
        match call("spotifyLogin", "()Ljava/lang/String;", &[])? {
            Some(cookie) if cookie_header(&cookie).is_some() => Ok(Some(Zeroizing::new(cookie))),
            Some(_) => Err(Error::Failed),
            None => Ok(None),
        }
    }

    pub fn cancel() {
        let _ = call("spotifyLoginCancel", "()V", &[]);
    }

    pub fn clear() {
        let _ = call("spotifyLogout", "()V", &[]);
    }
}

#[cfg(target_os = "android")]
pub use android::{cancel, clear, login};

#[test]
fn newest_secret_wins_and_escapes_are_unescaped() {
    let bundle = concat!(
        r#"x{secret:"old\",version:3} "#,
        r#"y{secret:'new\"er',version:11} "#,
        r#"z{secret:"middle",version:7}"#,
    );
    assert_eq!(
        extract(bundle),
        Some(("new\"er".to_owned(), 11))
    );
    assert_eq!(extract("nothing here"), None);
    assert_eq!(extract(r#"{secret:"unterminated,version:1}"#), None);
}

#[test]
fn totp_matches_the_web_player_algorithm() {
    let secret = "6f4e2a9b1c";
    assert_eq!(totp(secret, 1_700_000_000_000), "628832");
    assert_eq!(totp(secret, 1_700_000_029_999), "767339");
    assert_eq!(totp(secret, 1_700_000_040_000), "066217");
    // The live bundle's version 61 secret (same value Electron extracts).
    let live = r#",7/*F("rLJ2oxaKL^f+E1xvP@N"#;
    assert_eq!(totp(live, 1_700_000_000_000), "371599");
    assert_eq!(totp(live, 1_700_000_029_999), "947302");
}

#[test]
fn spotify_cookie_headers_require_sp_dc_and_stay_valid() {
    assert!(cookie_header("AQCz1-_.~%").is_some());
    assert!(cookie_header("sp_dc=AQCz1").is_some());
    assert!(cookie_header("sp_t=tracking; sp_dc=AQCz1; sp_key=key").is_some());
    assert!(cookie_header("").is_none());
    assert!(cookie_header("sp_t=tracking; sp_key=key").is_none());
    assert!(cookie_header("sp_dc=").is_none());
    assert!(cookie_header("sp_dc=a=b").is_some());
    assert!(cookie_header("sp_dc=a b").is_none());
    assert!(cookie_header("sp_dc=a; sp_t=a\rb").is_none());
    assert!(cookie_header(&format!("sp_dc={}", "a".repeat(4097))).is_none());
}

#[test]
fn rate_limit_waits_are_bounded_and_parse_seconds() {
    assert_eq!(retry_delay(Some("46")), Some(Duration::from_secs(46)));
    assert_eq!(retry_delay(Some("0")), Some(Duration::from_secs(1)));
    assert_eq!(retry_delay(None), Some(Duration::from_secs(1)));
    assert_eq!(retry_delay(Some("61")), None);
    assert_eq!(retry_delay(Some("nonsense")), Some(Duration::from_secs(1)));
}
