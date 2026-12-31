//! Short-lived OAuth loopback receiver. Only the matching browser redirect
//! completes the attempt; other requests (including stale tabs) are ignored.
use super::{Attempt, Error, Provider};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{RngCore, rngs::OsRng};
use reqwest::Url;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(super) struct Grant {
    pub code: Zeroizing<String>,
    pub verifier: Zeroizing<String>,
    pub redirect: String,
}

fn random() -> Result<String, Error> {
    let mut bytes = Zeroizing::new([0; 32]);
    OsRng
        .try_fill_bytes(&mut *bytes)
        .map_err(|_| Error::Failed)?;
    Ok(URL_SAFE_NO_PAD.encode(&*bytes))
}

fn authorize_url(
    provider: Provider,
    client_id: &str,
    redirect: &str,
    state: &str,
    verifier: &str,
) -> Url {
    let (endpoint, scope) = match provider {
        Provider::Spotify => (
            "https://accounts.spotify.com/authorize",
            "user-read-private user-library-read playlist-read-private playlist-read-collaborative",
        ),
        Provider::Yandex => ("https://oauth.yandex.ru/authorize", "login:info"),
        Provider::Youtube => (
            "https://accounts.google.com/o/oauth2/v2/auth",
            "https://www.googleapis.com/auth/youtube.readonly https://www.googleapis.com/auth/userinfo.profile",
        ),
    };
    let mut url = Url::parse(endpoint).unwrap();
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect)
        .append_pair("scope", scope)
        .append_pair("state", state)
        .append_pair("code_challenge_method", "S256")
        .append_pair(
            "code_challenge",
            &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)),
        );
    match provider {
        Provider::Youtube => {
            url.query_pairs_mut()
                .append_pair("access_type", "offline")
                .append_pair("prompt", "select_account consent");
        }
        Provider::Yandex => {
            url.query_pairs_mut().append_pair("force_confirm", "yes");
        }
        Provider::Spotify => {
            url.query_pairs_mut().append_pair("show_dialog", "true");
        }
    }
    url
}

type Reply = Result<Zeroizing<String>, Error>;

fn parse(bytes: &[u8], host: &str, path: &str, state: &str) -> Option<Reply> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    if !request.parse(bytes).ok()?.is_complete() || request.method != Some("GET") {
        return None;
    }
    let mut hosts = request
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("host"));
    if hosts.next()?.value != host.as_bytes() || hosts.next().is_some() {
        return None;
    }
    let target = request.path?;
    if target.split_once('?')?.0 != path || target.contains('#') {
        return None;
    }
    let url = Url::parse(&format!("http://{host}{target}")).ok()?;
    let (mut matched, mut code, mut error) = (false, None, None);
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "state" if !matched && value == state => matched = true,
            "code" if code.is_none() && !value.is_empty() => {
                code = Some(Zeroizing::new(value.into_owned()));
            }
            "error" if error.is_none() => error = Some(value),
            "state" | "code" | "error" => return None,
            _ => {}
        }
    }
    match (matched, code, error.as_deref()) {
        (true, Some(code), None) => Some(Ok(code)),
        (true, None, Some("access_denied")) => Some(Err(Error::Cancelled)),
        (true, None, Some(_)) => Some(Err(Error::Failed)),
        _ => None,
    }
}

fn receive(mut socket: TcpStream, host: &str, path: &str, state: &str) -> Option<Reply> {
    let timeout = Duration::from_millis(500);
    // Accepted sockets can inherit the listener's nonblocking mode on macOS.
    socket.set_nonblocking(false).ok()?;
    socket.set_read_timeout(Some(timeout)).ok()?;
    socket.set_write_timeout(Some(timeout)).ok()?;
    let start = Instant::now();
    let mut bytes = Zeroizing::new([0u8; 16384]);
    let mut used = 0;
    while start.elapsed() < timeout {
        let n = socket.read(&mut bytes[used..]).ok()?;
        if n == 0 {
            break;
        }
        let from = used.saturating_sub(3);
        used += n;
        if bytes[from..used].windows(4).any(|s| s == b"\r\n\r\n") {
            break;
        }
    }
    let result = parse(&bytes[..used], host, path, state);
    let (status, text) = match result {
        Some(Ok(_)) => (
            "200 OK",
            "Return to Oryva to finish signing in. Можно вернуться в Oryva.",
        ),
        Some(Err(_)) => ("200 OK", "Sign-in cancelled. Вход отменён."),
        None => ("400 Bad Request", "Invalid request."),
    };
    let _ = write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{text}"
    );
    result
}

pub(super) fn authorize(
    attempt: &Attempt,
    client_id: &str,
    open: impl FnOnce(&str) -> bool,
) -> Result<Grant, Error> {
    let (port, path) = match attempt.provider {
        Provider::Spotify => (43821, "/spotify/callback"),
        Provider::Yandex => (43822, "/yandex/callback"),
        Provider::Youtube => (0, "/"),
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(|_| Error::Port)?;
    listener.set_nonblocking(true).map_err(|_| Error::Port)?;
    let host = listener.local_addr().map_err(|_| Error::Port)?.to_string();
    let redirect = format!("http://{host}{path}");
    let verifier = Zeroizing::new(random()?);
    let state = random()?;
    let url = authorize_url(attempt.provider, client_id, &redirect, &state, &verifier);
    attempt.check()?;
    if !open(url.as_str()) {
        return Err(Error::Browser);
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(180) {
        attempt.check()?;
        match listener.accept() {
            Ok((socket, _)) => {
                if let Some(code) = receive(socket, &host, path, &state) {
                    return Ok(Grant {
                        code: code?,
                        verifier,
                        redirect,
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(60));
            }
            Err(_) => return Err(Error::Port),
        }
    }
    Err(Error::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_one_matching_state_code_host_and_path() {
        let read = |query: &str| {
            let request = format!("GET /cb?{query} HTTP/1.1\r\nHost: 127.0.0.1:42\r\n\r\n");
            parse(request.as_bytes(), "127.0.0.1:42", "/cb", "expected")
        };
        for invalid in [
            "code=test",
            "state=stale&code=test",
            "state=expected&code=",
            "state=expected&state=expected&code=test",
            "state=expected&code=a&code=b",
            "state=expected&error=access_denied&code=test",
        ] {
            assert!(read(invalid).is_none());
        }
        assert!(matches!(
            read("error=access_denied&state=expected"),
            Some(Err(Error::Cancelled))
        ));
        let request = b"GET /cb?code=x&state=y HTTP/1.1\r\nHost: localhost\r\n\r\n";
        assert!(parse(request, "127.0.0.1", "/cb", "y").is_none());
        assert!(parse(request, "localhost", "/other", "y").is_none());
    }

    #[test]
    fn callback_waits_for_the_rest_of_a_split_request() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (socket, _) = listener.accept().unwrap();
        socket.set_nonblocking(true).unwrap();
        client.write_all(b"GET /cb?state=expected&code=test HTTP/1.1\r\n").unwrap();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            write!(client, "Host: {addr}\r\n\r\n").unwrap();
        });
        let reply = receive(socket, &addr.to_string(), "/cb", "expected");
        sender.join().unwrap();
        assert!(matches!(reply, Some(Ok(code)) if code.as_str() == "test"));
    }

    #[test]
    fn spotify_uses_public_pkce_and_registered_loopback() {
        let registration = super::super::Registration::spotify();
        assert!(!registration.client_id.is_empty());
        assert!(registration.client_secret.is_empty());
        let attempt = Attempt::new(Provider::Spotify, "fixture");
        let grant = authorize(&attempt, &registration.client_id, |url| {
            let url = Url::parse(url).unwrap();
            assert_eq!(url.host_str(), Some("accounts.spotify.com"));
            let query = url.query_pairs().collect::<std::collections::HashMap<_, _>>();
            assert_eq!(query["client_id"], registration.client_id);
            assert_eq!(query["code_challenge_method"], "S256");
            assert!(!query.contains_key("client_secret"));
            assert_eq!(query["redirect_uri"], "http://127.0.0.1:43821/spotify/callback");
            let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, 43821)).unwrap();
            write!(socket, "GET /spotify/callback?state={}&code=fixture HTTP/1.1\r\nHost: 127.0.0.1:43821\r\n\r\n", query["state"]).unwrap();
            true
        }).unwrap();
        assert_eq!(grant.code.as_str(), "fixture");
    }

    #[test]
    fn loopback_flow_ignores_stale_redirect_and_binds_pkce_to_browser_request() {
        let attempt = Attempt::new(Provider::Youtube, "fixture");
        let mut challenge = String::new();
        let grant = authorize(&attempt, "fixture", |url| {
            let url = Url::parse(url).unwrap();
            let query = url
                .query_pairs()
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(query["code_challenge_method"], "S256");
            challenge = query["code_challenge"].to_string();
            let redirect = Url::parse(&query["redirect_uri"]).unwrap();
            let host = redirect.socket_addrs(|| None).unwrap()[0];
            assert!(host.ip().is_loopback());
            for state in ["old", &query["state"]] {
                let mut socket = TcpStream::connect(host).unwrap();
                write!(
                    socket,
                    "GET /?state={state}&code=a%2Bb HTTP/1.1\r\nHost: {host}\r\n\r\n"
                )
                .unwrap();
            }
            true
        })
        .unwrap();
        assert_eq!(grant.code.as_str(), "a+b");
        assert_eq!(
            challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(grant.verifier.as_bytes()))
        );
    }
}
