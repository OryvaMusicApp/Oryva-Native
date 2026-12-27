use super::*;
use oryva_platform::account::{AccountSession, EmailPair, Verification};

pub(crate) enum Action {
    RequestDeletion,
    ConfirmDeletion(Verification),
    Sessions(Option<String>),
    RevokeOthers,
    Issue(String, Zeroizing<String>),
    Verify(String, Verification, Verification),
}

pub(crate) enum Reply {
    DeletionCode(oryva_platform::account::EmailReceipt),
    Deleted(VaultCleanup),
    Panel(Result<oryva_platform::account::AccountPanel, Error>),
    Sessions(Result<Vec<AccountSession>, Error>),
    Issued(String, EmailPair),
    Changed(String),
}

pub(super) fn execute(
    client: &mut AccountClient,
    action: Action,
    email: &mut String,
) -> Result<Reply, Error> {
    match action {
        Action::RequestDeletion => client.account_deletion_code().map(Reply::DeletionCode),
        Action::ConfirmDeletion(proof) => client.delete_account(&proof).map(Reply::Deleted),
        Action::Sessions(None) => {
            let result = client.account_panel();
            if !client.has_session() { return Err(Error::Expired); }
            Ok(Reply::Panel(result))
        }
        Action::Sessions(Some(_)) | Action::RevokeOthers => {
            let result = match action {
                Action::Sessions(Some(id)) => client.account_sessions(Some(&id)),
                _ => client.revoke_other_sessions(),
            };
            if !client.has_session() {
                return Err(Error::Expired);
            }
            Ok(Reply::Sessions(result))
        }
        Action::Issue(target, password) => client
            .change_email_codes(&target, &password)
            .map(|pair| Reply::Issued(target, pair)),
        Action::Verify(target, current, next) => {
            client.change_email(&target, &current, &next)?;
            // PATCH committed. A failed profile read must not prompt a replay of the codes.
            let refreshed = client.me();
            if !client.has_session() { return Err(Error::Expired); }
            *email = refreshed.ok().and_then(|u| u.email).unwrap_or(target);
            Ok(Reply::Changed(email.clone()))
        }
    }
}

pub(super) fn install(ui: &MainWindow, commands: Sender<Command>) {
    let auth = ui.global::<Auth>();
    let submit = {
        let weak = ui.as_weak();
        let commands = commands.clone();
        move |build: &dyn Fn(&Auth) -> Option<Action>| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_busy() || auth.get_locked() || !auth.get_can_reset() {
                return;
            }
            if let Some(action) = build(&auth) {
                let owner = ui.global::<App>().get_account_profile().owner.to_string();
                if !owner.starts_with("hyprr:") { return; }
                begin(
                    &auth,
                    &commands,
                    Command::Security(owner, action),
                    "Loading…",
                );
            }
        }
    };
    auth.on_manage_sessions({
        let weak = ui.as_weak();
        let commands = commands.clone();
        move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_locked() || !auth.get_can_reset() || auth.get_loading_sessions() {
                return;
            }
            let everyone_else = id == "revoke-others";
            if !id.is_empty() && (auth.get_busy() || !auth.get_sessions().iter()
                .any(|s| !s.current && (everyone_else || s.id == id))) {
                return;
            }
            let owner = ui.global::<App>().get_account_profile().owner.to_string();
            if !owner.starts_with("hyprr:") {
                return;
            }
            let action = if everyone_else {
                Action::RevokeOthers
            } else {
                Action::Sessions((!id.is_empty()).then(|| id.to_string()))
            };
            auth.set_session_error("".into());
            if commands.send(Command::Security(owner, action)).is_ok() {
                auth.set_loading_sessions(true);
            } else {
                auth.set_session_error(Error::Network.message().into());
            }
        }
    });
    auth.on_request_email({
        let submit = submit.clone();
        move |target, password| {
            submit(&|auth| {
                let target = target.trim().to_lowercase();
                if !auth.get_can_change_email() || auth.invoke_remaining(auth.get_email_deadline()) > 0 {
                    return None;
                }
                if target == auth.get_email().to_lowercase() || target.len() > 254 {
                    auth.set_message("Enter a different email address.".into());
                    return None;
                }
                if let Err(message) = signup::validate_credentials(&target, &password) {
                    auth.set_message(message.into());
                    return None;
                }
                Some(Action::Issue(target, Zeroizing::new(password.to_string())))
            })
        }
    });
    auth.on_request_deletion({
        let submit = submit.clone();
        move || submit(&|auth| {
            (auth.get_can_delete() && auth.invoke_remaining(auth.get_deletion_deadline()) == 0)
                .then_some(Action::RequestDeletion)
        })
    });
    auth.on_confirm_deletion({
        let submit = submit.clone();
        move |code| submit(&|auth| {
            if !auth.get_can_delete() { return None; }
            let challenge = auth.get_deletion_challenge();
            if challenge.is_empty() || code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
                auth.set_message("Six-digit code".into());
                return None;
            }
            Some(Action::ConfirmDeletion(Verification {
                challenge: challenge.to_string(),
                code: Zeroizing::new(code.to_string()),
            }))
        })
    });
    auth.on_verify_email(move |old, new| {
        submit(&|auth| {
            if !auth.get_can_change_email() || auth.get_pending_email().is_empty()
                || auth.get_old_challenge().is_empty() || auth.get_new_challenge().is_empty()
            {
                return None;
            }
            let proof = |challenge: slint::SharedString, code: &str| Verification {
                challenge: challenge.to_string(),
                code: Zeroizing::new(code.to_string()),
            };
            if [&old, &new]
                .iter()
                .any(|s| s.len() != 6 || !s.bytes().all(|b| b.is_ascii_digit()))
            {
                auth.set_message("Six-digit code".into());
                return None;
            }
            Some(Action::Verify(
                auth.get_pending_email().to_string(),
                proof(auth.get_old_challenge(), &old),
                proof(auth.get_new_challenge(), &new),
            ))
        })
    });
}

pub(super) fn clear(auth: &Auth) {
    auth.set_can_delete(false);
    auth.set_can_change_email(false);
    auth.set_deletion_challenge("".into());
    auth.set_deletion_deadline(0);
    auth.set_pending_email("".into());
    auth.set_old_challenge("".into());
    auth.set_new_challenge("".into());
    auth.set_email_deadline(0);
    auth.set_sessions(ModelRc::default());
    auth.set_loading_sessions(false);
    auth.set_session_error("".into());
}

pub(super) fn apply(auth: &Auth, reply: Reply) {
    if !matches!(reply, Reply::Sessions(_) | Reply::Panel(_)) {
        auth.set_busy(false);
        auth.set_message("".into());
    }
    match reply {
        Reply::Panel(result) => {
            auth.set_can_delete(result.as_ref().is_ok_and(|p| p.deletion));
            auth.set_can_change_email(result.as_ref().is_ok_and(|p| p.email_change));
            apply(auth, Reply::Sessions(result.and_then(|panel| panel.sessions)));
        }
        Reply::DeletionCode(receipt) => {
            auth.set_deletion_challenge(receipt.challenge.into());
            auth.set_deletion_deadline(signup::now_seconds().wrapping_add(receipt.retry_after as i32));
        }
        Reply::Deleted(_) => unreachable!("deletion is handled as sign-out"),
        Reply::Sessions(rows) => {
            auth.set_loading_sessions(false);
            let rows = match rows {
                Ok(rows) => rows,
                Err(error) => {
                    auth.set_session_error(error.message().into());
                    return;
                }
            };
            // Group by visible name, including Native installs on different builds.
            let client_name = |s: &AccountSession| match s.client_version.as_deref() {
                _ if s.current => "Oryva Native".to_owned(),
                Some(v) if v.ends_with("-native") => "Oryva Native".to_owned(),
                Some(v) if !v.is_empty() => format!("Oryva {}", v.strip_suffix("-capacitor").unwrap_or(v)),
                _ => "Oryva".to_owned(),
            };
            // Disambiguate identical names
            // without collecting hostnames, hardware identifiers or IP addresses.
            let mut labels = std::collections::HashMap::new();
            for row in &rows {
                let key = (&row.platform, client_name(row));
                *labels.entry(key).or_insert(0) += 1;
            }
            let model: Vec<_> = rows
                .iter()
                .map(|s| {
                    let time = s
                        .issued_at
                        .as_deref()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| {
                            d.with_timezone(&chrono::Local)
                                .format("%Y-%m-%d")
                                .to_string()
                        })
                        .unwrap_or_default();
                    let last_seen = s.last_seen_at.as_deref()
                        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
                        .map(|date| date.with_timezone(&chrono::Local));
                    let os = s
                        .platform
                        .as_deref()
                        .filter(|v| !v.is_empty())
                        .unwrap_or(if s.current { std::env::consts::OS } else { "" });
                    let platform = match os.to_ascii_lowercase().as_str() {
                        "linux" => "Linux",
                        "android" => "Android",
                        "windows" => "Windows",
                        "macos" => "macOS",
                        "ios" => "iOS",
                        _ => os,
                    };
                    let name = client_name(s);
                    let mut title = if platform.is_empty() {
                        name.clone()
                    } else {
                        format!("{platform} · {name}")
                    };
                    if !s.current && labels[&(&s.platform, name)] > 1 {
                        title.push_str(" · ");
                        title.push_str(&s.id[..8]);
                    }
                    crate::SessionRow {
                        id: s.id.as_str().into(),
                        device_model: s.device_name.as_deref().unwrap_or_default()
                            .trim().chars().filter(|c| !c.is_control()).take(64).collect::<String>().into(),
                        title: title.into(),
                        platform: platform.into(),
                        current: s.current,
                        online: s.online,
                        time: time.into(),
                        seen_date: last_seen.map(|d| d.date_naive().to_string()).unwrap_or_default().into(),
                        seen_time: last_seen.map(|d| d.format("%H:%M").to_string()).unwrap_or_default().into(),
                    }
                })
                .collect();
            auth.set_sessions(ModelRc::new(VecModel::from(model)));
        }
        Reply::Issued(target, pair) => {
            let wait = pair.current.retry_after.max(pair.next.retry_after);
            auth.set_email_deadline(signup::now_seconds().wrapping_add(wait as i32));
            auth.set_old_challenge(pair.current.challenge.into());
            auth.set_new_challenge(pair.next.challenge.into());
            auth.set_pending_email(target.into());
        }
        Reply::Changed(email) => {
            clear(auth);
            auth.set_password_challenge("".into());
            auth.set_password_deadline(0);
            auth.set_email(email.into());
            auth.set_message("Email updated.".into());
            auth.invoke_manage_sessions("".into());
        }
    }
}

#[test]
fn session_version_matches_the_desktop_build() {
    assert_eq!(oryva_platform::account::CLIENT_VERSION, concat!(env!("CARGO_PKG_VERSION"), "-native"));
}

#[cfg(not(target_os = "android"))]
#[test]
fn panel_controls_require_the_current_owner_and_fresh_capabilities() {
    use slint::platform::{Platform, PlatformError, WindowAdapter, software_renderer::MinimalSoftwareWindow};
    struct Headless;
    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(MinimalSoftwareWindow::new(Default::default()))
        }
    }
    slint::platform::set_platform(Box::new(Headless)).unwrap();
    let ui = MainWindow::new().unwrap();
    let (commands, rx) = mpsc::channel();
    signup::install(&ui, commands.clone());
    install(&ui, commands);
    let auth = ui.global::<Auth>();
    let app = ui.global::<App>();
    let owner = |id: &str| app.set_account_profile(crate::ProfileCard {
        owner: id.into(), ..Default::default()
    });
    auth.set_locked(false);
    auth.set_can_reset(true);
    owner("hyprr:fixture");
    auth.invoke_request_deletion();
    auth.invoke_request_email("next@example.invalid".into(), "fixture-only".into());
    assert!(rx.try_recv().is_err());
    auth.invoke_manage_sessions("".into());
    auth.invoke_manage_sessions("".into());
    assert!(matches!(rx.try_recv(), Ok(Command::Security(id, Action::Sessions(None))) if id == "hyprr:fixture"));
    assert!(rx.try_recv().is_err());
    let row = |id: &str, current| AccountSession {
        id: id.into(), current, platform: Some("linux".into()),
        device_name: Some("Test PC".into()),
        client_version: Some("2.0.0-dev-native".into()), online: current,
        issued_at: Some("2026-12-19T13:00:00Z".into()),
        last_seen_at: Some("2026-12-19T14:00:00Z".into()),
    };
    let current = "11111111-1111-4111-8111-111111111111";
    let other = "22222222-2222-4222-8222-222222222222";
    apply(&auth, Reply::Panel(Ok(oryva_platform::account::AccountPanel {
        deletion: true, email_change: false,
        sessions: Ok(vec![row(current, true), row(other, false)]),
    })));
    let sessions = auth.get_sessions();
    assert!(sessions.iter().all(|row| row.title.starts_with("Linux · Oryva Native") && !row.title.contains("dev")));
    assert_ne!(sessions.row_data(0).unwrap().title, sessions.row_data(1).unwrap().title);
    assert_eq!(sessions.row_data(1).unwrap().device_model, "Test PC");
    assert!(!sessions.row_data(1).unwrap().seen_date.is_empty());
    auth.invoke_manage_sessions(current.into());
    auth.invoke_manage_sessions("unknown".into());
    auth.invoke_request_email("next@example.invalid".into(), "fixture-only".into());
    assert!(rx.try_recv().is_err());
    auth.invoke_manage_sessions(other.into());
    assert!(matches!(rx.try_recv(), Ok(Command::Security(_, Action::Sessions(Some(id)))) if id == other));
    apply(&auth, Reply::Sessions(Ok(vec![row(current, true)])));
    auth.invoke_manage_sessions("revoke-others".into());
    auth.invoke_request_deletion();
    auth.invoke_request_deletion();
    assert!(matches!(rx.try_recv(), Ok(Command::Security(_, Action::RequestDeletion))));
    assert!(rx.try_recv().is_err());
    apply(&auth, Reply::DeletionCode(oryva_platform::account::EmailReceipt {
        challenge: current.into(), retry_after: 60,
    }));
    auth.invoke_request_deletion();
    owner("liner:fixture");
    auth.invoke_confirm_deletion("000000".into());
    assert!(rx.try_recv().is_err());
    clear(&auth);
    owner("hyprr:second");
    assert!(auth.get_deletion_challenge().is_empty() && auth.get_sessions().row_count() == 0);
    auth.invoke_confirm_deletion("000000".into());
    auth.invoke_manage_sessions(other.into());
    assert!(rx.try_recv().is_err());
}
