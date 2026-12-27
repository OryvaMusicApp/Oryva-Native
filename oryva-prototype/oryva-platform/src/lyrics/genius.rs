//! Text only. Never load embeds, media, scripts or redirects from a song page.
use super::{Lyrics, MAX_RESPONSE, Track, plain, primary, similarity, words};
use html5ever::tokenizer::{
    BufferQueue, CharacterTokens, EndTag, StartTag, TagToken, Token, TokenSink, TokenSinkResult,
    Tokenizer, states::RawKind,
};
use reqwest::{Url, blocking::Client, redirect::Policy};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    io::Read,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

fn search_url(track: &Track) -> Option<Url> {
    if track.id.starts_with("local:")
        || track.title.trim().is_empty()
        || track.artists.trim().is_empty()
    {
        return None;
    }
    let query = format!("{} {}", primary(&track.artists), track.title.trim());
    if query.len() > 1024 {
        return None;
    }
    Url::parse_with_params("https://genius.com/api/search/song", &[("q", query)]).ok()
}

fn best_page(data: &Value, track: &Track) -> Option<Url> {
    let title = words(&track.title);
    data.pointer("/response/sections")?
        .as_array()?
        .iter()
        .filter_map(|s| s["hits"].as_array())
        .flatten()
        .filter_map(|hit| {
            let song = &hit["result"];
            let url = Url::parse(song["url"].as_str()?).ok()?;
            if !url.as_str().starts_with("https://genius.com/")
                || !url.path().ends_with("-lyrics")
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return None;
            }
            let name = song["title"].as_str()?;
            let artist = song.pointer("/primary_artist/name")?.as_str()?;
            let score = similarity(name, &track.title);
            let by = similarity(primary(artist), primary(&track.artists));
            let candidate = words(name);
            if score < 0.75
                || by < 0.8
                || ["remix", "live", "cover", "translation", "instrumental"]
                    .iter()
                    .any(|key| title.contains(*key) != candidate.contains(*key))
            {
                return None;
            }
            Some((score + by, url))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, url)| url)
}

#[derive(Default)]
struct Containers {
    depth: Cell<usize>,
    text: RefCell<String>,
}

impl TokenSink for Containers {
    type Handle = ();
    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let depth = self.depth.get();
        match token {
            TagToken(tag) => match (tag.kind, tag.name.as_ref()) {
                (StartTag, "script" | "style") => {
                    return TokenSinkResult::RawData(RawKind::Rawtext);
                }
                (StartTag, "div")
                    if depth > 0
                        || tag.attrs.iter().any(|attr| {
                            &*attr.name.local == "data-lyrics-container"
                                && &*attr.value == "true"
                        }) =>
                {
                    self.depth.set(depth + 1)
                }
                (EndTag, "div") if depth > 0 => {
                    self.depth.set(depth - 1);
                    self.text.borrow_mut().push('\n');
                }
                (StartTag, "br") if depth > 0 => self.text.borrow_mut().push('\n'),
                _ => {}
            },
            CharacterTokens(text) if depth > 0 => self.text.borrow_mut().push_str(&text),
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

fn parse(html: &str) -> Option<Lyrics> {
    let input = BufferQueue::default();
    input.push_back(html.into());
    let parser = Tokenizer::new(Containers::default(), Default::default());
    let _ = parser.feed(&input);
    parser.end();
    if parser.sink.depth.get() != 0 {
        return None;
    }
    let lines = plain(&parser.sink.text.borrow());
    (!lines.is_empty()).then_some(Lyrics {
        lines,
        synced: false,
    })
}

pub fn find(track: &Track, cancel: &AtomicBool) -> Option<Lyrics> {
    let search = search_url(track)?;
    static HTTP: OnceLock<Option<Client>> = OnceLock::new();
    let client = HTTP
        .get_or_init(|| {
            Client::builder()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(6))
                .user_agent("Oryva-Native/2.0")
                .build()
                .ok()
        })
        .as_ref()?;
    let fetch = |url: Url| {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let res = client.get(url).send().ok()?;
        if !res.status().is_success() {
            return None;
        }
        let mut body = String::new();
        res.take(MAX_RESPONSE + 1).read_to_string(&mut body).ok()?;
        (body.len() <= MAX_RESPONSE as usize && !cancel.load(Ordering::Acquire)).then_some(body)
    };
    let data = serde_json::from_str(&fetch(search)?).ok()?;
    parse(&fetch(best_page(&data, track)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_lyrics_containers_keep_inline_text_and_line_breaks() {
        let lyrics = parse(
            r#"header<div data-lyrics-container="true">A &amp; <a>B</a><br/>C</div>
            ad<div data-lyrics-container="true">Д</div>footer"#,
        )
        .unwrap();
        assert!(!lyrics.synced);
        assert_eq!(
            lyrics
                .lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            ["A & B", "C", "Д"]
        );
        assert!(parse("<html>challenge</html>").is_none());
    }
    #[test]
    fn restrict_search_and_page_to_matching_public_tracks() {
        let mut track = Track {
            title: "Тест #1".into(),
            artists: "Artist".into(),
            ..Default::default()
        };
        assert_eq!(
            search_url(&track).unwrap().query_pairs().next().unwrap().1,
            "Artist Тест #1"
        );
        let hit = |name: &str, artist: &str, url: &str| {
            serde_json::json!({"response":{"sections":[{"hits":[
                {"result":{"title":name,"primary_artist":{"name":artist},"url":url}}
            ]}]}})
        };
        let url = "https://genius.com/Test-lyrics";
        assert!(best_page(&hit("Тест #1", "Artist", url), &track).is_some());
        assert!(best_page(&hit("Тест #1", "Other", url), &track).is_none());
        assert!(
            best_page(
                &hit(
                    "Тест #1",
                    "Artist",
                    "https://genius.com.example/Test-lyrics"
                ),
                &track
            )
            .is_none()
        );
        track.id = "local:file".into();
        assert!(search_url(&track).is_none());
    }
}
