use super::Access;
use rand::{RngCore, rngs::OsRng};
use reqwest::Url;
use zeroize::Zeroizing;

// Public Yandex Music web client, as in Oryva Desktop's yandexMusicOAuth.ts.
const CLIENT_ID: &str = "23cabbbdc6cd418abb4b39c32c41195d";

pub fn state() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn authorize(state: &str) -> String {
    Url::parse_with_params(
        "https://oauth.yandex.ru/authorize",
        [
            ("response_type", "token"),
            ("client_id", CLIENT_ID),
            ("state", state),
            ("force_confirm", "yes"),
        ],
    )
    .unwrap()
    .into()
}

pub enum Navigation {
    Allow,
    Block,
    Failed,
    Complete(Zeroizing<String>),
}

pub fn navigation(raw: &str, state: &str) -> Navigation {
    use Navigation::*;
    let Ok(url) = Url::parse(raw) else {
        return Block;
    };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Block;
    }
    match url.host_str() {
        Some("music.yandex.ru") if url.path() == "/" => {}
        Some(
            "oauth.yandex.ru"
            | "passport.yandex.ru"
            | "id.yandex.ru"
            | "music.yandex.ru"
            | "oauth.yandex.com"
            | "passport.yandex.com"
            | "id.yandex.com"
            | "smartcaptcha.yandexcloud.net",
        ) => return Allow,
        _ => return Block,
    }
    let Some(fragment) = url.fragment() else {
        return Allow;
    };
    // The implicit grant is in the fragment, never the query or a pasted URL.
    let mut params = url.clone();
    params.set_query(Some(fragment));
    let mut token = None;
    let mut matched = false;
    for (name, value) in params.query_pairs() {
        match name.as_ref() {
            "error" => return Failed,
            "state" if matched || state.is_empty() || value != state => return Failed,
            "state" => matched = true,
            "access_token" if token.is_some() => return Failed,
            "access_token" => token = Some(Zeroizing::new(value.into_owned())),
            _ => {}
        }
    }
    match token {
        None => Allow,
        Some(token) if matched && valid_token(&token) => Complete(token),
        _ => Failed,
    }
}

fn valid_token(token: &str) -> bool {
    let bare = token.trim_end_matches('=');
    token.len() - bare.len() <= 2
        && (8..=2048).contains(&bare.len())
        && bare
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._~+/-".contains(&c))
}

pub fn access(mut token: Zeroizing<String>) -> Option<Access> {
    valid_token(&token).then(|| Access {
        tv_revision: None,
        token_type: None,
        access_token: std::mem::take(&mut *token),
        expires_at: None,
        native: false,
        youtube_tv: false,
        page_id: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Navigation::*;

    #[test]
    fn callback_requires_exact_origin_path_fragment_and_unique_state() {
        let check = |url: &str| navigation(url, "test");
        assert!(matches!(check(&authorize("test")), Allow));
        for prefix in [
            "http://music.yandex.ru/",
            "https://music.yandex.ru.evil.invalid/",
            "https://other@music.yandex.ru/",
            "https://music.yandex.ru:444/",
        ] {
            assert!(matches!(
                check(&format!("{prefix}#state=test&access_token=synthetic")),
                Block
            ));
        }
        for fragment in [
            "access_token=synthetic",
            "state=x&access_token=synthetic",
            "state=test&state=test&access_token=synthetic",
            "state=test&access_token=bad%0Avalue",
            "state=test&access_token=synthetic&access_token=synthetic",
            "state=test&error=denied",
        ] {
            assert!(matches!(
                check(&format!("https://music.yandex.ru/#{fragment}")),
                Failed
            ));
        }
        assert!(matches!(
            check("https://music.yandex.ru/other#state=test&access_token=synthetic"),
            Allow
        ));
        assert!(matches!(
            check("https://music.yandex.ru/?state=test&access_token=synthetic"),
            Allow
        ));
        let Complete(token) =
            check("https://music.yandex.ru/#access_token=synthetic%2B%3D&state=test")
        else {
            panic!()
        };
        assert_eq!(
            super::super::yandex_update(7, &access(token)),
            serde_json::json!({"revision":7,"session":{"accessToken":"synthetic+="}})
        );
        assert_eq!(
            super::super::yandex_update(8, &None),
            serde_json::json!({"revision":8,"session":null})
        );
    }
}
