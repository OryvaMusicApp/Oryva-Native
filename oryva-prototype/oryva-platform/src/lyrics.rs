//! Public LRCLIB fallback from Electron's fallbackLyrics.ts. Only track
//! metadata is sent, never account credentials. Server/word-sync providers
//! remain a separate adapter.
use std::{collections::HashSet, io::Read, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant}};
use oryva_core::client_track::Track;
use reqwest::{blocking::Client, StatusCode};
use serde::Deserialize;

pub mod genius;

const BASE: &str = "https://lrclib.net/api";
const MAX_RESPONSE: u64 = 2 * 1024 * 1024;
const MAX_LINES: usize = 600;
const MAX_LINE_CHARS: usize = 300;

#[derive(Clone, Debug, PartialEq)]
pub struct LyricLine {
    pub at_ms: Option<u64>,
    pub text: String,
    /// Enhanced LRC: UTF-8 byte in the displayed text and milliseconds
    /// relative to the line. A trailing cue can mark the last word's end.
    pub word_cues: Vec<(usize, u64)>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Lyrics { pub lines: Vec<LyricLine>, pub synced: bool }

impl Lyrics {
    /// Parse custom or embedded text without contacting a provider.
    pub fn from_text(content: &str) -> Self {
        let lines = if looks_like_lrc(content) { parse_lrc(content) } else { Vec::new() };
        if lines.is_empty() {
            Self { lines: plain(content), synced: false }
        } else {
            Self { lines, synced: true }
        }
    }
}

/// The language filter keeps only the verdict, not this temporary text.
#[derive(Clone, Debug, PartialEq)]
pub enum LanguageSample { Instrumental, Text(String) }

#[derive(Clone)]
pub struct LyricsClient { client: Client, cooldown: Arc<Mutex<Option<Instant>>> }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    track_name: String, artist_name: String, duration: Option<f64>,
    #[serde(default)] instrumental: bool,
    plain_lyrics: Option<String>, synced_lyrics: Option<String>,
}

fn clip(text: &str) -> String { text.trim().chars().take(MAX_LINE_CHARS).collect() }

pub(crate) fn timed_lines<'a>(rows: impl Iterator<Item=(u64, &'a str)>) -> Option<Lyrics> {
    let mut lines: Vec<_> = rows.filter(|(ms, text)| *ms < 86_400_000 && !text.trim().is_empty())
        .take(MAX_LINES).map(|(ms, text)| LyricLine { at_ms: Some(ms), text: clip(text), word_cues: Vec::new() }).collect();
    lines.sort_by_key(|l| l.at_ms);
    (!lines.is_empty()).then_some(Lyrics { lines, synced: true })
}

fn cue_ms(value: &str) -> Option<u64> {
    let (minutes, rest) = value.split_once(':')?;
    if !(1..=3).contains(&minutes.len()) || !minutes.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let minutes = minutes.parse::<u64>().ok()?;
    let fractional = rest.split_once(['.', ',', ':']);
    let (seconds, fraction) = fractional.unwrap_or((rest, ""));
    if !(1..=2).contains(&seconds.len()) || !seconds.bytes().all(|b| b.is_ascii_digit()) { return None; }
    if fractional.is_some() && (fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit())) { return None; }
    let seconds = seconds.parse::<u64>().ok()?;
    if seconds >= 60 { return None; }
    let fraction_ms: u64 = fraction.bytes().take(3).zip([100, 10, 1])
        .map(|(digit, place)| u64::from(digit - b'0') * place).sum();
    Some(minutes * 60_000 + seconds * 1000 + fraction_ms)
}

fn line_cue(line: &str) -> Option<(u64, &str)> {
    let (tag, tail) = line.strip_prefix('[')?.split_once(']')?;
    Some((cue_ms(tag)?, tail.trim_start()))
}

/// Use the same format decision in the editor and player. A short LRC file
/// can have more metadata headers than timed lines.
pub fn looks_like_lrc(content: &str) -> bool {
    let (mut timed, mut untimed) = (0, 0);
    let mut has_text = false;
    for line in content.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some((first, mut rest)) = line_cue(line) {
            timed += 1;
            if !has_text {
                while let Some((_, tail)) = line_cue(rest) { rest = tail; }
                has_text = !rest.is_empty() && (!rest.contains('>') || !strip_word_cues(rest, first).0.is_empty());
            }
            continue;
        }
        // Editors can add their own [key:value] headers, e.g. [tool:...].
        let header = line.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.split_once(':'))
            .is_some_and(|(key, _)| !key.is_empty() && key.bytes().all(|c| c.is_ascii_alphabetic()));
        if !header { untimed += 1; }
    }
    has_text && timed >= untimed && (timed > 1 || untimed == 0)
}

pub fn parse_lrc(content: &str) -> Vec<LyricLine> {
    parse_lrc_cues(content).lines
}

#[derive(Default)]
struct LrcCues {
    lines: Vec<LyricLine>,
    last_cue_ms: u64,
    vocal_lines: usize,
}

fn parse_lrc_cues(content: &str) -> LrcCues {
    let content = content.trim_start_matches('\u{feff}');
    let offset = content.lines().rev().find_map(|line| {
        let (tag, value) = line.trim().strip_prefix('[')?.strip_suffix(']')?.split_once(':')?;
        if !tag.eq_ignore_ascii_case("offset") { return None; }
        value.trim().parse::<i64>().ok()
    }).unwrap_or(0).clamp(-60_000, 60_000);
    let apply_offset = |time: u64| time.saturating_add_signed(offset);
    let mut result = LrcCues::default();
    for line in content.lines() {
        let mut rest = line.trim();
        let mut times = Vec::new();
        while let Some((time, tail)) = line_cue(rest) {
            if times.len() < 16 && !times.contains(&time) { times.push(time); }
            rest = tail;
        }
        let Some(&first) = times.first() else { continue };
        let (text, last_word, word_cues) = strip_word_cues(rest, first);
        if text.chars().any(char::is_alphanumeric) { result.vocal_lines += 1; }
        for time in times {
            let end = last_word.map_or(time, |word| time + word.saturating_sub(first));
            result.last_cue_ms = result.last_cue_ms.max(end);
            if !text.is_empty() && result.lines.len() < MAX_LINES {
                result.lines.push(LyricLine {
                    at_ms: Some(apply_offset(time)), text: text.clone(), word_cues: word_cues.clone(),
                });
            }
        }
    }
    result.lines.sort_by_key(|line| line.at_ms);
    result.lines.dedup();
    result
}

fn strip_word_cues(text: &str, first: u64) -> (String, Option<u64>, Vec<(usize, u64)>) {
    let mut display = String::new();
    let mut last = None;
    let mut cues = Vec::new();
    for segment in text.split_inclusive('>') {
        if let Some((before, tag)) = segment.strip_suffix('>').and_then(|part| part.rsplit_once('<'))
            && let Some(time) = cue_ms(tag)
        {
            display.push_str(before);
            if cues.len() <= MAX_LINE_CHARS {
                cues.push((display.len(), time.saturating_sub(first)));
            }
            last = Some(last.map_or(time, |previous: u64| previous.max(time)));
        } else {
            display.push_str(segment);
        }
    }
    let clipped = clip(&display);
    let leading = display.len() - display.trim_start().len();
    for (byte, _) in &mut cues {
        *byte = byte.saturating_sub(leading).min(clipped.len());
    }
    if cues.first().is_some_and(|&(byte, _)| byte > 0) { cues.insert(0, (0, 0)); }
    (clipped, last, cues)
}

fn plain(content: &str) -> Vec<LyricLine> {
    content.trim_start_matches('\u{feff}').lines().map(clip).filter(|text| !text.is_empty()).take(MAX_LINES)
        .map(|text| LyricLine { at_ms: None, text, word_cues: Vec::new() }).collect()
}

fn words(text: &str) -> HashSet<String> {
    let clean: String = text.to_lowercase().chars().map(|ch| if ch == 'ё' { 'е' }
        else if ch.is_alphanumeric() { ch } else { ' ' }).collect();
    clean.split_whitespace().map(str::to_owned).collect()
}
fn similarity(a: &str, b: &str) -> f64 {
    let a = words(a); let b = words(b);
    if a.is_empty() || b.is_empty() { return 0.0; }
    a.intersection(&b).count() as f64 / a.len().max(b.len()) as f64
}
fn primary(artist: &str) -> &str {
    artist.split([',', '&', ';']).next().unwrap_or(artist).split(" feat. ").next().unwrap_or(artist).trim()
}
fn duration_difference(record: &Record, duration: f64) -> Option<f64> {
    record.duration.filter(|value| value.is_finite() && *value > 0.0)
        .filter(|_| duration.is_finite() && duration > 0.0).map(|value| (value - duration / 1000.0).abs())
}
fn candidate(record: &Record, track: &Track) -> Option<(f64, Lyrics)> {
    if record.instrumental { return None; }
    let title = similarity(&record.track_name, &track.title);
    let artist = similarity(&record.artist_name, &track.artists).max(similarity(primary(&record.artist_name), primary(&track.artists)));
    let diff = duration_difference(record, track.duration_ms);
    if title < if track.artists.trim().is_empty() { 1.0 } else { 0.66 } { return None; }
    if if track.artists.trim().is_empty() { !diff.is_some_and(|d| d <= 2.0) } else { artist < 0.5 } { return None; }
    let timed = if diff.is_none_or(|d| d <= 8.0) {
        record.synced_lyrics.as_deref().map(parse_lrc_cues).unwrap_or_default()
    } else { LrcCues::default() };
    let plain = record.plain_lyrics.as_deref().map(plain).unwrap_or_default();
    let suspicious = timed.vocal_lines >= 8 && track.duration_ms > 0.0 &&
        track.duration_ms - timed.last_cue_ms as f64 >= 30_000f64.max(track.duration_ms * 0.2);
    let synced = !timed.lines.is_empty() && (!suspicious || plain.is_empty());
    let lines = if synced { timed.lines } else { plain };
    if lines.is_empty() { return None; }
    let duration_score = match diff { Some(d) if d <= 2.0 => 1.0, Some(d) if d <= 5.0 => 0.8,
        Some(d) if d <= 10.0 => 0.4, Some(_) => 0.0, None => 0.5 };
    let score = title * 0.5 + artist * 0.3 + duration_score * 0.2 +
        if synced { if suspicious { 0.15 } else { 0.25 } } else { 0.0 };
    Some((score, Lyrics { lines, synced }))
}

fn language_candidate(record: &Record, track: &Track) -> Option<(f64, LanguageSample)> {
    let title = similarity(&record.track_name, &track.title);
    let artist = similarity(&record.artist_name, &track.artists).max(similarity(primary(&record.artist_name), primary(&track.artists)));
    let diff = duration_difference(record, track.duration_ms);
    if title < 0.66 || artist < 0.5 || diff.is_some_and(|d| d > 12.0) { return None; }
    let duration_score = match diff { Some(d) if d <= 2.0 => 1.0, Some(d) if d <= 5.0 => 0.8,
        Some(d) if d <= 10.0 => 0.4, Some(_) => 0.0, None => 0.5 };
    let score = title * 0.5 + artist * 0.3 + duration_score * 0.2;
    if score < 0.6 { return None; }
    if record.instrumental { return Some((score, LanguageSample::Instrumental)); }
    let text = record.plain_lyrics.as_deref().filter(|text| !text.trim().is_empty())
        .or(record.synced_lyrics.as_deref())?.chars().take(4000).collect::<String>();
    if text.trim().is_empty() { return None; }
    Some((score, LanguageSample::Text(text)))
}

impl LyricsClient {
    pub fn new() -> Result<Self, String> {
        let client = Client::builder().connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(5)).redirect(reqwest::redirect::Policy::none())
            .user_agent("Oryva/1.8 native").build().map_err(|_| "Lyrics client unavailable")?;
        Ok(Self { client, cooldown: Arc::new(Mutex::new(None)) })
    }
    fn get<T: serde::de::DeserializeOwned>(&self, endpoint: &str, params: &[(&str, String)], cancelled: &AtomicBool)
        -> Result<Option<T>, String> {
        if cancelled.load(Ordering::Relaxed) { return Err("Lyrics request cancelled".into()); }
        if self.cooldown.lock().map_err(|_| "Lyrics state unavailable")?.is_some_and(|at| Instant::now() < at) {
            return Err("Lyrics provider temporarily unavailable. Try again later.".into());
        }
        let response = self.client.get(format!("{BASE}/{endpoint}")).query(params)
            .header("Lrclib-Client", "Oryva (https://github.com/flufi230/Oryva-Native)")
            .send().map_err(|_| "Lyrics provider connection failed")?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND { return Ok(None); }
        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            let delay = response.headers().get("retry-after").and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok()).unwrap_or(60).clamp(60, 3600);
            if let Ok(mut cooldown) = self.cooldown.lock() { *cooldown = Some(Instant::now() + Duration::from_secs(delay)); }
        }
        if !status.is_success() { return Err(format!("Lyrics provider HTTP {status}")); }
        let mut data = Vec::new();
        response.take(MAX_RESPONSE + 1).read_to_end(&mut data).map_err(|_| "Lyrics response failed")?;
        if cancelled.load(Ordering::Relaxed) { return Err("Lyrics request cancelled".into()); }
        if data.len() as u64 > MAX_RESPONSE { return Err("Lyrics response exceeds limit".into()); }
        serde_json::from_slice(&data).map(Some).map_err(|_| "Invalid lyrics response".into())
    }

    pub fn language_sample(&self, track: &Track, cancelled: &AtomicBool) -> Result<Option<LanguageSample>, String> {
        let title = track.title.trim();
        let artist = primary(&track.artists);
        if title.is_empty() || artist.is_empty() { return Ok(None); }
        let params = vec![("track_name", title.to_owned()), ("artist_name", artist.to_owned())];
        let mut exact = params.clone();
        if track.duration_ms > 0.0 && track.duration_ms.is_finite() {
            exact.push(("duration", (track.duration_ms / 1000.0).round().to_string()));
        }
        let mut best = self.get::<Record>("get", &exact, cancelled).ok().flatten()
            .as_ref().and_then(|record| language_candidate(record, track));
        if best.as_ref().is_some_and(|(score, _)| *score >= 0.8) {
            return Ok(best.map(|(_, sample)| sample));
        }
        let list = self.get::<Vec<Record>>("search", &params, cancelled)?.unwrap_or_default();
        for record in list.iter().take(100) {
            if let Some(value) = language_candidate(record, track)
                && best.as_ref().is_none_or(|(score, _)| value.0 > *score) { best = Some(value); }
        }
        Ok(best.map(|(_, sample)| sample))
    }

    pub fn find(&self, track: &Track, cancelled: &AtomicBool) -> Result<Option<Lyrics>, String> {
        let title = track.title.trim();
        let artist = primary(&track.artists);
        if title.is_empty() { return Ok(None); }
        let mut params = vec![("track_name", title.to_owned())];
        if !artist.is_empty() { params.push(("artist_name", artist.to_owned())); }
        let mut best: Option<(f64, Lyrics)> = None;
        let mut successful = false;
        let mut error = String::new();
        if !artist.is_empty() {
            let mut exact = params.clone();
            if track.duration_ms > 0.0 && track.duration_ms.is_finite() {
                exact.push(("duration", (track.duration_ms / 1000.0).round().to_string()));
            }
            match self.get::<Record>("get", &exact, cancelled) {
                Ok(record) => { successful = true; best = record.as_ref().and_then(|record| candidate(record, track)); }
                Err(message) => error = message,
            }
            if best.as_ref().is_some_and(|(score, lyrics)| lyrics.synced && *score >= 0.9) {
                return Ok(best.map(|(_, lyrics)| lyrics));
            }
        }
        for query in [params, vec![("q", format!("{artist} {title}").trim().to_owned())]] {
            if cancelled.load(Ordering::Relaxed) { return Err("Lyrics request cancelled".into()); }
            match self.get::<Vec<Record>>("search", &query, cancelled) {
                Ok(records) => {
                    successful = true;
                    for record in records.unwrap_or_default().iter().take(100) {
                        if let Some(value) = candidate(record, track) {
                            if best.as_ref().is_none_or(|(score, _)| value.0 > *score) { best = Some(value); }
                        }
                    }
                }
                Err(message) => error = message,
            }
            if best.as_ref().is_some_and(|(score, lyrics)| lyrics.synced && *score >= 0.9) { break; }
        }
        if best.is_some() || successful { Ok(best.map(|(_, lyrics)| lyrics)) } else { Err(error) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lrc_multi_timestamps_offset_order_and_invalid() {
        let lines = parse_lrc("[ar:Artist]\n[offset:-250]\n[00:02.5][00:01.50] line\n[00:99.1]bad\n[00:00.01] first");
        assert_eq!(lines.iter().map(|l| l.at_ms).collect::<Vec<_>>(), [Some(0),Some(1250),Some(2250)]);
        assert_eq!(lines[0].text, "first");
    }

    #[test]
    fn custom_plain_text_keeps_isolated_timestamp_lines() {
        let short = "Heading\n[00:01] Cue";
        assert_eq!(Lyrics::from_text(short).lines, plain(short));
        let text = "Heading\n[00:01] Cue\nNote";
        assert!(!looks_like_lrc(text));
        let lyrics = Lyrics::from_text(text);
        assert!(!lyrics.synced);
        assert_eq!(lyrics.lines, plain(text));
        assert!(!looks_like_lrc("[00:01][00:02]\n[00:03]<00:04>\nNote"));

        let lrc = "[id:123]\n[tool:Editor]\n[OFFSET:100]\n[00:01] Cue";
        assert!(looks_like_lrc(lrc));
        let lyrics = Lyrics::from_text(lrc);
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines[0].at_ms, Some(1100));
    }

    #[test]
    fn custom_lrc_accepts_bom_spaced_tags_offsets_and_fraction_formats() {
        let raw = "\u{feff}[ti:Synthetic]\r\n[offset:100]\r\n[01:02:30] [0:03,0408][0:03,0408] <01:02.30>First <01:02.90>line [echo]\r\n[OFFSET: -50]\r\n[0:01] intro";
        let lyrics = Lyrics::from_text(raw);
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines.iter().map(|line| line.at_ms).collect::<Vec<_>>(), [Some(950), Some(2_990), Some(62_250)]);
        assert_eq!(lyrics.lines[1].text, "First line [echo]");
        assert_eq!(lyrics.lines[2].text, lyrics.lines[1].text);
        assert!(looks_like_lrc("[ti:Test]\n[00:01] synthetic"));

        let plain = Lyrics::from_text("\u{feff}one\n\ntwo <still literal>");
        assert!(!plain.synced);
        assert_eq!(plain.lines[1].text, "two <still literal>");
        assert!(!looks_like_lrc("one\n[00:01] synthetic\ntwo"));
    }

    #[test]
    fn empty_outro_and_word_cues_prevent_false_timing_downgrades() {
        let track = Track { title: "Test song".into(), artists: "Artist".into(), duration_ms: 95_000.0, ..Default::default() };
        let raw = (1..=8).map(|n| format!("[00:{n:02}] line {n}\n")).collect::<String>();
        let mut record = Record { track_name: "Test song".into(), artist_name: "Artist".into(), duration: Some(95.0),
            instrumental: false, plain_lyrics: Some("plain".into()), synced_lyrics: Some(raw.clone()) };
        assert!(!candidate(&record, &track).unwrap().1.synced);
        for end in ["[01:32]", "[00:59] lyric <01:32>"] {
            record.synced_lyrics = Some(format!("{raw}{end}"));
            assert!(candidate(&record, &track).unwrap().1.synced);
        }
    }
    #[test]
    fn language_sample_preserves_instrumental_and_rejects_mismatches() {
        let track = Track { title: "Test song".into(), artists: "Artist".into(), duration_ms: 60_000.0, ..Default::default() };
        let mut record = Record { track_name: "Test song".into(), artist_name: "Artist".into(), duration: Some(60.0),
            instrumental: true, plain_lyrics: None, synced_lyrics: None };
        assert_eq!(language_candidate(&record, &track).unwrap().1, LanguageSample::Instrumental);
        record.duration = Some(120.0);
        assert!(language_candidate(&record, &track).is_none());
    }
    #[test]
    fn matches_track_and_downgrades_wrong_duration_to_plain() {
        let track = Track { title: "Test song".into(), artists: "Artist".into(), duration_ms: 60000.0, ..Default::default() };
        let mut record = Record { track_name: "Test song".into(), artist_name: "Artist".into(), duration: Some(60.0),
            instrumental: false, plain_lyrics: Some("line".into()), synced_lyrics: Some("[00:02.00] line".into()) };
        assert!(candidate(&record, &track).unwrap().1.synced);
        record.duration = Some(120.0);
        assert!(!candidate(&record, &track).unwrap().1.synced);
        record.artist_name = "Different".into();
        assert!(candidate(&record, &track).is_none());
    }
}
