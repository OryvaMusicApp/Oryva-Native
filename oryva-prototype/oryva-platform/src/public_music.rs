//! Read the anonymous public pages when the Music JSON service is unavailable.
//! Only decode embedded JSON; never evaluate page scripts or forward cookies.
use super::{duration_ms, search_items, text, values};
use crate::catalog::{Catalog, send, valid_id};
use oryva_core::{
    catalog::SearchResult,
    client_track::{ArtistCredit, Track},
};
use serde_json::Value;
use std::{io::Read, time::Duration};

fn initial_data(html: &str, path: &str) -> Option<Value> {
    let marker = format!(r"initialData.push({{path: '\/{path}',");
    let raw = html.split_once(&marker)?.1.split_once(", data: '")?.1;
    let mut bytes = raw.bytes();
    let mut json = Vec::new();
    loop {
        match bytes.next()? {
            b'\'' => return serde_json::from_slice(&json).ok(),
            b'\\' => match bytes.next()? {
                b'x' => {
                    let hi = (bytes.next()? as char).to_digit(16)?;
                    let lo = (bytes.next()? as char).to_digit(16)?;
                    json.push((hi * 16 + lo) as u8);
                }
                c @ (b'\\' | b'/' | b'\'' | b'"') => json.push(c),
                b'n' => json.push(b'\n'),
                b'r' => json.push(b'\r'),
                b't' => json.push(b'\t'),
                _ => return None,
            },
            c => json.push(c),
        }
    }
}

impl Catalog {
    fn public_page(&self, url: &str, params: &[(&str, &str)]) -> Result<String, String> {
        self.public_page_with_timeout(url, params, Duration::from_secs(4))
    }

    fn public_page_with_timeout(&self, url: &str, params: &[(&str, &str)], timeout: Duration) -> Result<String, String> {
        const LIMIT: u64 = 5 * 1024 * 1024;
        let request = self
            .youtube_direct
            .get(url)
            .query(params)
            .header("user-agent", crate::soundcloud::USER_AGENT)
            .header("accept-encoding", "gzip")
            .timeout(timeout);
        let response = send(request, "YouTube catalog")?;
        let mut html = String::new();
        let gzip = response
            .headers()
            .get("content-encoding")
            .is_some_and(|v| v == "gzip");
        let reader: Box<dyn Read> = if gzip {
            Box::new(flate2::read::GzDecoder::new(response.take(LIMIT)))
        } else {
            Box::new(response)
        };
        reader
            .take(LIMIT + 1)
            .read_to_string(&mut html)
            .map_err(|_| "YouTube catalog: incomplete page")?;
        if html.len() as u64 > LIMIT {
            return Err("YouTube catalog: page too large".into());
        }
        Ok(html)
    }

    pub(in crate::catalog) fn public_music_search(
        &self,
        query: &str,
        kind: &str,
    ) -> Result<Vec<SearchResult>, String> {
        self.public_music_search_with_timeout(query, kind, Duration::from_secs(4))
    }

    pub(in crate::catalog) fn public_music_search_with_timeout(
        &self, query: &str, kind: &str, timeout: Duration,
    ) -> Result<Vec<SearchResult>, String> {
        let html = self.public_page_with_timeout(
            "https://music.youtube.com/search",
            &[("q", query), ("hl", "ru")],
            timeout,
        )?;
        let data = initial_data(&html, "search").ok_or("Music search unavailable")?;
        if kind == "recording" {
            return Ok(super::map_rows(&data, true));
        }
        Ok(search_items(&data, kind))
    }

    pub(super) fn public_browse(&self, id: &str) -> Result<Value, String> {
        if !valid_id(id) || id.len() > 200 {
            return Err("Invalid Music ID".into());
        }
        let html = if let Some(list) = id.strip_prefix("VL") {
            self.public_page(
                "https://music.youtube.com/playlist",
                &[("list", list), ("hl", "ru")],
            )?
        } else {
            self.public_page(
                &format!("https://music.youtube.com/browse/{id}"),
                &[("hl", "ru")],
            )?
        };
        initial_data(&html, "browse")
            .filter(|v| v["contents"].is_object())
            .ok_or_else(|| "Music page unavailable".into())
    }

    pub(in crate::catalog) fn public_videos(&self, query: &str) -> Result<Vec<Track>, String> {
        self.public_videos_with_timeout(query, Duration::from_secs(4))
    }

    pub(in crate::catalog) fn public_videos_with_timeout(
        &self, query: &str, timeout: Duration,
    ) -> Result<Vec<Track>, String> {
        let html = self.public_page_with_timeout(
            "https://www.youtube.com/results",
            &[("search_query", query)],
            timeout,
        )?;
        let data = [
            "var ytInitialData",
            "window[\"ytInitialData\"]",
            "window['ytInitialData']",
        ]
        .into_iter()
        .find_map(|marker| html.split_once(marker)?.1.trim_start().strip_prefix('='))
        .ok_or("YouTube results unavailable")?;
        let body = serde_json::Deserializer::from_str(data)
            .into_iter::<Value>()
            .next()
            .and_then(Result::ok)
            .ok_or("Invalid YouTube results")?;
        Ok(video_rows(&body))
    }
}

fn video_rows(body: &Value) -> Vec<Track> {
    let sections = &body["contents"]["twoColumnSearchResultsRenderer"]["primaryContents"]["sectionListRenderer"]
        ["contents"];
    values(sections)
        .iter()
        .flat_map(|section| values(&section["itemSectionRenderer"]["contents"]))
        .filter_map(|item| {
            let video = &item["videoRenderer"];
            let id = video["videoId"]
                .as_str()
                .filter(|s| s.len() == 11 && valid_id(s))?;
            let title = text(&video["title"])?;
            let duration_ms = duration_ms(&text(&video["lengthText"])?)?;
            let author = &video["ownerText"]["runs"][0];
            let name = author["text"]
                .as_str()?
                .trim()
                .trim_end_matches(" - Topic")
                .to_owned();
            let artist_id = author
                .pointer("/navigationEndpoint/browseEndpoint/browseId")
                .and_then(Value::as_str)
                .filter(|id| id.starts_with("UC") && valid_id(id))
                .map(str::to_owned);
            Some(Track {
                id: id.into(),
                title,
                artists: name.clone(),
                duration_ms,
                cover_url: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
                artist_list: Some(vec![ArtistCredit {
                    id: artist_id.clone(),
                    name,
                }]),
                artist_id,
                ..Default::default()
            })
        })
        .take(20)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_matching_embedded_json_without_running_scripts() {
        let html = r#"initialData.push({path: '\/guide', params: {}, data: '{}'});
            initialData.push({path: '\/search', params: {}, data: '\x7b\x22title\x22:\x22Песня \x27A\x27 \/ B\x22\x7d'});throw 1;"#;
        assert_eq!(
            initial_data(html, "search").unwrap()["title"],
            "Песня 'A' / B"
        );
        assert!(initial_data(html, "browse").is_none());
        assert!(initial_data(&html.replace("\\x22", "\\xZZ"), "search").is_none());
        assert!(initial_data(&html.replace("\\x7d", ""), "search").is_none());
    }

    #[test]
    #[ignore = "read-only public search and artist metadata"]
    fn live_public_artist_and_search() {
        let c = Catalog::new().unwrap();
        let (songs, _) = c.search_youtube("Daft Punk One More Time").unwrap();
        assert!(
            songs
                .iter()
                .any(|t| t.title.to_lowercase().contains("one more time"))
        );
        let id = "UChmCeRomJZT8lyBC2cyl_aQ";
        use oryva_core::catalog::{DetailKind, Details};
        let Details::Artist(page) = c.details(DetailKind::Artist, id).unwrap() else {
            panic!()
        };
        let tracks: Vec<_> = page
            .tracks
            .into_iter()
            .map(|t| c.oryva_track(t.track))
            .collect();
        eprintln!(
            "{}: {} songs, {} with durations",
            page.artist.name,
            tracks.len(),
            tracks.iter().filter(|t| t.duration_ms > 0.).count()
        );
        assert!(tracks.len() > 5);
        let reference = crate::catalog::ArtistCatalog::select(
            &page.artist.name,
            &tracks,
            c.request_artist_catalogs(&page.artist.name)
                .into_iter()
                .flatten()
                .collect(),
        )
        .unwrap();
        let kept: Vec<_> = tracks
            .iter()
            .filter(|t| reference.rank(t).is_some())
            .collect();
        eprintln!("matched {} songs", kept.len());
        assert!(
            !c.public_videos("Daft Punk One More Time")
                .unwrap()
                .is_empty()
        );
        assert!(reference.mixed && kept.iter().any(|t| t.title == "Она опасна"));
        assert!(
            !kept
                .iter()
                .any(|t| t.title == "МЕТЕЛИЦА" || t.title == "Kaderim")
        );
    }
}
