use super::*;

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Capabilities {
    account_deletion: bool,
    account_deletion_grace_days: Option<u32>,
    sessions: bool,
    email_change: bool,
    email_change_requires_password: bool,
}

enum Feature { Sessions, Email, Deletion }

impl Capabilities {
    fn allows(&self, feature: Feature) -> bool {
        match feature {
            Feature::Sessions => self.sessions,
            Feature::Email => self.email_change && self.email_change_requires_password,
            // Never promise a recovery period on an older immediate-delete server.
            Feature::Deletion => self.account_deletion && self.account_deletion_grace_days == Some(7),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSession {
    pub id: String,
    pub current: bool,
    pub platform: Option<String>,
    pub client_version: Option<String>,
    pub device_name: Option<String>,
    pub issued_at: Option<String>,
    pub last_seen_at: Option<String>,
    pub online: bool,
}

#[derive(Deserialize)]
pub struct EmailPair {
    pub current: EmailReceipt,
    pub next: EmailReceipt,
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Rejection {
    code: Option<ErrorCode>,
    deletion_id: Option<String>,
    delete_at: Option<String>,
}

pub(super) fn rejection(
    status: u16,
    new_account_login: bool,
    body: Option<Rejection>,
    retry_after: Option<Duration>,
) -> Error {
    let code = body.as_ref().and_then(|b| b.code);
    if new_account_login && status == 409 && matches!(code, Some(ErrorCode::AccountPendingDeletion)) {
        let Some(Rejection { deletion_id: Some(deletion_id), delete_at: Some(stamp), .. }) = body else {
            return Error::InvalidResponse;
        };
        let Ok(delete_at) = chrono::DateTime::parse_from_rfc3339(&stamp) else {
            return Error::InvalidResponse;
        };
        if !valid_id(&deletion_id) {
            return Error::InvalidResponse;
        }
        return Error::PendingDeletion { deletion_id, delete_at };
    }
    Error::Http { status, code, retry_after }
}

impl AccountClient {
    /// Only the explicit Restore action uses this route. Never try the legacy
    /// account provider, including after a timeout or changed deletion ID.
    pub fn restore_account(&mut self, email: &str, password: &str, deletion_id: &str) -> Result<User, Error> {
        if self.has_session() || !valid_id(deletion_id) {
            return Err(Error::InvalidResponse);
        }
        let response = self.auth_request(Backend::Hyprr, "restore-account", email, || {
            json!({"email":email, "password":password, "deletionId":deletion_id})
        })?;
        self.adopt_session(Backend::Hyprr, response)
    }

    pub fn check_session(&mut self) -> Result<(), Error> {
        self.security_capabilities().map(|_| ())
    }

    fn security_capabilities(&mut self) -> Result<Capabilities, Error> {
        if !matches!(
            self.session.as_ref().map(|s| s.backend),
            Some(Backend::Hyprr)
        ) {
            return Err(Error::Expired);
        }
        self.request_status(Method::GET, self.api_url(&["v1", "me", "security-capabilities"])?, None, Some(200))
    }

    fn require_security(&mut self, feature: Feature) -> Result<(), Error> {
        let caps = self.security_capabilities()?;
        // Never send a password to the early, codes-only implementation.
        if caps.allows(feature) {
            Ok(())
        } else {
            Err(Error::Http {
                status: 503,
                code: Some(ErrorCode::FeatureUnavailable),
                retry_after: None,
            })
        }
    }

    pub fn account_sessions(&mut self, revoke: Option<&str>) -> Result<Vec<AccountSession>, Error> {
        self.require_security(Feature::Sessions)?;
        self.read_sessions(revoke)
    }

    pub fn revoke_other_sessions(&mut self) -> Result<Vec<AccountSession>, Error> {
        self.require_security(Feature::Sessions)?;
        #[derive(Deserialize)]
        struct Revoked { revoked: u64 }
        let Revoked { revoked: _count } = self.request_status(
            Method::POST,
            self.api_url(&["v1", "me", "sessions", "revoke-others"])?,
            None, Some(200),
        )?;
        self.read_sessions(None)
    }

    /// The account panel can use the same capability response for all three controls.
    pub fn account_panel(&mut self) -> Result<AccountPanel, Error> {
        let caps = match self.security_capabilities() {
            Ok(caps) => caps,
            Err(Error::Http { status: 404, .. } | Error::Http { code: Some(ErrorCode::FeatureUnavailable), .. }) => Capabilities::default(),
            Err(error) => return Err(error),
        };
        Ok(AccountPanel {
            deletion: caps.allows(Feature::Deletion),
            email_change: caps.allows(Feature::Email),
            sessions: if caps.sessions { self.read_sessions(None) } else { Ok(Vec::new()) },
        })
    }

    fn read_sessions(&mut self, revoke: Option<&str>) -> Result<Vec<AccountSession>, Error> {
        #[derive(Deserialize)]
        struct Reply {
            sessions: Vec<AccountSession>,
        }
        if let Some(id) = revoke {
            if !valid_id(id) {
                return Err(Error::InvalidResponse);
            }
            match self.request_status::<()>(
                Method::DELETE,
                self.api_url(&["v1", "me", "sessions", id])?,
                None, Some(204),
            ) {
                // A concurrent logout on that device also achieves the requested result.
                Ok(()) | Err(Error::Http { status: 404, code: Some(ErrorCode::SessionNotFound), .. }) => {}
                Err(error) => return Err(error),
            }
        }
        let reply: Reply = self.request_status(Method::GET, self.api_url(&["v1", "me", "sessions"])?, None, Some(200))?;
        let mut ids = std::collections::HashSet::new();
        if !reply.sessions.first().is_some_and(|s| s.current)
            || reply.sessions.iter().filter(|s| s.current).count() != 1
            || reply.sessions.iter().any(|s| !valid_id(&s.id) || !ids.insert(&s.id))
        {
            return Err(Error::InvalidResponse);
        }
        Ok(reply.sessions)
    }

    pub fn change_email_codes(&mut self, email: &str, password: &str) -> Result<EmailPair, Error> {
        self.require_security(Feature::Email)?;
        let pair: EmailPair = self.request_status(
            Method::POST,
            self.api_url(&["v1", "me", "email-change", "code"])?,
            Some(json!({"newEmail":email,"currentPassword":password})), Some(202),
        )?;
        if pair.current.challenge == pair.next.challenge {
            return Err(Error::InvalidResponse);
        }
        Ok(EmailPair {
            current: pair.current.validate()?,
            next: pair.next.validate()?,
        })
    }

    pub fn change_email(
        &mut self,
        email: &str,
        current: &Verification,
        next: &Verification,
    ) -> Result<(), Error> {
        self.require_security(Feature::Email)?;
        self.request_status(
            Method::PATCH,
            self.api_url(&["v1", "me", "email"])?,
            Some(json!({"newEmail":email,
                "current":{"challenge":current.challenge,"code":current.code.as_str()},
                "next":{"challenge":next.challenge,"code":next.code.as_str()}
            })), Some(204),
        )
    }
    pub fn account_deletion_code(&mut self) -> Result<EmailReceipt, Error> {
        self.require_security(Feature::Deletion)?;
        let receipt: EmailReceipt = self.request(
            Method::POST, self.api_url(&["v1", "me", "account-delete", "code"])?, None,
        )?;
        receipt.validate()
    }

    pub fn delete_account(&mut self, proof: &Verification) -> Result<VaultCleanup, Error> {
        if !valid_id(&proof.challenge) || proof.code.len() != 6
            || !proof.code.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::InvalidResponse);
        }
        self.require_security(Feature::Deletion)?;
        self.request_status::<()>(
            Method::DELETE, self.api_url(&["v1", "me", "account"])?,
            Some(json!({"challenge": proof.challenge, "code": proof.code.as_str()})), Some(204),
        )?;
        Ok(self.forget_revoked_session())
    }
}

pub struct AccountPanel {
    pub deletion: bool,
    pub email_change: bool,
    pub sessions: Result<Vec<AccountSession>, Error>,
}

#[test]
fn session_paths_and_password_capability_fail_closed() {
    assert!(valid_id("12345678-1234-1234-1234-123456789abc"));
    for bad in [
        "..",
        "revoke-others",
        "000000000000000000000000000000000000",
    ] {
        assert!(!valid_id(bad));
    }
    let old: Capabilities = serde_json::from_value(json!({"emailChange":true})).unwrap();
    assert!(!old.email_change_requires_password);
    assert!(!old.allows(Feature::Deletion));
    for days in [Value::Null, json!(0), json!(1), json!(10)] {
        let unsafe_cap: Capabilities = serde_json::from_value(json!({"accountDeletion":true,"accountDeletionGraceDays":days})).unwrap();
        assert!(!unsafe_cap.allows(Feature::Deletion));
    }
    let enabled: Capabilities = serde_json::from_value(json!({"accountDeletion":true,"accountDeletionGraceDays":7})).unwrap();
    assert!(enabled.allows(Feature::Deletion));
    assert!(!enabled.allows(Feature::Email));
}

#[test]
fn only_verified_new_provider_login_can_open_restore() {
    let id = "2eb26afe-f173-430d-8fe1-10265d351204";
    let body = |id: &str, date: &str| serde_json::from_value(json!({
        "code":"ACCOUNT_PENDING_DELETION","deletionId":id,"deleteAt":date
    })).ok();
    let stamp = "2026-12-26T14:30:12.000Z";
    assert!(matches!(rejection(409, true, body(id,stamp), None),
        Error::PendingDeletion { deletion_id, delete_at } if deletion_id == id && delete_at.to_rfc3339() == "2026-12-26T14:30:12+00:00"));
    assert!(matches!(rejection(401, true, body(id,stamp), None), Error::Http {..}));
    assert!(matches!(rejection(409, false, body(id,stamp), None), Error::Http {..}));
    assert!(matches!(rejection(409, true, body("x",stamp), None), Error::InvalidResponse));
    assert!(matches!(rejection(409, true, body(id,"bad"), None), Error::InvalidResponse));
}
