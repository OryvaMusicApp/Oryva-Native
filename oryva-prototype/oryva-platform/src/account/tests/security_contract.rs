use super::*;
use std::io::{BufRead, BufReader, Read, Write};

type Reply = (&'static str, u16, &'static str);

fn mock(replies: Vec<Reply>) -> (AccountClient, std::thread::JoinHandle<Vec<Value>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = fixture_client();
    client.test_origin = Some(format!("http://{}", listener.local_addr().unwrap()));
    client.http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let server = std::thread::spawn(move || {
        let mut rotated = false;
        replies.into_iter().map(|(route, status, response)| {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut reader = BufReader::new(&socket);
            let mut lines = reader.by_ref().lines().map(Result::unwrap);
            assert_eq!(lines.next().unwrap(), format!("{route} HTTP/1.1"));
            let headers: Vec<_> = lines.take_while(|l| !l.is_empty()).map(|l| l.to_lowercase()).collect();
            let size = headers.iter().find_map(|line| line.strip_prefix("content-length: "))
                .unwrap_or("0").parse().unwrap();
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).unwrap();
            let body = if size == 0 { Value::Null } else { serde_json::from_slice(&bytes).unwrap() };
            if route == "POST /v1/auth/refresh" {
                assert!(!headers.iter().any(|h| h.starts_with("authorization:")));
                assert_eq!(body, json!({"refreshToken":"r"}));
                rotated = true;
            } else {
                let expected = if rotated { "b" } else { "a" };
                assert!(headers.contains(&format!("authorization: bearer {expected}")));
            }
            write!(socket, "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            body
        }).collect()
    });
    (client, server)
}

const FLAGS: &str = "GET /v1/me/security-capabilities";
const REFRESH: Reply = (
    "POST /v1/auth/refresh",
    200,
    r#"{"accessToken":"b","refreshToken":"s"}"#,
);
const REQUIRED: &str = r#"{"code":"SESSION_REFRESH_REQUIRED"}"#;
const OTHERS: &str = "POST /v1/me/sessions/revoke-others";
const CODES: Reply = (
    "POST /v1/me/email-change/code",
    202,
    r#"{
    "current":{"challenge":"00000000-0000-0000-0000-000000000001","retryAfter":12},
    "next":{"challenge":"00000000-0000-0000-0000-000000000002","retryAfter":30}}"#,
);

const ENABLED: Reply = (
    FLAGS,
    200,
    r#"{"sessions":true,"emailChange":true,"emailChangeRequiresPassword":true}"#,
);
const LIST: Reply = (
    "GET /v1/me/sessions",
    200,
    r#"{"sessions":[
    {"id":"00000000-0000-0000-0000-000000000001","current":true,"online":true,"platform":"linux","lastSeenAt":null},
    {"id":"00000000-0000-0000-0000-000000000002","current":false,"online":false}]}"#,
);
const CURRENT: Reply = (
    "GET /v1/me/sessions",
    200,
    r#"{"sessions":[
    {"id":"00000000-0000-0000-0000-000000000001","current":true,"online":true}]}"#,
);

#[test]
fn capabilities_fail_closed_and_legacy_never_requests_them() {
    let (mut client, server) = mock(vec![
        (FLAGS, 404, "{}"),
        (FLAGS, 200, r#"{"emailChange":true}"#),
        (FLAGS, 200, r#"{"sessions":true,"emailChange":false}"#),
        LIST,
        (FLAGS, 500, "{}"),
    ]);
    for _ in 0..2 {
        let panel = client.account_panel().unwrap();
        assert!(panel.sessions.unwrap().is_empty() && !panel.email_change && !panel.deletion);
    }
    let panel = client.account_panel().unwrap();
    assert_eq!(panel.sessions.unwrap().len(), 2);
    assert!(!panel.email_change && !panel.deletion);
    assert!(client.account_panel().is_err());
    server.join().unwrap();
    client.session.as_mut().unwrap().backend = Backend::Liner;
    assert!(matches!(client.account_panel(), Err(Error::Expired)));
}

#[test]
fn current_session_survives_single_and_bulk_revocation_after_rotation() {
    let (mut client, server) = mock(vec![
        ENABLED,
        LIST,
        ENABLED,
        (
            "DELETE /v1/me/sessions/00000000-0000-0000-0000-000000000002",
            204,
            "",
        ),
        CURRENT,
        ENABLED,
        (OTHERS, 409, REQUIRED),
        REFRESH,
        (OTHERS, 200, r#"{"revoked":2}"#),
        CURRENT,
    ]);
    let rows = client.account_sessions(None).unwrap();
    assert!(rows[0].current && !rows[1].current);
    let remaining = client.account_sessions(Some(&rows[1].id)).unwrap();
    assert_eq!(remaining[0].id, rows[0].id);
    let remaining = client.revoke_other_sessions().unwrap();
    assert_eq!(remaining[0].id, rows[0].id);
    assert!(client.has_session() && !client.session_dirty);
    let saved = client
        .vault
        .get_password(VAULT_SERVICE, VAULT_ENTRY)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Session>(&saved)
            .unwrap()
            .tokens
            .refresh_token,
        "s"
    );
    server.join().unwrap();
}

#[test]
fn repeated_refresh_required_and_unrelated_conflict_do_not_logout_or_loop() {
    let (mut client, server) = mock(vec![
        ENABLED,
        (OTHERS, 409, REQUIRED),
        REFRESH,
        (OTHERS, 409, REQUIRED),
        ENABLED,
        (OTHERS, 409, r#"{"code":"CONFLICT"}"#),
    ]);
    for _ in 0..2 {
        assert!(matches!(
            client.revoke_other_sessions(),
            Err(Error::Http { status: 409, .. })
        ));
        assert!(client.has_session());
    }
    server.join().unwrap();
}

#[test]
fn deletion_requires_seven_day_grace_and_confirmed_response() {
    let grace = (
        FLAGS,
        200,
        r#"{"accountDeletion":true,"accountDeletionGraceDays":7}"#,
    );
    let (mut client, server) = mock(vec![
        (FLAGS, 200, r#"{"accountDeletion":true}"#),
        grace,
        ("DELETE /v1/me/account", 200, "null"),
        grace,
        ("DELETE /v1/me/account", 204, ""),
    ]);
    let proof = Verification {
        challenge: "00000000-0000-0000-0000-000000000001".into(),
        code: Zeroizing::new("012345".into()),
    };
    assert!(client.account_deletion_code().is_err());
    assert!(matches!(
        client.delete_account(&proof),
        Err(Error::InvalidResponse)
    ));
    assert!(client.has_session());
    assert!(matches!(
        client.delete_account(&proof),
        Ok(VaultCleanup::Cleared)
    ));
    assert!(!client.has_session());
    let requests = server.join().unwrap();
    assert_eq!(
        requests[2],
        json!({"challenge":proof.challenge,"code":"012345"})
    );
    assert_eq!(requests[2], requests[4]);
}

#[test]
fn email_change_requires_both_codes_and_exact_status_then_reloads_profile() {
    let (mut client, server) = mock(vec![
        ENABLED,
        CODES,
        ENABLED,
        (
            "PATCH /v1/me/email",
            400,
            r#"{"code":"INVALID_EMAIL_CODE"}"#,
        ),
        (
            "GET /v1/me",
            200,
            r#"{"id":"1","email":"a@example.invalid"}"#,
        ),
        ENABLED,
        CODES,
        ENABLED,
        ("PATCH /v1/me/email", 200, "null"),
        ENABLED,
        CODES,
        ENABLED,
        ("PATCH /v1/me/email", 409, REQUIRED),
        REFRESH,
        ("PATCH /v1/me/email", 204, ""),
        (
            "GET /v1/me",
            200,
            r#"{"id":"1","email":"b@example.invalid"}"#,
        ),
    ]);
    let proof = |receipt: EmailReceipt, code: &str| Verification {
        challenge: receipt.challenge,
        code: Zeroizing::new(code.to_owned()),
    };
    let address = "b@example.invalid";
    let pair = client.change_email_codes(address, "fixture").unwrap();
    assert!(matches!(
        client.change_email(
            address,
            &proof(pair.current, "123456"),
            &proof(pair.next, "000000")
        ),
        Err(Error::Http {
            code: Some(ErrorCode::InvalidEmailCode),
            ..
        })
    ));
    assert_eq!(
        client.me().unwrap().email.as_deref(),
        Some("a@example.invalid")
    );
    let pair = client.change_email_codes(address, "fixture").unwrap();
    assert!(matches!(
        client.change_email(
            address,
            &proof(pair.current, "123456"),
            &proof(pair.next, "654321")
        ),
        Err(Error::InvalidResponse)
    ));
    let pair = client.change_email_codes(address, "fixture").unwrap();
    client
        .change_email(
            address,
            &proof(pair.current, "123456"),
            &proof(pair.next, "654321"),
        )
        .unwrap();
    assert_eq!(client.me().unwrap().email.as_deref(), Some(address));
    let requests = server.join().unwrap();
    assert_eq!(
        requests[1],
        json!({"newEmail":address,"currentPassword":"fixture"})
    );
    assert_eq!(
        requests[12],
        json!({"newEmail":address,
        "current":{"challenge":"00000000-0000-0000-0000-000000000001","code":"123456"},
        "next":{"challenge":"00000000-0000-0000-0000-000000000002","code":"654321"}})
    );
    assert_eq!(requests[12], requests[14]);
}
