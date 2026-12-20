//! Signed-out forms. The account worker owns all requests that can change a session.
use super::{Auth, Command, MainWindow, begin};
use crate::AuthStep;
use oryva_core::account::User;
use oryva_platform::account::{
    AccountClient, EmailReceipt, Error, ErrorCode, Registration, Verification,
};
use slint::ComponentHandle;
use std::{
    sync::mpsc::Sender,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

pub(crate) enum Action {
    Register(Registration),
    RequestCode(String, bool),
    Reset(String, Zeroizing<String>, Verification),
}

pub(super) enum Response {
    NeedCode,
    Issued(String, EmailReceipt),
    Reset,
    Failed(Error),
}

pub(super) fn execute(client: &mut AccountClient, action: Action) -> Result<User, Response> {
    match action {
        Action::RequestCode(email, reset) => {
            let receipt = client
                .request_email_code(&email, reset)
                .map_err(Response::Failed)?;
            Err(Response::Issued(email, receipt))
        }
        Action::Reset(email, password, verification) => {
            client
                .reset_password(&email, &password, &verification)
                .map_err(Response::Failed)?;
            Err(Response::Reset)
        }
        Action::Register(data) => {
            if data.verification.is_none()
                && client
                    .email_capabilities()
                    .map_err(Response::Failed)?
                    .registration_verification
            {
                return Err(Response::NeedCode);
            }
            match client.register(&data) {
                Err(Error::Http {
                    code: Some(ErrorCode::EmailCodeRequired),
                    ..
                }) => Err(Response::NeedCode),
                result => result.map_err(Response::Failed),
            }
        }
    }
}

pub(super) fn now_seconds() -> i32 {
    // Keep the deadline in whole seconds, so sleep or a blocked event loop
    // doesn't extend the server's retry interval.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i32
}

pub(super) fn apply(auth: &Auth, response: Response) {
    if !auth.get_locked() {
        return;
    }
    auth.set_busy(false);
    auth.set_message("".into());
    match response {
        Response::NeedCode => auth.set_step(AuthStep::Verify),
        Response::Issued(email, receipt) => {
            auth.set_issued_email(email.into());
            auth.set_challenge(receipt.challenge.into());
            auth.set_resend_at(now_seconds().wrapping_add(receipt.retry_after as i32));
            auth.set_countdown(receipt.retry_after as i32);
            auth.set_step(AuthStep::Code);
            auth.set_code("".into());
        }
        Response::Reset => {
            auth.set_step(AuthStep::Login);
            auth.set_reset_done(true);
        }
        Response::Failed(error) => {
            match error {
                Error::Http {
                    code: Some(ErrorCode::InvalidEmailCode),
                    ..
                } => {
                    auth.set_step(AuthStep::Code);
                    auth.set_code("".into());
                }
                Error::Http {
                    code: Some(ErrorCode::EmailAlreadyUsed),
                    ..
                } if !auth.get_reset() => {
                    auth.set_step(AuthStep::Register);
                }
                Error::Http {
                    code: Some(ErrorCode::UsernameTaken | ErrorCode::InvalidUsername),
                    ..
                } => {
                    auth.set_step(AuthStep::Profile);
                }
                _ => {}
            }
            auth.set_message(auth_message(&error).into());
        }
    }
}

pub(super) fn auth_message(error: &Error) -> &'static str {
    match error {
        Error::Network | Error::Timeout => {
            "Unable to reach the server. Please check your connection."
        }
        Error::Http { status: 429, .. } => "Too many requests. Wait a bit and try again.",
        Error::Http {
            status: 500..=599, ..
        } => "Oryva's servers are having trouble right now. Please try again in a few minutes.",
        _ => error.message(),
    }
}

pub(super) fn validate_email(email: &str) -> Result<(), &'static str> {
    let invalid = "Enter a valid email address.";
    let (name, domain) = email.split_once('@').ok_or(invalid)?;
    if name.is_empty()
        || domain.contains('@')
        || email.chars().any(char::is_whitespace)
        || !domain
            .match_indices('.')
            .any(|(i, _)| i > 0 && i + 1 < domain.len())
    {
        return Err(invalid);
    }
    Ok(())
}

pub(super) fn validate_credentials(email: &str, password: &str) -> Result<(), &'static str> {
    validate_email(email)?;
    // LoginPage measures JavaScript string length (UTF-16 code units).
    if password.encode_utf16().count() < 8 {
        return Err("Password must contain at least 8 characters.");
    }
    Ok(())
}

fn suggest_handle(prefix: &str) -> String {
    let handle: String = prefix
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
        .take(30)
        .collect();
    if handle.len() < 3 {
        String::new()
    } else {
        handle
    }
}

fn advance(
    auth: &Auth,
    commands: &Sender<Command>,
    email: String,
    password: &str,
    confirmation: &str,
) -> Result<(), &'static str> {
    let step = auth.get_step();
    let verification = if matches!(step, AuthStep::Code | AuthStep::NewPassword) {
        let code = auth.get_code();
        if auth.get_issued_email() != email.as_str()
            || auth.get_challenge().is_empty()
            || code.len() != 6
            || !code.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("Six-digit code");
        }
        if step == AuthStep::Code && auth.get_reset() {
            auth.set_step(AuthStep::NewPassword);
            return Ok(());
        }
        Some(Verification {
            challenge: auth.get_challenge().to_string(),
            code: Zeroizing::new(code.to_string()),
        })
    } else {
        None
    };
    validate_credentials(&email, password)?;
    if password != confirmation {
        return Err("Passwords do not match.");
    }
    if step == AuthStep::Register {
        let prefix = email.split('@').next().unwrap_or_default();
        if auth.get_handle().is_empty() {
            auth.set_handle(suggest_handle(prefix).into());
        }
        if auth.get_name_draft().is_empty() {
            auth.set_name_draft(prefix.into());
        }
        auth.set_step(AuthStep::Profile);
        return Ok(());
    }
    let password = Zeroizing::new(password.to_string());
    let action = if auth.get_reset() {
        Action::Reset(email, password, verification.ok_or("Six-digit code")?)
    } else {
        let username = auth.get_handle().trim().to_lowercase();
        let display_name = auth.get_name_draft().trim().to_string();
        if username.is_empty() || username != suggest_handle(&username) {
            return Err("Username must be 3-30 lowercase letters, numbers, or underscores.");
        }
        if display_name.is_empty() {
            return Err("Display name is required.");
        }
        Action::Register(Registration {
            email,
            password,
            username,
            display_name,
            verification,
        })
    };
    let message = if auth.get_reset() {
        "Save new password"
    } else {
        "Creating account…"
    };
    begin(auth, commands, Command::Signup(action), message);
    Ok(())
}

pub(super) fn install(ui: &MainWindow, commands: Sender<Command>) {
    let auth = ui.global::<Auth>();
    auth.on_filter_code(|input| {
        input
            .chars()
            .filter(char::is_ascii_digit)
            .take(6)
            .collect::<String>()
            .into()
    });
    auth.on_normalize_email(|email| email.trim().to_lowercase().into());
    auth.on_remaining(|deadline| deadline.wrapping_sub(now_seconds()).clamp(0, 3600));
    let weak = ui.as_weak();
    auth.on_initialize_form(move || {
        // A slow capabilities endpoint must not block normal sign-in.
        let weak = weak.clone();
        let _ = std::thread::Builder::new()
            .name("oryva-email-capabilities".into())
            .spawn(move || {
                let available = AccountClient::new()
                    .and_then(|client| client.email_capabilities())
                    .is_ok_and(|caps| caps.password_reset);
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.global::<Auth>().set_reset_available(available)
                });
            });
    });
    let weak = ui.as_weak();
    let tx = commands.clone();
    auth.on_send_code(move |address| {
        let Some(ui) = weak.upgrade() else { return };
        let auth = ui.global::<Auth>();
        if !auth.get_locked()
            || auth.get_busy()
            || auth.get_recoverable()
            || !matches!(auth.get_step(), AuthStep::Verify | AuthStep::Code)
        {
            return;
        }
        let email = address.trim().to_lowercase();
        if validate_email(&email).is_err() || email.encode_utf16().count() > 254 {
            auth.set_message("Enter a valid email address.".into());
            return;
        }
        if auth.get_countdown() > 0 && auth.get_issued_email() == email.as_str() {
            if auth.get_step() == AuthStep::Verify {
                auth.set_message("".into());
                auth.set_step(AuthStep::Code);
            }
            return;
        }
        begin(
            &auth,
            &tx,
            Command::Signup(Action::RequestCode(email, auth.get_reset())),
            "Send code",
        );
    });
    let weak = ui.as_weak();
    auth.on_advance(move |address, password, confirmation| {
        let Some(ui) = weak.upgrade() else { return };
        let auth = ui.global::<Auth>();
        if !auth.get_locked() || auth.get_busy() || auth.get_recoverable() {
            return;
        }
        auth.set_message("".into());
        if let Err(message) = advance(
            &auth,
            &commands,
            address.trim().to_lowercase(),
            &password,
            &confirmation,
        ) {
            auth.set_message(message.into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_electron_email_and_password_boundaries() {
        for invalid in [
            "@example.test",
            "a@b",
            "a@.test",
            "a@b.",
            "a@@b.test",
            "a b@c.test",
        ] {
            assert!(validate_email(invalid).is_err(), "{invalid}");
        }
        assert!(validate_credentials("a+b@example.test", "яяяяяяя").is_err());
        assert!(validate_credentials("a+b@example.test", "🎵🎵🎵🎵").is_ok());
    }

    #[test]
    fn registration_suggests_only_usable_handles() {
        assert_eq!(suggest_handle("a.b+c_2"), "abc_2");
        assert_eq!(suggest_handle("é.a"), "");
        assert_eq!(suggest_handle(&"a".repeat(31)), "a".repeat(30));
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn reset_reuses_only_the_issued_address_and_never_resubmits_while_busy() {
        use slint::platform::{
            Platform, PlatformError, WindowAdapter, software_renderer::MinimalSoftwareWindow,
        };
        struct Headless;
        impl Platform for Headless {
            fn create_window_adapter(
                &self,
            ) -> Result<std::rc::Rc<dyn WindowAdapter>, PlatformError> {
                Ok(MinimalSoftwareWindow::new(Default::default()))
            }
        }
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        let ui = MainWindow::new().unwrap();
        let (commands, rx) = std::sync::mpsc::channel();
        install(&ui, commands);
        let auth = ui.global::<Auth>();
        auth.set_locked(true);
        auth.set_reset(true);
        auth.set_step(AuthStep::Verify);
        let email = "fixture@example.test";
        auth.invoke_send_code(email.into());
        auth.invoke_send_code(email.into());
        assert!(
            matches!(rx.try_recv(), Ok(Command::Signup(Action::RequestCode(address, true))) if address == email)
        );
        assert!(rx.try_recv().is_err());
        apply(
            &auth,
            Response::Issued(
                email.into(),
                EmailReceipt {
                    challenge: "00000000-0000-0000-0000-000000000000".into(),
                    retry_after: 30,
                },
            ),
        );
        assert_eq!(auth.get_step(), AuthStep::Code);
        auth.invoke_send_code(email.into());
        auth.set_step(AuthStep::Verify);
        auth.invoke_send_code(" Fixture@EXAMPLE.test ".into());
        assert_eq!(auth.get_step(), AuthStep::Code);
        assert!(rx.try_recv().is_err());
        auth.set_code(auth.invoke_filter_code(" 001-2a345".into()));
        assert_eq!(auth.get_code(), "001234");
        auth.invoke_advance("changed@example.test".into(), "".into(), "".into());
        assert_eq!(auth.get_step(), AuthStep::Code);
        auth.invoke_advance(email.into(), "".into(), "".into());
        assert_eq!(auth.get_step(), AuthStep::NewPassword);
        assert!(rx.try_recv().is_err());
        let draft = "synthetic input";
        auth.invoke_advance(email.into(), draft.into(), "".into());
        assert!(rx.try_recv().is_err());
        auth.invoke_advance(email.into(), draft.into(), draft.into());
        assert!(matches!(rx.try_recv(), Ok(Command::Signup(Action::Reset(address, _, verification)))
            if address == email && verification.code.as_str() == "001234"));
        assert!(!auth.get_reset_done());
        apply(&auth, Response::Failed(Error::Http {
            status: 400, code: Some(ErrorCode::InvalidEmailCode), retry_after: None,
        }));
        assert!(!auth.get_reset_done());
        assert_eq!(auth.get_step(), AuthStep::Code);
        assert!(auth.get_code().is_empty());
        auth.set_step(AuthStep::Verify);
        auth.invoke_send_code("changed@example.test".into());
        assert!(
            matches!(rx.try_recv(), Ok(Command::Signup(Action::RequestCode(address, true))) if address == "changed@example.test")
        );
        apply(&auth, Response::Issued("changed@example.test".into(), EmailReceipt {
            challenge: "second".into(), retry_after: 30,
        }));
        auth.set_code("123456".into());
        auth.invoke_advance("changed@example.test".into(), "".into(), "".into());
        auth.invoke_advance("changed@example.test".into(), draft.into(), draft.into());
        assert!(matches!(rx.try_recv(), Ok(Command::Signup(Action::Reset(_, _, verification)))
            if verification.challenge == "second"));
        apply(&auth, Response::Reset);
        assert!(auth.get_reset_done());
        assert_eq!(auth.get_step(), AuthStep::Login);
    }
}
