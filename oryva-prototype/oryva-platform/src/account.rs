//! Blocking account transport. Own it on one worker: refresh-token rotation,
//! keyring updates and logout are serialized with authenticated requests.
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose};
use oryva_core::{
    account::{
        AccountTrack, DailyMix, HistoryItem, LikedSong, Page, Pin, PlaylistItem, Privacy, Profile,
        User, UserPlaylistDetails,
    },
    catalog::{Album, Artist, ArtistCredit, Cover, DetailKind, Playlist, SearchResult, UserPlaylist},
    client_track::{Track, TrackDate},
    library::{LikedLibrary, PageResult},
};
use reqwest::{Method, Url, blocking::Client, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::{KeyringAdapter, KeyringImpl};

// Deployed service origins, independent of the desktop product name.
pub(crate) const ACCOUNT_API: &str = "https://api.oryva.ink";
// Oryva's sharing worker still serves policy and public profiles on this origin.
pub(crate) const LEGACY_API: &str = "https://lane-app.site";
pub(crate) const VAULT_SERVICE: &str = "site.oryva-app.native";
pub(crate) const VAULT_ENTRY: &str = "account-session-v1";
// Same version-client convention as 1.8.21. Development builds report the
// actual crate version rather than claiming the pending stable release.
pub const CLIENT_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "-native");

static SESSION_DEVICE_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_session_device_name(label: &str) {
    let name: String = label.trim().chars().filter(|c| !c.is_control()).take(64).collect();
    if !name.is_empty() {
        let _ = SESSION_DEVICE_NAME.set(general_purpose::URL_SAFE_NO_PAD.encode(name));
    }
}

fn reports_device_name(url: &Url, authenticated: bool) -> bool {
    authenticated && matches!(url.as_str().strip_prefix(ACCOUNT_API),
        Some("/v1/me" | "/v1/me/sessions" | "/v1/me/security-capabilities"))
}

#[test]
fn session_label_is_limited_to_authenticated_account_calls() {
    let me = endpoint(ACCOUNT_API, &["v1", "me"]);
    assert!(reports_device_name(&me, true));
    assert!(!reports_device_name(&me, false));
    assert!(!reports_device_name(&endpoint(LEGACY_API, &["v1", "me"]), true));
    assert!(!reports_device_name(&endpoint(ACCOUNT_API, &["v1", "auth", "login"]), true));
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Backend {
    Hyprr,
    Liner,
}

impl Backend {
    fn origin(self) -> &'static str {
        match self {
            Self::Hyprr => ACCOUNT_API,
            Self::Liner => LEGACY_API,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Hyprr => "hyprr",
            Self::Liner => "liner",
        }
    }
}

#[derive(Deserialize, Serialize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
struct Tokens {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[zeroize(skip)]
    access_token_expires_at: Option<Value>,
    #[zeroize(skip)]
    expires_at: Option<Value>,
}

impl Tokens {
    fn expiry(&self) -> Option<i64> {
        self.access_token_expires_at
            .as_ref()
            .and_then(expiry_ms)
            .or_else(|| self.expires_at.as_ref().and_then(expiry_ms))
    }
}

pub fn collection_date_ms(value: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(value).map(|date| date.timestamp_millis()).unwrap_or_default()
}

fn expiry_ms(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64().filter(|n| *n > 0) {
        return Some(if number < 10_000_000_000 {
            number * 1000
        } else {
            number
        });
    }
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|time| time.timestamp_millis())
}

#[derive(Deserialize, Serialize)]
struct Session {
    backend: Backend,
    tokens: Tokens,
    // Desktop queues can exceed the Windows credential size limit.
    #[cfg_attr(not(target_os = "android"), serde(skip_serializing))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_player: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_deadline_ms: Option<i64>,
}

#[derive(Deserialize)]
struct LoginResponse {
    #[serde(flatten)]
    tokens: Tokens,
    user: User,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailCapabilities {
    pub registration_verification: bool,
    pub password_reset: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailReceipt {
    pub challenge: String,
    pub retry_after: u32,
}

impl EmailReceipt {
    fn validate(self) -> Result<Self, Error> {
        if !security::valid_id(&self.challenge) || self.retry_after > 3600 {
            return Err(Error::InvalidResponse);
        }
        Ok(self)
    }
}

pub struct Verification {
    pub challenge: String,
    pub code: Zeroizing<String>,
}

mod security;
pub use security::{AccountPanel, AccountSession, EmailPair};

pub struct Registration {
    pub email: String,
    pub password: Zeroizing<String>,
    pub username: String,
    pub display_name: String,
    pub verification: Option<Verification>,
}

impl Registration {
    fn body(&self) -> Value {
        let mut body = json!({
            "email": self.email, "password": self.password.as_str(),
            "username": self.username, "displayName": self.display_name,
        });
        if let Some(verification) = &self.verification {
            body["challenge"] = json!(verification.challenge);
            body["code"] = json!(verification.code.as_str());
        }
        body
    }
}

#[derive(Clone, Debug)]
pub enum Error {
    PendingDeletion {
        deletion_id: String,
        delete_at: chrono::DateTime<chrono::FixedOffset>,
    },
    Network,
    Timeout,
    InvalidResponse,
    PlaylistDescriptionTooLong,
    Http {
        status: u16,
        code: Option<ErrorCode>,
        retry_after: Option<Duration>,
    },
    HumanCheck,
    LegacyHumanCheck,
    Proof,
    Expired,
    Vault,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    AccountPendingDeletion,
    SessionNotFound,
    SessionRefreshRequired,
    InvalidCurrentPassword,
    FeatureUnavailable,
    EmailUnavailable,
    EmailAlreadyUsed,
    UsernameTaken,
    InvalidUsername,
    EmailCodeRequired,
    InvalidEmailCode,
    InvalidCredentials,
    AccountNotFound,
    InvalidRefreshToken,
    RefreshSessionExpired,
    PowExpired,
    PowReused,
    #[serde(other)]
    Other,
}

impl Error {
    pub fn message(&self) -> &'static str {
        match self {
            Self::PendingDeletion { .. } => "Account scheduled for deletion",
            Self::Network => {
                "Unable to reach the Oryva server. Check your connection and try again."
            }
            Self::Timeout => "The Oryva server took too long to respond. Try again.",
            Self::InvalidResponse => "The Oryva server returned an unexpected response.",
            Self::PlaylistDescriptionTooLong => "The description and its playlist metadata exceed 2,000 characters.",
            Self::HumanCheck => {
                "This server requires a browser verification. Use the legacy desktop client to sign in."
            }
            Self::LegacyHumanCheck => "Check your email and password. Older accounts need browser verification in the classic app.",
            Self::Proof => "The sign-in check could not be completed. Try again.",
            Self::Expired => "Your session has expired. Sign in again.",
            Self::Vault => "The system credential store is unavailable. Unlock it and try again.",
            Self::Http { code: Some(ErrorCode::InvalidCurrentPassword), .. } => "Current password is incorrect.",
            Self::Http { code: Some(ErrorCode::FeatureUnavailable), .. } => "The requested data is unavailable on this Oryva server.",
            Self::Http { code: Some(ErrorCode::EmailAlreadyUsed | ErrorCode::EmailUnavailable), .. } => "This email is already in use.",
            Self::Http { code: Some(ErrorCode::UsernameTaken), .. } => "This username is already taken. Please choose another.",
            Self::Http { code: Some(ErrorCode::InvalidUsername), .. } => "Username must be 3-30 lowercase letters, numbers, or underscores.",
            Self::Http { code: Some(ErrorCode::InvalidEmailCode), .. } => "The code is incorrect or expired.",
            Self::Http {
                status: 401,
                code: Some(ErrorCode::InvalidCredentials | ErrorCode::AccountNotFound),
                ..
            } => "Email or password is incorrect.",
            Self::Http { status: 429, .. } => "Too many requests. Wait a moment and try again.",
            Self::Http {
                status: 500..=599, ..
            } => "The Oryva server is temporarily unavailable.",
            Self::Http { status: 403, .. } => "The Oryva server refused the request.",
            Self::Http { status: 404, .. } => {
                "The requested data is unavailable on this Oryva server."
            }
            Self::Http { status: 409, .. } => {
                "The data changed on the server. Reload it before trying again."
            }
            Self::Http { .. } => "The Oryva server could not complete the request.",
        }
    }
}

/// Short-lived playback metadata from the authenticated Oryva server.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinerAudioStream {
    pub url: String,
    pub mime_type: String,
    pub codec: Option<String>,
    pub size: u64,
}

pub struct AccountClient {
    #[cfg(test)]
    test_origin: Option<String>,
    http: Client,
    legacy_login: Client,
    vault: Box<dyn KeyringAdapter>,
    session: Option<Session>,
    refresh_cooldown: Option<(Instant, Error)>,
    forget_pending: bool,
    session_dirty: bool,
    // Scoped to the current refresh token. Never extend on successive failures.
    recovery_until: Option<Instant>,
}

/// The server has already revoked the session. A locked vault can delay only
/// removal of the local copy, never the sign-out itself.
#[derive(Debug, PartialEq, Eq)]
pub enum VaultCleanup {
    Cleared,
    Pending,
}

pub mod comments;

impl AccountClient {
    pub fn new() -> Result<Self, Error> {
        Self::with_vault(Box::new(KeyringImpl))
    }

    fn with_vault(vault: Box<dyn KeyringAdapter>) -> Result<Self, Error> {
        let client = || {
            Client::builder()
                .connect_timeout(Duration::from_secs(6))
                .timeout(Duration::from_secs(15))
                .redirect(Policy::none())
                .https_only(true)
        };
        Ok(Self {
            #[cfg(test)]
            test_origin: None,
            http: client().build().map_err(|_| Error::Network)?,
            legacy_login: client()
                .cookie_store(true)
                .build()
                .map_err(|_| Error::Network)?,
            vault,
            session: None,
            refresh_cooldown: None,
            forget_pending: false,
            session_dirty: false,
            recovery_until: None,
        })
    }

    pub fn restore(&mut self) -> Result<Option<User>, Error> {
        if self.session.is_none() {
            if self.forget_pending {
                self.delete_saved()?;
            }
            let Some(saved) = self
                .vault
                .get_password(VAULT_SERVICE, VAULT_ENTRY)
                .map_err(|_| Error::Vault)?
            else {
                return Ok(None);
            };
            let saved = Zeroizing::new(saved);
            self.restore_saved(&saved, now_ms(), Instant::now())?;
        }
        self.me().map(Some)
    }

    fn restore_saved(&mut self, saved: &str, wall_ms: i64, now: Instant) -> Result<(), Error> {
        let session: Session = serde_json::from_str(saved).map_err(|_| Error::InvalidResponse)?;
        #[cfg(not(target_os = "android"))]
        if session.legacy_player.is_some() {
            self.session_dirty = true;
        }
        // A restart must not grant a fresh window. Keep even a spent marker
        // so another timeout for the same token cannot start the timer again.
        self.recovery_until = session.recovery_deadline_ms.map(|deadline| {
            match deadline.saturating_sub(wall_ms) {
                ms @ 1..=120_000 => now + Duration::from_millis(ms as u64),
                _ => now,
            }
        });
        self.session = Some(session);
        Ok(())
    }

    pub fn login(&mut self, email: &str, password: &str) -> Result<User, Error> {
        let (backend, response) = match self.login_at(Backend::Hyprr, email, password) {
            Ok(response) => (Backend::Hyprr, response),
            Err(
                Error::Network
                | Error::Http {
                    status: 500..=599, ..
                }
                | Error::Http {
                    status: 401,
                    code: Some(ErrorCode::InvalidCredentials | ErrorCode::AccountNotFound),
                    ..
                },
            ) => (
                Backend::Liner,
                self.login_at(Backend::Liner, email, password).map_err(|error| match error {
                    Error::HumanCheck => Error::LegacyHumanCheck,
                    other => other,
                })?,
            ),
            Err(error) => return Err(error),
        };
        self.adopt_session(backend, response)
    }

    pub fn email_capabilities(&self) -> Result<EmailCapabilities, Error> {
        send(&self.http, Method::GET, endpoint(ACCOUNT_API, &["v1", "auth", "email-capabilities"]), None, None)
    }

    pub fn request_email_code(&self, email: &str, reset: bool) -> Result<EmailReceipt, Error> {
        let purpose = if reset { "reset" } else { "register" };
        send::<EmailReceipt>(&self.http, Method::POST, endpoint(ACCOUNT_API, &["v1", "auth", "email-code"]),
            None, Some(json!({ "email": email, "purpose": purpose })))?.validate()
    }

    pub fn reset_password(&self, email: &str, password: &str, verification: &Verification) -> Result<(), Error> {
        send::<Value>(&self.http, Method::POST, endpoint(ACCOUNT_API, &["v1", "auth", "reset-password"]),
            None, Some(json!({
                "email": email, "password": password, "challenge": verification.challenge,
                "code": verification.code.as_str(),
            }))).map(|_| ())
    }

    pub fn register(&mut self, input: &Registration) -> Result<User, Error> {
        // Never send registration or email codes to the legacy login fallback.
        let response = self.auth_request(Backend::Hyprr, "register", &input.email, || input.body())?;
        self.adopt_session(Backend::Hyprr, response)
    }

    fn adopt_session(&mut self, backend: Backend, response: LoginResponse) -> Result<User, Error> {
        if response.user.id.is_empty()
            || response.tokens.access_token.is_empty()
            || response.tokens.refresh_token.is_empty()
        {
            return Err(Error::InvalidResponse);
        }
        self.session = Some(Session {
            backend,
            tokens: response.tokens,
            legacy_player: None,
            recovery_deadline_ms: None,
        });
        self.session_dirty = true;
        self.refresh_cooldown = None;
        self.recovery_until = None;
        // Login works for this run even if an otherwise working desktop has a
        // locked keyring. The caller reports the failure and offers a retry.
        Ok(response.user)
    }

    pub fn save_session(&mut self) -> Result<(), Error> {
        if !self.session_dirty {
            return Ok(());
        }
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        let saved = Zeroizing::new(serde_json::to_string(session).map_err(|_| Error::Vault)?);
        self.vault
            .set_password(VAULT_SERVICE, VAULT_ENTRY, &saved)
            .map_err(|_| Error::Vault)?;
        self.forget_pending = false;
        self.session_dirty = false;
        Ok(())
    }

    fn delete_saved(&mut self) -> Result<(), Error> {
        self.forget_pending = true;
        self.vault
            .delete_password(VAULT_SERVICE, VAULT_ENTRY)
            .map_err(|_| Error::Vault)?;
        self.forget_pending = false;
        Ok(())
    }

    pub fn logout(&mut self) -> Result<(), Error> {
        self.delete_saved()?;
        self.refresh_cooldown = None;
        self.recovery_until = None;
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        let result = send::<Value>(
            &self.http,
            Method::POST,
            endpoint(session.backend.origin(), &["v1", "auth", "logout"]),
            Some(&session.tokens.access_token),
            Some(json!({ "refreshToken": session.tokens.refresh_token })),
        );
        // An expired access token must not stop local sign-out.
        match result {
            Ok(_) | Err(Error::Http { status: 401, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn has_session(&self) -> bool {
        self.session.is_some()
    }

    pub fn account_key(&self, user: &User) -> Option<String> {
        self.session
            .as_ref()
            .map(|session| format!("{}:{}", session.backend.name(), user.id))
    }

    pub fn legacy_player(&self, owner: &str) -> Option<&[u8]> {
        let (expected, player) = self.session.as_ref()?.legacy_player.as_ref()?;
        (expected == owner).then_some(player.as_bytes())
    }

    pub fn finish_player_import(&mut self) {
        if let Some(session) = self.session.as_mut() {
            self.session_dirty |= session.legacy_player.take().is_some();
        }
    }

    fn login_at(
        &self,
        backend: Backend,
        email: &str,
        password: &str,
    ) -> Result<LoginResponse, Error> {
        self.auth_request(backend, "login", email, || json!({ "email": email, "password": password }))
    }

    fn auth_request(
        &self,
        backend: Backend,
        purpose: &str,
        email: &str,
        make_body: impl Fn() -> Value,
    ) -> Result<LoginResponse, Error> {
        let client = match backend {
            Backend::Hyprr => &self.http,
            Backend::Liner => &self.legacy_login,
        };
        for attempt in 0..2 {
            let proof = challenge(client, backend, purpose, email);
            let result = proof.and_then(|proof| {
                let mut body = make_body();
                if let Some(proof) = proof {
                    body["pow"] = proof;
                }
                send(
                    client,
                    Method::POST,
                    endpoint(backend.origin(), &["v1", "auth", purpose]),
                    None,
                    Some(body),
                )
            });
            if attempt == 0
                && matches!(
                    result,
                    Err(Error::Proof
                        | Error::Http {
                            code: Some(ErrorCode::PowExpired | ErrorCode::PowReused),
                            ..
                        })
                )
            {
                continue;
            }
            return result;
        }
        unreachable!()
    }

    pub fn forget_revoked_session(&mut self) -> VaultCleanup {
        self.session = None;
        self.refresh_cooldown = None;
        self.recovery_until = None;
        self.session_dirty = false;
        if self.delete_saved().is_ok() {
            VaultCleanup::Cleared
        } else {
            VaultCleanup::Pending
        }
    }

    fn expire<T>(&mut self) -> Result<T, Error> {
        Err(match self.forget_revoked_session() {
            VaultCleanup::Cleared => Error::Expired,
            VaultCleanup::Pending => Error::Vault,
        })
    }

    fn refresh(&mut self) -> Result<(), Error> {
        if let Some((until, error)) = &self.refresh_cooldown {
            if *until > Instant::now() {
                return Err(error.clone());
            }
        }
        let session = self.session.as_ref().ok_or(Error::Expired)?;
        let response = send(
            &self.http,
            Method::POST,
            self.api_url(&["v1", "auth", "refresh"])?,
            None,
            Some(json!({ "refreshToken": session.tokens.refresh_token })),
        );
        self.finish_refresh(response, Instant::now())
    }

    fn finish_refresh(&mut self, response: Result<Tokens, Error>, now: Instant) -> Result<(), Error> {
        let session = self.session.as_ref().ok_or(Error::Expired)?;
        let mut tokens = match response.and_then(|tokens| {
            if tokens.access_token.is_empty() {
                Err(Error::InvalidResponse)
            } else {
                Ok(tokens)
            }
        }) {
            Ok(tokens) => tokens,
            Err(Error::Http {
                status: 401 | 403,
                code: Some(ErrorCode::InvalidRefreshToken | ErrorCode::RefreshSessionExpired),
                ..
            }) => {
                if let Some(until) = self.recovery_until.filter(|until| *until > now) {
                    let retry = until.min(now + Duration::from_secs(10));
                    self.refresh_cooldown = Some((retry, Error::Network));
                    return Err(Error::Network);
                }
                return self.expire();
            }
            Err(error) => {
                // A missing or malformed success body can hide server-side rotation.
                // Match the server replay window, including repeated rejections.
                if self.recovery_until.is_none()
                    && matches!(error, Error::Network | Error::Timeout | Error::InvalidResponse)
                {
                    self.recovery_until = Some(now + Duration::from_secs(120));
                    if let Some(session) = self.session.as_mut() {
                        session.recovery_deadline_ms = Some(now_ms() + 120_000);
                    }
                    self.session_dirty = true;
                    let _ = self.save_session();
                }
                let delay = match &error {
                    Error::Http {
                        status: 429 | 500..=599,
                        retry_after,
                        ..
                    } => retry_after.unwrap_or(Duration::from_secs(30)),
                    _ => Duration::from_secs(5),
                };
                self.refresh_cooldown = Some((now + delay, error.clone()));
                return Err(error);
            }
        };
        if tokens.refresh_token.is_empty() {
            tokens
                .refresh_token
                .clone_from(&session.tokens.refresh_token);
        }
        if tokens.refresh_token != session.tokens.refresh_token {
            self.recovery_until = None;
        }
        let session = self.session.as_mut().ok_or(Error::Expired)?;
        session.recovery_deadline_ms = session.recovery_deadline_ms.filter(|_| self.recovery_until.is_some());
        session.tokens = tokens;
        self.session_dirty = true;
        self.refresh_cooldown = None;
        // Keep the rotated tokens in memory even if the keyring is temporarily
        // locked. The next synchronization retries storing them.
        let _ = self.save_session();
        Ok(())
    }

    fn get<T: DeserializeOwned>(&mut self, url: Url) -> Result<T, Error> {
        self.request(Method::GET, url, None)
    }

    fn request<T: DeserializeOwned>(
        &mut self,
        method: Method,
        url: Url,
        body: Option<Value>,
    ) -> Result<T, Error> {
        self.request_status(method, url, body, None)
    }

    fn request_status<T: DeserializeOwned>(
        &mut self, method: Method, url: Url, body: Option<Value>, expected: Option<u16>,
    ) -> Result<T, Error> {
        let expiry = self.session.as_ref().ok_or(Error::Expired)?.tokens.expiry();
        let now = now_ms();
        let mut refreshed = false;
        if let Some(expiry) = expiry.filter(|expiry| *expiry <= now + 120_000) {
            match self.refresh() {
                Ok(()) => refreshed = true,
                Err(error) if expiry <= now || self.session.is_none() => return Err(error),
                Err(_) => {}
            }
        }
        let request = |client: &Self| {
            let session = client.session.as_ref().ok_or(Error::Expired)?;
            send_status(
                &client.http,
                method.clone(),
                url.clone(),
                Some(&session.tokens.access_token),
                body.clone(),
                expected,
            )
        };
        if expected.is_some() && refreshed { self.save_session()?; }
        let mut result = request(self);
        let needs_refresh = matches!(result, Err(Error::Http { status: 401, .. }))
            || matches!(result, Err(Error::Http {
                status: 409, code: Some(ErrorCode::SessionRefreshRequired), ..
            }));
        if !refreshed && needs_refresh {
            self.refresh()?;
            if expected.is_some() { self.save_session()?; }
            result = request(self);
        }
        result
    }

    fn api_url(&self, path: &[&str]) -> Result<Url, Error> {
        #[cfg(test)]
        if let Some(origin) = &self.test_origin { return Ok(endpoint(origin, path)); }
        Ok(endpoint(
            self.session
                .as_ref()
                .ok_or(Error::Expired)?
                .backend
                .origin(),
            path,
        ))
    }

    /// Same endpoint as the Electron resolver. The token remains on the
    /// account worker; the returned presigned media URL is used anonymously.
    pub fn resolve_liner_audio(&mut self, video_id: &str) -> Result<Option<LinerAudioStream>, Error> {
        if video_id.len() != 11 || !video_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            return Err(Error::InvalidResponse);
        }
        let url = self.api_url(&["v1", "tracks", video_id, "playback"])?;
        match self.request(Method::POST, url, Some(json!({}))) {
            Err(Error::Http { status: 404, .. }) => {
                crate::catalog::playback_debug(format_args!("stage=server_response track={video_id} http_status=404"));
                Ok(None)
            }
            result => result,
        }
    }

    pub fn me(&mut self) -> Result<User, Error> {
        let user: User = self.get(self.api_url(&["v1", "me"])?)?;
        if user.id.is_empty() {
            return Err(Error::InvalidResponse);
        }
        Ok(user)
    }

    pub fn update_privacy(&mut self, patch: Privacy) -> Result<User, Error> {
        let body = serde_json::to_value(patch).map_err(|_| Error::InvalidResponse)?;
        self.update_profile(body)
    }

    pub fn update_profile(&mut self, body: serde_json::Value) -> Result<User, Error> {
        self.request(Method::PATCH, self.api_url(&["v1", "me"])?, Some(body))
    }

    pub fn profile(&mut self, id: &str) -> Result<Profile, Error> {
        self.get(self.api_url(&["v1", "users", id])?)
    }

    pub fn profile_customization(&mut self) -> Result<crate::catalog::ProfileCustomization, Error> {
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        self.get(endpoint(LEGACY_API, &["v1", "me", "profile-customization", backend]))
    }

    pub fn save_profile_music(&mut self, patch: Value) -> Result<crate::catalog::ProfileCustomization, Error> {
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let url = endpoint(LEGACY_API, &["v1", "me", "profile-customization", backend]);
        self.request(Method::PATCH, url, Some(patch))
    }

    pub fn follow_list(&mut self, owner: &str, following: bool) -> Result<Vec<crate::catalog::PublicProfile>, Error> {
        let session = self.session.as_ref().ok_or(Error::Expired)?;
        let (backend, id) = owner.split_once(':').ok_or(Error::InvalidResponse)?;
        if backend != session.backend.name() || id.is_empty() || matches!(id, "." | "..") {
            return Err(Error::InvalidResponse);
        }
        let kind = if following { "following" } else { "followers" };
        let mut people: Vec<crate::catalog::PublicProfile> = self.get(self.api_url(&["v1", "users", id, kind])?)?;
        for person in &mut people {
            person.backend = backend.to_owned();
            if person.social.username.is_empty() { person.social.username.clone_from(&person.social.id); }
        }
        Ok(people)
    }

    pub fn follow_user(&mut self, id: &str, follow: bool) -> Result<(bool, Option<u64>), Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Receipt { is_following: bool, followers_count: u64 }
        let url = self.api_url(&["v1", "users", id, "follow"])?;
        let method = if follow { Method::POST } else { Method::DELETE };
        let receipt: Option<Receipt> = self.request(method, url, Some(json!({})))?;
        if let Some(receipt) = receipt {
            return Ok((receipt.is_following, Some(receipt.followers_count)));
        }
        // Some backends return 204. Re-read instead of repeating a write.
        let profile = self.profile(id)?;
        if profile.id != id { return Err(Error::InvalidResponse); }
        Ok((profile.is_following.ok_or(Error::InvalidResponse)?, profile.followers_count))
    }

    pub fn upload_banner(&mut self, jpeg: &[u8]) -> Result<String, Error> {
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let url = endpoint(LEGACY_API, &["v1", "me", "profile-customization", backend]);
        let banner = format!("data:image/jpeg;base64,{}", general_purpose::STANDARD.encode(jpeg));
        let value: Value = self.request(Method::PATCH, url, Some(json!({"banner": banner})))?;
        value["banner"].as_str().filter(|s| !s.is_empty()).map(str::to_owned).ok_or(Error::InvalidResponse)
    }

    pub fn upload_avatar(&mut self, jpeg: &[u8]) -> Result<User, Error> {
        let url = self.api_url(&["v1", "me", "avatar"])?;
        let data = format!("data:image/jpeg;base64,{}", general_purpose::STANDARD.encode(jpeg));
        let response: Value = self.request(Method::POST, url.clone(), Some(json!({"dataUrl":data})))?;
        let value = response["avatarUrl"].as_str().filter(|s| !s.is_empty()).ok_or(Error::InvalidResponse)?;
        let avatar = if value.starts_with("data:image/") {
            value.to_owned()
        } else {
            let mut avatar = url.join(value).map_err(|_| Error::InvalidResponse)?;
            if avatar.scheme() != "https" { return Err(Error::InvalidResponse); }
            avatar.query_pairs_mut().append_pair("v", &now_ms().to_string());
            avatar.to_string()
        };
        self.update_profile(json!({"avatarUrl": avatar}))
    }

    pub fn playlists(&mut self) -> Result<Vec<UserPlaylist>, Error> {
        self.get::<Page<UserPlaylist>>(self.api_url(&["v1", "me", "playlists"])?)
            .map(|page| page.items)
    }

    pub fn saved_playlists(&mut self) -> Result<Vec<Playlist>, Error> {
        let url = self.api_url(&["v1", "me", "library", "playlists"])?;
        let page: Page<Value> = self.get(url.clone())?;
        Ok(page.items.iter().filter_map(|entry| saved_playlist(entry, &url)).collect())
    }

    pub fn saved_collections(&mut self, kind: DetailKind) -> Result<Vec<(SearchResult, i64)>, Error> {
        let url = self.api_url(&["v1", "me", "library", kind.endpoint()])?;
        let page: Page<Value> = self.get(url.clone())?;
        Ok(page.items.iter().filter_map(|entry| {
            let item = saved_collection(kind, entry, &url)?;
            Some((item, entry.get("savedAt").and_then(expiry_ms).unwrap_or_default()))
        }).collect())
    }

    pub fn set_saved_collection(&mut self, snapshot: &SearchResult, saved: bool) -> Result<(), Error> {
        let (kind, id, body) = match snapshot {
            SearchResult::Album(album) => (DetailKind::Album, &album.id, json!(album)),
            SearchResult::Artist(artist) => (DetailKind::Artist, &artist.id, json!(artist)),
            _ => return Err(Error::InvalidResponse),
        };
        let url = self.api_url(&["v1", "me", "library", kind.endpoint(), id])?;
        let (method, body) = if saved { (Method::PUT, Some(json!({"snapshot": body}))) }
            else { (Method::DELETE, None) };
        self.request::<Value>(method, url, body).map(drop)
    }

    pub fn set_saved_playlist(&mut self, snapshot: &Playlist, saved: bool) -> Result<(), Error> {
        let url = self.api_url(&["v1", "me", "library", "playlists", &snapshot.id])?;
        let (method, body) = if saved {
            (Method::PUT, Some(json!({ "snapshot": snapshot })))
        } else {
            (Method::DELETE, None)
        };
        self.request::<Value>(method, url, body).map(drop)
    }

    pub fn playlist(&mut self, id: &str) -> Result<UserPlaylistDetails, Error> {
        let url = self.api_url(&["v1", "me", "playlists", id])?;
        let mut page: UserPlaylistDetails = self.get(url.clone())?;
        for item in &mut page.items {
            resolve_cover(&url, &mut item.track);
        }
        Ok(page)
    }

    /// Only for display. Writes, reconciliation and imports always use playlist().
    pub fn display_playlist(&mut self, summary: &UserPlaylist, cache: &crate::artwork_cache::ArtworkCache)
        -> Result<UserPlaylistDetails, Error>
    {
        let url = self.api_url(&["v1", "me", "playlists", &summary.id])?;
        let key = format!("playlist:{}", summary.id);
        let mut page = if let Some(page) = cache.read(&key, Duration::MAX)
            .and_then(|bytes| serde_json::from_slice::<UserPlaylistDetails>(&bytes).ok())
            .filter(|page| page.playlist.id == summary.id && page.playlist.revision == summary.revision
                && page.playlist.updated_at == summary.updated_at && !summary.updated_at.is_empty())
        {
            page
        } else {
            // Preserve the wire shape of both catalog and imported tracks.
            let raw: Value = self.get(url.clone())?;
            let bytes = serde_json::to_vec(&raw).map_err(|_| Error::InvalidResponse)?;
            let page: UserPlaylistDetails = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)?;
            if page.playlist.id != summary.id { return Err(Error::InvalidResponse); }
            let _ = cache.store(&key, &bytes);
            page
        };
        for item in &mut page.items {
            resolve_cover(&url, &mut item.track);
        }
        Ok(page)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_playback(&mut self, playback_id: &str, listening_id: &str, listened_at_ms: u64,
        track: &Track, context: Option<&str>, played_ms: u64, duration_ms: u64,
        completed: bool, skipped: bool, seek_backward: bool, loop_count: u32) -> Result<(), Error> {
        let url = self.api_url(&["v1", "me", "playback", "events"])?;
        let context = context.map(|value| {
            let (kind, id) = match value.split_once(':') {
                Some((kind, id)) => (kind, Some(id)),
                None if value == "my-vibe" => ("radio", Some("vibe")),
                None if value == "likes" => ("playlist", Some("likes")),
                None if value == "recent" => ("recent", None),
                None if value.contains("search") => ("search", None),
                None => ("explore", Some(value)),
            };
            if let Some(id) = id { json!({"type": kind, "id": id}) } else { json!({"type": kind}) }
        });
        let mut body = json!({
            "playbackSessionId": playback_id, "listeningSessionId": listening_id,
            "trackId": track.id, "trackSnapshot": track_body(track)["trackSnapshot"],
            "playedDurationMs": played_ms, "trackDurationMs": duration_ms,
            "completionRate": if duration_ms > 0 { (played_ms as f64 / duration_ms as f64).min(1.0) } else { 0.0 },
            "completed": completed, "skipped": skipped, "loopCount": loop_count,
            "hasSeekBackward": seek_backward,
        });
        if let Some(context) = context { body["context"] = context; }
        if duration_ms == 0 { body.as_object_mut().expect("playback object").remove("trackDurationMs"); }
        if self.session.as_ref().is_some_and(|session| session.backend.name() == "hyprr") {
            if let Some(time) = chrono::DateTime::from_timestamp_millis(listened_at_ms as i64) {
                body["listenedAt"] = json!(time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            }
        }
        self.request::<Value>(Method::POST, url, Some(body)).map(drop)
    }

    pub fn set_liked(&mut self, track: &Track, liked: bool) -> Result<(), Error> {
        let url = self.api_url(&["v1", "me", "library", "tracks", &track.id])?;
        let (method, body) = if liked {
            (Method::PUT, Some(track_body(track)))
        } else {
            (Method::DELETE, None)
        };
        self.request::<Value>(method, url, body).map(drop)
    }

    pub fn create_playlist(&mut self, title: &str) -> Result<UserPlaylist, Error> {
        self.create_playlist_with_description(title, "")
    }

    pub fn create_playlist_with_description(&mut self, title: &str, description: &str) -> Result<UserPlaylist, Error> {
        let url = self.api_url(&["v1", "me", "playlists"])?;
        let mut body = json!({ "title": title, "isPublic": false });
        if !description.is_empty() {
            body["description"] = json!(edit_playlist_description("", description, None)?);
        }
        self.request(Method::POST, url, Some(body))
    }

    pub fn linked_provider(&mut self, provider: crate::integrations::Provider) -> Result<Option<crate::integrations::Access>, Error> {
        let reply = self.provider_session(crate::integrations::ProviderRequest::Read(provider, 0))?;
        Ok(reply.session.filter(|access| access.active()))
    }

    pub fn provider_session(&mut self, request: crate::integrations::ProviderRequest) -> Result<crate::integrations::ProviderSession, Error> {
        use crate::integrations::{Provider, ProviderRequest, ProviderSession, yandex_update};
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let url = |provider: Provider| endpoint(LEGACY_API, &["v1", "me", "integration-sessions", backend, provider.name()]);
        match request {
            ProviderRequest::Read(provider, known) => {
                let mut url = url(provider);
                if known > 0 {
                    url.query_pairs_mut().append_pair("revision", &known.to_string());
                }
                self.get(url)
            }
            ProviderRequest::SetYandex { revision, session } => {
                #[derive(Deserialize)]
                struct Reply { revision: u64 }
                let reply: Reply = self.request(Method::PUT, url(Provider::Yandex),
                    Some(yandex_update(revision, &session)))?;
                Ok(ProviderSession { revision: reply.revision, session })
            }
            ProviderRequest::DisconnectYoutube(revision) => {
                self.request(Method::PUT, url(Provider::Youtube),
                    Some(json!({"revision": revision, "session": null})))
            }
        }
    }

    pub(crate) fn element_session<T: DeserializeOwned>(
        &mut self, known: u64, update: Option<Value>,
    ) -> Result<T, Error> {
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let mut url = endpoint(LEGACY_API, &["v1", "me", "integration-sessions", backend, "element"]);
        if update.is_some() {
            return self.request(Method::PUT, url, update);
        }
        if known > 0 {
            url.query_pairs_mut().append_pair("revision", &known.to_string());
        }
        self.get(url)
    }

    pub(crate) fn youtube_session<T: DeserializeOwned>(
        &mut self, known: u64, update: Option<Value>,
    ) -> Result<T, Error> {
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let mut url = endpoint(LEGACY_API, &["v1", "me", "integration-sessions", backend, "youtube"]);
        if update.is_some() {
            return self.request(Method::PUT, url, update);
        }
        if known > 0 {
            url.query_pairs_mut().append_pair("revision", &known.to_string());
        }
        self.get(url)
    }

    pub(crate) fn youtube_legacy_revision(&mut self, disconnect: bool) -> Result<Option<u64>, Error> {
        if !matches!(self.session.as_ref().map(|s| s.backend), Some(Backend::Liner)) {
            return Ok(None);
        }
        #[derive(Deserialize)]
        struct Revision { revision: u64 }
        let reply: Revision = if disconnect {
            self.request(Method::POST, self.api_url(&["v1", "me", "youtube-auth", "sign-out"])?, None)?
        } else {
            self.get(self.api_url(&["v1", "me", "youtube-auth-state"])?)?
        };
        Ok(Some(reply.revision))
    }

    pub fn update_playlist(&mut self, id: &str, patch: Value) -> Result<UserPlaylist, Error> {
        let url = self.api_url(&["v1", "me", "playlists", id])?;
        self.request(Method::PATCH, url, Some(patch))
    }

    pub fn set_local_like(&mut self, track_id: &str, entry: Option<LocalEntry>) -> Result<Vec<LocalEntry>, Error> {
        let mut carriers = self.playlists()?.into_iter().filter(|playlist| is_local_likes(&playlist.title));
        let existing = carriers.next();
        if carriers.next().is_some() { return Err(Error::InvalidResponse); }
        let playlist = match (existing, entry.is_some()) {
            (Some(playlist), _) => playlist,
            (None, false) => return Ok(Vec::new()),
            (None, true) => self.create_playlist(LOCAL_LIKES_TITLE)?,
        };
        let current = self.playlist(&playlist.id)?.playlist;
        if !is_local_likes(&current.title) || current.is_public { return Err(Error::InvalidResponse); }
        let previous = current.description.as_deref().unwrap_or_default();
        let mut entries = read_local_entries(previous)?;
        entries.retain(|entry| entry.id != track_id);
        if let Some(entry) = entry { entries.insert(0, entry); }
        let description = with_local_entries(previous, &entries)?;
        self.update_playlist(&playlist.id, json!({"description":description}))?;
        let saved = self.playlist(&playlist.id)?.playlist;
        read_local_entries(saved.description.as_deref().unwrap_or_default())
    }

    pub fn set_local_playlist_track(&mut self, id: &str, track_id: &str, entry: Option<LocalEntry>) -> Result<(), Error> {
        let current = self.playlist(id)?.playlist;
        if is_local_likes(&current.title) { return Err(Error::InvalidResponse); }
        let previous = current.description.as_deref().unwrap_or_default();
        let mut entries = read_local_entries(previous)?;
        entries.retain(|entry| entry.id != track_id);
        if let Some(entry) = entry { entries.push(entry); }
        let description = with_local_entries(previous, &entries)?;
        self.update_playlist(id, json!({"description":description})).map(drop)
    }

    pub fn edit_playlist(&mut self, id: &str, title: &str, description: &str, public: bool) -> Result<UserPlaylist, Error> {
        let current = self.playlist(id)?.playlist;
        let previous = current.description.as_deref().unwrap_or_default();
        let description = edit_playlist_description(previous, description, playlist_cover(previous))?;
        self.update_playlist(id, json!({ "title": title, "description": description, "isPublic": public }))
    }

    pub fn delete_playlist(&mut self, id: &str) -> Result<(), Error> {
        let url = self.api_url(&["v1", "me", "playlists", id])?;
        self.request::<Value>(Method::DELETE, url, None).map(drop)
    }

    pub fn share_playlist(&mut self, id: &str, title: &str) -> Result<String, Error> {
        self.share_link("playlist", id, title)
    }

    pub fn share_profile(&mut self, owner: &str, title: &str) -> Result<String, Error> {
        self.share_link("profile", owner, title)
    }

    fn share_link(&mut self, kind: &str, id: &str, title: &str) -> Result<String, Error> {
        #[derive(Deserialize)]
        struct Share { id: String }
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let share: Share = self.request(Method::POST, endpoint(LEGACY_API, &["v1", "shares"]),
            Some(json!({
                "type": kind,
                "entityId": id,
                "snapshot": { "title": title },
                "authBackend": backend,
            })))?;
        public_share_url(&share.id)
    }

    fn catalog_snapshot(title: &str, subtitle: &str, cover: &str) -> Value {
        let mut snapshot = json!({"title": title});
        if !subtitle.trim().is_empty() { snapshot["subtitle"] = json!(subtitle); }
        if let Ok(url) = Url::parse(cover)
            && url.scheme() == "https" && url.has_host() && url.username().is_empty()
            && url.password().is_none() && url.fragment().is_none() && url.query().is_none() {
            snapshot["coverUrl"] = json!(cover);
        }
        snapshot
    }

    /// Public links for catalog tracks, artists and albums.
    pub fn share_catalog_entity(&mut self, kind: &str, id: &str, title: &str, subtitle: &str, cover_url: &str) -> Result<String, Error> {
        self.share_catalog_with_cover(kind, id, title, subtitle, cover_url, None)
    }

    pub fn share_catalog_with_cover(&mut self, kind: &str, id: &str, title: &str, subtitle: &str, cover_url: &str, jpeg: Option<&[u8]>) -> Result<String, Error> {
        if !matches!(kind, "track" | "album" | "artist") || id.is_empty()
            || ["local:", "daily-mix", "mix-", "yt-account:"].iter().any(|prefix| id.starts_with(*prefix)) {
            return Err(Error::InvalidResponse);
        }
        #[derive(Deserialize)]
        struct Share { id: String }
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let mut snapshot = Self::catalog_snapshot(title, subtitle, cover_url);
        let mut endpoint = endpoint(LEGACY_API, &["v1", "shares"]);
        if let Some(bytes) = jpeg.filter(|b| b.len() <= 120_000)
            && kind == "track" && crate::element::track_link(id).is_some() {
            snapshot["coverJpeg"] = json!(general_purpose::STANDARD.encode(bytes));
            endpoint.set_query(Some("cover=jpeg"));
        }
        let share: Share = self.request(Method::POST, endpoint,
            Some(json!({
                "type": kind, "entityId": id,
                "snapshot": snapshot,
                "authBackend": backend,
            })))?;
        public_share_url(&share.id)
    }

    pub fn change_playlist_cover(&mut self, id: &str, jpeg: Option<&[u8]>) -> Result<UserPlaylist, Error> {
        #[derive(Deserialize)]
        struct Artwork { url: String }

        let current = self.playlist(id)?.playlist;
        let previous = current.description.as_deref().unwrap_or_default();
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let url = endpoint(LEGACY_API, &["v1", "me", "playlist-artwork", backend, id]);
        let (latest, cover) = if let Some(jpeg) = jpeg {
            let placeholder = format!("{LEGACY_API}/v1/playlist-artwork/{}?v={}", "0".repeat(36), "0".repeat(36));
            edit_playlist_description(previous, &playlist_description(previous), Some(&placeholder))?;
            let image = format!("data:image/jpeg;base64,{}", general_purpose::STANDARD.encode(jpeg));
            let artwork: Artwork = self.request(Method::PUT, url.clone(), Some(json!({ "image": image })))?;
            (self.playlist(id)?.playlist, Some(artwork.url))
        } else {
            (current.clone(), None)
        };
        let description = latest.description.as_deref().unwrap_or_default();
        let next = edit_playlist_description(description, &playlist_description(description), cover.as_deref())?;
        let playlist = if next == description { latest } else { self.update_playlist(id, json!({ "description": next }))? };
        if jpeg.is_none() && playlist_cover(previous).is_some_and(|cover| cover.starts_with("https://lane-app.site/v1/playlist-artwork/")) {
            match self.request::<Value>(Method::DELETE, url, None) {
                Ok(_) | Err(Error::Http { status: 404, .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(playlist)
    }

    /// False means the caller must reconcile the ordered prefix before falling back.
    pub fn add_playlist_snapshots(&mut self, id: &str, tracks: &[Track]) -> Result<bool, Error> {
        #[derive(Deserialize)]
        struct Saved {
            added: usize,
            #[serde(default)]
            rejected: usize,
        }
        let url = self.api_url(&["v1", "me", "playlists", id, "tracks"])?;
        let body = json!({"tracks": tracks.iter().map(track_snapshot).collect::<Vec<_>>()});
        match self.request::<Saved>(Method::POST, url, Some(body)) {
            Ok(saved) => Ok(saved.added == tracks.len() && saved.rejected == 0),
            Err(Error::Http { status: 404 | 405 | 413, .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn add_playlist_track(&mut self, id: &str, track: &Track) -> Result<PlaylistItem, Error> {
        let url = self.api_url(&["v1", "me", "playlists", id, "tracks", &track.id])?;
        let mut item: PlaylistItem =
            self.request(Method::POST, url.clone(), Some(track_body(track)))?;
        resolve_cover(&url, &mut item.track);
        Ok(item)
    }

    pub fn remove_playlist_item(&mut self, id: &str, item: &str) -> Result<(), Error> {
        let url = self.api_url(&["v1", "me", "playlists", id, "items", item])?;
        self.request::<Value>(Method::DELETE, url, None).map(drop)
    }

    pub fn move_playlist_item(
        &mut self,
        id: &str,
        item: &str,
        before: Option<&str>,
        revision: f64,
    ) -> Result<UserPlaylistDetails, Error> {
        let url = self.api_url(&["v1", "me", "playlists", id, "items", item, "move"])?;
        let mut details: UserPlaylistDetails = self.request(
            Method::POST,
            url.clone(),
            Some(json!({ "beforeItemId": before, "revision": revision })),
        )?;
        for item in &mut details.items {
            resolve_cover(&url, &mut item.track);
        }
        Ok(details)
    }

    pub fn history(&mut self) -> Result<Vec<HistoryItem>, Error> {
        Ok(self.history_window(None)?.items)
    }

    pub fn history_page(&mut self, cursor: Option<&str>, limit: usize) -> Result<Page<HistoryItem>, Error> {
        self.history_page_with_cache(cursor, limit, None)
    }

    pub fn cached_history(&self, cache: &crate::artwork_cache::ArtworkCache) -> Option<Page<HistoryItem>> {
        let url = self.api_url(&["v1", "me", "history"]).ok()?;
        let bytes = cache.read("history:recent", Duration::from_secs(7 * 86400))?;
        let mut page: Page<HistoryItem> = serde_json::from_slice(&bytes).ok()?;
        for item in &mut page.items { resolve_cover(&url, &mut item.track); }
        Some(page)
    }

    pub fn history_page_with_cache(&mut self, cursor: Option<&str>, limit: usize,
        cache: Option<&crate::artwork_cache::ArtworkCache>) -> Result<Page<HistoryItem>, Error> {
        let mut url = self.api_url(&["v1", "me", "history"])?;
        url.query_pairs_mut().append_pair("limit", &limit.clamp(1, 100).to_string());
        if let Some(cursor) = cursor { url.query_pairs_mut().append_pair("cursor", cursor); }
        let mut page: Page<HistoryItem> = if let Some(cache) = cache.filter(|_| cursor.is_none()) {
            let raw: Value = self.get(url.clone())?;
            let bytes = serde_json::to_vec(&raw).map_err(|_| Error::InvalidResponse)?;
            let page = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)?;
            let _ = cache.store("history:recent", &bytes);
            page
        } else { self.get(url.clone())? };
        for item in &mut page.items { resolve_cover(&url, &mut item.track); }
        Ok(page)
    }

    pub fn history_window(&mut self, start_cursor: Option<&str>) -> Result<Page<HistoryItem>, Error> {
        let mut url = self.api_url(&["v1", "me", "history"])?;
        let mut items = Vec::new();
        let mut cursor = start_cursor.map(str::to_owned);
        let mut seen = std::collections::HashSet::new();
        if let Some(cursor) = &cursor { seen.insert(cursor.clone()); }
        // Same initial limit as RecentPage. Keep a bounded window for the UI.
        for _ in 0..40 {
            if items.len() >= 200 { break; }
            url.query_pairs_mut().clear().append_pair("limit", "50");
            if let Some(cursor) = &cursor {
                url.query_pairs_mut().append_pair("cursor", cursor);
            }
            let page: Page<HistoryItem> = self.get(url.clone())?;
            items.extend(page.items);
            let Some(next) = page.next_cursor else { cursor = None; break };
            if !seen.insert(next.clone()) {
                return Err(Error::InvalidResponse);
            }
            cursor = Some(next);
        }
        for item in &mut items {
            resolve_cover(&url, &mut item.track);
        }
        Ok(Page { items, next_cursor: cursor })
    }

    pub fn mixes(&mut self) -> Result<Vec<DailyMix>, Error> {
        let url = self.api_url(&["v1", "me", "recommendations", "daily-mixes"])?;
        let mut page: Page<DailyMix> = self.get(url.clone())?;
        page.items.truncate(10);
        for mix in &mut page.items {
            // Keep the bounded candidate pool until unavailable/duplicate
            // entries have been removed on the client.
            mix.tracks.truncate(50);
            for track in &mut mix.tracks {
                resolve_cover(&url, track);
            }
        }
        Ok(page.items)
    }

    pub fn pins(&mut self, id: &str) -> Result<Vec<Pin>, Error> {
        self.request_pins(id, None)
    }

    pub fn save_pins(&mut self, id: &str, pins: &[Pin]) -> Result<Vec<Pin>, Error> {
        self.request_pins(id, Some(pins))
    }

    fn request_pins(&mut self, id: &str, pins: Option<&[Pin]>) -> Result<Vec<Pin>, Error> {
        #[derive(Deserialize)]
        struct Pins {
            pins: Option<Vec<Pin>>,
        }
        let backend = self.session.as_ref().ok_or(Error::Expired)?.backend.name();
        let url = endpoint(LEGACY_API, &["v1", "me", "sidebar-pins", backend, id]);
        let result: Pins = if let Some(pins) = pins {
            self.request(Method::PUT, url.clone(), Some(serde_json::json!({ "pins": pins })))?
        } else {
            self.get(url.clone())?
        };
        let mut pins = result.pins.unwrap_or_default();
        for pin in &mut pins {
            if let Some(image) = &mut pin.image_url {
                *image = media_url(&url, image);
            }
        }
        Ok(pins)
    }

    pub fn catalog_details(&mut self, kind: oryva_core::catalog::DetailKind, id: &str)
        -> Result<oryva_core::catalog::Details, Error> {
        let path = ["v1", kind.endpoint(), id];
        let mut url = self.api_url(&path)?;
        let mut details: oryva_core::catalog::Details = match self.get(url.clone()) {
            Ok(details) => details,
            Err(Error::Http { status: 404, .. }) if url.host_str() != Some("lane-app.site") => {
                url = endpoint(LEGACY_API, &path);
                self.get(url.clone())?
            }
            Err(error) => return Err(error),
        };
        use oryva_core::catalog::{Cover, Details};
        let cover = |cover: &mut Option<Cover>| {
            if let Some(cover) = cover { cover.url = media_url(&url, &cover.url); }
        };
        let tracks = match &mut details {
            Details::Album(details) => { cover(&mut details.album.cover); &mut details.tracks }
            Details::Artist(details) => {
                cover(&mut details.artist.cover);
                for release in details.albums.iter_mut().chain(&mut details.singles) { cover(&mut release.cover); }
                &mut details.tracks
            }
            Details::Playlist(details) => { cover(&mut details.playlist.cover); &mut details.tracks }
        };
        for track in tracks { cover(&mut track.track.cover); }
        Ok(details)
    }

    pub fn update_likes(&mut self, id: &str, library: &mut LikedLibrary) -> Result<bool, Error> {
        #[derive(Deserialize)]
        struct Revision {
            revision: String,
        }
        let owner = format!(
            "{}:{id}",
            self.session.as_ref().ok_or(Error::Expired)?.backend.name()
        );
        library.set_owner(owner);
        let revision =
            match self.get::<Revision>(self.api_url(&["v1", "me", "library", "likes-revision"])?) {
                Ok(revision) => Some(revision.revision),
                Err(Error::Http { status: 404, .. }) => None,
                Err(error) => return Err(error),
            };
        if revision.is_some()
            && library.snapshot().and_then(|snapshot| snapshot.revision()) == revision.as_deref()
        {
            return Ok(false);
        }
        let mut url = self.api_url(&["v1", "me", "library", "tracks"])?;
        let token = library.begin_refresh(revision);
        let mut cursor = None::<String>;
        loop {
            url.query_pairs_mut()
                .clear()
                .append_pair("limit", "100")
                .append_pair("fresh", "1");
            if let Some(cursor) = &cursor {
                url.query_pairs_mut().append_pair("cursor", cursor);
            }
            // Retry just this cursor once on a dropped body. Earlier pages
            // remain staged and the previous complete snapshot stays live.
            let page: Page<LikedSong> = match self.get(url.clone()) {
                Err(Error::Network | Error::Timeout) => self.get(url.clone()),
                result => result,
            }.inspect_err(|_| {
                library.cancel_refresh(token);
            })?;
            let result = library.push_page(
                token,
                cursor.as_deref(),
                page.next_cursor.clone(),
                page.items.into_iter().map(|mut item| {
                    resolve_cover(&url, &mut item.track);
                    (item.track.into(), TrackDate::Text(item.liked_at))
                }),
            );
            match result {
                PageResult::Complete => return Ok(true),
                PageResult::Progress => cursor = page.next_cursor,
                _ => return Err(Error::InvalidResponse),
            }
        }
    }
}

fn saved_artwork(snapshot: &Value, base: &Url) -> Option<Cover> {
    let cover = &snapshot["cover"];
    let path = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| media_url(base, s));
    let mut fallback = path(&cover["fallbackUrl"]);
    let url = path(&cover["url"]).or_else(|| path(cover))
        .or_else(|| path(&snapshot["coverUrl"])).or_else(|| path(&snapshot["imageUrl"]))
        .or_else(|| path(&snapshot["avatarUrl"])).or_else(|| fallback.take())?;
    Some(Cover {
        url, fallback_url: fallback,
        width: cover["width"].as_f64().unwrap_or_default(),
        height: cover["height"].as_f64().unwrap_or_default(),
    })
}

fn saved_collection(kind: DetailKind, entry: &Value, url: &Url) -> Option<SearchResult> {
    let key = match kind {
        DetailKind::Album => "album", DetailKind::Artist => "artist",
        DetailKind::Playlist => return saved_playlist(entry, url).map(SearchResult::Playlist),
    };
    let snapshot = entry.get(key).filter(|value| value.is_object()).unwrap_or(entry);
    let id = snapshot.get("id")?.as_str().filter(|id| !id.is_empty())?.to_owned();
    let title = snapshot.get("title").and_then(Value::as_str).filter(|value| !value.is_empty()).unwrap_or(&id);
    let cover = saved_artwork(snapshot, url);
    Some(match kind {
        DetailKind::Album => SearchResult::Album(Album {
            id: id.clone(), title: title.into(), cover,
            year: snapshot.get("year").and_then(Value::as_f64),
            artists: snapshot.get("artists").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|artist| serde_json::from_value::<ArtistCredit>(artist.clone()).ok()).collect(),
        }),
        DetailKind::Artist => SearchResult::Artist(Artist {
            id: id.clone(), name: snapshot.get("name").and_then(Value::as_str)
                .filter(|value| !value.is_empty()).unwrap_or(title).into(), cover,
        }),
        DetailKind::Playlist => unreachable!(),
    })
}

fn saved_playlist(entry: &Value, url: &Url) -> Option<Playlist> {
    let snapshot = entry.get("playlist").filter(|value| value.is_object()).unwrap_or(entry);
    let id = snapshot.get("id")?.as_str().filter(|id| !id.is_empty())?;
    let title = snapshot.get("title").and_then(Value::as_str).filter(|title| !title.is_empty()).unwrap_or(id);
    let author = snapshot.get("author").and_then(Value::as_str).map(str::to_owned);
    let cover = saved_artwork(snapshot, url);
    Some(Playlist { id: id.into(), title: title.into(), author, cover })
}

pub const LOCAL_LIKES_TITLE: &str = "\u{2063}oryva:liked-files";
pub fn is_local_likes(title: &str) -> bool {
    matches!(title, LOCAL_LIKES_TITLE | "\u{2063}lane:liked-files")
}
pub const LOCAL_ITEM_PREFIX: &str = "oryva-local:";

#[derive(Clone, Debug, PartialEq)]
pub struct LocalEntry {
    pub id: String,
    pub title: String,
    pub artists: String,
    pub duration_ms: f64,
    pub device_id: String,
    pub device_name: String,
    pub added_at: f64,
}

type PackedLocalEntry = (String, String, String, f64, String, String, f64);

pub fn read_local_entries(description: &str) -> Result<Vec<LocalEntry>, Error> {
    let mut markers = playlist_markers().captures_iter(description).filter(|marker| &marker[1] == "local");
    let Some(marker) = markers.next() else { return Ok(Vec::new()); };
    // Never overwrite unreadable or ambiguous metadata with an empty list.
    if markers.next().is_some() { return Err(Error::InvalidResponse); }
    let bytes = general_purpose::URL_SAFE_NO_PAD.decode(&marker[2]).map_err(|_| Error::InvalidResponse)?;
    let packed: Vec<PackedLocalEntry> = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)?;
    packed.into_iter().map(|(id, title, artists, duration_ms, device_id, device_name, added_at)| {
        if !id.starts_with("local:") || id.len() > 200 || !duration_ms.is_finite() || !added_at.is_finite() {
            return Err(Error::InvalidResponse);
        }
        Ok(LocalEntry { id, title, artists, duration_ms, device_id, device_name, added_at })
    }).collect()
}

fn with_local_entries(previous: &str, entries: &[LocalEntry]) -> Result<String, Error> {
    let mut markers = String::new();
    if !entries.is_empty() {
        let packed: Vec<PackedLocalEntry> = entries.iter().map(|entry| (
            entry.id.clone(), entry.title.chars().take(80).collect(), entry.artists.chars().take(60).collect(),
            entry.duration_ms.round(), entry.device_id.clone(), entry.device_name.chars().take(40).collect(), entry.added_at,
        )).collect();
        let bytes = serde_json::to_vec(&packed).map_err(|_| Error::InvalidResponse)?;
        markers.push_str("\u{2063}oryva-local:");
        markers.push_str(&general_purpose::URL_SAFE_NO_PAD.encode(bytes));
    }
    for mark in playlist_markers().captures_iter(previous) {
        if &mark[1] != "local" { markers.push_str(mark.get(0).unwrap().as_str().trim_start()); }
    }
    let mut description = playlist_description(previous);
    if !description.is_empty() && !markers.is_empty() { description.push_str("\n\n"); }
    description.push_str(&markers);
    if description.encode_utf16().count() > 2_000 { return Err(Error::PlaylistDescriptionTooLong); }
    Ok(description)
}

fn playlist_markers() -> &'static regex::Regex {
    static MARKERS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\s*\u{2063}(?:oryva|lane)-(cover|local|source):([^\s\u{2063}]+)").unwrap()
    });
    &MARKERS
}

pub fn playlist_description(description: &str) -> String {
    playlist_markers().replace_all(description, "").trim().to_owned()
}

fn playlist_marker<'a>(description: &'a str, kind: &str) -> Option<&'a str> {
    playlist_markers().captures_iter(description)
        .find_map(|marker| (marker.get(1)?.as_str() == kind).then(|| marker.get(2).unwrap().as_str()))
}

pub fn playlist_source(description: &str) -> Option<&str> {
    playlist_marker(description, "source")
}

pub fn playlist_cover(description: &str) -> Option<&str> {
    let url = playlist_marker(description, "cover")?;
    ["https://", "http://", "data:image/jpeg;base64,", "data:image/png;base64,", "data:image/webp;base64,"]
        .iter().any(|prefix| url.starts_with(prefix)).then_some(url)
}

fn edit_playlist_description(previous: &str, text: &str, cover: Option<&str>) -> Result<String, Error> {
    let mut markers = String::new();
    for marker in playlist_markers().captures_iter(previous) {
        if &marker[1] != "cover" {
            markers.push_str(marker.get(0).unwrap().as_str().trim_start());
        }
    }
    if let Some(cover) = cover {
        markers.push_str("\u{2063}oryva-cover:");
        markers.push_str(cover);
    }
    let mut next = playlist_description(text);
    if !next.is_empty() && !markers.is_empty() { next.push_str("\n\n"); }
    next.push_str(&markers);
    if next.encode_utf16().count() > 2_000 { return Err(Error::PlaylistDescriptionTooLong); }
    Ok(next)
}

fn track_body(track: &Track) -> Value {
    let snapshot = track_snapshot(track);
    json!({ "track": snapshot, "trackSnapshot": snapshot })
}

fn track_snapshot(track: &Track) -> oryva_core::catalog::Track {
    let artists = track.artist_list.as_ref().map_or_else(
        || {
            vec![oryva_core::catalog::ArtistCredit {
                id: track.artist_id.clone().unwrap_or_default(),
                name: track.artists.clone(),
            }]
        },
        |credits| {
            credits
                .iter()
                .map(|credit| oryva_core::catalog::ArtistCredit {
                    id: credit.id.clone().unwrap_or_default(),
                    name: credit.name.clone(),
                })
                .collect()
        },
    );
    oryva_core::catalog::Track {
        id: track.id.clone(),
        title: track.title.clone(),
        artists,
        duration_ms: track.duration_ms,
        album: track.album.clone(),
        plays: track.plays,
        cover: (!track.cover_url.is_empty()).then(|| oryva_core::catalog::Cover {
            url: track.cover_url.clone(),
            width: 480.0,
            height: 480.0,
            fallback_url: None,
        }),
        explicit: track.explicit,
        music_video_type: track.music_video_type.clone(),
        catalog_unavailable: track.catalog_unavailable,
        release_date: track.release_date.clone(),
    }
}

fn resolve_cover(base: &Url, track: &mut AccountTrack) {
    track.map_cover_url(|url| media_url(base, url));
}

fn media_url(base: &Url, path: &str) -> String {
    if path.starts_with("element:") { return path.to_owned(); }
    if path.starts_with("data:image/") { return path.to_owned(); }
    if path.starts_with("//") { return format!("https:{path}"); }
    if path.is_empty() || path.starts_with("https://") || path.starts_with("http://") {
        return path.to_owned();
    }
    format!(
        "{}/{}",
        base.origin().ascii_serialization(),
        path.trim_start_matches('/')
    )
}

fn public_share_url(id: &str) -> Result<String, Error> {
    let url = format!("{}{id}", crate::catalog::SHARE_PREFIX);
    crate::catalog::share_token(&url).ok_or(Error::InvalidResponse)?;
    Ok(url)
}

fn endpoint(origin: &str, path: &[&str]) -> Url {
    let mut url = Url::parse(origin).expect("Oryva HTTPS origin");
    url.path_segments_mut()
        .expect("hierarchical URL")
        .extend(path.iter().copied());
    url
}

fn send<T: DeserializeOwned>(
    client: &Client,
    method: Method,
    url: Url,
    bearer: Option<&str>,
    body: Option<Value>,
) -> Result<T, Error> {
    send_status(client, method, url, bearer, body, None)
}

fn send_status<T: DeserializeOwned>(
    client: &Client, method: Method, url: Url, bearer: Option<&str>, body: Option<Value>,
    expected: Option<u16>,
) -> Result<T, Error> {
    let deleting_account = method == Method::DELETE && url.path() == "/v1/me/account";
    let likes_page = method == Method::GET && url.path() == "/v1/me/library/tracks";
    let new_account_login = method == Method::POST
        && url.as_str().strip_prefix(ACCOUNT_API) == Some("/v1/auth/login");
    let label = method == Method::GET && reports_device_name(&url, bearer.is_some());
    let mut request = client
        .request(method, url)
        .header("Accept", "application/json")
        .header("x-client-version", CLIENT_VERSION)
        .header("x-platform", std::env::consts::OS);
    if label && let Some(name) = SESSION_DEVICE_NAME.get() {
        request = request.header("x-device-name", name);
    }
    if let Some(bearer) = bearer {
        request = request.bearer_auth(bearer);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().map_err(|error| {
        if error.is_timeout() {
            Error::Timeout
        } else {
            Error::Network
        }
    })?;
    let status = response.status();
    if !status.is_success() {
        if status.as_u16() == 403
            && matches!(response.url().path(), "/v1/auth/login" | "/v1/auth/challenge")
            && response.headers().get("cf-mitigated").is_some_and(|v| v == "challenge")
        {
            return Err(Error::HumanCheck);
        }
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(|seconds| Duration::from_secs(seconds.min(3600)));
        return Err(security::rejection(status.as_u16(), new_account_login, response.json().ok(), retry_after));
    }
    if expected.is_some_and(|code| code != status.as_u16()) || (deleting_account && status.as_u16() != 204) {
        return Err(Error::InvalidResponse);
    }
    if status.as_u16() == 204 {
        return serde_json::from_value(Value::Null).map_err(|_| Error::InvalidResponse);
    }
    // reqwest's json() reports both a dropped body and a schema mismatch
    // as decode errors. Only a transport failure warrants another GET.
    if likes_page {
        let bytes = response.bytes().map_err(|error| {
            if error.is_timeout() { Error::Timeout } else { Error::Network }
        })?;
        return serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse);
    }
    response.json().map_err(|error| {
        if error.is_timeout() {
            Error::Timeout
        } else {
            Error::InvalidResponse
        }
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Challenge {
    mode: String,
    algorithm: String,
    turnstile: Option<HumanCheck>,
    #[serde(default)]
    token: String,
    #[serde(default)]
    salt: String,
    #[serde(default)]
    difficulty: u32,
    #[serde(default, rename = "memoryKiB")]
    memory_ki_b: u32,
    #[serde(default)]
    iterations: u32,
    #[serde(default)]
    parallelism: u32,
    #[serde(default)]
    hash_length: usize,
    expires_at: Option<String>,
}

#[derive(Deserialize)]
struct HumanCheck {
    mode: String,
    #[serde(default)]
    edge: bool,
}

fn challenge(client: &Client, backend: Backend, purpose: &str, email: &str) -> Result<Option<Value>, Error> {
    let challenge: Challenge = match send(
        client,
        Method::POST,
        endpoint(backend.origin(), &["v1", "auth", "challenge"]),
        None,
        Some(json!({ "purpose": purpose, "email": email })),
    ) {
        Ok(challenge) => challenge,
        Err(Error::Http { status: 404, .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    if challenge
        .turnstile
        .as_ref()
        .is_some_and(|check| check.mode == "required" || check.edge)
    {
        return Err(Error::HumanCheck);
    }
    if challenge.mode == "off" {
        return Ok(None);
    }
    if challenge.algorithm != "argon2id-v1" {
        return if challenge.mode == "required" {
            Err(Error::Proof)
        } else {
            Ok(None)
        };
    }
    solve(challenge).map(Some)
}

fn solve(challenge: Challenge) -> Result<Value, Error> {
    use argon2::{Algorithm, Argon2, Params, Version};
    if challenge.difficulty > 24
        || challenge.memory_ki_b > 128 * 1024
        || challenge.iterations > 8
        || challenge.parallelism > 8
        || !(4..=64).contains(&challenge.hash_length)
    {
        return Err(Error::Proof);
    }
    let params = Params::new(
        challenge.memory_ki_b,
        challenge.iterations,
        challenge.parallelism,
        Some(challenge.hash_length),
    )
    .map_err(|_| Error::Proof)?;
    let hasher = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let salt = general_purpose::URL_SAFE_NO_PAD
        .decode(challenge.salt.as_bytes())
        .or_else(|_| general_purpose::URL_SAFE.decode(challenge.salt.as_bytes()))
        .map_err(|_| Error::Proof)?;
    let remaining = challenge
        .expires_at
        .as_ref()
        .and_then(|date| expiry_ms(&Value::String(date.clone())))
        .map(|expiry| expiry - now_ms())
        .unwrap_or(55_000);
    let deadline =
        Instant::now() + Duration::from_millis((remaining - 3_000).clamp(0, 52_000) as u64);
    let mut hash = vec![0; challenge.hash_length];
    for nonce in 0..(1u32 << (challenge.difficulty + 6)) {
        if Instant::now() >= deadline {
            break;
        }
        let input = format!("{}:{nonce}", challenge.token);
        hasher
            .hash_password_into(input.as_bytes(), &salt, &mut hash)
            .map_err(|_| Error::Proof)?;
        let leading: u32 = hash.iter().take_while(|byte| **byte == 0).count() as u32 * 8
            + hash
                .iter()
                .find(|byte| **byte != 0)
                .map_or(0, |byte| byte.leading_zeros());
        if leading >= challenge.difficulty {
            return Ok(json!({ "token": challenge.token, "nonce": nonce.to_string() }));
        }
    }
    Err(Error::Proof)
}

#[cfg(test)]
mod tests {
    #[test]
    fn public_snapshot_omits_empty_and_private_artwork() {
        for url in ["", "element:42", "https://example.org/a?key=test"] {
            assert_eq!(super::AccountClient::catalog_snapshot("Artist", "", url), serde_json::json!({"title":"Artist"}));
        }
        assert_eq!(super::AccountClient::catalog_snapshot("Song", "Artist", "https://example.org/a"),
            serde_json::json!({"title":"Song","subtitle":"Artist","coverUrl":"https://example.org/a"}));
    }
    mod security_contract;
    use super::*;

    #[derive(Default)]
    struct TestVault(std::sync::Mutex<Option<String>>);

    impl KeyringAdapter for TestVault {
        fn set_password(&self, _: &str, _: &str, value: &str) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(value.into());
            Ok(())
        }
        fn get_password(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn delete_password(&self, _: &str, _: &str) -> Result<(), String> {
            self.0.lock().unwrap().take();
            Ok(())
        }
    }

    #[test]
    #[ignore = "live test account only: provide email and password on separate stdin lines"]
    fn live_integration_restore() {
        use crate::integrations::{Provider, ProviderRequest};
        let mut client = AccountClient::with_vault(Box::<TestVault>::default()).unwrap();
        let mut email = zeroize::Zeroizing::new(String::new());
        let mut password = zeroize::Zeroizing::new(String::new());
        std::io::stdin().read_line(&mut email).unwrap();
        std::io::stdin().read_line(&mut password).unwrap();
        assert!(!email.trim().is_empty() && !password.trim().is_empty());
        let user = client.login(email.trim(), password.trim_end()).expect("test login");
        client.refresh().expect("refresh test session");
        client.save_session().expect("persist refreshed session");
        let mut client = AccountClient::with_vault(client.vault).unwrap();
        let restored = client.restore().expect("restore refreshed session").expect("saved login");
        assert!(restored.id == user.id, "account changed after restore");
        eprintln!("Oryva login OK");
        let playlists = client.playlists().expect("library");
        eprintln!("Yandex import present: {}", playlists.iter().any(|p|
            p.description.as_deref().and_then(playlist_source) == Some("yandex")));
        for provider in [Provider::Yandex, Provider::Youtube] {
            let reply = client.provider_session(ProviderRequest::Read(provider, 0)).unwrap();
            eprintln!("{} linked: {}", provider.name(), reply.session.is_some());
            if let Some(access) = reply.session {
                let check = client.provider_session(ProviderRequest::Read(provider, reply.revision)).unwrap();
                assert_eq!(check.revision, reply.revision);
                assert!(check.session.is_none());
                eprintln!("{} profile: {:?}", provider.name(), access.profile(provider).map(|_| ()));
                if matches!(provider, Provider::Yandex) {
                    let (total, songs) = access.yandex_likes(|| false).unwrap();
                    eprintln!("Yandex metadata: {}/{total}", songs.len());
                }
            }
        }
    }

    fn fixture_client() -> AccountClient {
        let mut client = AccountClient::with_vault(Box::<TestVault>::default()).unwrap();
        client.session = Some(Session {
            backend: Backend::Hyprr,
            legacy_player: None,
            tokens: serde_json::from_value(json!({"accessToken":"a","refreshToken":"r"})).unwrap(),
            recovery_deadline_ms: None,
        });
        client.session_dirty = true;
        client.save_session().unwrap();
        client
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn desktop_import_persists_login_without_storing_queue_in_keyring() {
        let mut client = fixture_client();
        let legacy = r#"{"backend":"liner","tokens":{"accessToken":"new","refreshToken":"r"},"legacy_player":["liner:42","{}"]}"#;
        client.restore_saved(legacy, now_ms(), Instant::now()).unwrap();
        client.save_session().unwrap();
        let saved = client.vault.get_password("", "").unwrap().unwrap();
        let session: Session = serde_json::from_str(&saved).unwrap();
        assert_eq!(session.tokens.access_token, "new");
        assert!(session.legacy_player.is_none());
        assert_eq!(client.legacy_player("liner:42"), Some(&b"{}"[..]));
        assert!(client.legacy_player("hyprr:42").is_none());
    }

    #[test]
    fn pending_capacitor_player_is_bound_to_verified_account_and_survives_rotation() {
        let mut client = fixture_client();
        let legacy = r#"{"backend":"hyprr","tokens":{"accessToken":"a","refreshToken":"r"},"legacy_player":["hyprr:42","{}"]}"#;
        client.restore_saved(legacy, now_ms(), Instant::now()).unwrap();
        client.finish_refresh(Ok(serde_json::from_value(json!({"accessToken":"b","refreshToken":"s"})).unwrap()), Instant::now()).unwrap();
        assert!(client.legacy_player("liner:42").is_none());
        assert!(client.legacy_player("hyprr:43").is_none());
        assert_eq!(client.legacy_player("hyprr:42"), Some(&b"{}"[..]));
        client.finish_player_import();
        assert!(client.legacy_player("hyprr:42").is_none());
        assert!(client.session_dirty);
    }

    #[test]
    fn revoked_session_cannot_be_restored_while_vault_cleanup_is_pending() {
        struct LockedVault(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl KeyringAdapter for LockedVault {
            fn set_password(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
                panic!("revoked credentials must never be saved")
            }
            fn get_password(&self, _: &str, _: &str) -> Result<Option<String>, String> {
                assert!(!self.0.load(std::sync::atomic::Ordering::SeqCst));
                Ok(None)
            }
            fn delete_password(&self, _: &str, _: &str) -> Result<(), String> {
                if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("locked".into());
                }
                Ok(())
            }
        }
        let locked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut client = fixture_client();
        client.vault = Box::new(LockedVault(locked.clone()));
        client.session_dirty = true;
        client.refresh_cooldown = Some((Instant::now(), Error::Timeout));
        client.recovery_until = Some(Instant::now() + Duration::from_secs(120));
        assert_eq!(client.forget_revoked_session(), VaultCleanup::Pending);
        assert!(!client.has_session() && client.forget_pending && !client.session_dirty);
        assert!(client.refresh_cooldown.is_none() && client.recovery_until.is_none());
        client.save_session().unwrap();
        assert!(matches!(client.restore(), Err(Error::Vault)));
        assert!(!client.has_session());
        locked.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(client.restore().unwrap().is_none());
        assert!(!client.forget_pending);
    }

    fn rejection(status: u16, code: ErrorCode) -> Result<Tokens, Error> {
        Err(Error::Http {
            status,
            code: Some(code),
            retry_after: Some(Duration::from_secs(41)),
        })
    }

    #[test]
    fn likes_retries_the_interrupted_cursor_only() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = fixture_client();
        client.test_origin = Some(format!("http://{}", listener.local_addr().unwrap()));
        client.http = Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap();
        let server = std::thread::spawn(move || {
            for (index, body) in [r#"{"revision":"r1"}"#, r#"{"items":[],"nextCursor":"abc"}"#,
                r#"{"items":"#, r#"{"items":[]}"#].into_iter().enumerate() {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut lines = BufReader::new(&stream).lines().map(Result::unwrap);
                assert_eq!(lines.next().unwrap().contains("cursor=abc"), index >= 2);
                lines.find(|line| line.is_empty()).unwrap();
                let len = body.len() + usize::from(index == 2);
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}").unwrap();
            }
        });
        let mut library = LikedLibrary::default();
        assert!(client.update_likes("fixture", &mut library).unwrap());
        assert_eq!(library.snapshot().unwrap().revision(), Some("r1"));
        server.join().unwrap();
    }

    #[test]
    fn login_distinguishes_browser_challenge_from_api_denial() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/v1/auth/login", listener.local_addr().unwrap())).unwrap();
        let server = std::thread::spawn(move || {
            for header in ["cf-mitigated: challenge\r\n", ""] {
                let (mut socket, _) = listener.accept().unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() { break; }
                }
                write!(socket, "HTTP/1.1 403 Forbidden\r\n{header}Content-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let http = Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap();
        let login = || send::<Value>(&http, Method::POST, url.clone(), None, None);
        assert!(matches!(login(), Err(Error::HumanCheck)));
        assert!(matches!(login(), Err(Error::Http { status: 403, .. })));
        server.join().unwrap();
    }

    #[test]
    fn account_transport_reports_native_build_and_honors_rate_limit_over_body() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/v1/auth/refresh", listener.local_addr().unwrap())).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let headers: Vec<_> = BufReader::new(&socket).lines()
                .map(|line| line.unwrap().to_ascii_lowercase())
                .take_while(|line| !line.is_empty()).collect();
            let body = r#"{"code":"INVALID_REFRESH_TOKEN"}"#;
            write!(socket, "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nRetry-After: 43\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            headers
        });
        let http = Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap();
        let response = send(&http, Method::POST, url, None, None);
        let headers = server.join().unwrap();
        assert!(headers.contains(&format!("x-platform: {}", std::env::consts::OS)));
        assert!(headers.contains(&format!("x-client-version: {}-native", env!("CARGO_PKG_VERSION"))));
        let mut client = fixture_client();
        let now = Instant::now();
        assert!(matches!(client.finish_refresh(response, now), Err(Error::Http {
            status: 429, code: Some(ErrorCode::InvalidRefreshToken), ..
        })));
        assert!(client.has_session());
        assert_eq!(client.refresh_cooldown.unwrap().0, now + Duration::from_secs(43));
    }

    #[test]
    fn restart_preserves_only_remaining_refresh_recovery_time() {
        let now = Instant::now();
        let mut client = fixture_client();
        let old = client.vault.get_password("", "").unwrap().unwrap();
        client.restore_saved(&old, 0, now).unwrap();
        assert!(client.recovery_until.is_none());
        client.finish_refresh(Err(Error::Timeout), now).unwrap_err();
        let saved = client.vault.get_password("", "").unwrap().unwrap();
        let end = serde_json::from_str::<Session>(&saved).unwrap().recovery_deadline_ms.unwrap();
        let mut restarted = fixture_client();
        restarted.restore_saved(&saved, end - 5000, now).unwrap();
        let denied = || rejection(401, ErrorCode::InvalidRefreshToken);
        assert!(matches!(restarted.finish_refresh(denied(), now), Err(Error::Network)));
        assert!(restarted.has_session());
        restarted.restore_saved(&saved, end, now).unwrap();
        restarted.finish_refresh(Err(Error::Timeout), now).unwrap_err();
        assert!(matches!(restarted.finish_refresh(denied(), now), Err(Error::Expired)));
        restarted.restore_saved(&saved, end - 120_001, now).unwrap();
        assert!(matches!(restarted.finish_refresh(denied(), now), Err(Error::Expired)));
    }

    #[test]
    fn ambiguous_refresh_has_one_bounded_replay_window() {
        for failure in [Error::Timeout, Error::Network, Error::InvalidResponse] {
            let mut client = fixture_client();
            let start = Instant::now();
            let at = |s| start + Duration::from_secs(s);
            client.finish_refresh(Err(failure), start).unwrap_err();
            client.finish_refresh(Err(Error::Network), at(8)).unwrap_err();
            for (s, code) in [(20, ErrorCode::InvalidRefreshToken), (119, ErrorCode::RefreshSessionExpired)] {
                assert!(matches!(client.finish_refresh(rejection(401, code), at(s)), Err(Error::Network)));
                assert!(client.has_session());
                assert!(client.vault.get_password("", "").unwrap().is_some());
            }
            assert_eq!(client.refresh_cooldown.as_ref().unwrap().0, at(120));
            let revoked = rejection(403, ErrorCode::RefreshSessionExpired);
            assert!(matches!(client.finish_refresh(revoked, at(120)), Err(Error::Expired)));
            assert!(!client.has_session());
            assert!(client.vault.get_password("", "").unwrap().is_none());
        }
    }

    #[test]
    fn transient_http_status_overrides_rejection_body() {
        let mut client = fixture_client();
        let now = Instant::now();
        for status in [429, 500, 503] {
            client.finish_refresh(rejection(status, ErrorCode::InvalidRefreshToken), now).unwrap_err();
            assert_eq!(client.refresh_cooldown.as_ref().unwrap().0, now + Duration::from_secs(41));
            assert!(matches!(client.refresh(), Err(Error::Http { status: s, .. }) if s == status));
        }
        for status in [401, 403] {
            client.finish_refresh(rejection(status, ErrorCode::Other), now).unwrap_err();
            assert!(client.has_session());
        }
        let denied = rejection(401, ErrorCode::InvalidRefreshToken);
        assert!(matches!(client.finish_refresh(denied, now), Err(Error::Expired)));
    }

    #[test]
    fn malformed_success_then_rotation_saves_new_pair_and_resets_recovery() {
        let mut client = fixture_client();
        let now = Instant::now();
        let empty = serde_json::from_value(json!({"accessToken":""})).unwrap();
        assert!(matches!(client.finish_refresh(Ok(empty), now), Err(Error::InvalidResponse)));
        assert!(client.recovery_until.is_some());
        let next = serde_json::from_value(json!({"accessToken":"b","refreshToken":"s"})).unwrap();
        client.finish_refresh(Ok(next), now).unwrap();
        let saved = client.vault.get_password("", "").unwrap().unwrap();
        let restored: Session = serde_json::from_str(&saved).unwrap();
        assert!(restored.tokens.refresh_token == "s" && restored.tokens.access_token == "b");
        assert!(restored.recovery_deadline_ms.is_none());
        assert!(client.refresh_cooldown.is_none() && client.recovery_until.is_none());
    }

    #[test]
    fn email_receipts_bound_cooldown_and_validate_challenge_before_use() {
        let receipt = |challenge: &str, retry_after| {
            serde_json::from_value::<EmailReceipt>(json!({"challenge": challenge, "retryAfter": retry_after}))
                .ok().and_then(|r| r.validate().ok())
        };
        let id = "00000000-0000-0000-0000-000000000000";
        assert!(receipt(id, 3600).is_some());
        assert!(receipt(id, 3601).is_none());
        assert!(receipt(id, -1).is_none());
        assert!(receipt("short", 0).is_none());
        assert!(receipt(&"z".repeat(36), 0).is_none());
        assert!(receipt(&"-".repeat(36), 0).is_none());
        assert!(receipt("0000000-00000-0000-0000-000000000000", 0).is_none());
    }

    #[test]
    fn saved_collections_accept_current_and_legacy_snapshots() {
        let url = Url::parse("https://example.invalid/v1/me/library/albums").unwrap();
        let album = saved_collection(DetailKind::Album, &json!({"id":"a","title":"Album","artists":[{"id":"b","name":"Band"}],"cover":{"url":"/cover.png"}}), &url).unwrap();
        assert!(matches!(album, SearchResult::Album(album) if album.id == "a" && album.artists[0].name == "Band" && album.cover.as_ref().is_some_and(|cover| cover.url == "https://example.invalid/cover.png")));
        let artist = saved_collection(DetailKind::Artist, &json!({"artist":{"id":"b","title":"Band"}}), &url).unwrap();
        assert!(matches!(artist, SearchResult::Artist(artist) if artist.name == "Band"));
        assert!(saved_collection(DetailKind::Album, &json!({"title":"missing ID"}), &url).is_none());
        let art = saved_artwork(&json!({"cover":{"url":" ","fallbackUrl":"/fallback.jpg"}}), &url).unwrap();
        assert_eq!(art.url, format!("{}/fallback.jpg", url.origin().ascii_serialization()));
        assert!(art.fallback_url.is_none());
        let item = saved_playlist(&json!({"playlist":{"id":"p","cover":{"url":"//cdn.invalid/a","fallbackUrl":"/b"}}}), &url).unwrap();
        let art = item.cover.unwrap();
        assert_eq!(art.url, "https://cdn.invalid/a");
        assert!(art.fallback_url.unwrap().ends_with("/b"));
        assert_eq!(saved_artwork(&json!({"avatarUrl":"data:image/png;base64,AAAA"}), &url).unwrap().url, "data:image/png;base64,AAAA");
    }

    #[test]
    fn pre_rename_playlists_keep_private_carrier_art_and_import_source() {
        assert!(is_local_likes("\u{2063}lane:liked-files"));
        assert!(is_local_likes(LOCAL_LIKES_TITLE));
        assert!(!is_local_likes("My liked-files"));
        let desc = "Mix\n\n\u{2063}lane-cover:https://example.invalid/a.png\u{2063}lane-source:spotify\u{2063}lane-local:W10";
        assert_eq!(playlist_description(desc), "Mix");
        assert_eq!(playlist_source(desc), Some("spotify"));
        assert_eq!(playlist_cover(desc), Some("https://example.invalid/a.png"));
        assert!(read_local_entries(desc).unwrap().is_empty());
        let edited = edit_playlist_description(desc, "New", Some("https://example.invalid/b")).unwrap();
        assert_eq!(playlist_source(&edited), Some("spotify"));
        assert_eq!(playlist_cover(&edited), Some("https://example.invalid/b"));
    }

    #[test]
    fn local_marker_matches_original_and_preserves_other_markers() {
        let entry = LocalEntry { id: "local:550e8400-e29b-41d4-a716-446655440000".into(),
            title: "Трек".into(), artists: "Артист".into(), duration_ms: 123000.0,
            device_id: "device".into(), device_name: "PC (Linux)".into(), added_at: 1700000000000.0 };
        let original = "Description\n\n\u{2063}oryva-cover:https://example.invalid/a.png\u{2063}oryva-source:spotify";
        let written = with_local_entries(original, &[entry.clone()]).unwrap();
        assert_eq!(read_local_entries(&written).unwrap(), vec![entry]);
        assert_eq!(playlist_description(&written), "Description");
        assert_eq!(playlist_cover(&written), Some("https://example.invalid/a.png"));
        assert!(written.ends_with("\u{2063}oryva-source:spotify"));
        assert_eq!(with_local_entries(&written, &[]).unwrap(), original);
        assert!(read_local_entries("\u{2063}oryva-local:not-json").is_err());
    }

    #[test]
    fn expiry_accepts_seconds_milliseconds_and_iso() {
        assert_eq!(expiry_ms(&json!(1_800_000_000)), Some(1_800_000_000_000));
        assert_eq!(
            expiry_ms(&json!(1_800_000_000_000_i64)),
            Some(1_800_000_000_000)
        );
        assert_eq!(
            expiry_ms(&json!("2027-01-15T08:00:00Z")),
            Some(1_800_000_000_000)
        );
        assert_eq!(expiry_ms(&json!("unavailable")), None);
    }

    #[test]
    fn proof_uses_the_server_memory_kib_field() {
        let challenge: Challenge = serde_json::from_value(json!({
            "mode": "required", "algorithm": "argon2id-v1", "token": "test-proof",
            "salt": "bmF0aXZlLXRlc3Q", "memoryKiB": 32, "iterations": 1,
            "parallelism": 1, "difficulty": 0, "hashLength": 32
        }))
        .unwrap();
        assert_eq!(
            solve(challenge).unwrap(),
            json!({ "token": "test-proof", "nonce": "0" })
        );
    }

    #[test]
    fn account_ids_are_single_path_segments() {
        assert_eq!(
            endpoint(LEGACY_API, &["v1", "users", "a/b?#@"]).path(),
            "/v1/users/a%2Fb%3F%23@"
        );
    }

    #[test]
    fn saved_playlists_accept_both_server_shapes() {
        let url = endpoint(LEGACY_API, &["v1", "me", "library", "playlists"]);
        let snapshot = json!({"id": "pl-test", "title": "Oryva", "cover": {"url": "/covers/example.jpg"}});
        let direct = saved_playlist(&snapshot, &url).unwrap();
        let wrapped = saved_playlist(&json!({"playlist": snapshot}), &url).unwrap();
        assert_eq!(direct, wrapped);
        assert_eq!(direct.cover.unwrap().url, "https://lane-app.site/covers/example.jpg");
        assert_eq!(saved_playlist(&json!({"id": "pl-older"}), &url).unwrap().title, "pl-older");
    }

    #[test]
    fn playlist_edits_preserve_local_tracks_and_import_metadata() {
        let original = "Before\n\n\u{2063}oryva-local:abc\u{2063}oryva-source:spotify\u{2063}oryva-cover:https://lane-app.site/old";
        assert_eq!(playlist_description(original), "Before");
        let edited = edit_playlist_description(original, "After", playlist_cover(original)).unwrap();
        assert_eq!(playlist_description(&edited), "After");
        assert_eq!(playlist_cover(&edited), Some("https://lane-app.site/old"));
        let reset = edit_playlist_description(&edited, "After", None).unwrap();
        assert_eq!(reset, "After\n\n\u{2063}oryva-local:abc\u{2063}oryva-source:spotify");
        assert!(matches!(edit_playlist_description(&reset, &"😀".repeat(1000), None),
            Err(Error::PlaylistDescriptionTooLong)));
    }

    #[test]
    #[ignore = "requires an unlocked OS credential store"]
    fn live_keyring_roundtrip() {
        let name = format!("roundtrip-{:x}", rand::random::<u64>());
        let sample = format!("test-{:x}", rand::random::<u64>());
        let vault = KeyringImpl;
        vault.set_password(VAULT_SERVICE, &name, &sample).unwrap();
        let found = vault.get_password(VAULT_SERVICE, &name).unwrap();
        vault.delete_password(VAULT_SERVICE, &name).unwrap();
        assert!(found.as_deref() == Some(sample.as_str()));
        assert!(vault.get_password(VAULT_SERVICE, &name).unwrap().is_none());
    }

    #[test]
    #[ignore = "makes live requests to production with no real account"]
    fn live_account_contract() {
        assert!(crate::client_policy::fetch().is_some(), "invalid sharing policy");
        let catalog = crate::catalog::Catalog::new().unwrap();
        let found = catalog.public_profile("therikky", "hyprr", false).unwrap().expect("public search");
        let exact = catalog.public_profile(&found.social.username, "hyprr", true).unwrap().expect("exact public profile");
        assert!(found.social.id == exact.social.id, "profile lookup mismatch");
        assert!(catalog.public_profile("oryva_nonexistent_test_2419", "hyprr", true).unwrap().is_none());
        let client = AccountClient::new().unwrap();
        let email = "oryva-smoke@example.invalid";
        for backend in [Backend::Hyprr, Backend::Liner] {
            assert!(challenge(&client.http, backend, "login", email).is_ok());
            assert!(matches!(
                send::<User>(
                    &client.http,
                    Method::GET,
                    endpoint(backend.origin(), &["v1", "me"]),
                    None,
                    None
                ),
                Err(Error::Http { status: 401, .. })
            ));
        }
        assert!(matches!(
            client.login_at(Backend::Hyprr, email, "native-contract-check-invalid"),
            Err(Error::Http {
                status: 401,
                code: Some(ErrorCode::InvalidCredentials),
                ..
            })
        ));
    }
}
