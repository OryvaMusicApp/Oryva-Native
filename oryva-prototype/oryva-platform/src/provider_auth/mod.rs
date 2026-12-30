//! Native provider accounts. Credentials stay in the OS vault, scoped to
//! both the Oryva backend/user and the provider, never in player snapshots.
mod callback;
mod spotify;
mod spotify_web;
pub(crate) mod youtube;
mod youtube_config;
mod youtube_sync;

#[cfg(target_os = "android")]
pub use spotify_web::{
    cancel as spotify_web_cancel, clear as spotify_web_clear, login as spotify_web_login,
};

use crate::{KeyringAdapter, KeyringImpl};
use reqwest::{StatusCode, blocking::Client, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::{ZeroizeOnDrop, Zeroizing};

const SERVICE: &str = "oryva-native.provider.v1";
// Public PKCE application registration and callback used by Oryva desktop.
// Public PKCE client identifier shared by desktop and Android. The native
// client never needs a Spotify client secret.
const SPOTIFY_ID: &str = "8282ae5ea7fb4a038a271b716cf7d076";

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    Spotify,
    Yandex,
    Youtube,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Cancelled,
    Browser,
    Port,
    Timeout,
    Configuration,
    Network,
    Vault,
    Expired,
    Forbidden,
    YoutubePermission,
    RateLimited,
    SpotifyProfile,
    SpotifySession,
    Failed,
}

#[derive(Serialize, Deserialize, ZeroizeOnDrop)]
pub struct Registration {
    client_id: String,
    #[serde(default)]
    client_secret: String,
}

impl Registration {
    pub fn spotify() -> Self {
        let override_id = std::env::var("ORYVA_SPOTIFY_CLIENT_ID").ok();
        Self {
            client_id: override_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .unwrap_or(SPOTIFY_ID).to_owned(),
            client_secret: String::new(),
        }
    }

    pub fn yandex(id: &str) -> Result<Self, Error> {
        let id = id.trim();
        if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::Configuration);
        }
        Ok(Self {
            client_id: id.into(),
            client_secret: String::new(),
        })
    }

    pub fn youtube(path: &Path) -> Result<Self, Error> {
        // Only accept installed app credentials. In particular, never use
        // endpoints supplied by a downloaded configuration file.
        #[derive(Deserialize)]
        struct Desktop {
            installed: Registration,
        }
        let file = std::fs::File::open(path).map_err(|_| Error::Configuration)?;
        let Desktop { installed } = read_json(file).map_err(|_| Error::Configuration)?;
        if !installed.client_id.ends_with(".apps.googleusercontent.com")
            || installed.client_secret.trim().is_empty()
        {
            return Err(Error::Configuration);
        }
        Ok(installed)
    }
}

#[derive(Serialize, Deserialize, ZeroizeOnDrop)]
struct Tokens {
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    expires_in: u64,
}

#[derive(Serialize, Deserialize, ZeroizeOnDrop)]
struct Session {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tv_revision: Option<u64>,
    #[serde(default)]
    tv_dirty: bool,
    #[serde(default)]
    youtube_tv: bool,
    registration: Registration,
    tokens: Tokens,
    issued: u64,
    #[serde(default)]
    page_id: Option<String>,
    /// The Spotify web-player login cookies, present only for the in-app
    /// browser sign-in that mirrors the Electron login window. Older sessions
    /// store only the bare `sp_dc` value; both forms are accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cookie: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn read_json<T: DeserializeOwned>(reader: impl Read) -> Result<T, Error> {
    let mut buffer = Zeroizing::new(Vec::new());
    reader
        .take(65537)
        .read_to_end(&mut buffer)
        .map_err(|_| Error::Network)?;
    if buffer.len() > 65536 {
        return Err(Error::Failed);
    }
    serde_json::from_slice(&buffer).map_err(|_| Error::Failed)
}

fn http() -> Result<Client, Error> {
    Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| Error::Network)
}

fn exchange(
    http: &Client,
    provider: Provider,
    registration: &Registration,
    grant: Option<&callback::Grant>,
    refresh: &str,
) -> Result<Tokens, Error> {
    let endpoint = match provider {
        Provider::Spotify => "https://accounts.spotify.com/api/token",
        Provider::Yandex => "https://oauth.yandex.ru/token",
        Provider::Youtube => "https://oauth2.googleapis.com/token",
    };
    let mut params = vec![("client_id", registration.client_id.as_str())];
    if provider == Provider::Youtube {
        params.push(("client_secret", &registration.client_secret));
    }
    if let Some(grant) = grant {
        params.extend([
            ("grant_type", "authorization_code"),
            ("code", grant.code.as_str()),
            ("code_verifier", grant.verifier.as_str()),
        ]);
        if provider != Provider::Yandex {
            params.push(("redirect_uri", &grant.redirect));
        }
    } else {
        params.extend([("grant_type", "refresh_token"), ("refresh_token", refresh)]);
    }
    let response = http
        .post(endpoint)
        .form(&params)
        .send()
        .map_err(|_| Error::Network)?;
    if matches!(provider, Provider::Spotify | Provider::Youtube) && response.status() == StatusCode::TOO_MANY_REQUESTS {
        return Err(Error::RateLimited);
    }
    if !response.status().is_success() {
        #[derive(Deserialize)]
        struct Rejected {
            error: String,
        }
        return match read_json::<Rejected>(response)
            .ok()
            .map(|r| r.error)
            .as_deref()
        {
            Some("invalid_grant") if grant.is_none() => Err(Error::Expired),
            Some("invalid_client" | "unauthorized_client" | "invalid_scope") => {
                Err(Error::Configuration)
            }
            _ => Err(Error::Failed),
        };
    }
    let mut tokens: Tokens = read_json(response)?;
    if tokens.access_token.is_empty() || tokens.expires_in == 0 {
        return Err(Error::Failed);
    }
    if tokens.refresh_token.is_empty() {
        tokens.refresh_token = refresh.to_owned();
    }
    Ok(tokens)
}

fn spotify_avatar(user: &Value) -> Option<String> {
    user["images"].as_array()?.iter().filter_map(|image| {
        let url = reqwest::Url::parse(image["url"].as_str()?).ok()?;
        if url.scheme() != "https" || url.port().is_some() || !url.username().is_empty()
            || url.password().is_some() || url.query().is_some() || url.fragment().is_some()
            || !matches!(url.host_str()?, "i.scdn.co" | "image-cdn-ak.spotifycdn.com" | "image-cdn-fa.spotifycdn.com")
            || url.path() == "/" { return None; }
        Some((image["width"].as_u64().unwrap_or(0), url.to_string()))
    }).min_by_key(|(width, _)| (*width < 128, width.abs_diff(128))).map(|(_, url)| url)
}

#[test]
fn spotify_avatar_prefers_small_hidpi_image_and_rejects_foreign_hosts() {
    let user = serde_json::json!({"images":[
        {"width":128,"url":"https://i.scdn.co.evil.example/a"},
        {"width":128,"url":"https://user@i.scdn.co/a"},
        {"width":640,"url":"https://i.scdn.co/image/b"},
        {"width":300,"url":"https://i.scdn.co/image/c"},
        {"width":64,"url":"https://i.scdn.co/image/d"}
    ]});
    assert_eq!(spotify_avatar(&user).as_deref(), Some("https://i.scdn.co/image/c"));
    assert!(spotify_avatar(&serde_json::json!({"images":[]})).is_none());
}

fn profile(http: &Client, attempt: &Attempt, tokens: &Tokens) -> Result<String, Error> {
    let provider = attempt.provider;
    let access = &tokens.access_token;
    let get = |url: &str| -> Result<Value, Error> {
        let request = http.get(url);
        let request = if provider == Provider::Yandex {
            request.header("Authorization", format!("OAuth {access}"))
        } else {
            request.bearer_auth(access)
        };
        let response = request.send().map_err(|_| Error::Network)?;
        match response.status() {
            StatusCode::OK => read_json(response).map_err(|error| match (provider, error) {
                (Provider::Spotify, Error::Failed) => Error::SpotifyProfile,
                (_, error) => error,
            }),
            StatusCode::UNAUTHORIZED => Err(Error::Expired),
            StatusCode::FORBIDDEN => Err(Error::Forbidden),
            StatusCode::TOO_MANY_REQUESTS if provider == Provider::Spotify => Err(Error::RateLimited),
            _ if provider == Provider::Spotify => Err(Error::SpotifyProfile),
            _ => Err(Error::Failed),
        }
    };
    let name = match provider {
        Provider::Spotify => {
            let user = get("https://api.spotify.com/v1/me")?;
            if let Some(url) = spotify_avatar(&user) {
                let _ = attempt.spotify_avatar.set(url);
            }
            display_name(&user, &["display_name", "id"])
        }
        Provider::Yandex => {
            let user = get("https://login.yandex.ru/info?format=json")?;
            display_name(&user, &["display_name", "login", "id"])
        }
        Provider::Youtube => return youtube::profile_name(tokens.scope.as_deref(), get),
    };
    name.ok_or(if provider == Provider::Spotify { Error::SpotifyProfile } else { Error::Failed })
}

fn spotify_session_error(error: Error) -> Error {
    match error {
        Error::Failed => Error::SpotifySession,
        other => other,
    }
}

/// The signed-in Spotify web session is the cookie/token pair. Looking up
/// the display profile through `api.spotify.com` is best effort: Spotify
/// rate-limits that endpoint independently of the web-player token. Keep the
/// session and show the generic "Spotify" name instead of failing sign-in.
fn web_profile_name(result: Result<String, Error>) -> Result<String, Error> {
    match result {
        Ok(name) => Ok(name),
        Err(error @ (Error::Expired | Error::Forbidden)) => Err(error),
        Err(_) => Ok(String::new()),
    }
}

fn display_name(user: &Value, fields: &[&str]) -> Option<String> {
    fields.iter().find_map(|field| {
        let name: String = user[*field]
            .as_str()?
            .chars()
            .filter(|c| !c.is_control())
            .take(96)
            .collect();
        (!name.trim().is_empty()).then(|| name.trim().to_owned())
    })
}

/// One operation per card. Cancellation and the final vault mutation have
/// a single winner, including when a Oryva account changes mid-request.
pub struct Attempt {
    spotify_avatar: std::sync::OnceLock<String>,
    activation: std::sync::Mutex<Option<(String, String)>>,
    provider: Provider,
    entry: String,
    vault: Box<dyn KeyringAdapter>,
    finished: AtomicBool,
}

impl Attempt {
    pub fn spotify_avatar(&self) -> Option<&str> {
        self.spotify_avatar.get().map(String::as_str)
    }

    // Login, refresh and unlink must serialize only for the same vault entry.
    // Re-read the vault inside this gate so waiters use any rotated grant.
    fn gate(&self) -> std::sync::Arc<std::sync::Mutex<()>> {
        use std::{collections::HashMap, sync::{Arc, LazyLock, Mutex, Weak}};
        type Gates = HashMap<String, Weak<Mutex<()>>>;
        static GATES: LazyLock<Mutex<Gates>> = LazyLock::new(Default::default);
        let mut gates = GATES.lock().unwrap();
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(&self.entry).and_then(Weak::upgrade) {
            return gate;
        }
        let gate = Arc::default();
        gates.insert(self.entry.clone(), Arc::downgrade(&gate));
        gate
    }

    pub fn new(provider: Provider, owner: &str) -> Self {
        let prefix = match provider {
            Provider::Spotify => "spotify",
            Provider::Yandex => "yandex",
            Provider::Youtube => "youtube",
        };
        Self {
            spotify_avatar: Default::default(),
            activation: Default::default(),
            provider,
            entry: format!("{prefix}:{:x}", Sha256::digest(owner)),
            vault: Box::new(KeyringImpl),
            finished: AtomicBool::new(false),
        }
    }

    pub fn cancel(&self) -> bool {
        self.finish().is_ok()
    }

    fn finish(&self) -> Result<(), Error> {
        if self.finished.swap(true, Ordering::AcqRel) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    fn check(&self) -> Result<(), Error> {
        if self.finished.load(Ordering::Acquire) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    fn save(&self, session: &Session) -> Result<(), Error> {
        let gate = self.gate();
        let _guard = gate.lock().map_err(|_| Error::Vault)?;
        self.store_locked(session)
    }

    fn store_locked(&self, session: &Session) -> Result<(), Error> {
        let data = Zeroizing::new(serde_json::to_string(session).map_err(|_| Error::Vault)?);
        self.finish()?;
        self.vault
            .set_password(SERVICE, &self.entry, &data)
            .map_err(|_| Error::Vault)
    }

    pub fn disconnect(&self) -> Result<(), Error> {
        let gate = self.gate();
        let _guard = gate.lock().map_err(|_| Error::Vault)?;
        let revoke = if self.provider == Provider::Youtube {
            self.load().ok().flatten().filter(|s| s.youtube_tv)
        } else {
            None
        };
        self.delete_locked()?;
        drop(_guard);
        if let Some(session) = revoke {
            session.revoke_tv();
        }
        Ok(())
    }

    fn delete_locked(&self) -> Result<(), Error> {
        self.finish()?;
        self.vault
            .delete_password(SERVICE, &self.entry)
            .map_err(|_| Error::Vault)
    }

    pub fn sign_in(
        &self,
        registration: Registration,
        open: impl FnOnce(&str) -> bool,
    ) -> Result<String, Error> {
        self.check()?;
        let grant = callback::authorize(self, &registration.client_id, open)?;
        self.check()?;
        let http = http()?;
        let tokens = exchange(&http, self.provider, &registration, Some(&grant), "")
            .map_err(|error| if self.provider == Provider::Spotify { spotify_session_error(error) } else { error })?;
        self.check()?;
        let session = Session {
            tv_revision: None,
            tv_dirty: false,
            youtube_tv: false,
            registration,
            tokens,
            issued: now(),
            page_id: None,
            cookie: None,
        };
        let name = self.account_name(&http, &session)?;
        self.save(&session)?;
        Ok(name)
    }

    /// Spotify sign-in through the web player session (the Electron flow): an
    /// in-app browser returns the `sp_dc` cookie and later requests use the
    /// web player token derived from it. No OAuth app is involved.
    pub fn sign_in_web(
        &self,
        login: impl FnOnce() -> Result<Option<Zeroizing<String>>, Error>,
    ) -> Result<String, Error> {
        if self.provider != Provider::Spotify {
            return Err(Error::Configuration);
        }
        self.check()?;
        let cookie = match login() {
            Ok(Some(cookie)) => cookie,
            Ok(None) => return Err(Error::Cancelled),
            Err(error) => return Err(if self.check().is_err() { Error::Cancelled } else { error }),
        };
        self.check()?;
        if spotify_web::cookie_header(&cookie).is_none() {
            return Err(Error::SpotifySession);
        }
        self.check()?;
        let web = spotify_web::token(&cookie, || self.check().is_err())
            .map_err(spotify_session_error)?;
        self.check()?;
        let http = http()?;
        let session = Session {
            tv_revision: None,
            tv_dirty: false,
            youtube_tv: false,
            registration: Registration::spotify(),
            tokens: Tokens {
                token_type: Some("Bearer".into()),
                scope: None,
                access_token: web.access.to_string(),
                refresh_token: String::new(),
                expires_in: web.expires.saturating_sub(now()).max(60),
            },
            issued: now(),
            page_id: None,
            cookie: Some(cookie.to_string()),
        };
        let name = web_profile_name(self.account_name(&http, &session))?;
        self.save(&session)?;
        Ok(name)
    }

    /// Renew the web player token from the stored cookie and persist it.
    fn refresh_web(&self, session: &mut Session) -> Result<(), Error> {
        let cookie = session.cookie.take().ok_or(Error::Configuration)?;
        let web = spotify_web::token(&cookie, || self.check().is_err());
        session.cookie = Some(cookie);
        let web = web.map_err(spotify_session_error)?;
        session.tokens.access_token = web.access.to_string();
        session.tokens.expires_in = web.expires.saturating_sub(now()).max(60);
        session.issued = now();
        self.store_locked(session)
    }

    fn load(&self) -> Result<Option<Session>, Error> {
        self.check()?;
        let Some(data) = self
            .vault
            .get_password(SERVICE, &self.entry)
            .map_err(|_| Error::Vault)?
            .map(Zeroizing::new)
        else {
            return Ok(None);
        };
        let session: Session = serde_json::from_str(&data).map_err(|_| Error::Vault)?;
        // Never refresh a previous client's grant under the new registration.
        // Leave the old entry untouched until a successful sign-in replaces it.
        if self.provider == Provider::Spotify && Self::spotify_configured()
            && (session.cookie.is_some() || session.registration.client_id != Registration::spotify().client_id)
        {
            return Ok(None);
        }
        Ok(Some(session))
    }

    pub fn restore(&self) -> Result<Option<String>, Error> {
        let gate = self.gate();
        let _guard = gate.lock().map_err(|_| Error::Vault)?;
        let Some(mut session) = self.load()? else {
            return Ok(None);
        };
        if session.youtube_tv && session.tokens.access_token.is_empty() {
            return Ok(None);
        }
        self.check()?;
        let http = http()?;
        if session.cookie.is_some() {
            let stale = session.tokens.access_token.is_empty()
                || session.issued.saturating_add(session.tokens.expires_in) <= now() + 60;
            if stale {
                self.refresh_web(&mut session)?;
            }
            let name = match self.account_name(&http, &session) {
                Err(Error::Expired) if !stale => {
                    self.check()?;
                    self.refresh_web(&mut session)?;
                    self.account_name(&http, &session)
                }
                result => result,
            };
            return web_profile_name(name).map(Some);
        }
        if session.issued.saturating_add(session.tokens.expires_in) > now() + 60 {
            if self.provider == Provider::Youtube && session.youtube_tv {
                return Ok(Some("YouTube".into()));
            }
            match self.account_name(&http, &session) {
                Err(Error::Expired) => {}
                result => return result.map(Some),
            }
        }
        // Yandex's refresh grant requires a confidential client. Public
        // desktop clients reauthorize with PKCE instead.
        if self.provider == Provider::Yandex || session.tokens.refresh_token.is_empty() {
            return Err(Error::Expired);
        }
        self.check()?;
        self.refresh_locked(&http, &mut session)?;
        // Preserve rotated refresh tokens even on subsequent profile failure.
        self.store_locked(&session)?;
        if self.provider == Provider::Youtube && session.youtube_tv {
            return Ok(Some("YouTube".into()));
        }
        self.account_name(&http, &session).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    #[derive(Default, Clone)]
    struct Vault(Arc<Mutex<HashMap<String, String>>>);

    impl KeyringAdapter for Vault {
        fn set_password(&self, _: &str, user: &str, data: &str) -> Result<(), String> {
            self.0.lock().unwrap().insert(user.into(), data.into());
            Ok(())
        }
        fn get_password(&self, _: &str, user: &str) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().get(user).cloned())
        }
        fn delete_password(&self, _: &str, user: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(user);
            Ok(())
        }
    }

    #[test]
    fn youtube_mode_survives_restart_and_old_grants_default_to_google() {
        let vault = Vault::default();
        let job = || Attempt {
            vault: Box::new(vault.clone()),
            ..Attempt::new(Provider::Youtube, "liner:fixture")
        };
        let legacy = r#"{"registration":{"client_id":"fixture"},"tokens":{"access_token":"synthetic","expires_in":3600},"issued":1}"#;
        vault.set_password(SERVICE, &job().entry, legacy).unwrap();
        let mut session = job().load().unwrap().unwrap();
        assert!(!session.youtube_tv);
        session.youtube_tv = true;
        session.issued = now();
        session.tokens.refresh_token = "synthetic-refresh".into();
        job().save(&session).unwrap();
        assert!(job().load().unwrap().unwrap().youtube_tv);
        assert_eq!(job().restore(), Ok(Some("YouTube".into())));
        session.tokens.access_token.clear();
        session.tokens.refresh_token.clear();
        session.tv_revision = Some(7);
        session.tv_dirty = true;
        job().save(&session).unwrap();
        assert_eq!(job().restore(), Ok(None));
    }

    #[test]
    fn youtube_page_and_disconnect_are_scoped_to_the_current_owner() {
        let vault = Vault::default();
        let job = |owner| Attempt {
            vault: Box::new(vault.clone()),
            ..Attempt::new(Provider::Youtube, owner)
        };
        let first = job("liner:first");
        let second = job("liner:second");
        let mut session = Session {
            tv_revision: None,
            tv_dirty: false,
            youtube_tv: false,
            registration: Registration {
                client_id: "fixture".into(),
                client_secret: String::new(),
            },
            tokens: Tokens {
                token_type: None,
                scope: None,
                access_token: "fixture".into(),
                refresh_token: String::new(),
                expires_in: 60,
            },
            issued: now(),
            page_id: None,
            cookie: None,
        };
        second.save(&session).unwrap();
        session.page_id = Some("fixture-brand".into());
        first.save(&session).unwrap();
        assert_eq!(
            job("liner:first").load().unwrap().unwrap().page_id.as_deref(),
            Some("fixture-brand")
        );
        assert!(job("liner:second").load().unwrap().unwrap().page_id.is_none());
        job("liner:first").disconnect().unwrap();
        assert!(job("liner:first").load().unwrap().is_none());
        assert!(job("liner:second").load().unwrap().is_some());
    }

    #[test]
    fn spotify_web_session_follows_the_selected_login_flow() {
        let vault = Vault::default();
        let job = || Attempt {
            vault: Box::new(vault.clone()),
            ..Attempt::new(Provider::Spotify, "liner:fixture")
        };
        let mut session: Session = serde_json::from_str(
            r#"{"registration":{"client_id":"previous"},"tokens":{"access_token":"synthetic","expires_in":3600},"issued":1}"#
        ).unwrap();
        session.registration = Registration::spotify();
        session.cookie = Some("fixture".into());
        job().save(&session).unwrap();
        // The default Electron-style flow restores the stored web session.
        // An explicit OAuth override ignores it instead of mixing flows.
        assert_eq!(job().load().unwrap().is_some(), !Attempt::spotify_configured());
        session.cookie = None;
        job().save(&session).unwrap();
        assert_eq!(job().load().unwrap().is_some(), !Attempt::spotify_configured());
    }

    #[test]
    fn spotify_web_keeps_the_session_when_the_profile_is_rate_limited() {
        assert_eq!(web_profile_name(Ok("Listener".into())), Ok("Listener".into()));
        assert_eq!(web_profile_name(Err(Error::RateLimited)), Ok(String::new()));
        assert_eq!(web_profile_name(Err(Error::Network)), Ok(String::new()));
        assert_eq!(web_profile_name(Err(Error::SpotifyProfile)), Ok(String::new()));
        assert_eq!(web_profile_name(Err(Error::Expired)), Err(Error::Expired));
        assert_eq!(web_profile_name(Err(Error::Forbidden)), Err(Error::Forbidden));
    }

    #[test]
    fn sessions_are_isolated_and_a_late_login_cannot_undo_disconnect() {
        let vault = Vault::default();
        let job = |provider, owner| Attempt {
            vault: Box::new(vault.clone()),
            ..Attempt::new(provider, owner)
        };
        let session = Session {
            tv_revision: None,
            tv_dirty: false,
            youtube_tv: false,
            registration: Registration::yandex("0123456789abcdef0123456789abcdef").unwrap(),
            tokens: Tokens {
                token_type: None,
                scope: None,
                access_token: "fixture".into(),
                refresh_token: String::new(),
                expires_in: 1,
            },
            issued: 0,
            page_id: None,
            cookie: None,
        };
        let yandex = || job(Provider::Yandex, "liner:one");
        yandex().save(&session).unwrap();
        assert_eq!(job(Provider::Yandex, "hyprr:one").restore(), Ok(None));
        assert_eq!(job(Provider::Yandex, "liner:two").restore(), Ok(None));
        assert_eq!(job(Provider::Youtube, "liner:one").restore(), Ok(None));
        let youtube = || job(Provider::Youtube, "liner:one");
        assert!(matches!(youtube().playback_access(), Ok(None)));
        youtube().save(&session).unwrap();
        assert!(matches!(youtube().playback_access(), Err(Error::Expired)));
        assert!(matches!(job(Provider::Youtube, "liner:two").playback_access(), Ok(None)));
        youtube().disconnect().unwrap();
        assert_eq!(yandex().restore(), Err(Error::Expired));
        let stale = yandex();
        assert!(stale.cancel());
        yandex().disconnect().unwrap();
        assert_eq!(stale.save(&session), Err(Error::Cancelled));
        assert_eq!(yandex().restore(), Ok(None));
    }
}
