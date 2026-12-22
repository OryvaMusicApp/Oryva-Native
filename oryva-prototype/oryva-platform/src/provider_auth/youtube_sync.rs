//! Shared TV grants stay in the account worker and the per-owner vault.
//! Never serialize the public client registration into the integration API.
use super::*;
use crate::account::{AccountClient, Error as ApiError};
use serde_json::json;

#[derive(Deserialize)]
struct Remote {
    revision: u64,
    session: Option<Grant>,
}

#[derive(Deserialize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
struct Grant {
    access_token: String,
    refresh_token: String,
    token_type: String,
    expires_at: u64,
    page_id: Option<String>,
}

impl Grant {
    fn into_session(mut self, revision: u64, client: Registration) -> Result<Session, Error> {
        if !self.token_type.eq_ignore_ascii_case("Bearer")
            || self.access_token.is_empty()
            || self.refresh_token.is_empty()
            || self.page_id.as_deref().is_some_and(|p| {
                !(1..=40).contains(&p.len()) || !p.bytes().all(|c| c.is_ascii_digit())
            })
        {
            return Err(Error::Failed);
        }
        let issued = now();
        Ok(Session {
            tv_revision: Some(revision),
            tv_dirty: false,
            youtube_tv: true,
            registration: client,
            page_id: self.page_id.take(),
            issued,
            tokens: Tokens {
                access_token: std::mem::take(&mut self.access_token),
                refresh_token: std::mem::take(&mut self.refresh_token),
                token_type: Some("Bearer".into()),
                expires_in: (self.expires_at / 1000).saturating_sub(issued),
                scope: None,
            },
            cookie: None,
        })
    }
}

fn update(revision: u64, session: Option<&Session>) -> Value {
    let grant = session.map(|s| {
        json!({
            "accessToken": s.tokens.access_token,
            "refreshToken": s.tokens.refresh_token,
            "tokenType": s.tokens.token_type.as_deref().unwrap_or("Bearer"),
            "expiresAt": s.issued.saturating_add(s.tokens.expires_in).saturating_mul(1000),
            "pageId": s.page_id,
        })
    });
    json!({"revision":revision, "session":grant})
}

impl Attempt {
    fn sync_legacy_revision(
        &self,
        account: &mut AccountClient,
        signed_in: bool,
        disconnect: bool,
    ) -> Result<bool, Error> {
        let Some(revision) = account
            .youtube_legacy_revision(disconnect)
            .map_err(|_| Error::Network)?
        else {
            return Ok(false);
        };
        let service = "oryva-native.youtube-revision.v1";
        let previous = self
            .vault
            .get_password(service, &self.entry)
            .map_err(|_| Error::Vault)?
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_default();
        if revision <= previous {
            return Ok(false);
        }
        self.check()?;
        if signed_in && !disconnect {
            self.delete_locked()?;
        }
        self.vault
            .set_password(service, &self.entry, &revision.to_string())
            .map_err(|_| Error::Vault)?;
        Ok(signed_in && !disconnect)
    }

    // Called only by the authenticated account worker after matching the
    // complete backend:user owner. No UI thread waits on the vault gate.
    pub fn sync_tv(
        &self,
        account: &mut AccountClient,
        disconnect: bool,
    ) -> Result<Option<u64>, Error> {
        if self.provider != Provider::Youtube || !Self::shared_tv_enabled() {
            return Ok(None);
        }
        // Resolve extraction before holding the vault gate: it may fetch the
        // public TV page, which must not block other owner operations.
        let (client, tv) = Registration::youtube_device()?;
        if !tv {
            return Ok(None);
        }
        let gate = self.gate();
        let _guard = gate.lock().map_err(|_| Error::Vault)?;
        let mut local = self.load()?;
        if local.as_ref().is_some_and(|s| {
            !s.youtube_tv
                || s.registration.client_id != client.client_id
                || s.tv_revision.is_none()
        }) {
            return Ok(None);
        }
        let known = local
            .as_ref()
            .and_then(|s| s.tv_revision)
            .unwrap_or_default();
        let remote: Remote = match account.youtube_session(known, None) {
            Ok(remote) => remote,
            Err(ApiError::Http { status: 404, .. }) => {
                self.sync_legacy_revision(account, local.is_some(), disconnect)?;
                return Ok(Some(0));
            }
            Err(_) => return Err(Error::Network),
        };
        if remote.revision < known || (disconnect && remote.revision != known) {
            return Err(Error::Failed);
        }
        if remote.revision == 0
            && !disconnect
            && self.sync_legacy_revision(account, local.is_some(), false)?
        {
            return Ok(Some(0));
        }
        if remote.revision > known {
            let conflict = local.as_ref().is_some_and(|s| s.tv_dirty);
            if let Some(grant) = remote.session {
                self.store_locked(&grant.into_session(remote.revision, client)?)?;
            } else if local.is_some() {
                self.delete_locked()?;
            }
            if conflict {
                return Err(Error::Failed);
            }
            return Ok(Some(remote.revision));
        }
        // An unchanged revision omits its session, even when still signed in.
        let Some(session) = local.as_mut() else {
            return Ok(Some(known));
        };
        if !disconnect && !session.tv_dirty {
            return Ok(Some(known));
        }
        self.check()?;
        #[derive(Deserialize)]
        struct Ack {
            revision: u64,
        }
        let terminal = session.tokens.refresh_token.is_empty();
        let body = update(known, (!disconnect && !terminal).then_some(session));
        let ack: Ack = match account.youtube_session(0, Some(body)) {
            Ok(ack) => ack,
            Err(ApiError::Http { status: 503, .. }) if !disconnect => return Ok(None),
            Err(_) => return Err(Error::Network),
        };
        if known.checked_add(1) != Some(ack.revision) {
            return Err(Error::Failed);
        }
        if terminal {
            self.delete_locked()?;
        } else if !disconnect {
            session.tv_revision = Some(ack.revision);
            session.tv_dirty = false;
            self.store_locked(session)?;
        }
        Ok(Some(ack.revision))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_session_round_trip_excludes_registration() {
        let expires = (now() + 3600) * 1000;
        let body = json!({"accessToken":"synthetic","refreshToken":"synthetic-refresh",
            "tokenType":"Bearer","expiresAt":expires,"pageId":"123"});
        let grant: Grant = serde_json::from_value(body.clone()).unwrap();
        let session = grant
            .into_session(
                7,
                Registration {
                    client_id: "fixture".into(),
                    client_secret: "excluded".into(),
                },
            )
            .unwrap();
        assert_eq!(
            update(7, Some(&session)),
            json!({"revision":7,"session":body})
        );
        assert_eq!(update(7, None), json!({"revision":7,"session":null}));
    }
}
