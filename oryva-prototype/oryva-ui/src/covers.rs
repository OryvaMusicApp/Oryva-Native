//! Bounded decoded-cover cache and background decoder.
//!
//! Covers are decoded at the pixel size the UI actually needs (logical size
//! multiplied by the window scale factor, rounded up to a 64 px bucket), kept
//! in an LRU bounded by bytes, and dropped when the budget is exceeded. Only a
//! small number of decode requests can be queued, so fast scrolling cannot
//! produce an unbounded backlog.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufReader, Cursor, Read, Seek};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

use oryva_platform::catalog::Catalog;
use oryva_platform::artwork_cache::ArtworkCache;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const MAX_PENDING: usize = 48;
const RETRY_BELOW: usize = MAX_PENDING * 3 / 4;
const NETWORK_LIMIT: usize = 12; // four active, at most eight waiting when saturated
const FRESH: Duration = Duration::from_secs(24 * 3600);
const REFRESH_RETRY: Duration = Duration::from_secs(60);
const ELEMENT_GRID: u32 = 320;
const ELEMENT_ART: u32 = 896;
type Fetch = Result<Option<(Vec<u8>, String)>, String>; // None = HTTP 304

#[derive(Default, Debug)]
struct CoverMetrics {
    memory_hits: usize,
    disk_hits: usize,
    local_hits: usize,
    network_hits: usize,
    network_requests: usize,
    repeated_network_requests: usize,
    corrupt: usize,
    deferred: usize,
    failures: usize,
    decodes: usize,
    decode_total_us: u128,
    decode_max_us: u128,
    peak_pending: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct CoverKey {
    // Keep cover first: all resolutions of a slot form one ordered range.
    pub cover: usize,
    pub size: u16,
    pub corner_radius: u16,
    pub blurred: bool,
}

impl CoverKey {
    fn source_variant(self) -> (usize, bool) {
        (self.cover, self.size > 320)
    }
}

struct Entry {
    image: Image,
    bytes: usize,
    check_at: Option<Instant>,
}

struct Request {
    fallback: Option<Arc<str>>,
    disk: Option<ArtworkCache>,
    key: CoverKey,
    source: CoverSource,
    target: u32,
    refresh: Option<String>,
}

fn larger_artwork(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https" || parsed.query().is_some() || parsed.fragment().is_some() { return None; }
    match parsed.host_str()? {
        "i.ytimg.com" => {
            let (base, file) = url.rsplit_once('/')?;
            matches!(file, "default.jpg" | "mqdefault.jpg" | "hqdefault.jpg" | "sddefault.jpg")
                .then(|| format!("{base}/maxresdefault.jpg"))
        }
        "yt3.googleusercontent.com" | "lh3.googleusercontent.com" | "lh3.ggpht.com" | "yt3.ggpht.com" => {
            if let Some((base, size)) = url.rsplit_once("=s") {
                let suffix = size.trim_start_matches(|c: char| c.is_ascii_digit());
                let side = size[..size.len() - suffix.len()].parse::<u32>().ok()?;
                return ((1..1024).contains(&side) && (suffix.is_empty() || suffix.starts_with('-')))
                    .then(|| format!("{base}=s1024{suffix}"));
            }
            let (base, size) = url.rsplit_once("=w")?;
            let (width, rest) = size.split_once("-h")?;
            let suffix = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            if width != &rest[..rest.len() - suffix.len()] || width.parse::<u32>().ok()? >= 1024
                || !(suffix.is_empty() || suffix.starts_with('-')) { return None; }
            Some(format!("{base}=w1024-h1024{suffix}"))
        }
        "i1.sndcdn.com" => Some(format!("{}-t500x500.jpg", url.strip_suffix("-large.jpg")?)),
        _ => None,
    }
}

#[test]
fn large_art_preserves_crop_options_and_skips_signed_and_nonsquare_urls() {
    let base = "https://yt3.googleusercontent.com/cover";
    assert_eq!(larger_artwork(&format!("{base}=w120-h120-l90-rj")), Some(format!("{base}=w1024-h1024-l90-rj")));
    assert_eq!(larger_artwork("https://yt3.ggpht.com/channel=s88-c-k"), Some("https://yt3.ggpht.com/channel=s1024-c-k".into()));
    assert!(larger_artwork(&format!("{base}=s1600-c")).is_none());
    for suffix in ["=w120-h90", "=w120-h120?sig=test", "=w1600-h1600"] {
        assert!(larger_artwork(&format!("{base}{suffix}")).is_none());
    }
    assert!(larger_artwork("https://example.org/a=w120-h120").is_none());
    assert_eq!(larger_artwork("https://i.ytimg.com/vi/abcdefghijk/hqdefault.jpg").unwrap(),
        "https://i.ytimg.com/vi/abcdefghijk/maxresdefault.jpg");
    assert!(larger_artwork("https://i.ytimg.com/vi/abcdefghijk/hqdefault.jpg?sig=x").is_none());
    assert_eq!(larger_artwork("https://i1.sndcdn.com/art-large.jpg").unwrap(), "https://i1.sndcdn.com/art-t500x500.jpg");
}

pub enum CoverSource {
    File(PathBuf),
    Local(PathBuf, String),
    Remote(std::sync::Arc<str>),
    Avatar(std::sync::Arc<str>),
    Banner(std::sync::Arc<str>),
}

impl CoverSource {
    fn url(&self) -> Option<&str> {
        match self {
            Self::Remote(url) | Self::Banner(url) | Self::Avatar(url) if !url.starts_with("data:") => Some(url),
            _ => None,
        }
    }
}

struct Response {
    key: CoverKey,
    disk: Option<ArtworkCache>,
    refresh: bool,
    check_at: Option<Instant>,
    network: bool,
    disk_hit: bool,
    decode_time: Duration,
    decoded: Result<Option<SharedPixelBuffer<Rgba8Pixel>>, String>,
}

enum Completion {
    Ready(Response),
    Deferred(CoverKey),
}

pub struct CoverCache {
    pub disk: Option<ArtworkCache>,
    memory_owner: Option<ArtworkCache>,
    budget: usize,
    used: usize,
    entries: BTreeMap<CoverKey, Entry>,
    lru: VecDeque<CoverKey>,
    pending: HashSet<CoverKey>,
    // A round portrait and a wide banner use different slots and decoders,
    // but their original bytes are shared by the account's disk cache.
    pending_originals: HashMap<CoverKey, (Arc<str>, bool)>,
    requested: usize,
    failed: HashMap<(usize, bool), Instant>,
    decoded_covers: Option<HashSet<usize>>,
    peak_used: usize,
    queue_full: bool,
    request_tx: SyncSender<Request>,
    result_rx: Receiver<Completion>,
    network_pending: Arc<AtomicUsize>,
    deferred: HashSet<CoverKey>,
    corrupt: Arc<AtomicUsize>,
    metrics: CoverMetrics,
    network_seen: Option<HashSet<(usize, bool)>>,
}

impl CoverCache {
    pub fn new(
        budget_bytes: usize,
        profile: bool,
        catalog: Option<Catalog>,
        notify: impl Fn() + Clone + Send + 'static,
    ) -> Self {
        Self::with_fetch(budget_bytes, profile, move |url, validator| {
            if url.starts_with("data:") {
                return Catalog::inline_cover(url).map(|bytes| Some((bytes, String::new())));
            }
            let catalog = catalog.as_ref().ok_or_else(|| "Catalog is offline".to_owned())?;
            if let Some(id) = url.strip_prefix("element:song/") {
                return catalog.element.share_cover(id, catalog.element.epoch())
                    .map(|bytes| Some((bytes, String::new()))).ok_or_else(|| "Element cover unavailable".into());
            }
            if let Some(raw) = url.strip_prefix("soundcloud-art:") {
                let id = raw.parse::<u64>().map_err(|_| "Invalid SoundCloud track")?;
                let (_, artwork) = catalog.soundcloud_chart_artwork(&[id]).pop().ok_or("SoundCloud cover unavailable")?;
                return oryva_platform::artwork_cache::fetch_artwork(catalog, &artwork, "");
            }
            if let Some(page) = url.strip_prefix("apple-artist:") {
                let photo = catalog.apple_artist_photo(page).ok_or("Artist portrait unavailable")?;
                return oryva_platform::artwork_cache::fetch_artwork(catalog, &photo, validator);
            }
            oryva_platform::artwork_cache::fetch_artwork(catalog, url, validator)
        }, notify)
    }

    fn with_fetch(
        budget_bytes: usize,
        profile: bool,
        fetch: impl Fn(&str, &str) -> Fetch + Clone + Send + 'static,
        notify: impl Fn() + Clone + Send + 'static,
    ) -> Self {
        let (request_tx, disk_rx) = std::sync::mpsc::sync_channel::<Request>(MAX_PENDING);
        let (network_tx, request_rx) = std::sync::mpsc::sync_channel::<Request>(NETWORK_LIMIT);
        let (result_tx, result_rx) = std::sync::mpsc::sync_channel::<Completion>(2);
        let network_pending = Arc::new(AtomicUsize::new(0));
        let outstanding = network_pending.clone();
        let corrupt = Arc::new(AtomicUsize::new(0));
        let invalid = corrupt.clone();
        let disk_result = result_tx.clone();
        let disk_notify = notify.clone();
        let local_fetch = fetch.clone();
        std::thread::spawn(move || {
            while let Ok(mut request) = disk_rx.recv() {
                if request.source.url().is_none() {
                    let local = decode(&request, &local_fetch, None);
                    if disk_result.send(Completion::Ready(local)).is_err() { break; }
                    disk_notify();
                    continue;
                }
                if let (Some(cache), Some(url)) = (&request.disk, request.source.url())
                    && url.starts_with("element:") && request.target <= ELEMENT_GRID
                {
                    let key = format!("grid-v1:{url}");
                    if let Some(entry) = cache.lookup(&key, Duration::MAX) {
                        let hit = decode(&request, &local_fetch, Some(&entry.bytes));
                        if hit.decoded.is_ok() {
                            if disk_result.send(Completion::Ready(hit)).is_err() { break; }
                            disk_notify();
                            continue;
                        }
                        invalid.fetch_add(1, Ordering::Relaxed);
                        cache.discard_corrupt(&key, &entry.bytes);
                    }
                }
                if let Some(cache) = &request.disk
                    && let Some(url) = request.source.url()
                    && let Some(entry) = cache.lookup_cover(url)
                {
                    let mut hit = decode(&request, &local_fetch, Some(&entry.bytes));
                    if hit.decoded.is_ok() {
                        // Avatar uploads change the URL (including Oryva's version query).
                        let immutable = url.starts_with("element:") || matches!(request.source, CoverSource::Avatar(_));
                        let stale = !immutable && entry.age >= FRESH;
                        hit.check_at = (!immutable).then(|| Instant::now() + if stale { REFRESH_RETRY } else { FRESH - entry.age });
                        if disk_result.send(Completion::Ready(hit)).is_err() { break; }
                        disk_notify();
                        // Paint first. Only the disk thread reserves slots; leave
                        // at least two of the four HTTP workers for cold misses.
                        if stale && outstanding.load(Ordering::Relaxed) < 2 {
                            request.refresh = Some(entry.validator);
                            outstanding.fetch_add(1, Ordering::Relaxed);
                            if network_tx.send(request).is_err() { break; }
                        }
                        continue;
                    }
                    invalid.fetch_add(1, Ordering::Relaxed);
                    cache.discard_corrupt(url, &entry.bytes);
                }
                // Only this reader reserves slots. Release on UI delivery, so
                // even a full HTTP pipeline cannot consume all pending keys.
                if outstanding.load(Ordering::Relaxed) >= NETWORK_LIMIT {
                    if disk_result.send(Completion::Deferred(request.key)).is_err() { break; }
                    disk_notify();
                    continue;
                }
                outstanding.fetch_add(1, Ordering::Relaxed);
                if network_tx.send(request).is_err() { break; }
            }
        });
        let request_rx = std::sync::Arc::new(std::sync::Mutex::new(request_rx));

        for _ in 0..4 {
            let request_rx = request_rx.clone();
            let result_tx = result_tx.clone();
            let notify = notify.clone();
            let fetch = fetch.clone();
            std::thread::Builder::new()
                .name("oryva-cover".into())
                .spawn(move || {
                    loop {
                        let mut request = {
                            let receiver = request_rx.lock().unwrap();
                            match receiver.recv() {
                                Ok(request) => request,
                                Err(_) => break,
                            }
                        };
                        let mut decoded = decode(&request, &fetch, None);
                        if decoded.decoded.is_err() && request.refresh.is_none()
                            && let Some(original) = request.fallback.take() {
                            request.source = match request.source {
                                CoverSource::Banner(_) => CoverSource::Banner(original.clone()),
                                _ => CoverSource::Remote(original.clone()),
                            };
                            let entry = request.disk.as_ref().and_then(|cache| cache.lookup_cover(&original));
                            decoded = decode(&request, &fetch, entry.as_ref().map(|e| e.bytes.as_slice()));
                        }
                        if result_tx.send(Completion::Ready(decoded)).is_err() {
                            break;
                        }
                        notify();
                    }
                })
                .expect("spawn cover worker");
        }

        Self {
            disk: None,
            memory_owner: None,
            budget: budget_bytes,
            used: 0,
            peak_used: 0,
            queue_full: false,
            entries: BTreeMap::new(),
            lru: VecDeque::new(),
            pending: HashSet::new(),
            pending_originals: HashMap::new(),
            requested: 0,
            failed: HashMap::new(),
            decoded_covers: profile.then(HashSet::new),
            request_tx,
            result_rx,
            network_pending,
            deferred: HashSet::new(),
            corrupt,
            metrics: CoverMetrics::default(),
            network_seen: profile.then(HashSet::new),
        }
    }

    /// Return a cached cover or enqueue one. The view paints its own fallback.
    pub fn get_or_request(
        &mut self,
        key: CoverKey,
        source: impl FnOnce() -> CoverSource,
    ) -> Image {
        self.sync_owner();
        if let Some(entry) = self.entries.get(&key)
            && entry.check_at.is_none_or(|deadline| deadline > Instant::now())
        {
            self.metrics.memory_hits += 1;
            let image = entry.image.clone();
            self.touch(key);
            return image;
        }
        let target = u32::from(key.size);
        if (target as usize).pow(2) * 4 <= self.budget
            && !self.pending.contains(&key) && !self.deferred.contains(&key)
            && !self.failed.contains_key(&key.source_variant())
        {
            if self.pending.len() >= MAX_PENDING {
                self.queue_full = true;
            } else {
                let mut source = source();
                let mut fallback = None;
                if target >= 256 && !key.blurred && let CoverSource::Remote(url) | CoverSource::Banner(url) = &mut source
                    && let Some(large) = larger_artwork(url) {
                    fallback = Some(std::mem::replace(url, large.into()));
                }
                let request = Request { key, source, target, disk: self.disk.clone(), refresh: None, fallback };
                let original = match &request.source {
                    CoverSource::Remote(url) | CoverSource::Banner(url) | CoverSource::Avatar(url)
                        if request.disk.is_some() && !url.starts_with("data:") => Some(url.clone()),
                    _ => None,
                };
                let waiting = original.as_ref().and_then(|url| self.pending_originals.values_mut()
                    .find(|(pending, _)| pending == url));
                if let Some((_, retry)) = waiting {
                    *retry = true;
                } else {
                    match self.request_tx.try_send(request) {
                        Ok(()) => {
                            if let Some(url) = original { self.pending_originals.insert(key, (url, false)); }
                            self.pending.insert(key);
                            self.metrics.peak_pending = self.metrics.peak_pending.max(self.pending.len());
                            self.requested += 1;
                        }
                        Err(TrySendError::Full(_)) => self.queue_full = true,
                        Err(TrySendError::Disconnected(_)) => {}
                    }
                }
            }
        }
        // A failed full-size download may leave only the original thumbnail.
        if self.failed.contains_key(&key.source_variant()) {
            return self.preview(key, true).unwrap_or_default();
        }
        self.cached_preview(key).unwrap_or_default()
    }

    pub fn cached_preview(&mut self, key: CoverKey) -> Option<Image> {
        self.sync_owner();
        self.preview(key, false)
    }

    fn preview(&mut self, key: CoverKey, allow_thumbnail: bool) -> Option<Image> {
        // Search only this slot, even when the cache holds thousands of covers.
        let first = CoverKey { size: 0, corner_radius: 0, blurred: false, ..key };
        let (preview, image) = self.entries.range(first..).take_while(|(other, _)| other.cover == key.cover)
            .filter(|(other, _)| other.blurred == key.blurred
                && (other.corner_radius == 0) == (key.corner_radius == 0))
            // Upscaling a grid icon also magnifies its baked-in corner mask.
            .filter(|(other, _)| allow_thumbnail || key.size < 256 || (other.size >= 256
                && other.size >= key.size.div_ceil(2)
                && (u32::from(other.corner_radius) * u32::from(key.size))
                    .abs_diff(u32::from(key.corner_radius) * u32::from(other.size)) <= 2 * u32::from(other.size)))
            .min_by_key(|(other, _)| other.size.abs_diff(key.size))
            .map(|(other, entry)| (*other, entry.image.clone()))?;
        self.touch(preview);
        Some(image)
    }

    fn sync_owner(&mut self) {
        if self.memory_owner != self.disk {
            self.memory_owner = self.disk.clone();
            self.entries.clear();
            self.lru.clear();
            self.failed.clear();
            self.pending_originals.clear();
            self.deferred.clear();
            self.used = 0;
        }
    }

    fn touch(&mut self, key: CoverKey) {
        if self.lru.back() == Some(&key) { return; }
        if let Some(position) = self.lru.iter().rposition(|entry| *entry == key) {
            self.lru.remove(position);
        }
        self.lru.push_back(key);
    }

    /// Handle one decode notification. A failed request frees a pending slot too.
    pub fn poll(&mut self) -> Option<(CoverKey, bool)> {
        let completion = self.result_rx.try_recv().ok()?;
        let response = match completion {
            Completion::Deferred(key) => {
                self.pending.remove(&key);
                self.pending_originals.remove(&key);
                self.metrics.deferred += 1;
                if self.network_pending.load(Ordering::Relaxed) < NETWORK_LIMIT {
                    return Some((key, true));
                }
                // Remember only recent misses during a long offline scroll.
                // The next HTTP completion re-evaluates visible bindings.
                if self.deferred.len() >= MAX_PENDING * 16 {
                    self.deferred.clear();
                }
                self.deferred.insert(key);
                if self.pending.len() < RETRY_BELOW && std::mem::take(&mut self.queue_full) {
                    return Some((key, true));
                }
                return None;
            }
            Completion::Ready(response) => response,
        };
        self.sync_owner();
        let Response { key, disk, refresh, check_at, network, disk_hit, decode_time, decoded } = response;
        self.metrics.corrupt = self.corrupt.load(Ordering::Relaxed);
        if !refresh { self.pending.remove(&key); }
        let mut retry = self.pending.len() < RETRY_BELOW && std::mem::take(&mut self.queue_full);
        if !refresh && let Some((_, waiting)) = self.pending_originals.remove(&key) {
            retry |= waiting;
        }
        if network {
            self.network_pending.fetch_sub(1, Ordering::Relaxed);
            retry |= !self.deferred.is_empty();
            self.deferred.clear();
            self.metrics.network_requests += 1;
            if let Some(seen) = &mut self.network_seen && !seen.insert(key.source_variant()) {
                self.metrics.repeated_network_requests += 1;
            }
        }
        if disk != self.disk { return Some((key, true)); }
        let pixels = match decoded {
            Ok(Some(rgba)) => rgba,
            Ok(None) => {
                if let Some(entry) = self.entries.get_mut(&key) { entry.check_at = check_at; }
                return Some((key, retry));
            }
            Err(_) if refresh => {
                self.metrics.failures += 1;
                return Some((key, retry));
            }
            Err(error) => {
                self.metrics.failures += 1;
                self.failed.insert(key.source_variant(), Instant::now() + Duration::from_secs(30));
                eprintln!("COVER_DECODE_FAILED cover={} size={} error={error}", key.cover, key.size);
                return Some((key, retry));
            }
        };
        self.metrics.decodes += 1;
        self.metrics.decode_total_us += decode_time.as_micros();
        self.metrics.decode_max_us = self.metrics.decode_max_us.max(decode_time.as_micros());
        if network {
            self.metrics.network_hits += 1;
        } else if disk_hit {
            self.metrics.disk_hits += 1;
        } else {
            self.metrics.local_hits += 1;
        }
        let bytes = pixels.as_bytes().len();
        if let Some(previous) = self.entries.remove(&key) {
            self.used -= previous.bytes;
            self.lru.retain(|other| *other != key);
        } else if refresh {
            // The thumbnail scrolled out of memory while HTTP was pending.
            return Some((key, retry));
        }
        while bytes > self.budget - self.used {
            let oldest = self.lru.pop_front().expect("cache byte count matches the LRU");
            self.used -= self.entries.remove(&oldest).expect("LRU entry exists").bytes;
        }
        let image = Image::from_rgba8(pixels);
        self.entries.insert(key, Entry { image, bytes, check_at });
        self.used += bytes;
        self.peak_used = self.peak_used.max(self.used);
        // New entries are absent from the LRU; refreshes were removed above.
        self.lru.push_back(key);
        if let Some(covers) = self.decoded_covers.as_mut() {
            covers.insert(key.cover);
        }
        Some((key, retry))
    }

    pub fn retry_element(&mut self, base: usize, urls: &[impl AsRef<str>]) {
        self.failed.retain(|&(slot, _), _| !slot.checked_sub(base)
            .and_then(|i| urls.get(i)).is_some_and(|url| url.as_ref().starts_with("element:")));
    }

    pub fn expire_failures(&mut self, now: Instant) -> bool {
        let before = self.failed.len();
        self.failed.retain(|_, deadline| *deadline > now);
        before != self.failed.len()
    }

    pub fn awaiting_cover(&self, cover: usize) -> bool {
        self.pending.iter().any(|key| key.cover == cover)
            || self.deferred.iter().any(|key| key.cover == cover)
    }

    pub fn progress(&self) -> (usize, usize) {
        (self.requested, self.pending.len())
    }

    /// End-of-profile only: measuring disk usage walks the account directory.
    pub fn print_metrics(&self) {
        let disk_bytes = self.disk.as_ref().and_then(|disk| disk.size_bytes().ok());
        eprintln!("COVER_METRICS {:?} pending={} network_pending={} disk_bytes={disk_bytes:?}",
            self.metrics, self.pending.len(), self.network_pending.load(Ordering::Relaxed));
    }

    pub fn used_bytes(&self) -> usize {
        self.used
    }

    pub fn pixels(&self, key: CoverKey) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
        if self.memory_owner != self.disk { return None; }
        self.entries.get(&key)?.image.to_rgba8()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn peak_used_bytes(&self) -> usize {
        self.peak_used
    }

    pub fn decoded_cover_count(&self) -> usize {
        self.decoded_covers.as_ref().map_or(0, HashSet::len)
    }
}

fn decode(
    request: &Request,
    fetch: &impl Fn(&str, &str) -> Fetch,
    cached: Option<&[u8]>,
) -> Response {
    let network = cached.is_none() && request.source.url().is_some();
    let mut started = Instant::now();
    let mut downloaded = None;
    let response = |decoded, decode_time| Response {
        key: request.key, disk: request.disk.clone(), refresh: request.refresh.is_some(),
        check_at: (network && request.disk.is_some() && !matches!(request.source, CoverSource::Avatar(_))
            && !request.source.url().is_some_and(|s| s.starts_with("element:")))
            .then(|| Instant::now() + FRESH),
        decoded, network, disk_hit: cached.is_some(), decode_time,
    };
    let decoded = match &request.source {
        CoverSource::File(path) => std::fs::File::open(path)
            .map_err(|error| error.to_string())
            .and_then(|file| decode_image(BufReader::new(file), request.target)),
        CoverSource::Local(root, id) => oryva_platform::local_media::cover_path(&root, &id)
            .ok_or_else(|| "No local cover".to_owned())
            .and_then(|path| std::fs::File::open(path).map_err(|error| error.to_string()))
            .and_then(|file| decode_image(BufReader::new(file), request.target)),
        CoverSource::Remote(url) | CoverSource::Banner(url) | CoverSource::Avatar(url) => {
            if cached.is_none() {
                match fetch(url, request.refresh.as_deref().unwrap_or_default()) {
                    Ok(Some(data)) => downloaded = Some(data),
                    Ok(None) => {
                        if let (Some(cache), Some(validator)) = (&request.disk, &request.refresh) {
                            cache.validated(url, validator);
                        }
                        return response(Ok(None), Duration::ZERO);
                    }
                    Err(error) => return response(Err(error), Duration::ZERO),
                }
            }
            (|| {
                let bytes = cached.unwrap_or_else(|| downloaded.as_ref().unwrap().0.as_slice());
                started = Instant::now();
                let reader = Cursor::new(bytes);
                let image = if url.starts_with("element:") {
                    decode_element_cover(reader, request.target, request.disk.as_ref(), url, cached.is_none())?
                } else if matches!(request.source, CoverSource::Banner(_)) {
                    let original = read_image(reader)?;
                    if original.width().max(original.height()) > request.target {
                        original.resize(request.target, request.target, image::imageops::FilterType::Lanczos3).into_rgba8()
                    } else {
                        original.into_rgba8()
                    }
                } else {
                    decode_image(reader, request.target)?
                };
                Ok(image)
            })()
        }
    }.map(|mut rgba| {
        if request.key.blurred {
            // CSS blur(24px) on a 1260px square at the reference window size.
            return image::imageops::blur(&rgba, request.target as f32 * (24.0 / 1260.0));
        }
        round_corners(&mut rgba, u32::from(request.key.corner_radius));
        rgba
    }).map(|rgba| {
        // Allocate and convert the decoded pixels in the worker, not when
        // the UI receives a cover (up to 4 MiB for fullscreen artwork).
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height())
    });
    let decode_time = started.elapsed();
    if decoded.is_ok() && let (Some(cache), Some(url), Some((bytes, validator))) =
        (&request.disk, request.source.url(), downloaded)
    {
        if !url.starts_with("element:") {
            let _ = cache.store_artwork(url, &bytes, &validator);
        }
    }
    response(decoded.map(Some), decode_time)
}

fn read_image(reader: impl Read + Seek + std::io::BufRead) -> Result<image::DynamicImage, String> {
    read_bounded(reader, 2048, 32)
}

fn read_bounded(reader: impl Read + Seek + std::io::BufRead, side: u32, mib: u64) -> Result<image::DynamicImage, String> {
    let mut reader = image::ImageReader::new(reader).with_guessed_format().map_err(|error| error.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(side);
    limits.max_image_height = Some(side);
    limits.max_alloc = Some(mib * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(|error| error.to_string())
}

// A 4:3 video thumbnail can contain a 16:9 frame with the album art
// centered inside it. Only remove the bars if both edges match that layout.
fn cover_side(image: &image::DynamicImage) -> u32 {
    use image::GenericImageView;
    let (w, h) = image.dimensions();
    if h < 64 || w * 3 != h * 4 {
        return w.min(h);
    }
    let bar = h / 8;
    let is_black = |x, y| {
        let [r, g, b, a] = image.get_pixel(x, y).0;
        a == 255 && r.max(g).max(b) <= 24
    };
    for bottom in [false, true] {
        let row = |offset| if bottom { h - 1 - offset } else { offset };
        let mut content = 0;
        for i in 1..32 {
            let x = w * i / 32;
            if !is_black(x, row(bar / 2)) || !is_black(x, row(bar - 3)) {
                return h;
            }
            if !is_black(x, row(bar + 3)) {
                content += 1;
            }
        }
        if content < 3 { return h; }
    }
    h - 2 * bar
}

fn decode_image(reader: impl Read + Seek + std::io::BufRead, target: u32) -> Result<image::RgbaImage, String> {
    square_cover(read_image(reader)?, target)
}

/// Called by explicit download workers, including for rows never scrolled into view.
pub(super) fn save_track_art(cache: &ArtworkCache, catalog: &Catalog, url: &str) {
    if url.starts_with("https://") {
        if cache.lookup_cover(url).is_some() { return; }
        if let Ok(Some((bytes, validator))) = oryva_platform::artwork_cache::fetch_artwork(catalog, url, "")
            && read_image(Cursor::new(&bytes)).is_ok()
        {
            let _ = cache.store_artwork(url, &bytes, &validator);
        }
        return;
    }
    if !url.starts_with("element:") { return; }
    if let Some(entry) = cache.lookup_cover(url) {
        if cache.lookup(&format!("grid-v1:{url}"), Duration::MAX).is_some() { return; }
        if decode_element_cover(Cursor::new(&entry.bytes), ELEMENT_GRID, Some(cache), url, false).is_ok() { return; }
    }
    if let Ok(bytes) = catalog.cover(url) {
        let _ = decode_element_cover(Cursor::new(&bytes), ELEMENT_GRID, Some(cache), url, true);
    }
}

fn store_element_art(cache: &ArtworkCache, key: &str, image: &image::DynamicImage) -> std::io::Result<()> {
    let mut bytes = Cursor::new(Vec::new());
    if image.color().has_alpha() {
        image.write_to(&mut bytes, image::ImageFormat::Png).map_err(std::io::Error::other)?;
    } else {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 88)
            .encode_image(image).map_err(std::io::Error::other)?;
    }
    cache.store(key, bytes.get_ref())
}

fn decode_element_cover(reader: Cursor<&[u8]>, target: u32, disk: Option<&ArtworkCache>, url: &str, downloaded: bool) -> Result<image::RgbaImage, String> {
    // Element sends original album art, commonly 3000px. Bound peak allocation
    // to one full-resolution decode across disk and network workers.
    static DECODE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let bytes = *reader.get_ref();
    let (width, height) = image::ImageReader::new(reader.clone()).with_guessed_format()
        .map_err(|e| e.to_string())?.into_dimensions().map_err(|e| e.to_string())?;
    let side = width.max(height);
    if !downloaded && side <= ELEMENT_GRID { return decode_image(reader, target); }
    let image = if side > ELEMENT_ART {
        let _guard = DECODE.lock().unwrap_or_else(|e| e.into_inner());
        read_bounded(reader, 4096, 64)?.thumbnail(ELEMENT_ART, ELEMENT_ART)
    } else {
        read_image(reader)?
    };
    if let Some(cache) = disk {
        // Migrate old full-resolution entries on first read. Keep unmasked
        // pixels so cards, circular portraits and the player share the files.
        if side > ELEMENT_ART {
            if store_element_art(cache, url, &image).is_err() && downloaded {
                let _ = cache.store(url, bytes);
            }
        } else if downloaded {
            let _ = cache.store(url, bytes);
        }
        if side > ELEMENT_GRID {
            let key = format!("grid-v1:{url}");
            if downloaded || target <= ELEMENT_GRID || side > ELEMENT_ART {
                let grid = image.thumbnail(ELEMENT_GRID, ELEMENT_GRID);
                let _ = store_element_art(cache, &key, &grid);
                if target <= ELEMENT_GRID { return square_cover(grid, target); }
            }
        }
    }
    square_cover(image, target)
}

pub(super) fn share_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    let pixels = decode_element_cover(Cursor::new(bytes), 480, None, "", true).ok()?;
    let rgb = image::DynamicImage::ImageRgba8(pixels).into_rgb8();
    for quality in [80, 60, 40] {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
            .encode_image(&rgb).ok()?;
        if jpeg.len() <= 120_000 { return Some(jpeg); }
    }
    None
}

fn square_cover(image: image::DynamicImage, target: u32) -> Result<image::RgbaImage, String> {
    use image::{GenericImageView, imageops};
    let (width, height) = image.dimensions();
    if width == height {
        return Ok(if width == target { image.into_rgba8() } else {
            image.resize_exact(target, target, imageops::FilterType::Triangle).into_rgba8()
        });
    }
    // Crop before resizing. A 2048×1 banner must not create an intermediate
    // 2,097,152×1024 image for a square fullscreen cover.
    let side = cover_side(&image);
    if side == 0 { return Err("Empty cover".into()); }
    let square = image.view((width - side) / 2, (height - side) / 2, side, side);
    Ok(imageops::resize(&*square, target, target, imageops::FilterType::Triangle))
}

/// Clip at decode size so Slint can draw the result without a rounded
/// offscreen framebuffer for every visible card.
fn round_corners(image: &mut image::RgbaImage, radius: u32) {
    let (width, height) = image.dimensions();
    let radius = radius.min(width.min(height) / 2);
    for y in 0..radius {
        for x in 0..radius {
            let dx = (radius - x) as f32 - 0.5;
            let dy = (radius - y) as f32 - 0.5;
            let coverage = (radius as f32 + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0);
            if coverage < 1.0 {
                for (x, y) in [(x, y), (width - 1 - x, y), (x, height - 1 - y),
                    (width - 1 - x, height - 1 - y)]
                {
                    let pixel = image.get_pixel_mut(x, y);
                    pixel[3] = (pixel[3] as f32 * coverage).round() as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_element_art_is_bounded_square_jpeg() {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(700, 769).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        let jpeg = share_jpeg(bytes.get_ref()).unwrap();
        assert!(jpeg.starts_with(&[255, 216, 255]) && jpeg.len() <= 120_000);
        assert_eq!(image::load_from_memory(&jpeg).unwrap().to_rgb8().dimensions(), (480, 480));
        assert!(share_jpeg(b"broken").is_none());
    }

    #[test]
    #[ignore = "requires a linked local Element account; reports only artwork diagnostics"]
    fn live_element_grid() {
        let mut account = oryva_platform::account::AccountClient::new().ok().unwrap();
        let user = account.restore().ok().flatten().expect("Oryva session unavailable");
        let owner = account.account_key(&user).unwrap();
        let disk = ArtworkCache::new(&crate::desktop::profile_dir().unwrap(), &owner);
        let catalog = Catalog::new().unwrap();
        catalog.element.restore(&owner);
        let start = Instant::now();
        while !catalog.element.connected() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let tracks = catalog.element.favorites(|| false).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let scratch = ArtworkCache::new(temp.path(), "synthetic");
        let mut failed = 0;
        let mut seen = HashSet::new();
        for (i, track) in tracks.iter().enumerate().take(40).skip(10) {
            let url = &track.cover_url;
            if !url.starts_with("element:") || !seen.insert(url) { continue; }
            let cached = disk.lookup(&format!("grid-v1:{url}"), Duration::MAX).or_else(|| disk.lookup(url, Duration::MAX));
            let now = Instant::now();
            let result = if let Some(entry) = cached {
                decode_element_cover(Cursor::new(&entry.bytes), 192, Some(&scratch), url, false).map(|_| "disk")
            } else {
                catalog.cover(url).and_then(|bytes| {
                    decode_element_cover(Cursor::new(&bytes), 192, Some(&scratch), url, true).map(|_| "network")
                })
            };
            failed += usize::from(result.is_err());
            eprintln!("art {}: {result:?} {:?}", i+1, now.elapsed());
        }
        assert_eq!(failed, 0);
    }

    #[test]
    fn saturated_element_grid_retries_visible_tiles_without_scrolling() {
        let root = tempfile::tempdir().unwrap();
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(48, 48).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut cache = CoverCache::with_fetch(16 << 20, true, move |_, _|
            Ok(Some((png.get_ref().clone(), String::new()))), move || { let _ = tx.send(()); });
        cache.disk = Some(ArtworkCache::new(root.path(), "grid"));
        let count = MAX_PENDING + 12;
        let render = |cache: &mut CoverCache| {
            for cover in 0..count {
                let key = CoverKey { cover, size: 64, corner_radius: 6, blurred: false };
                cache.get_or_request(key, || CoverSource::Remote(format!("element:{}", cover + 1).into()));
            }
        };
        render(&mut cache);
        assert!(cache.awaiting_cover(0));
        let deadline = Instant::now() + Duration::from_secs(12);
        while cache.entries.len() < count {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            if let Some((_, true)) = cache.poll() { render(&mut cache); }
        }
        assert_eq!(cache.metrics.network_requests, count);
        assert!((0..count).all(|cover| !cache.awaiting_cover(cover)));
    }

    #[test]
    fn element_grid_and_player_reopen_without_network_or_cross_account_access() {
        let root = tempfile::tempdir().unwrap();
        let disk = ArtworkCache::new(root.path(), "a");
        let url = "element:42";
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1200, 1200).write_to(&mut bytes, image::ImageFormat::Jpeg).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut cache = CoverCache::with_fetch(4 << 20, true, move |_, _| {
            Ok(Some((bytes.get_ref().clone(), String::new())))
        }, move || { let _ = tx.send(()); });
        cache.disk = Some(disk.clone());
        let key = CoverKey { cover: 0, size: 192, corner_radius: 10, blurred: false };
        cache.get_or_request(key, || CoverSource::Remote(url.into()));
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        cache.poll().unwrap();
        drop(cache);
        for (name, side) in [(url, ELEMENT_ART), ("grid-v1:element:42", ELEMENT_GRID)] {
            let data = disk.read(name, Duration::MAX).unwrap();
            assert_eq!(image::load_from_memory(&data).unwrap().width(), side);
            assert!(ArtworkCache::new(root.path(), "b").read(name, Duration::MAX).is_none());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let mut offline = CoverCache::with_fetch(4 << 20, true, |_, _| panic!("network"), move || { let _ = tx.send(()); });
        offline.disk = Some(disk);
        for size in [128, 640] {
            let key = CoverKey { size, ..key };
            offline.get_or_request(key, || CoverSource::Remote(url.into()));
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            offline.poll().unwrap();
            assert_eq!(offline.pixels(key).unwrap().width(), u32::from(size));
        }
        assert_eq!(offline.metrics.disk_hits, 2);
        assert_eq!(offline.metrics.network_requests, 0);
    }

    #[test]
    fn element_art_above_standard_image_limit_is_resized() {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(3000, 2160).write_to(&mut bytes, image::ImageFormat::Jpeg).unwrap();
        bytes.set_position(0);
        assert_eq!(decode_element_cover(Cursor::new(bytes.get_ref().as_slice()), 144, None, "element:1", true).unwrap().dimensions(), (144, 144));
    }

    #[test]
    fn letterboxed_video_art_fills_the_square_without_cropping_regular_covers() {
        use image::{DynamicImage, Rgba, RgbaImage};
        let art = Rgba([180, 90, 160, 255]);
        let black = Rgba([5, 5, 5, 255]);
        let frame = DynamicImage::ImageRgba8(RgbaImage::from_fn(480, 360, |x, y| {
            if !(45..315).contains(&y) { black }
            else if !(105..375).contains(&x) { Rgba([10, 70, 30, 255]) }
            else { art }
        }));
        let mut bytes = Cursor::new(Vec::new());
        frame.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.set_position(0);
        let cover = decode_image(bytes, 175).unwrap();
        assert!(cover.pixels().all(|pixel| *pixel == art));
        for (w, h, color) in [(480, 360, art), (480, 360, black), (360, 360, art), (640, 360, art)] {
            assert_eq!(cover_side(&DynamicImage::ImageRgba8(RgbaImage::from_pixel(w, h, color))), 360);
        }
        let one_bar = DynamicImage::ImageRgba8(RgbaImage::from_fn(480, 360, |_, y| if y < 45 { black } else { art }));
        assert_eq!(cover_side(&one_bar), 360);
    }

    #[test]
    fn pending_player_cover_keeps_its_grid_preview_recent() {
        let bytes = 64 * 64 * 4;
        let mut cache = CoverCache::new(2 * bytes, false, None, || {});
        let grid = CoverKey { cover: 1, size: 64, corner_radius: 6, blurred: false };
        let other = CoverKey { cover: 2, ..grid };
        for key in [grid, other] {
            let image = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(64, 64));
            cache.entries.insert(key, Entry { image, bytes, check_at: None });
            cache.used += bytes;
            cache.touch(key);
        }
        let player = CoverKey { size: 96, corner_radius: 5, ..grid };
        cache.pending.insert(player);
        let preview = cache.get_or_request(player, || panic!("duplicate request"));
        assert_eq!(preview.size().width, 64);
        assert_eq!(cache.lru.front(), Some(&other));
        assert!(cache.cached_preview(CoverKey { cover: 3, ..player }).is_none());
        assert!(cache.cached_preview(CoverKey { blurred: true, ..player }).is_none());
        let large = CoverKey { size: 448, corner_radius: 17, ..grid };
        assert!(cache.cached_preview(large).is_none());
        assert!(cache.preview(large, true).is_some());
        let image = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(512, 512));
        cache.entries.insert(CoverKey { size: 512, corner_radius: 19, ..grid },
            Entry { image, bytes: 512 * 512 * 4, check_at: None });
        assert!(cache.cached_preview(large).is_some());
        assert!(cache.cached_preview(CoverKey { corner_radius: 70, ..large }).is_none());
    }

    #[test]
    fn inline_playlist_art_decodes_without_network_or_catalog() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut cache = CoverCache::new(1024 * 1024, true, None, move || { let _ = tx.send(()); });
        let mut images = vec!["data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_owned()];
        // Optional isolated diagnostic. Only inline bytes are ever decoded.
        if let Some(path) = std::env::var_os("ORYVA_TEST_INLINE_ART") {
            let data: serde_json::Value = serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
            images.extend(data["oryva_playlist_covers_v1"].as_object().unwrap().values()
                .filter_map(|v| v.as_str()).filter(|url| url.starts_with("data:image/")).map(str::to_owned));
            assert!(images.len() > 1);
        }
        for (cover, url) in images.iter().enumerate() {
            for size in [64, 192, 384] {
                let key = CoverKey { cover, size, corner_radius: 8, blurred: false };
                cache.get_or_request(key, || CoverSource::Remote(url.as_str().into()));
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(cache.poll().unwrap().0, key);
                assert_eq!(cache.pixels(key).unwrap().width(), u32::from(size));
            }
        }
        assert_eq!(cache.metrics.network_requests, 0);
        println!("Offline inline artwork: {} images × 3 sizes", images.len());
    }

    #[test]
    fn missing_large_artwork_falls_back_to_the_original_thumbnail() {
        let (tx, rx) = std::sync::mpsc::channel();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = calls.clone();
        let mut cache = CoverCache::with_fetch(1024 * 1024, true, move |url, _| {
            log.lock().unwrap().push(url.to_owned());
            if url.contains("1024") { return Err("unavailable".into()); }
            let mut png = Cursor::new(Vec::new());
            image::RgbaImage::new(120, 120).write_to(&mut png, image::ImageFormat::Png).unwrap();
            Ok(Some((png.into_inner(), String::new())))
        }, move || { let _ = tx.send(()); });
        let key = CoverKey { cover: 0, size: 384, corner_radius: 0, blurred: false };
        let url = "https://yt3.googleusercontent.com/cover=w120-h120";
        cache.get_or_request(key, || CoverSource::Remote(url.into()));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(cache.poll().unwrap().0, key);
        assert!(cache.pixels(key).is_some());
        assert_eq!(*calls.lock().unwrap(), ["https://yt3.googleusercontent.com/cover=w1024-h1024", url]);
        calls.lock().unwrap().clear();
        let banner = CoverKey { cover: 1, ..key };
        cache.get_or_request(banner, || CoverSource::Banner(url.into()));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(cache.poll().unwrap().0, banner);
        assert_eq!(cache.pixels(banner).unwrap().height(), 120);
        assert_eq!(*calls.lock().unwrap(), ["https://yt3.googleusercontent.com/cover=w1024-h1024", url]);
    }

    #[test]
    fn simultaneous_artist_portrait_and_banner_fetch_one_original() {
        let root = std::env::temp_dir().join(format!("oryva-artist-{:016x}", fastrand::u64(..)));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut cache = CoverCache::with_fetch(1024 * 1024, true, |_, _| {
            let mut png = Cursor::new(Vec::new());
            image::RgbaImage::new(192, 80).write_to(&mut png, image::ImageFormat::Png).unwrap();
            Ok(Some((png.into_inner(), String::new())))
        }, move || { let _ = tx.send(()); });
        cache.disk = Some(ArtworkCache::new(&root, "synthetic"));
        let url = "https://example.invalid/artist";
        let portrait = CoverKey { cover: 0, size: 64, corner_radius: 32, blurred: false };
        let banner = CoverKey { cover: 1, size: 192, corner_radius: 0, blurred: false };
        cache.get_or_request(portrait, || CoverSource::Remote(url.into()));
        cache.get_or_request(banner, || CoverSource::Banner(url.into()));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(cache.poll(), Some((portrait, true)));
        cache.get_or_request(banner, || CoverSource::Banner(url.into()));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(cache.poll().unwrap().0, banner);
        assert_eq!(cache.pixels(banner).unwrap().height(), 80);
        assert_eq!(cache.pixels(portrait).unwrap().height(), 64);
        assert_eq!(cache.metrics.network_requests, 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_artwork_survives_restart_without_network() {
        let root = tempfile::tempdir().unwrap();
        for pass in 0..2 {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut cache = CoverCache::with_fetch(1024 * 1024, true, move |_, _| {
                assert_eq!(pass, 0);
                let mut png = Cursor::new(Vec::new());
                image::RgbaImage::new(64, 64).write_to(&mut png, image::ImageFormat::Png).unwrap();
                Ok(Some((png.into_inner(), String::new())))
            }, move || { let _ = tx.send(()); });
            cache.disk = Some(ArtworkCache::new(root.path(), "synthetic"));
            for (cover, host) in ["youtube", "soundcloud", "audius", "yandex"].into_iter().enumerate() {
                let key = CoverKey { cover, size: 64, corner_radius: 0, blurred: false };
                cache.get_or_request(key, || CoverSource::Remote(format!("https://{host}.invalid/art").into()));
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(cache.poll().unwrap().0, key);
                assert!(cache.pixels(key).is_some());
            }
            if pass == 1 { assert_eq!(cache.metrics.network_requests, 0); }
        }
    }

    #[test]
    fn stale_artwork_paints_first_and_only_valid_changes_replace_it() {
        let root = std::env::temp_dir().join(format!("oryva-refresh-{:016x}", fastrand::u64(..)));
        let disk = ArtworkCache::new(&root, "synthetic");
        let url = "https://example.invalid/same";
        let key = CoverKey { cover: 0, size: 32, corner_radius: 0, blurred: false };
        let png = |red| {
            let mut data = Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(32, 32, image::Rgba([red, 2, 3, 255]))
                .write_to(&mut data, image::ImageFormat::Png).unwrap();
            data.into_inner()
        };
        for (result, red, fresh) in [
            (Err("offline".to_owned()), 1, false),
            (Ok(Some((b"invalid".to_vec(), "\"bad\"".to_owned()))), 1, false),
            (Ok(None), 1, true),
            (Ok(Some((png(9), "\"new\"".to_owned()))), 9, true),
        ] {
            disk.store_artwork(url, &png(1), "\"old\"").unwrap();
            let only_child = |path| std::fs::read_dir(path).unwrap().next().unwrap().unwrap().path();
            let file = only_child(only_child(root.join("artwork-v1")));
            std::fs::OpenOptions::new().write(true).open(file).unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(10 * 86400)).unwrap();
            {
                let (tx, rx) = std::sync::mpsc::channel();
                let mut avatars = CoverCache::with_fetch(4096, true, |_, _| panic!("unchanged avatar fetched"),
                    move || { let _ = tx.send(()); });
                avatars.disk = Some(disk.clone());
                avatars.get_or_request(key, || CoverSource::Avatar(url.into()));
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
                avatars.poll().unwrap();
                assert!(avatars.entries[&key].check_at.is_none());
                assert_eq!(avatars.pixels(key).unwrap().as_bytes()[0], 1);
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let mut cache = CoverCache::with_fetch(4096, true, move |requested, validator| {
                assert_eq!(requested, url);
                assert_eq!(validator, "\"old\"");
                result.clone()
            }, move || { let _ = tx.send(()); });
            cache.disk = Some(disk.clone());
            cache.get_or_request(key, || CoverSource::Remote(url.into()));
            for expected in [1, red] {
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(cache.poll().unwrap().0, key);
                assert_eq!(cache.pixels(key).unwrap().as_bytes()[0], expected);
                assert_eq!(cache.used_bytes(), 4096);
                assert_eq!(cache.progress().1, 0);
            }
            assert_eq!(cache.metrics.network_requests, 1);
            assert_eq!(cache.network_pending.load(Ordering::Relaxed), 0);
            assert_eq!(disk.read(url, Duration::MAX).unwrap(), png(red));
            assert_eq!(disk.read(url, FRESH).is_some(), fresh);
            cache.disk = Some(ArtworkCache::new(&root, "other"));
            assert!(cache.pixels(key).is_none());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_artwork_reopens_offline_bypasses_saturated_http_and_repairs_corruption() {
        let root = std::env::temp_dir().join(format!("oryva-art-{:016x}", fastrand::u64(..)));
        std::fs::create_dir(&root).unwrap();
        let disk = || ArtworkCache::new(&root, "synthetic");
        let url = "https://example.invalid/cover";
        let key = CoverKey { cover: 0, size: 32, corner_radius: 0, blurred: false };
        let source = || CoverSource::Remote(url.into());
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(32, 32, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut png, image::ImageFormat::Png).unwrap();
        let png = png.into_inner();
        let online = || {
            let bytes = png.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let mut cache = CoverCache::with_fetch(4096, true, move |_, _| Ok(Some((bytes.clone(), String::new()))),
                move || { let _ = tx.send(()); });
            cache.disk = Some(disk());
            cache.get_or_request(key, source);
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(cache.poll().unwrap().0, key);
            assert_eq!(cache.metrics.network_hits, 1);
            assert_eq!(cache.pixels(key).unwrap().as_bytes()[..4], [1, 2, 3, 255]);
            cache.metrics.corrupt
        };
        assert_eq!(online(), 0);
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut cache = CoverCache::new(4096, true, None, move || { let _ = tx.send(()); });
            cache.disk = Some(disk());
            cache.get_or_request(key, source);
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(cache.poll().unwrap().0, key);
            cache.get_or_request(key, || panic!("memory hit must not request source"));
            assert_eq!(cache.metrics.memory_hits, 1);
            assert_eq!(cache.metrics.disk_hits, 1);
            assert_eq!(cache.metrics.network_requests, 0);
        }
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let wait = Arc::new(std::sync::Mutex::new(wait));
            let mut cache = CoverCache::with_fetch(4096, true, move |_, _| {
                let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
                Err("offline".into())
            }, move || { let _ = tx.send(()); });
            cache.disk = Some(disk());
            for cover in 1..MAX_PENDING {
                cache.get_or_request(CoverKey { cover, ..key }, ||
                    CoverSource::Remote(format!("https://example.invalid/{cover}").into()));
            }
            cache.get_or_request(key, source);
            for _ in NETWORK_LIMIT..MAX_PENDING {
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
                cache.poll();
            }
            assert_eq!(cache.metrics.peak_pending, 48);
            assert!(cache.metrics.deferred > 0);
            assert_eq!(cache.metrics.disk_hits, 1);
            assert!(cache.pixels(key).is_some());
            drop(release);
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (_, retry_visible) = cache.poll().unwrap();
            assert!(retry_visible);
            assert!(cache.deferred.is_empty());
        }
        disk().store(url, b"broken png").unwrap();
        assert_eq!(online(), 1);
        assert_eq!(disk().read(url, Duration::MAX).unwrap(), png);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn narrow_artwork_uses_the_center_in_both_orientations() {
        for (width, height) in [(2047, 1), (1, 2047)] {
            let mut banner = image::RgbaImage::new(width, height);
            banner.put_pixel(width / 2, height / 2, image::Rgba([1, 2, 3, 255]));
            let mut bytes = Cursor::new(Vec::new());
            banner.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
            bytes.set_position(0);
            let cover = decode_image(bytes, 64).unwrap();
            assert_eq!(cover.dimensions(), (64, 64));
            assert!(cover.pixels().all(|pixel| pixel.0 == [1, 2, 3, 255]));
        }
    }

    #[test]
    fn rounded_cover_keeps_the_center_and_masks_all_four_corners() {
        let mut image = image::RgbaImage::from_pixel(32, 32, image::Rgba([255; 4]));
        round_corners(&mut image, 8);
        assert_eq!(image.get_pixel(16, 16)[3], 255);
        assert_eq!(image.get_pixel(0, 0)[3], 0);
        assert!((1..255).contains(&image.get_pixel(1, 3)[3]));
        assert_eq!(image.get_pixel(1, 3), image.get_pixel(30, 28));
    }
}
