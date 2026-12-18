use super::*;
use std::time::Instant;

const DEVICE: &str = "https://oauth2.googleapis.com/device/code";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const ACCOUNTS: &str = "https://www.youtube.com/youtubei/v1/account/accounts_list";
pub(crate) const TV_VERSION: &str = "7.20260707.07.00";
pub(crate) const TV_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";

#[derive(Deserialize)]
struct Challenge {
    verification_url: String,
    device_code: ZeroizingCode,
    user_code: String,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Deserialize, ZeroizeOnDrop)]
struct ZeroizingCode(String);

impl Challenge {
    fn validate(&self) -> Result<(), Error> {
        if self.verification_url != "https://www.google.com/device"
            || self.device_code.0.is_empty()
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
            *interval += Duration::from_secs(5);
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
    scope.split_ascii_whitespace().any(|item| matches!(item,
        "https://www.googleapis.com/auth/youtube.readonly" |
        "https://www.googleapis.com/auth/youtube" |
        "https://www.googleapis.com/auth/youtube.force-ssl"))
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
    pub fn youtube_device_configured() -> bool {
        std::env::var_os("ORYVA_YOUTUBE_TV_CLIENT_ID").is_some()
    }

    pub fn activation_code(&self) -> Option<String> {
        self.activation.lock().ok()?.clone()
    }

    pub fn sign_in_device(&self, notify: impl Fn()) -> Result<String, Error> {
        if self.provider != Provider::Youtube {
            return Err(Error::Configuration);
        }
        self.check()?;
        let registration = Registration {
            client_id: std::env::var("ORYVA_YOUTUBE_TV_CLIENT_ID")
                .map_err(|_| Error::Configuration)?,
            client_secret: std::env::var("ORYVA_YOUTUBE_TV_CLIENT_SECRET")
                .map_err(|_| Error::Configuration)?,
        };
        if !registration
            .client_id
            .ends_with(".apps.googleusercontent.com")
            || registration.client_secret.trim().is_empty()
        {
            return Err(Error::Configuration);
        }
        let http = http()?;
        let result = self.request_device_tokens(&http, &registration, &notify);
        self.activation.lock().unwrap().take();
        self.check()?;
        let tokens = result?;
        let session = Session {
            registration,
            tokens,
            issued: now(),
            page_id: None,
        };
        let name = self.account_name(&http, &session)?;
        self.save(&session)?;
        Ok(name)
    }

    fn request_device_tokens(
        &self,
        http: &Client,
        registration: &Registration,
        notify: &impl Fn(),
    ) -> Result<Tokens, Error> {
        let response = http
            .post(DEVICE)
            .form(&[
                ("client_id", registration.client_id.as_str()),
                (
                    "scope",
                    "https://www.googleapis.com/auth/youtube.readonly profile",
                ),
            ])
            .send()
            .map_err(|_| Error::Network)?;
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
        let deadline = Instant::now() + Duration::from_secs(code.expires_in.min(1800));
        let mut interval = Duration::from_secs(code.interval.unwrap_or(5).clamp(1, 1800));
        *self.activation.lock().unwrap() = Some(code.user_code);
        notify();
        loop {
            let next = (Instant::now() + interval).min(deadline);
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
            let response = http
                .post(TOKEN)
                .form(&[
                    ("client_id", registration.client_id.as_str()),
                    ("client_secret", registration.client_secret.as_str()),
                    ("device_code", code.device_code.0.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
                .send()
                .map_err(|_| Error::Network)?;
            if response.status().is_success() {
                let tokens: Tokens = read_json(response)?;
                if tokens.access_token.is_empty() || tokens.expires_in == 0 {
                    return Err(Error::Failed);
                }
                return Ok(tokens);
            }
            let forbidden = response.status().as_u16() == 403;
            let rejection: Value = read_json(response).map_err(|e| if forbidden { Error::Forbidden } else { e })?;
            poll_error(
                rejection["error"].as_str().unwrap_or(if forbidden { "access_denied" } else { "" }),
                &mut interval,
            )?;
        }
    }

    pub(super) fn account_name(&self, http: &Client, session: &Session) -> Result<String, Error> {
        if self.provider == Provider::Youtube {
            if session.tokens.scope.as_deref().is_some_and(|s| !youtube_granted(s)) {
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
                })).send().ok().filter(|r| r.status().is_success())
                .and_then(|r| read_json::<Value>(r).ok());
            if let Some(body) = accounts {
                let mut entries = Vec::new();
                channels(&body, &mut entries);
                if let Some(selected) = selected_channel(&entries, session.page_id.as_deref()) {
                    return Ok(selected.name.clone());
                }
            }
        }
        profile(http, self.provider, &session.tokens)
    }

    pub(crate) fn youtube_access(owner: &str) -> Option<(Zeroizing<String>, Option<String>, u64)> {
        let job = Self::new(Provider::Youtube, owner);
        let gate = job.gate();
        let _guard = gate.lock().ok()?;
        let mut session = job.load().ok()??;
        if session.issued.saturating_add(session.tokens.expires_in) <= now() + 60 {
            if session.tokens.refresh_token.is_empty() {
                return None;
            }
            session.tokens = exchange(
                &http().ok()?,
                Provider::Youtube,
                &session.registration,
                None,
                &session.tokens.refresh_token,
            )
            .ok()?;
            session.issued = now();
            job.store_locked(&session).ok()?;
        }
        Some((
            Zeroizing::new(std::mem::take(&mut session.tokens.access_token)),
            session.page_id.take(),
            session.issued.saturating_add(session.tokens.expires_in).saturating_mul(1000),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(profile_name(scope, |_| Err(Error::Expired)), Err(Error::Expired));
        assert_eq!(profile_name(scope, |_| Err(Error::Forbidden)), Err(Error::Forbidden));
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
