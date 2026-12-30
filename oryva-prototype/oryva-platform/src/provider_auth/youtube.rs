use super::*;
use std::time::Instant;

const DEVICE: &str = "https://oauth2.googleapis.com/device/code";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const TV_DEVICE: &str = "https://www.youtube.com/o/oauth2/device/code";
const TV_TOKEN: &str = "https://www.youtube.com/o/oauth2/token";
const TV_SCOPE: &str =
    "http://gdata.youtube.com https://www.googleapis.com/auth/youtube-paid-content";
const TV_GRANT: &str = "http://oauth.net/grant_type/device/1.0";
const ACCOUNTS: &str = "https://www.youtube.com/youtubei/v1/account/accounts_list";
pub(crate) const TV_VERSION: &str = "7.20260707.07.00";
pub(crate) const TV_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";

#[derive(Deserialize)]
struct Challenge {
    verification_url: String,
    device_code: ZeroizingCode,
    user_code: String,
    #[serde(default = "challenge_lifetime")]
    expires_in: u64,
    interval: Option<u64>,
}

fn challenge_lifetime() -> u64 {
    1800
}

fn tv_device_request(http: &Client, id: &str) -> reqwest::blocking::RequestBuilder {
    let mut bytes = rand::random::<[u8; 16]>();
    bytes[6] = (bytes[6] & 15) | 0x40;
    bytes[8] = (bytes[8] & 63) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    http.post(TV_DEVICE).json(&serde_json::json!({
        "client_id": id, "scope": TV_SCOPE, "device_id": uuid, "device_model": "ytlr::"
    }))
}

enum TvGrant<'a> {
    Device(&'a str),
    Refresh(&'a str),
}

fn tv_token_request(
    http: &Client,
    client: &Registration,
    grant: TvGrant<'_>,
) -> reqwest::blocking::RequestBuilder {
    let (kind, key, value) = match grant {
        TvGrant::Device(code) => (TV_GRANT, "code", code),
        TvGrant::Refresh(token) => ("refresh_token", "refresh_token", token),
    };
    http.post(TV_TOKEN).json(&std::collections::BTreeMap::from([
        ("client_id", client.client_id.as_str()),
        ("client_secret", client.client_secret.as_str()),
        ("grant_type", kind),
        (key, value),
    ]))
}

// OAuth errors can also arrive in a successful HTTP response. Pending and
// slow_down are only meaningful while polling, never during a refresh.
fn tv_reply(
    reader: impl Read,
    status: StatusCode,
    previous: &str,
    interval: Option<&mut Duration>,
) -> Result<Option<Tokens>, Error> {
    #[derive(Deserialize, ZeroizeOnDrop)]
    struct Reply {
        error: Option<String>,
        token_type: Option<String>,
        #[serde(default)]
        access_token: String,
        #[serde(default)]
        refresh_token: String,
        expires_in: Option<u64>,
        scope: Option<String>,
    }
    if interval.is_none() && status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Error::RateLimited);
    }
    let transient = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
    let mut reply: Reply = read_json(reader).map_err(|error| match status {
        _ if transient => Error::Network,
        StatusCode::FORBIDDEN => Error::Forbidden,
        _ => error,
    })?;
    if let Some(error) = reply.error.as_deref().filter(|s| !s.is_empty()) {
        if let Some(interval) = interval {
            poll_error(error, interval)?;
            return Ok(None);
        }
        return Err(match error {
            "invalid_grant" | "unauthorized_client" => Error::Expired,
            "invalid_client" => Error::Configuration,
            _ => Error::Network,
        });
    }
    if !status.is_success() {
        return Err(if status == StatusCode::FORBIDDEN {
            Error::Forbidden
        } else {
            Error::Network
        });
    }
    if reply.refresh_token.is_empty() {
        reply.refresh_token = previous.to_owned();
    }
    if reply.access_token.trim().is_empty()
        || reply.refresh_token.trim().is_empty()
        || reply.expires_in == Some(0)
    {
        return Err(Error::Failed);
    }
    Ok(Some(Tokens {
        token_type: reply.token_type.take().filter(|s| !s.is_empty()),
        access_token: std::mem::take(&mut reply.access_token),
        refresh_token: std::mem::take(&mut reply.refresh_token),
        expires_in: reply.expires_in.unwrap_or(3600),
        scope: reply.scope.take(),
    }))
}

impl Session {
    pub(super) fn revoke_tv(&self) {
        if !self.tokens.refresh_token.is_empty()
            && let Ok(http) = http()
        {
            // Keep the grant out of URLs and proxy logs.
            let _ = http
                .post("https://www.youtube.com/o/oauth2/revoke")
                .form(&[("token", &self.tokens.refresh_token)])
                .send();
        }
    }

    fn refresh(&mut self, http: &Client, provider: Provider) -> Result<(), Error> {
        let refresh = &self.tokens.refresh_token;
        self.tokens = if provider == Provider::Youtube && self.youtube_tv {
            // Electron resolves the pair from youtube.com/tv at runtime, so a
            // rotated TV client keeps refreshing without another sign-in.
            let registration =
                Registration::youtube_tv_runtime(http).unwrap_or_else(|| Registration {
                    client_id: self.registration.client_id.clone(),
                    client_secret: self.registration.client_secret.clone(),
                });
            let response = tv_token_request(http, &registration, TvGrant::Refresh(refresh))
                .send()
                .map_err(|_| Error::Network)?;
            let status = response.status();
            let tokens = tv_reply(response, status, refresh, None)?.ok_or(Error::Failed)?;
            let rotated = tokens.refresh_token != *refresh;
            self.registration = registration;
            if self.tv_revision.is_some() && rotated {
                self.tv_dirty = true;
            }
            tokens
        } else {
            exchange(http, provider, &self.registration, None, refresh)?
        };
        self.issued = now();
        Ok(())
    }
}

#[derive(Deserialize, ZeroizeOnDrop)]
struct ZeroizingCode(String);

impl Challenge {
    fn validate(&self) -> Result<(), Error> {
        if !matches!(
            self.verification_url.trim_end_matches('/'),
            "https://www.google.com/device"
                | "https://google.com/device"
                | "https://www.youtube.com/activate"
                | "https://youtube.com/activate"
                | "https://yt.be/activate"
        ) || self.device_code.0.is_empty()
            || !(4..=32).contains(&self.user_code.len())
            || !self
                .user_code
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || self.expires_in == 0
        {
            return Err(Error::Failed);
        }
        Ok(())
    }
}

fn poll_error(error: &str, interval: &mut Duration) -> Result<(), Error> {
    match error {
        "authorization_pending" => Ok(()),
        "slow_down" => {
            *interval = interval.saturating_add(Duration::from_secs(5));
            Ok(())
        }
        "expired_token" => Err(Error::Timeout),
        "access_denied" => Err(Error::Forbidden),
        "invalid_grant" => Err(Error::Expired),
        "invalid_client" | "unauthorized_client" | "invalid_scope" => Err(Error::Configuration),
        _ => Err(Error::Failed),
    }
}

struct Channel {
    name: String,
    page: Option<String>,
    selected: bool,
}

fn selected_channel<'a>(entries: &'a [Channel], page: Option<&str>) -> Option<&'a Channel> {
    page.and_then(|id| entries.iter().find(|c| c.page.as_deref() == Some(id)))
        .or_else(|| entries.iter().find(|c| c.selected))
        .or_else(|| entries.first())
}

fn channels(value: &Value, out: &mut Vec<Channel>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| channels(item, out)),
        Value::Object(map) => {
            if let Some(item) = map.get("accountItem") {
                let text = &item["accountName"];
                let Some(name) = display_name(text, &["simpleText"])
                    .or_else(|| display_name(&text["runs"][0], &["text"]))
                else {
                    return;
                };
                let page = item
                    .pointer("/serviceEndpoint/selectActiveIdentityEndpoint/supportedTokens")
                    .and_then(Value::as_array)
                    .and_then(|tokens| {
                        tokens
                            .iter()
                            .find_map(|t| t["pageIdToken"]["pageId"].as_str())
                    })
                    .map(str::to_owned);
                out.push(Channel {
                    name,
                    page,
                    selected: item["isSelected"].as_bool().unwrap_or(false),
                });
            } else {
                map.values().for_each(|v| channels(v, out));
            }
        }
        _ => {}
    }
}

fn youtube_granted(scope: &str) -> bool {
    scope.split_ascii_whitespace().any(|item| {
        matches!(
            item,
            "https://www.googleapis.com/auth/youtube.readonly"
                | "https://www.googleapis.com/auth/youtube"
                | "https://www.googleapis.com/auth/youtube.force-ssl"
        )
    })
}

pub(super) fn profile_name(
    scope: Option<&str>,
    get: impl Fn(&str) -> Result<Value, Error>,
) -> Result<String, Error> {
    let channels = get(
        "https://www.googleapis.com/youtube/v3/channels?part=snippet&mine=true&fields=items(snippet(title))",
    );
    match channels {
        Ok(body) => {
            if let Some(name) = display_name(&body["items"][0]["snippet"], &["title"]) {
                return Ok(name);
            }
        }
        // A disabled or quota-limited Data API does not invalidate OAuth.
        // Require an explicit YouTube grant before accepting Google identity alone.
        Err(Error::Forbidden) if scope.is_some_and(youtube_granted) => {}
        Err(error) => return Err(error),
    }
    let user = get("https://www.googleapis.com/oauth2/v2/userinfo")?;
    display_name(&user, &["name", "id"]).ok_or(Error::Failed)
}

impl Attempt {
    pub(super) fn refresh_locked(&self, http: &Client, session: &mut Session) -> Result<(), Error> {
        let result = session.refresh(http, self.provider);
        if self.provider == Provider::Youtube && session.youtube_tv && result == Err(Error::Expired)
        {
            if session.tv_revision.is_some() {
                // Keep only the revision until the Worker acknowledges the
                // unlink. Never import the same rejected grant on restart.
                session.tokens = Tokens {
                    access_token: String::new(),
                    refresh_token: String::new(),
                    token_type: None,
                    scope: None,
                    expires_in: 0,
                };
                session.page_id = None;
                session.tv_dirty = true;
                self.store_locked(session)?;
            } else {
                self.delete_locked()?;
            }
        }
        result
    }

    pub fn activation_code(&self) -> Option<String> {
        self.check().ok()?;
        self.activation
            .lock()
            .ok()?
            .as_ref()
            .map(|(code, _)| code.clone())
    }

    pub fn activation_url(&self) -> Option<String> {
        self.check().ok()?;
        let activation = self.activation.lock().ok()?;
        let (code, url) = activation.as_ref()?;
        Some(format!("{url}?user_code={code}"))
    }

    pub fn sign_in_device(&self, notify: impl Fn()) -> Result<String, Error> {
        self.sign_in_device_at(notify, None)
    }

    pub fn sign_in_device_at(
        &self,
        notify: impl Fn(),
        revision: Option<u64>,
    ) -> Result<String, Error> {
        if self.provider != Provider::Youtube {
            return Err(Error::Configuration);
        }
        self.check()?;
        let (registration, youtube_tv) = Registration::youtube_device()?;
        let http = http()?;
        let tokens = self.device_tokens(&http, &registration, youtube_tv, notify, |request| {
            request.send().map_err(|_| Error::Network)
        })?;
        let session = Session {
            tv_revision: revision.filter(|_| youtube_tv && Self::shared_tv_enabled()),
            tv_dirty: youtube_tv && revision.is_some() && Self::shared_tv_enabled(),
            youtube_tv,
            registration,
            tokens,
            issued: now(),
            page_id: None,
            cookie: None,
        };
        // The integration worker loads the profile independently. A failed
        // accounts_list must never discard an approved TV grant.
        let name = if youtube_tv {
            "YouTube".into()
        } else {
            self.account_name(&http, &session)?
        };
        self.save(&session)?;
        Ok(name)
    }

    fn device_tokens(
        &self,
        http: &Client,
        registration: &Registration,
        youtube_tv: bool,
        notify: impl Fn(),
        send: impl Fn(reqwest::blocking::RequestBuilder) -> Result<reqwest::blocking::Response, Error>,
    ) -> Result<Tokens, Error> {
        loop {
            self.check()?;
            let result = self.request_device_tokens(http, registration, youtube_tv, &notify, &send);
            self.activation.lock().unwrap().take();
            self.check()?;
            notify();
            match result {
                Err(Error::Timeout) => continue,
                other => return other,
            }
        }
    }

    fn request_device_tokens(
        &self,
        http: &Client,
        registration: &Registration,
        youtube_tv: bool,
        notify: &impl Fn(),
        send: &impl Fn(reqwest::blocking::RequestBuilder) -> Result<reqwest::blocking::Response, Error>,
    ) -> Result<Tokens, Error> {
        let request = if youtube_tv {
            tv_device_request(http, &registration.client_id)
        } else {
            http.post(DEVICE).form(&[
                ("client_id", registration.client_id.as_str()),
                (
                    "scope",
                    "https://www.googleapis.com/auth/youtube.readonly profile",
                ),
            ])
        };
        let response = send(request)?;
        if response.status().as_u16() == 403 {
            return Err(Error::Forbidden);
        }
        if response.status().is_server_error() || response.status().as_u16() == 429 {
            return Err(Error::Network);
        }
        if !response.status().is_success() {
            return Err(Error::Configuration);
        }
        let code: Challenge = read_json(response)?;
        code.validate()?;
        self.check()?;
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(code.expires_in))
            .ok_or(Error::Failed)?;
        let mut interval =
            Duration::from_secs(code.interval.unwrap_or(5).max(1).min(code.expires_in));
        *self.activation.lock().unwrap() = Some((code.user_code, code.verification_url));
        notify();
        loop {
            let next = Instant::now()
                .checked_add(interval)
                .unwrap_or(deadline)
                .min(deadline);
            while Instant::now() < next {
                self.check()?;
                std::thread::sleep(
                    next.saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(150)),
                );
            }
            self.check()?;
            if Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            let request = if youtube_tv {
                tv_token_request(http, registration, TvGrant::Device(&code.device_code.0))
            } else {
                http.post(TOKEN).form(&[
                    ("client_id", registration.client_id.as_str()),
                    ("client_secret", registration.client_secret.as_str()),
                    ("device_code", code.device_code.0.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
            };
            let response = send(request)?;
            if youtube_tv {
                let status = response.status();
                if let Some(tokens) = tv_reply(response, status, "", Some(&mut interval))? {
                    return Ok(tokens);
                }
                continue;
            }
            if response.status().is_server_error() || response.status().as_u16() == 429 {
                return Err(Error::Network);
            }
            if response.status().is_success() {
                let tokens: Tokens = read_json(response)?;
                if tokens.access_token.is_empty() || tokens.expires_in == 0 {
                    return Err(Error::Failed);
                }
                return Ok(tokens);
            }
            let forbidden = response.status().as_u16() == 403;
            let rejection: Value =
                read_json(response).map_err(|e| if forbidden { Error::Forbidden } else { e })?;
            poll_error(
                rejection["error"]
                    .as_str()
                    .unwrap_or(if forbidden { "access_denied" } else { "" }),
                &mut interval,
            )?;
        }
    }

    pub(super) fn account_name(&self, http: &Client, session: &Session) -> Result<String, Error> {
        if self.provider == Provider::Youtube {
            if !session.youtube_tv
                && session
                    .tokens
                    .scope
                    .as_deref()
                    .is_some_and(|s| !youtube_granted(s))
            {
                return Err(Error::YoutubePermission);
            }
            let accounts = http.post(ACCOUNTS)
                .header("User-Agent", TV_AGENT)
                .header("X-YouTube-Client-Name", "7")
                .header("X-YouTube-Client-Version", TV_VERSION)
                .bearer_auth(&session.tokens.access_token)
                .json(&serde_json::json!({
                    "context":{"client":{"clientName":"TVHTML5","clientVersion":TV_VERSION,"userAgent":TV_AGENT}},
                    "accountReadMask":{"returnOwner":true,"returnBrandAccounts":true,"returnPersonaAccounts":false},
                    "callCircumstance":"SWITCHING_USERS_FULL"
                })).send();
            if session.youtube_tv {
                match accounts.as_ref().map_err(|_| Error::Network)?.status() {
                    StatusCode::UNAUTHORIZED => return Err(Error::Expired),
                    StatusCode::FORBIDDEN => return Err(Error::Forbidden),
                    status if !status.is_success() => return Err(Error::Network),
                    _ => {}
                }
            }
            let accounts = accounts
                .ok()
                .filter(|r| r.status().is_success())
                .and_then(|r| read_json::<Value>(r).ok());
            if let Some(body) = accounts {
                let mut entries = Vec::new();
                channels(&body, &mut entries);
                if let Some(selected) = selected_channel(&entries, session.page_id.as_deref()) {
                    return Ok(selected.name.clone());
                }
                if session.youtube_tv && body.get("error").is_none() {
                    return Ok("YouTube".into());
                }
            }
            // TV grants do not necessarily include Data API or userinfo access.
            if session.youtube_tv {
                return Err(Error::Failed);
            }
        }
        profile(http, self, &session.tokens)
    }

    pub(crate) fn clear_removed_page(owner: &str, observed: &crate::integrations::Access) -> bool {
        let job = Self::new(Provider::Youtube, owner);
        let gate = job.gate();
        let Ok(_guard) = gate.lock() else {
            return false;
        };
        let Ok(Some(mut session)) = job.load() else {
            return false;
        };
        if !session.youtube_tv
            || session.tv_revision != observed.tv_revision
            || session.tokens.access_token != observed.access_token
            || session.page_id != observed.page_id
        {
            return false;
        }
        session.page_id = None;
        session.tv_dirty = session.tv_revision.is_some();
        job.store_locked(&session).is_ok()
    }

    pub(crate) fn youtube_access(owner: &str) -> Result<Option<crate::integrations::Access>, Error> {
        Self::new(Provider::Youtube, owner).playback_access()
    }

    pub(super) fn playback_access(&self) -> Result<Option<crate::integrations::Access>, Error> {
        let gate = self.gate();
        let _guard = gate.lock().map_err(|_| Error::Vault)?;
        let Some(mut session) = self.load()? else { return Ok(None) };
        if session.tokens.access_token.is_empty() {
            return Ok(None);
        }
        if session.issued.saturating_add(session.tokens.expires_in) <= now() + 60 {
            if session.tokens.refresh_token.is_empty() {
                return Err(Error::Expired);
            }
            self.refresh_locked(&http()?, &mut session)?;
            self.store_locked(&session)?;
        }
        Ok(Some(crate::integrations::Access {
            tv_revision: session.tv_revision,
            native: true,
            youtube_tv: session.youtube_tv,
            token_type: session.tokens.token_type.take(),
            access_token: std::mem::take(&mut session.tokens.access_token),
            page_id: session.page_id.take(),
            expires_at: Some(
                session
                    .issued
                    .saturating_add(session.tokens.expires_in)
                    .saturating_mul(1000),
            ),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "contacts Google and YouTube with an intentionally invalid synthetic client"]
    fn live_device_endpoints_reject_unregistered_client() {
        let http = http().unwrap();
        let registration = Registration {
            client_id: "synthetic.invalid".into(),
            client_secret: String::new(),
        };
        for tv in [false, true] {
            let job = Attempt::new(Provider::Youtube, "test");
            let result = job.device_tokens(
                &http,
                &registration,
                tv,
                || {
                    assert!(job.activation_code().is_none());
                },
                |request| {
                    let response = request.send().map_err(|_| Error::Network)?;
                    // Both device endpoints return 401 invalid_client for an unknown registration.
                    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
                    Ok(response)
                },
            );
            assert!(matches!(result, Err(Error::Configuration)));
        }
    }

    #[test]
    fn tv_http_renews_expired_code_and_waits_for_approval() {
        use std::{cell::RefCell, io::Write, net::TcpListener};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for (endpoint, status, body) in [
                (
                    "device/code",
                    200,
                    r#"{"verification_url":"https://yt.be/activate","user_code":"FIRST","device_code":"one","interval":1}"#,
                ),
                ("token", 400, r#"{"error":"expired_token"}"#),
                (
                    "device/code",
                    200,
                    r#"{"verification_url":"https://yt.be/activate","user_code":"SECOND","device_code":"two","interval":1}"#,
                ),
                ("token", 400, r#"{"error":"authorization_pending"}"#),
                (
                    "token",
                    200,
                    r#"{"access_token":"synthetic","refresh_token":"fixture"}"#,
                ),
            ] {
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
                    let request = std::str::from_utf8(&data).unwrap();
                    let Some((headers, payload)) = request.split_once("\r\n\r\n") else {
                        continue;
                    };
                    assert!(headers.starts_with(&format!("POST /o/oauth2/{endpoint} ")));
                    if serde_json::from_str::<Value>(payload).is_ok() {
                        break;
                    }
                }
                write!(socket, "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(4))
            .build()
            .unwrap();
        let job = Attempt::new(Provider::Youtube, "test");
        let client = Registration {
            client_id: "fixture".into(),
            client_secret: "test".into(),
        };
        let codes = RefCell::new(Vec::new());
        let tokens = job
            .device_tokens(
                &http,
                &client,
                true,
                || {
                    codes.borrow_mut().push(job.activation_code());
                },
                |builder| {
                    let mut request = builder.build().unwrap();
                    *request.url_mut() = format!("http://{addr}{}", request.url().path())
                        .parse()
                        .unwrap();
                    http.execute(request).map_err(|_| Error::Network)
                },
            )
            .unwrap();
        server.join().unwrap();
        assert_eq!(tokens.access_token, "synthetic");
        assert_eq!(
            codes.into_inner(),
            [Some("FIRST".into()), None, Some("SECOND".into()), None]
        );
    }

    #[test]
    fn tv_requests_match_device_and_refresh_contracts() {
        let http = http().unwrap();
        let client = Registration {
            client_id: "fixture".into(),
            client_secret: "test".into(),
        };
        let json = |request: reqwest::blocking::RequestBuilder, endpoint: &str| -> Value {
            let req = request.build().unwrap();
            assert_eq!(req.url().as_str(), endpoint);
            assert_eq!(req.headers()["content-type"], "application/json");
            serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap()
        };
        let device = json(tv_device_request(&http, "fixture"), TV_DEVICE);
        assert_eq!(device["device_model"], "ytlr::");
        assert_eq!(device["scope"], TV_SCOPE);
        assert!(
            regex::Regex::new(
                r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
            )
            .unwrap()
            .is_match(device["device_id"].as_str().unwrap())
        );
        let poll = json(
            tv_token_request(&http, &client, TvGrant::Device("fixture")),
            TV_TOKEN,
        );
        assert_eq!(poll["code"], "fixture");
        assert_eq!(poll["grant_type"], TV_GRANT);
        assert!(poll.get("device_code").is_none());
        let refresh = json(
            tv_token_request(&http, &client, TvGrant::Refresh("old")),
            TV_TOKEN,
        );
        assert_eq!(refresh["refresh_token"], "old");
        assert_eq!(refresh["grant_type"], "refresh_token");
        assert!(refresh.get("code").is_none());
    }

    #[test]
    fn tv_oauth_errors_take_precedence_over_http_success() {
        let mut interval = Duration::from_secs(5);
        for (status, error) in [
            (StatusCode::OK, "authorization_pending"),
            (StatusCode::TOO_MANY_REQUESTS, "slow_down"),
        ] {
            let body = format!(r#"{{"error":"{error}"}}"#);
            assert!(
                tv_reply(body.as_bytes(), status, "", Some(&mut interval))
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(interval.as_secs(), 10);
        assert!(matches!(tv_reply(&b""[..], StatusCode::TOO_MANY_REQUESTS, "old", None), Err(Error::RateLimited)));
        for error in ["unauthorized_client", "invalid_grant"] {
            let body = format!(r#"{{"error":"{error}","access_token":"ignored"}}"#);
            assert!(matches!(
                tv_reply(body.as_bytes(), StatusCode::OK, "old", None),
                Err(Error::Expired)
            ));
        }
        let body = br#"{"access_token":"fixture","token_type":"Bearer"}"#.as_slice();
        assert!(tv_reply(body, StatusCode::BAD_REQUEST, "old", None).is_err());
        let tokens = tv_reply(body, StatusCode::OK, "old", None)
            .unwrap()
            .unwrap();
        assert_eq!(tokens.token_type.as_deref(), Some("Bearer"));
    }

    #[test]
    fn tv_refresh_retains_or_rotates_grant() {
        let tv_tokens = |body: &[u8], previous: &str| {
            tv_reply(body, StatusCode::OK, previous, None)?.ok_or(Error::Failed)
        };
        let body = br#"{"access_token":"fixture"}"#.as_slice();
        assert!(tv_tokens(body, "").is_err());
        let tokens = tv_tokens(body, "old").unwrap();
        assert_eq!(tokens.refresh_token, "old");
        assert_eq!(tokens.expires_in, 3600);
        let body =
            br#"{"access_token":"fixture","refresh_token":"new","expires_in":120}"#.as_slice();
        let tokens = tv_tokens(body, "old").unwrap();
        assert_eq!(tokens.refresh_token, "new");
        assert_eq!(tokens.expires_in, 120);
    }

    #[test]
    fn activation_link_is_bound_to_attempt() {
        let mut code: Challenge = serde_json::from_str(r#"{"verification_url":"https://yt.be/activate","device_code":"fixture","user_code":"ABCD-1234"}"#).unwrap();
        assert_eq!(code.expires_in, 1800);
        code.validate().unwrap();
        let job = Attempt::new(Provider::Youtube, "test");
        *job.activation.lock().unwrap() =
            Some((code.user_code.clone(), code.verification_url.clone()));
        assert_eq!(
            job.activation_url().as_deref(),
            Some("https://yt.be/activate?user_code=ABCD-1234")
        );
        job.cancel();
        assert!(job.activation_code().is_none());
        assert!(job.activation_url().is_none());
        code.verification_url.push_str("?next=other");
        assert_eq!(code.validate(), Err(Error::Failed));
    }

    #[test]
    fn forbidden_channel_lookup_needs_youtube_grant_and_verified_google_identity() {
        let get = |url: &str| {
            if url.ends_with("/userinfo") {
                Ok(serde_json::json!({"name":"Fixture"}))
            } else {
                Err(Error::Forbidden)
            }
        };
        let scope = Some("profile https://www.googleapis.com/auth/youtube.readonly");
        assert_eq!(profile_name(scope, get).as_deref(), Ok("Fixture"));
        assert_eq!(profile_name(Some("profile"), get), Err(Error::Forbidden));
        assert_eq!(profile_name(None, get), Err(Error::Forbidden));
        assert_eq!(
            profile_name(scope, |_| Err(Error::Expired)),
            Err(Error::Expired)
        );
        assert_eq!(
            profile_name(scope, |_| Err(Error::Forbidden)),
            Err(Error::Forbidden)
        );
    }

    #[test]
    fn pending_backoff_and_terminal_errors() {
        let mut interval = Duration::from_secs(5);
        poll_error("authorization_pending", &mut interval).unwrap();
        poll_error("slow_down", &mut interval).unwrap();
        assert_eq!(interval.as_secs(), 10);
        assert_eq!(
            poll_error("expired_token", &mut interval),
            Err(Error::Timeout)
        );
        assert_eq!(
            poll_error("access_denied", &mut interval),
            Err(Error::Forbidden)
        );
    }

    #[test]
    fn only_display_safe_codes() {
        let mut code: Challenge = serde_json::from_str(r#"{"verification_url":"https://www.google.com/device","device_code":"fixture","user_code":"ABCD-1234","expires_in":90}"#).unwrap();
        code.validate().unwrap();
        code.verification_url = "https://example.invalid/device".into();
        assert_eq!(code.validate(), Err(Error::Failed));
        code.verification_url = "https://www.google.com/device".into();
        code.user_code = "A&redirect=other".into();
        assert_eq!(code.validate(), Err(Error::Failed));
    }

    #[test]
    fn owner_and_brand_channels() {
        let mut entries = Vec::new();
        channels(
            &serde_json::json!({"items":[
                {"accountItem":{"accountName":{"simpleText":"Owner"}}},
                {"accountItem":{"isSelected":true,"accountName":{"runs":[{"text":"Brand"}]},"serviceEndpoint":{
                    "selectActiveIdentityEndpoint":{"supportedTokens":[{"pageIdToken":{"pageId":"fixture"}}]}}}}
            ]}),
            &mut entries,
        );
        assert_eq!(entries.len(), 2);
        assert!(entries[0].page.is_none());
        assert_eq!(entries[1].page.as_deref(), Some("fixture"));
        assert_eq!(selected_channel(&entries, None).unwrap().name, "Brand");
        assert_eq!(
            selected_channel(&entries, Some("removed")).unwrap().name,
            "Brand"
        );
        entries[0].selected = true;
        entries[1].selected = false;
        assert_eq!(
            selected_channel(&entries, Some("fixture")).unwrap().name,
            "Brand"
        );
    }
}
