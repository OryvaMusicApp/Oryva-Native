//! Selection policy only. The queue retains its original identity.
use crate::{catalog::{is_rate_limited, playback_restricted}, chart_match};
use oryva_core::client_track::Track;
use std::{collections::HashMap, sync::{Arc, Mutex}, time::{Duration, Instant}};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Failure {
    Cancelled, Restricted, Limited, Missing, Format, Temporary, Other,
}

pub fn classify(message: &str) -> Failure {
    if is_rate_limited(message) { return Failure::Limited; }
    let text = message.to_ascii_lowercase();
    if playback_restricted(message) || ["login_required", "age_check_required", "content_check_required",
        "http 401", "drm", "access denied", "private video", "sign in to confirm",
        "playback restricted:", "not available in your country", "geo-restricted"]
        .iter().any(|key| text.contains(*key)) {
        return Failure::Restricted;
    }
    if text.contains("cancel") { Failure::Cancelled }
    else if text.contains("unplayable") || text.contains("http 404") { Failure::Missing }
    else if ["no supported", "decode", "audio format", "unsupported audio"].iter().any(|s| text.contains(s)) { Failure::Format }
    else if ["timed out", "timeout", "network", "connection", "expired", "http 5", "http 403"]
        .iter().any(|s| text.contains(s)) { Failure::Temporary }
    else { Failure::Other }
}

pub fn stop(message: &str) -> bool {
    matches!(classify(message), Failure::Restricted | Failure::Limited | Failure::Cancelled)
}

pub(crate) const MAX_CANDIDATES: usize = 8;

pub(crate) fn attempt_budget(remaining: Duration, tried: usize) -> usize {
    if remaining.is_zero() { return 0; }
    let slots = (remaining.as_millis() / 750).clamp(1, MAX_CANDIDATES as u128) as usize;
    slots.min(MAX_CANDIDATES.saturating_sub(tried))
}

type SearchSlot = Arc<Mutex<Option<(Instant, Vec<Track>)>>>;

#[derive(Clone, Default)]
pub(crate) struct Searches(Arc<Mutex<HashMap<(String, String), SearchSlot>>>);

impl Searches {
    pub fn clear(&self) { self.0.lock().unwrap().clear(); }

    pub fn lookup(&self, index: &str, query: &str, deadline: Instant,
        cancelled: &std::sync::atomic::AtomicBool,
        fetch: impl FnOnce(Duration) -> Result<Vec<Track>, String>,
    ) -> Result<Vec<Track>, String> {
        let slot = {
            let mut rows = self.0.lock().unwrap();
            let key = (index.to_owned(), query.to_owned());
            if rows.len() >= 32 && !rows.contains_key(&key) {
                rows.retain(|_, slot| Arc::strong_count(slot) > 1);
                if rows.len() >= 32 { return Err("Search busy".into()); }
            }
            rows.entry(key).or_default().clone()
        };
        // Only callers looking up the same public index and query wait for one another.
        loop {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) { return Err("Search cancelled".into()); }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() { return Err("Search timed out".into()); }
            if let Ok(mut entry) = slot.try_lock() {
                if let Some((expires, rows)) = entry.as_ref() && Instant::now() < *expires {
                    return Ok(rows.clone());
                }
                let mut rows = fetch(remaining)?;
                for track in &mut rows { track.cover_url.clear(); }
                if rows.len() <= 100 {
                    let ttl = if rows.is_empty() { 15 } else { 120 };
                    *entry = Some((Instant::now() + Duration::from_secs(ttl), rows.clone()));
                }
                return Ok(rows);
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
}

pub(crate) fn queries(source: &Track) -> Vec<String> {
    let mut result = vec![chart_match::normalize(&chart_match::playback_search_query(source))];
    let title = chart_match::base_title(&source.title);
    let artist = source.artists.split(", ").next().unwrap_or_default();
    for query in [format!("{title} {artist}"), format!("{} {}",source.artists,source.title),
        source.album.as_ref().map(|a| format!("{artist} {} {title}",a.title)).unwrap_or_default()] {
        let query = chart_match::normalize(&query);
        if !query.is_empty() && !result.contains(&query) { result.push(query); }
    }
    result
}

// Only public recording metadata, never a URL, cookie or stream handle.
#[derive(Clone, Default)]
pub(crate) struct Alternatives(Arc<Mutex<HashMap<String, (Instant, Track)>>>);

impl Alternatives {
    pub fn remember(&self, source: &Track, candidate: &Track) {
        if let Ok(mut rows) = self.0.lock() {
            if rows.len() >= 128 { rows.retain(|_,(at,_)| at.elapsed() < Duration::from_secs(600)); }
            if rows.len() >= 128 { rows.clear(); }
            let mut candidate = candidate.clone();
            candidate.cover_url.clear();
            rows.insert(source.id.clone(), (Instant::now(), candidate));
        }
    }

    pub fn get(&self, source: &Track) -> Option<Track> {
        let (at, row) = self.0.lock().ok()?.get(&source.id)?.clone();
        if at.elapsed() >= Duration::from_secs(600) { return None; }
        chart_match::playback_candidates(source, [row]).pop()
    }

    pub fn forget(&self, id: &str) {
        if let Ok(mut rows) = self.0.lock() { rows.remove(id); }
    }

    pub fn clear(&self) {
        if let Ok(mut rows) = self.0.lock() { rows.clear(); }
    }
}

#[test]
fn search_cache_scopes_queries_and_does_not_store_refusals() {
    let cache = Searches::default();
    let flag = std::sync::atomic::AtomicBool::new(false);
    let end = Instant::now() + Duration::from_secs(2);
    assert!(cache.lookup("music","a",end,&flag, |_| Err("HTTP 429".into())).is_err());
    cache.lookup("music","a",end,&flag, |_| Ok(vec![])).unwrap();
    cache.lookup("music","a",end,&flag, |_| panic!("duplicate")).unwrap();
    assert!(cache.lookup("video","a",end,&flag, |_| Err("offline".into())).is_err());
    cache.clear();
    assert!(cache.lookup("music","a",end,&flag, |_| Err("offline".into())).is_err());
}

#[test]
fn terminal_failures_do_not_start_provider_search() {
    for reason in ["HTTP 429","YouTube direct player: AGE_CHECK_REQUIRED","LOGIN_REQUIRED",
        "YouTube playback restricted: country","HTTP 401","Audio load cancelled"] {
        assert!(stop(reason));
    }
    assert_eq!(classify("HTTP 502"),Failure::Temporary);
    assert_eq!(classify("No supported audio"),Failure::Format);
    assert_eq!(classify("UNPLAYABLE"),Failure::Missing);
    assert!(attempt_budget(Duration::from_secs(5), 3) > 0);
    assert_eq!(attempt_budget(Duration::from_secs(5), MAX_CANDIDATES), 0);
}
