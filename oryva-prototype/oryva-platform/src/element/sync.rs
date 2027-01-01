use super::*;
use crate::account::AccountClient;
use serde::Deserialize;

#[derive(Default, Clone, Copy, PartialEq)]
pub(super) struct SessionSync {
    pub ready: bool,
    pub fingerprint: Option<[u8; 32]>,
    pub login: bool,
    pub disconnect: bool,
    revision: u64,
}

#[derive(Deserialize, zeroize::ZeroizeOnDrop)]
struct Grant {
    #[serde(rename = "accessToken")]
    key: String,
}

#[derive(Deserialize)]
struct Reply {
    revision: u64,
    session: Option<Grant>,
}

#[derive(Debug, PartialEq)]
enum Action {
    Keep,
    Upload,
    Remove,
    Restore,
    Clear,
}

impl SessionSync {
    fn action(self, revision: u64, remote: Option<[u8; 32]>) -> Action {
        if self.disconnect {
            return if remote.is_some() && self.fingerprint == remote {
                Action::Remove
            } else {
                Action::Keep
            };
        }
        if self.login || revision == 0 {
            return if self.fingerprint.is_some() && self.fingerprint != remote {
                Action::Upload
            } else {
                Action::Keep
            };
        }
        if revision == self.revision || remote == self.fingerprint {
            return Action::Keep;
        }
        if remote.is_some() {
            Action::Restore
        } else {
            Action::Clear
        }
    }
}

impl Element {
    pub fn session_ready(&self) -> bool {
        self.state.lock().unwrap().sync.ready
    }

    // Called on the authenticated account worker. Neither passwords nor
    // email codes enter the integration API. A deleted revision is a tombstone.
    pub fn sync_session(&self, account: &mut AccountClient, owner: &str, epoch: u64) {
        let owner = format!("{:x}", Sha256::digest(owner.as_bytes()));
        let current =
            |s: &State| s.owner.as_ref() == Some(&owner) && s.epoch == epoch && s.sync.ready;
        let sync = {
            let s = self.state.lock().unwrap();
            if !current(&s) {
                return;
            }
            s.sync
        };
        let known = if sync.login || sync.disconnect {
            0
        } else {
            sync.revision
        };
        let Ok(reply) = account.element_session::<Reply>(known, None) else {
            return;
        };
        let remote = reply
            .session
            .as_ref()
            .map(|g| Sha256::digest(g.key.as_bytes()).into());
        let action = sync.action(reply.revision, remote);
        let valid = |s: &State| current(s) && s.sync == sync;
        if !valid(&self.state.lock().unwrap()) {
            return;
        }
        let mut revision = reply.revision;
        if matches!(action, Action::Upload | Action::Remove) {
            let session = if action == Action::Upload {
                if !self.connected() {
                    return;
                }
                let _guard = VAULT.lock().unwrap();
                let Ok(Some(key)) = KeyringImpl.get_password(SERVICE, &owner) else {
                    return;
                };
                let key = Zeroizing::new(key);
                if Some(Sha256::digest(key.as_bytes()).into()) != sync.fingerprint {
                    return;
                }
                json!({"accessToken":key.as_str()})
            } else {
                serde_json::Value::Null
            };
            if !valid(&self.state.lock().unwrap()) {
                return;
            }
            let Ok(saved) = account
                .element_session::<Reply>(0, Some(json!({"revision":revision,"session":session})))
            else {
                return;
            };
            revision = saved.revision;
        }
        let _guard = VAULT.lock().unwrap();
        if !valid(&self.state.lock().unwrap()) {
            return;
        }
        // The system keyring may prompt. Never hold the UI's state lock during I/O.
        let next = if matches!(action, Action::Restore | Action::Clear) {
            if let Some(grant) = reply.session {
                let Ok(client) = Client::new(Some(Zeroizing::new(grant.key.clone()))) else {
                    return;
                };
                // Leave the revision pending so the next sync retries a locked vault.
                if KeyringImpl.set_password(SERVICE, &owner, &grant.key).is_err() { return; }
                Some(Arc::new(client))
            } else {
                let _ = KeyringImpl.delete_password(SERVICE, &owner);
                None
            }
        } else {
            None
        };
        let mut s = self.state.lock().unwrap();
        if !valid(&s) {
            return;
        }
        if matches!(action, Action::Restore | Action::Clear) {
            if let Some(old) = s.client.take() {
                old.active.store(false, Ordering::Release);
            }
            s.client = next;
            s.sync.fingerprint = remote;
            s.epoch = s.epoch.wrapping_add(1);
            s.songs.clear();
            s.slugs.clear();
            s.legacy = false;
            self.cancel_search();
        }
        if sync.disconnect {
            s.sync.fingerprint = None;
        }
        s.sync.login = false;
        s.sync.disconnect = false;
        s.sync.revision = revision;
    }
}

#[test]
#[ignore = "syncs an existing linked Element grant to the signed-in Oryva account"]
fn live_element_session_roundtrip() {
    let mut account = AccountClient::new().ok().unwrap();
    let user = account
        .restore()
        .ok()
        .flatten()
        .expect("Oryva sign-in required");
    let owner = account.account_key(&user).unwrap();
    let provider = Element::default();
    provider.restore(&owner);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !provider.session_ready() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let fingerprint = provider
        .state
        .lock()
        .unwrap()
        .sync
        .fingerprint
        .expect("Element sign-in required");
    let before = account
        .element_session::<Reply>(0, None)
        .expect("read integration");
    if before.revision != 0 {
        assert!(
            before
                .session
                .as_ref()
                .is_some_and(
                    |grant| <[u8; 32]>::from(Sha256::digest(grant.key.as_bytes())) == fingerprint
                ),
            "Refusing to overwrite an existing remote login or revocation"
        );
    }
    provider
        .account_avatar(provider.epoch())
        .expect("local authorization");
    provider.sync_session(&mut account, &owner, provider.epoch());
    let reply = account
        .element_session::<Reply>(0, None)
        .expect("read synced integration");
    assert!(reply.revision > 0);
    let grant = reply.session.expect("missing synced session");
    assert!(<[u8; 32]>::from(Sha256::digest(grant.key.as_bytes())) == fingerprint);
    let other = Element::default();
    other.state.lock().unwrap().client = Some(Arc::new(
        Client::new(Some(Zeroizing::new(grant.key.clone()))).unwrap(),
    ));
    let url = other
        .account_avatar(other.epoch())
        .expect("fresh connection authorization");
    if url.starts_with("element:") {
        assert!(!other.cover(&url).unwrap().is_empty());
    }
    let unchanged = account
        .element_session::<Reply>(reply.revision, None)
        .unwrap();
    assert!(unchanged.session.is_none() && unchanged.revision == reply.revision);
}

#[test]
fn session_migration_respects_revocation_and_concurrent_logins() {
    let mut local = SessionSync {
        fingerprint: Some([1; 32]),
        ..Default::default()
    };
    assert_eq!(local.action(0, None), Action::Upload);
    assert_eq!(local.action(2, None), Action::Clear);
    assert_eq!(
        SessionSync::default().action(1, local.fingerprint),
        Action::Restore
    );
    local.revision = 1;
    assert_eq!(local.action(1, None), Action::Keep);
    local.disconnect = true;
    assert_eq!(local.action(1, local.fingerprint), Action::Remove);
    assert_eq!(local.action(2, Some([2; 32])), Action::Keep);
}
