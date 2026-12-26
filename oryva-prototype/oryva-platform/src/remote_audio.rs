//! Bounded, seekable HTTP byte-range source for interactive AAC playback.
//! Keep sequential playback on the first verified response when possible.
//! Seeks and interrupted transfers can still request individual byte ranges.
use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use reqwest::{Url, blocking::{Client, Response}, header::{ACCEPT_ENCODING, CONTENT_RANGE, RANGE, USER_AGENT}};
use symphonia::core::io::MediaSource;

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const BLOCK: u64 = 256 * 1024;
// Playback waits for the entire verified prefix, but subsequent reads stream.
const STARTUP_BYTES: u64 = 64 * 1024;
const CACHE_FILL_BLOCK: u64 = 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(6);
// The blocking client's timeout bounds each I/O operation. A request-level
// timeout would also expire while a paused decoder holds a healthy response.
pub(crate) const MEDIA_IO_TIMEOUT: Duration = Duration::from_secs(8);
static CACHE_FILL_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
enum RangeMode { Header, Query, Whole }

#[derive(Clone)]
pub(crate) struct RemoteAudio {
    client: Client,
    url: Url,
    user_agent: &'static str,
    length: u64,
    mode: RangeMode,
    mp4_index: Arc<Mutex<Option<Option<Arc<Mp4Index>>>>>,
    cached: Arc<Mutex<Option<RangeCache>>>,
    refusal: Arc<OnceLock<u16>>,
    expired_read: Arc<AtomicBool>,
    denied_read: Arc<AtomicBool>,
    transfer_failed: Arc<AtomicBool>,
}

// Only absolute Unix seconds from known progressive media URL schemes.
// Relative lifetimes, ambiguous parameters and HTTP errors aren't expiry evidence.
fn expired_url(url: &Url, now: u64) -> bool {
    let Some(host) = url.host_str() else { return false };
    let key = if host.ends_with(".googlevideo.com") { "expire" }
        else if host.ends_with(".sndcdn.com") { "Expires" }
        else { return false };
    let mut values = url.query_pairs().filter(|(name, _)| name == key);
    let Some((_, value)) = values.next() else { return false };
    values.next().is_none() && value.len() == 10 && value.bytes().all(|b| b.is_ascii_digit())
        && value.parse::<u64>().is_ok_and(|at| at >= 1_000_000_000 && at <= now)
}

fn content_range(response: &Response) -> Option<(u64, u64, u64)> {
    let value = response.headers().get(CONTENT_RANGE)?.to_str().ok()?.strip_prefix("bytes ")?;
    let (interval, length) = value.split_once('/')?;
    let (start, end) = interval.split_once('-')?;
    let (start, end, length): (u64, u64, u64) = (start.parse().ok()?, end.parse().ok()?, length.parse().ok()?);
    (start <= end && end < length && length <= MAX_BYTES).then_some((start, end, length))
}

enum RangeError { Network, Timeout, Http(u16) }

impl RangeError {
    fn message(self) -> String {
        match self {
            Self::Network => "Remote audio range network failure".into(),
            Self::Timeout => "Remote audio range timed out".into(),
            Self::Http(code) => format!("Remote audio range: HTTP {code}"),
        }
    }
}

fn range_request(client: &Client, url: &Url, user_agent: &'static str, mode: RangeMode,
    start: u64, end: u64, timeout: Duration) -> Result<Response, RangeError> {
    let mut url = url.clone();
    let interval = format!("{start}-{end}");
    if matches!(mode, RangeMode::Query) {
        // The provider's standard byte-range query is also used by Oryva's
        // existing desktop stream probe when a Range header is not honored.
        let mut query = url.query().unwrap_or("").split('&')
            .filter(|pair| !pair.is_empty() && !pair.starts_with("range="))
            .collect::<Vec<_>>().join("&");
        if !query.is_empty() { query.push('&'); }
        query.push_str("range=");
        query.push_str(&interval);
        url.set_query(Some(&query));
    }
    let mut request = client.get(url).header(USER_AGENT, user_agent)
        .header(ACCEPT_ENCODING, "identity").timeout(timeout);
    if !matches!(mode, RangeMode::Query) { request = request.header(RANGE, format!("bytes={interval}")); }
    range_response(request)
}

fn range_response(request: reqwest::blocking::RequestBuilder) -> Result<Response, RangeError> {
    let response = request.send().map_err(|error| {
        if error.is_timeout() { RangeError::Timeout } else { RangeError::Network }
    })?;
    if !response.status().is_success() {
        return Err(RangeError::Http(response.status().as_u16()));
    }
    Ok(response)
}

// A 200 is useful only for the initial open-ended request. Never treat a
// whole object returned for a nonzero offset as the requested bytes.
fn initial_range(response: &Response, hint: Option<u64>) -> Option<(u64, u64)> {
    if response.status().as_u16() == 200 && !response.headers().contains_key(CONTENT_RANGE) {
        let length = response.content_length()?;
        if !(1..=MAX_BYTES).contains(&length) || hint.is_some_and(|size| size != length) { return None; }
        return Some((length - 1, length));
    }
    let (_, end, _) = content_range(response)?;
    let length = valid_range(response, 0, end, hint, RangeMode::Header)?;
    Some((end, length))
}

fn valid_range(response: &Response, start: u64, end: u64, hint: Option<u64>, mode: RangeMode) -> Option<u64> {
    if response.status().as_u16() == 206 {
        let (actual_start, actual_end, length) = content_range(response)?;
        if actual_start != start || actual_end != end || hint.is_some_and(|size| size != length) { return None; }
        if response.content_length().is_some_and(|len| len != end - start + 1) { return None; }
        return Some(length);
    }
    // A provider query may return 200 for the requested subrange rather than
    // 206; accept only when its exact length and total metadata are known.
    if matches!(mode, RangeMode::Query) && response.status().as_u16() == 200 {
        let length = hint.filter(|length| *length <= MAX_BYTES && end < *length)?;
        if response.content_length() == Some(end - start + 1) { return Some(length); }
    }
    None
}

impl RemoteAudio {
    pub(crate) fn len(&self) -> u64 { self.length }

    pub(crate) fn refused_url(&self) -> Option<&Url> {
        (self.refusal.get() == Some(&403)).then_some(&self.url)
    }

    // Share verified bytes and refusals, never a speculative worker's expiry signal.
    pub(crate) fn independent_reader(&self) -> Self {
        Self { expired_read: Default::default(), denied_read: Default::default(),
            transfer_failed: Default::default(), ..self.clone() }
    }

    pub(crate) fn expired_read(&self) -> bool {
        self.expired_read.load(Ordering::Relaxed) && self.refusal.get().is_none()
    }

    // A speculative refusal alone must not restart a working decoder. A
    // restored position can require random access before the first new PCM.
    pub(crate) fn refresh_after_read(&self, playback_ms: u64) -> bool {
        self.expired_read() || (self.transfer_failed.load(Ordering::Relaxed) && self.refusal.get().is_none())
            || (playback_ms > 0 && self.range_denied())
    }

    pub(crate) fn range_denied(&self) -> bool {
        self.denied_read.load(Ordering::Relaxed) && self.refusal.get() == Some(&403)
    }

    pub(crate) fn rate_limited(&self) -> bool {
        self.denied_read.load(Ordering::Relaxed) && self.refusal.get() == Some(&429)
    }

    pub(crate) fn terminal_read(&self) -> bool {
        self.denied_read.load(Ordering::Relaxed) || self.expired_read()
    }

    pub(crate) fn probe(client: Client, url: Url, user_agent: &'static str,
        length_hint: Option<u64>, cancelled: &AtomicBool) -> Result<Self, String> {
        Self::probe_with_timeout(client, url, user_agent, length_hint, cancelled, Duration::from_secs(8))
    }

    pub(crate) fn probe_with_timeout(client: Client, url: Url, user_agent: &'static str,
        length_hint: Option<u64>, cancelled: &AtomicBool, timeout: Duration) -> Result<Self, String> {
        Self::probe_inner(client, url, user_agent, length_hint, cancelled, timeout, false)
    }

    pub(crate) fn probe_youtube(client: Client, url: Url, user_agent: &'static str,
        length_hint: Option<u64>, cancelled: &AtomicBool, timeout: Duration) -> Result<Self, String> {
        Self::probe_inner(client, url, user_agent, length_hint, cancelled, timeout, true)
    }

    fn probe_inner(client: Client, url: Url, user_agent: &'static str,
        length_hint: Option<u64>, cancelled: &AtomicBool, timeout: Duration, continuous: bool) -> Result<Self, String> {
        let deadline = Instant::now() + timeout;
        if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
        if length_hint.is_some_and(|len| len == 0 || len > MAX_BYTES) { return Err("Remote audio size is unsupported".into()); }
        // Unknown-length MP3s also reuse the decoder prefix. RFC 9110 permits
        // clipping the requested interval at the actual end of a short file.
        let end = length_hint.unwrap_or(STARTUP_BYTES).min(STARTUP_BYTES) - 1;
        for mode in [RangeMode::Header, RangeMode::Query] {
            if cancelled.load(Ordering::Relaxed) { return Err("Audio load cancelled".into()); }
            // Do not retry a refusal or rate-limit via an alternate request
            // style. Only fall back when a successful response ignored Range.
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() { return Err("Remote audio probe timed out".into()); }
            let open_ended = continuous && matches!(mode, RangeMode::Header);
            let response = if open_ended {
                // In particular, a prefetched response may sit unused for the
                // rest of the preceding song. The client bounds individual I/O.
                let request = client.get(url.clone()).header(USER_AGENT, user_agent)
                    .header(ACCEPT_ENCODING, "identity").header(RANGE, "bytes=0-");
                range_response(request)
            } else {
                range_request(&client, &url, user_agent, mode, 0, end, remaining)
            }.map_err(RangeError::message)?;
            let interval = if open_ended {
                initial_range(&response, length_hint)
            } else {
                let end = match (length_hint, content_range(&response)) {
                    (None, Some((_, _, total))) => end.min(total - 1),
                    _ => end,
                };
                valid_range(&response, 0, end, length_hint, mode).map(|length| (end, length))
            };
            if let Some((end, length)) = interval {
                let mode = if open_ended && response.status().as_u16() == 200 { RangeMode::Whole } else { mode };
                return Self::from_response(client, url, user_agent, response, mode, end, length,
                    || cancelled.load(Ordering::Relaxed), deadline);
            }
            if open_ended || response.status().as_u16() != 200 || length_hint.is_none() { break; }
        }
        Err("Remote audio source does not support verified byte ranges".into())
    }

    // Keep the accepted 200 body. Reopening the URL to probe it would throw
    // away the first bytes and may yield a different upstream response.
    pub(crate) fn from_relay(client: Client, url: Url, response: Response,
        cancelled: impl Fn() -> bool, deadline: Instant) -> Result<Self, String> {
        let (end, length) = initial_range(&response, None)
            .filter(|_| response.status().as_u16() == 200)
            .ok_or("Invalid relay audio length")?;
        Self::from_response(client, url, "Oryva/1.8 (native)", response, RangeMode::Whole,
            end, length, cancelled, deadline)
    }

    fn from_response(client: Client, url: Url, user_agent: &'static str, mut response: Response,
        mode: RangeMode, end: u64, length: u64, cancelled: impl Fn() -> bool,
        deadline: Instant) -> Result<Self, String> {
        let next = (end + 1).min(STARTUP_BYTES);
        let mut prefix = vec![0; next as usize];
        let mut left = prefix.as_mut_slice();
        while !left.is_empty() {
            if cancelled() { return Err("Audio load cancelled".into()); }
            if Instant::now() >= deadline { return Err("Remote audio probe timed out".into()); }
            let Ok(n @ 1..) = response.read(left) else {
                return Err("Remote audio probe did not return the promised bytes".into());
            };
            left = &mut left[n..];
        }
        if cancelled() { return Err("Audio load cancelled".into()); }
        if Instant::now() >= deadline { return Err("Remote audio probe timed out".into()); }
        if prefix.starts_with(b"<") || prefix.starts_with(b"{") { return Err("Remote audio returned an error document".into()); }
        let mut cached = RangeCache::new();
        if let Some(cache) = cached.as_mut() {
            if cache.record(0, &prefix).is_err() {
                cached = None;
            } else if next <= end {
                // The decoder and its read-ahead worker share this response on demand.
                cache.continuation = Some(Arc::new(Mutex::new(BlockResponse {
                    response: Box::new(response), next, end,
                })));
            }
        }
        crate::catalog::playback_debug(format_args!("stage=stream_probe_bytes bytes={} cached={} continuous={}", prefix.len(), cached.is_some(), next <= end));
        Ok(Self { client, url, user_agent, length, mode, mp4_index: Arc::new(Mutex::new(None)), cached: Arc::new(Mutex::new(cached)),
            refusal: Default::default(), expired_read: Default::default(), denied_read: Default::default(),
            transfer_failed: Default::default() })
    }

    pub(crate) fn open(&self, cancelled: Arc<AtomicBool>) -> RangeSource {
        self.open_with_seekability(cancelled, Arc::new(AtomicBool::new(true)))
    }

    pub(crate) fn open_with_seekability(&self, cancelled: Arc<AtomicBool>, seekable: Arc<AtomicBool>) -> RangeSource {
        RangeSource { remote: self.clone(), pos: 0, active: Mutex::new(None), cancelled, seekable, block_bytes: BLOCK }
    }
}

// ISO BMFF segment index. Keep only the small initialization header and
// validated time/byte entries, never the audio payload or a second full file.
const MAX_INIT: usize = 128 * 1024;
#[derive(Clone, Debug)]
struct Segment {
    offset: u64,
    time: u64,
    duration: u64,
}
struct Mp4Index {
    init: Vec<u8>,
    timescale: u64,
    segments: Vec<Segment>,
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}
fn be64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(bytes.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

// The optimized path applies to one-track, empty/sample-free fragmented
// MP4 initialization. Ordinary MP4 and unsupported layouts keep the decoder's
// original seek path.
fn empty_fragmented_moov(body: &[u8]) -> bool {
    fn scan(mut bytes: &[u8], depth: usize, tracks: &mut usize, tables: &mut usize, fragmented: &mut bool) -> Option<()> {
        if depth > 6 { return None; }
        while !bytes.is_empty() {
            let size = be32(bytes, 0)? as usize;
            if size < 8 || size > bytes.len() { return None; }
            let kind = bytes.get(4..8)?;
            let child = &bytes[8..size];
            match kind {
                b"trak" => { *tracks += 1; scan(child, depth + 1, tracks, tables, fragmented)?; }
                b"mdia" | b"minf" | b"stbl" => scan(child, depth + 1, tracks, tables, fragmented)?,
                b"mvex" => *fragmented = true,
                b"stsz" => { if be32(child, 8)? != 0 { return None; } *tables += 1; }
                b"stz2" => return None,
                _ => {}
            }
            bytes = &bytes[size..];
        }
        Some(())
    }
    let (mut tracks, mut tables, mut fragmented) = (0, 0, false);
    scan(body, 0, &mut tracks, &mut tables, &mut fragmented).is_some()
        && tracks == 1 && tables == 1 && fragmented
}

fn parse_sidx(body: &[u8], end: u64, length: u64, init: Vec<u8>) -> Option<Mp4Index> {
    let timescale = u64::from(be32(body, 8)?);
    if timescale == 0 { return None; }
    let (earliest, first_offset, count_pos) = match *body.first()? {
        0 => (u64::from(be32(body, 12)?), u64::from(be32(body, 16)?), 22usize),
        1 => (be64(body, 12)?, be64(body, 20)?, 30usize),
        _ => return None,
    };
    // A nonzero timeline origin or hierarchical index needs a more general
    // demuxer. Do not guess its timestamp or offset.
    if earliest != 0 { return None; }
    let count = u16::from_be_bytes(body.get(count_pos..count_pos + 2)?.try_into().ok()?) as usize;
    if count == 0 || count > 4096 { return None; }
    let mut time = 0u64;
    let mut offset = end.checked_add(first_offset)?;
    let mut segments = Vec::with_capacity(count);
    for i in 0..count {
        let at = count_pos + 2 + i * 12;
        let size = be32(body, at)?;
        let duration = u64::from(be32(body, at + 4)?);
        let _sap = be32(body, at + 8)?;
        if size == 0 || size & 0x8000_0000 != 0 || duration == 0 || offset < init.len() as u64 + 8 {
            return None;
        }
        segments.push(Segment { offset, time, duration });
        offset = offset.checked_add(u64::from(size))?;
        time = time.checked_add(duration)?;
        if offset > length { return None; }
    }
    Some(Mp4Index { init, timescale, segments })
}

fn read_mp4_index(reader: &mut impl Read, length: u64) -> io::Result<Option<Mp4Index>> {
    let mut init = Vec::new();
    let (mut ftyp, mut moov) = (false, false);
    loop {
        if init.len() + 8 > MAX_INIT { return Ok(None); }
        let mut header = [0u8; 8];
        reader.read_exact(&mut header)?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        if size < 8 || size > MAX_INIT - init.len() { return Ok(None); }
        let kind = &header[4..8];
        if !matches!(kind, b"ftyp" | b"moov" | b"free" | b"skip" | b"wide" | b"sidx") { return Ok(None); }
        let mut body = vec![0; size - 8];
        reader.read_exact(&mut body)?;
        match kind {
            b"ftyp" => ftyp = true,
            b"moov" => moov = empty_fragmented_moov(&body),
            b"sidx" => {
                if !ftyp || !moov { return Ok(None); }
                let end = (init.len() + size) as u64;
                return Ok(parse_sidx(&body, end, length, init));
            }
            _ => {}
        }
        init.extend_from_slice(&header);
        init.extend_from_slice(&body);
    }
}

impl Mp4Index {
    fn segment_at(&self, ms: u64) -> Option<(&Segment, u64)> {
        let time = ((u128::from(ms) * u128::from(self.timescale)) / 1000).min(u128::from(u64::MAX)) as u64;
        let seg = self.segments.iter().find(|seg| time >= seg.time && time < seg.time + seg.duration)?;
        let base_ms = ((u128::from(seg.time) * 1000) / u128::from(self.timescale)) as u64;
        Some((seg, base_ms))
    }
}

impl RemoteAudio {
    pub(crate) fn indexed_mp4_at(&self, ms: u64, cancelled: Arc<AtomicBool>, seekable: Arc<AtomicBool>)
        -> Result<Option<(IndexedSource, u64)>, String> {
        let index = {
            let mut slot = self.mp4_index.lock().map_err(|_| "MP4 index unavailable")?;
            if slot.is_none() {
                let mut reader = self.open(cancelled.clone());
                let index = read_mp4_index(&mut reader, self.length).map_err(|error| format!("MP4 index download failed: {error}"))?;
                *slot = Some(index.map(Arc::new));
            }
            slot.as_ref().and_then(|index| index.clone())
        };
        let Some(index) = index else { return Ok(None); };
        let Some((segment, base_ms)) = index.segment_at(ms) else { return Ok(None); };
        let start = segment.offset;
        // Keep original absolute byte coordinates, including tfhd offsets:
        // replace skipped data with a synthetic free atom (zeros generated on
        // demand). No allocation or network transfer proportional to the gap.
        let gap = u32::try_from(start - index.init.len() as u64).map_err(|_| "MP4 index gap too large")?;
        let mut free = [0; 8];
        free[..4].copy_from_slice(&gap.to_be_bytes());
        free[4..].copy_from_slice(b"free");
        let mut real = self.open_with_seekability(cancelled.clone(), seekable.clone());
        real.seek(SeekFrom::Start(start)).map_err(|_| "MP4 range seek failed")?;
        Ok(Some((IndexedSource { index, free, start, pos: 0, real, seekable, cancelled }, base_ms)))
    }
}

pub(crate) struct IndexedSource {
    index: Arc<Mp4Index>,
    free: [u8; 8],
    start: u64,
    pos: u64,
    real: RangeSource,
    seekable: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

impl Read for IndexedSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Relaxed) { return Err(io::Error::other("Audio stream cancelled")); }
        if out.is_empty() { return Ok(0); }
        let init_end = self.index.init.len() as u64;
        let n = if self.pos < init_end {
            let start = self.pos as usize;
            let n = out.len().min(self.index.init.len() - start);
            out[..n].copy_from_slice(&self.index.init[start..start + n]);
            n
        } else if self.pos < init_end + 8 {
            let start = (self.pos - init_end) as usize;
            let n = out.len().min(8 - start);
            out[..n].copy_from_slice(&self.free[start..start + n]);
            n
        } else if self.pos < self.start {
            let n = out.len().min((self.start - self.pos) as usize);
            out[..n].fill(0);
            n
        } else {
            if self.real.pos != self.pos { self.real.seek(SeekFrom::Start(self.pos))?; }
            self.real.read(out)?
        };
        self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for IndexedSource {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let next = match target {
            SeekFrom::Start(pos) => i128::from(pos),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.real.remote.length) + i128::from(delta),
        };
        self.pos = u64::try_from(next).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid indexed audio seek"))?;
        Ok(self.pos)
    }
}
impl MediaSource for IndexedSource {
    fn is_seekable(&self) -> bool { self.seekable.load(Ordering::Relaxed) }
    fn byte_len(&self) -> Option<u64> { Some(self.real.remote.length) }
}

// Sparse temporary storage; never keep full audio payloads in RAM. A hole
// is not data. Only exact received byte intervals may be served or persisted.
struct CacheTarget {
    cache: crate::audio_cache::AudioCache,
    id: String,
    quality: oryva_core::player_state::AudioQuality,
    generation: u64,
}
struct RangeCache {
    file: tempfile::NamedTempFile,
    covered: Vec<(u64, u64)>, // sorted half-open intervals
    continuation: Option<Arc<Mutex<BlockResponse>>>,
    target: Option<CacheTarget>,
    fill_started: bool,
}
impl RangeCache {
    fn new() -> Option<Self> {
        Some(Self { file: tempfile::Builder::new().prefix("oryva-range-").tempfile().ok()?,
            covered: Vec::new(), continuation: None, target: None, fill_started: false })
    }
    fn read_at(&mut self, pos: u64, out: &mut [u8]) -> io::Result<usize> {
        let Some((_, end)) = self.covered.iter().find(|(start, end)| *start <= pos && pos < *end) else { return Ok(0); };
        let size = out.len().min((*end - pos) as usize);
        self.file.as_file_mut().seek(SeekFrom::Start(pos))?;
        self.file.as_file_mut().read_exact(&mut out[..size])?;
        Ok(size)
    }
    fn record(&mut self, start: u64, data: &[u8]) -> io::Result<()> {
        if data.is_empty() { return Ok(()); }
        if self.covered.len() >= 4096 { return Err(io::Error::other("Too many sparse audio ranges")); }
        self.file.as_file_mut().seek(SeekFrom::Start(start))?;
        self.file.as_file_mut().write_all(data)?;
        let mut a = start;
        let mut b = start + data.len() as u64;
        let first = self.covered.partition_point(|&(_, end)| end < a);
        let mut last = first;
        while last < self.covered.len() && self.covered[last].0 <= b {
            a = a.min(self.covered[last].0);
            b = b.max(self.covered[last].1);
            last += 1;
        }
        self.covered.splice(first..last, [(a, b)]);
        Ok(())
    }
    fn complete(&self, len: u64) -> bool { self.covered.as_slice() == [(0, len)] }
}
impl RemoteAudio {
    pub(crate) fn attach_cache(&self, cache: crate::audio_cache::AudioCache, id: &str,
        quality: oryva_core::player_state::AudioQuality, generation: u64) {
        if !cache.can_store(self.length, generation) { return; }
        if let Ok(mut slot) = self.cached.lock() && let Some(state) = slot.as_mut() {
            state.target = Some(CacheTarget { cache, id: id.into(), quality, generation });
            self.commit_if_complete(state);
        }
    }
    // Keep the sparse file accessible during network I/O. A seek normally
    // uses a range; if ranges are unavailable we can still consume an already
    // open body up to the requested position, without a second HTTP request.
    fn cached_read(&self, pos: u64, out: &mut [u8], cancelled: &AtomicBool) -> usize {
        let pending = {
            let Ok(mut slot) = self.cached.lock() else { return 0; };
            let Some(state) = slot.as_mut() else { return 0; };
            match state.read_at(pos, out) {
                Ok(0) => {}
                Ok(n) => return n,
                Err(_) => { *slot = None; return 0; }
            }
            let Some(pending) = &state.continuation else { return 0; };
            if state.covered.first() != Some(&(0, pos)) && !matches!(self.mode, RangeMode::Whole)
                && self.refusal.get() != Some(&403) { return 0; }
            pending.clone()
        };
        let Ok(mut block) = pending.lock() else { return 0; };
        // The other reader may have just recorded this interval.
        if cancelled.load(Ordering::Relaxed) { return 0; }
        if pos < block.next || pos > block.end {
            return self.cached.lock().ok()
                .and_then(|mut slot| slot.as_mut()?.read_at(pos, out).ok()).unwrap_or(0);
        }
        if block.next < pos {
            let until = Instant::now() + MEDIA_IO_TIMEOUT;
            let mut gap = vec![0; 32 * 1024];
            while block.next < pos {
                if cancelled.load(Ordering::Relaxed) || Instant::now() >= until { return 0; }
                let size = gap.len().min((pos - block.next) as usize);
                if self.read_body(&mut block, &mut gap[..size]) == 0 { return 0; }
            }
        }
        self.read_body(&mut block, out)
    }
    fn read_body(&self, block: &mut BlockResponse, out: &mut [u8]) -> usize {
        let size = out.len().min((block.end - block.next + 1) as usize);
        let n = block.response.read(&mut out[..size]).unwrap_or(0);
        if n > 0 {
            self.record_bytes(block.next, &out[..n]);
            block.next += n as u64;
        }
        // An interrupted body leaves the first missing byte to the ordinary
        // range reader. Never publish an unreceived interval as cached.
        if n == 0 || block.next > block.end {
            block.next = block.end + 1;
            if let Ok(mut slot) = self.cached.lock() && let Some(cache) = slot.as_mut() {
                cache.continuation = None;
            }
        }
        n
    }
    fn record_bytes(&self, pos: u64, bytes: &[u8]) {
        let Ok(mut slot) = self.cached.lock() else { return; };
        let Some(state) = slot.as_mut() else { return; };
        if state.record(pos, bytes).is_err() { *slot = None; return; }
        self.commit_if_complete(state);
    }
    fn commit_if_complete(&self, state: &mut RangeCache) {
        if state.complete(self.length) {
            if let Some(target) = state.target.take() {
                let Ok(input) = state.file.reopen() else { return; };
                let len = self.length;
                // Copy and trim off the decoder thread. Generation checks
                // prevent clear/logout or limit changes from restoring data.
                let _ = std::thread::Builder::new().name("oryva-cache-commit".into()).spawn(move || {
                    if target.cache.put_complete_reader(&target.id, target.quality, input, len, target.generation).is_ok() {
                        crate::catalog::playback_debug(format_args!("stage=stream_cache_complete bytes={len}"));
                    }
                });
            }
        }
    }
    pub(crate) fn fill_in_background(&self, cancelled: Arc<AtomicBool>, seeking: Arc<AtomicBool>) {
        {
            let Ok(mut slot) = self.cached.lock() else { return; };
            let Some(state) = slot.as_mut() else { return; };
            if state.fill_started || state.complete(self.length) { return; }
            if CACHE_FILL_ACTIVE.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_err() { return; }
            state.fill_started = true;
        }
        let remote = self.independent_reader();
        let spawned = std::thread::Builder::new().name("oryva-cache-fill".into()).spawn(move || {
            struct Release;
            impl Drop for Release {
                fn drop(&mut self) { CACHE_FILL_ACTIVE.store(false, Ordering::Release); }
            }
            let _release = Release;
            // First PCM is already playing. Fetch the bytes immediately after
            // the probe before the decoder runs out of its startup prefix.
            let mut reader = remote.open(cancelled.clone());
            // Larger read-ahead ranges amortize high RTT without allocating
            // a whole range in memory. Foreground reads remain small.
            let mut buffer = [0u8; 32 * 1024];
            while !cancelled.load(Ordering::Relaxed) {
                if seeking.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(30));
                    continue;
                }
                let missing = {
                    let Ok(slot) = remote.cached.lock() else { return; };
                    let Some(state) = slot.as_ref() else { return; };
                    let prefix = state.covered.first().filter(|(start, _)| *start == 0)
                        .map_or(0, |&(_, end)| end);
                    // Without persistent caching, warm only one temporary block.
                    if let Some(target) = &state.target {
                        if !target.cache.can_store(remote.length, target.generation) { return; }
                        reader.block_bytes = CACHE_FILL_BLOCK;
                    } else if prefix >= STARTUP_BYTES + BLOCK { return; }
                    prefix
                };
                if missing >= remote.length { return; }
                if reader.pos != missing && reader.seek(SeekFrom::Start(missing)).is_err() { return; }
                match reader.read(&mut buffer) {
                    Ok(n) if n > 0 => {},
                    _ => return,
                }
            }
        });
        if spawned.is_err() { CACHE_FILL_ACTIVE.store(false, Ordering::Release); }
    }
}

struct BlockResponse {
    response: Box<dyn Read + Send>,
    end: u64,
    next: u64,
}

// reqwest's timeout also runs while the decoder is playing buffered samples.
// A 256 KiB range at 128 kbps lasts ~16 s, well past ATTEMPT_TIMEOUT. Drain
// just the current validated foreground response independently of that clock.
// Cache fill already reads continuously and does not need another worker.
fn playback_body(mut response: Response, length: u64) -> io::Result<Box<dyn Read + Send>> {
    if length > BLOCK {
        return Ok(Box::new(response));
    }
    const CHUNK: usize = 16 * 1024;
    let (tx, rx) = std::sync::mpsc::sync_channel((BLOCK as usize / CHUNK) + 1);
    std::thread::Builder::new().name("oryva-range-body".into()).spawn(move || {
        let mut left = length as usize;
        while left > 0 {
            let mut chunk = Vec::with_capacity(CHUNK.min(left));
            let result = response.by_ref().take(CHUNK.min(left) as u64).read_to_end(&mut chunk);
            if chunk.is_empty() { break; }
            left -= chunk.len();
            // Preserve a partial final read. The existing range retry starts
            // at the first unread byte. Dropping the reader cancels delivery.
            if tx.send(chunk).is_err() || result.is_err() { break; }
        }
    })?;
    Ok(Box::new(PlaybackBody { rx, current: io::Cursor::new(Vec::new()) }))
}

struct PlaybackBody {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    current: io::Cursor<Vec<u8>>,
}

impl Read for PlaybackBody {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() { return Ok(0); }
        if self.current.position() == self.current.get_ref().len() as u64 {
            let Ok(chunk) = self.rx.recv() else { return Ok(0); };
            self.current = io::Cursor::new(chunk);
        }
        self.current.read(out)
    }
}

pub(crate) struct RangeSource {
    remote: RemoteAudio,
    pos: u64,
    // Blocking reqwest's response need only be Send; the mutex also fulfills
    // Symphonia's MediaSource Sync contract without sharing read cursors.
    active: Mutex<Option<BlockResponse>>,
    cancelled: Arc<AtomicBool>,
    seekable: Arc<AtomicBool>,
    block_bytes: u64,
}

impl Read for RangeSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Relaxed) { return Err(io::Error::other("Audio stream cancelled")); }
        if out.is_empty() || self.pos >= self.remote.length { return Ok(0); }
        let active = self.active.get_mut().map_err(|_| io::Error::other("Remote audio reader unavailable"))?;
        if active.as_ref().is_some_and(|block| self.pos > block.end || self.pos != block.next) { *active = None; }
        // A response can expire during playback or pause. Reopen at the first
        // unread byte; share one retry budget across headers and body.
        let mut retries = 0;
        let deadline = Instant::now() + READ_TIMEOUT;
        loop {
            if retries > 0 {
                std::thread::sleep(Duration::from_millis(100 * retries));
                if self.cancelled.load(Ordering::Relaxed) { return Err(io::Error::other("Audio stream cancelled")); }
            }
            // Read-ahead may have filled the hole while a request stalled.
            let cached = self.remote.cached_read(self.pos, out, &self.cancelled);
            if self.cancelled.load(Ordering::Relaxed) { return Err(io::Error::other("Audio stream cancelled")); }
            if cached > 0 {
                self.pos += cached as u64;
                return Ok(cached);
            }
            if active.is_none() {
                if let Some(&code) = self.remote.refusal.get() {
                    self.remote.denied_read.store(true, Ordering::Relaxed);
                    return Err(io::Error::other(RangeError::Http(code).message()));
                }
                if SystemTime::now().duration_since(UNIX_EPOCH)
                    .is_ok_and(|now| expired_url(&self.remote.url, now.as_secs())) {
                    self.remote.expired_read.store(true, Ordering::Relaxed);
                    return Err(io::Error::other("Progressive audio URL expired"));
                }
                let end = (self.pos + self.block_bytes - 1).min(self.remote.length - 1);
                let started = Instant::now();
                let remaining = deadline.saturating_duration_since(started);
                if remaining.is_zero() {
                    self.remote.transfer_failed.store(true, Ordering::Relaxed);
                    return Err(io::Error::other(RangeError::Timeout.message()));
                }
                let response = match range_request(&self.remote.client, &self.remote.url, self.remote.user_agent,
                    self.remote.mode, self.pos, end, remaining.min(ATTEMPT_TIMEOUT)) {
                    Ok(response) => response,
                    Err(error @ (RangeError::Network | RangeError::Timeout | RangeError::Http(408 | 500 | 502..=504))) => {
                        if retries < 2 { retries += 1; continue; }
                        self.remote.transfer_failed.store(true, Ordering::Relaxed);
                        return Err(io::Error::other(error.message()));
                    }
                    Err(RangeError::Http(403)) if SystemTime::now().duration_since(UNIX_EPOCH)
                        .is_ok_and(|now| expired_url(&self.remote.url, now.as_secs())) => {
                        // The signed deadline may have passed in flight.
                        self.remote.expired_read.store(true, Ordering::Relaxed);
                        return Err(io::Error::other("Progressive audio URL expired"));
                    }
                    Err(RangeError::Http(code @ (401 | 403 | 407 | 429 | 451))) => {
                        let _ = self.remote.refusal.set(code);
                        // Recheck the cache and any accepted body once. The
                        // latched refusal prevents any further HTTP attempt.
                        retries = 0;
                        continue;
                    }
                    Err(error) => return Err(io::Error::other(error.message())),
                };
                if valid_range(&response, self.pos, end, Some(self.remote.length), self.remote.mode).is_none() {
                    if matches!(self.remote.mode, RangeMode::Whole) {
                        self.remote.transfer_failed.store(true, Ordering::Relaxed);
                    }
                    return Err(io::Error::other("Remote audio response returned an invalid range"));
                }
                crate::catalog::playback_debug(format_args!("stage=stream_range start={} end={end} retries={retries} elapsed_ms={}", self.pos, started.elapsed().as_millis()));
                let response = if self.block_bytes == BLOCK {
                    playback_body(response, end - self.pos + 1)?
                } else {
                    Box::new(response)
                };
                *active = Some(BlockResponse { response, end, next: self.pos });
            }
            let block = active.as_mut().expect("range just opened");
            let size = out.len().min((block.end - self.pos + 1) as usize);
            if let Ok(read @ 1..) = block.response.read(&mut out[..size]) {
                if self.cancelled.load(Ordering::Relaxed) { return Err(io::Error::other("Audio stream cancelled")); }
                self.remote.record_bytes(self.pos, &out[..read]);
                self.pos += read as u64;
                block.next = self.pos;
                return Ok(read);
            }
            *active = None;
            if self.cancelled.load(Ordering::Relaxed) { return Err(io::Error::other("Audio stream cancelled")); }
            if retries == 2 {
                self.remote.transfer_failed.store(true, Ordering::Relaxed);
                return Err(io::Error::other("Remote audio range transfer failed"));
            }
            retries += 1;
        }
    }
}

impl Seek for RangeSource {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let next = match target {
            SeekFrom::Start(pos) => i128::from(pos),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.remote.length) + i128::from(delta),
        };
        let next = u64::try_from(next).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid remote audio seek"))?;
        if next != self.pos {
            *self.active.get_mut().map_err(|_| io::Error::other("Remote audio reader unavailable"))? = None;
            self.pos = next;
        }
        Ok(self.pos)
    }
}

impl MediaSource for RangeSource {
    fn is_seekable(&self) -> bool { self.seekable.load(Ordering::Relaxed) }
    fn byte_len(&self) -> Option<u64> { Some(self.remote.length) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{io::{BufRead, BufReader, Write}, net::TcpListener, thread};

    #[test]
    fn progressive_expiry_requires_an_unambiguous_absolute_provider_deadline() {
        let expired = |url: &str| expired_url(&Url::parse(url).unwrap(), 1_800_000_000);
        assert!(expired("https://a.googlevideo.com/v?expire=1800000000"));
        assert!(expired("https://a.sndcdn.com/v?Expires=1700000000"));
        assert!(!expired("https://a.googlevideo.com/v?expire=1800000001"));
        assert!(!expired("https://a.googlevideo.com/v?expire=3600"));
        assert!(!expired("https://a.googlevideo.com/v?expire=1700000000&expire=1900000000"));
        assert!(!expired("https://other.invalid/v?expire=1700000000"));
    }

    // Model an already probed stream so demuxer tests can exercise a
    // refusal observed by read-ahead without opening a network connection.
    pub(crate) fn cached_prefix(prefix: &[u8], length: u64, refusal: Option<u16>) -> RemoteAudio {
        let mut cache = RangeCache::new().unwrap();
        cache.record(0, prefix).unwrap();
        let refused = OnceLock::new();
        if let Some(code) = refusal { refused.set(code).unwrap(); }
        RemoteAudio {
            client: Client::new(), url: Url::parse("https://fixture.googlevideo.com/v?expire=1600000000").unwrap(),
            user_agent: "Oryva test", length, mode: RangeMode::Header,
            cached: Arc::new(Mutex::new(Some(cache))), mp4_index: Default::default(),
            refusal: Arc::new(refused), expired_read: Default::default(), denied_read: Default::default(),
            transfer_failed: Default::default(),
        }
    }

    #[test]
    fn expired_read_serves_cached_bytes_and_refusals_override_refresh() {
        let remote = cached_prefix(b"ab", 12, None);
        let mut reader = remote.open(Default::default());
        let mut bytes = [0; 2];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ab");
        assert!(!remote.expired_read());
        assert!(reader.read(&mut bytes).is_err());
        assert!(remote.expired_read());
        let other = remote.independent_reader();
        assert!(!other.expired_read());
        other.refusal.set(403).unwrap();
        assert!(!remote.expired_read());
        assert!(!remote.terminal_read());
        assert!(!remote.refresh_after_read(1000));
        assert!(reader.read(&mut bytes).unwrap_err().to_string().contains("HTTP 403"));
        assert!(remote.terminal_read());
        assert!(!remote.refresh_after_read(0));
        assert!(remote.refresh_after_read(1000));
        assert!(!other.refresh_after_read(1000));
    }

    #[test]
    fn sparse_cache_only_returns_received_bytes_and_merges_holes() {
        let mut cache = RangeCache::new().unwrap();
        cache.record(4, b"efgh").unwrap();
        let mut out = [0; 8];
        assert_eq!(cache.read_at(0, &mut out).unwrap(), 0);
        assert_eq!(cache.read_at(4, &mut out).unwrap(), 4);
        assert_eq!(&out[..4], b"efgh");
        assert!(!cache.complete(8));
        cache.record(0, b"abcd").unwrap();
        assert!(cache.complete(8));
        assert_eq!(cache.read_at(0, &mut out).unwrap(), 8);
        assert_eq!(&out, b"abcdefgh");
    }

    #[test]
    fn sidx_rejects_hierarchical_and_invalid_ranges() {
        let mut bytes = vec![0u8; 36];
        bytes[8..12].copy_from_slice(&1000u32.to_be_bytes());
        bytes[22..24].copy_from_slice(&1u16.to_be_bytes());
        bytes[24..28].copy_from_slice(&200u32.to_be_bytes());
        bytes[28..32].copy_from_slice(&1000u32.to_be_bytes());
        let index = parse_sidx(&bytes, 128, 328, vec![0; 64]).unwrap();
        assert_eq!(index.segment_at(999).unwrap().0.offset, 128);
        assert!(index.segment_at(1000).is_none());
        assert!(parse_sidx(&bytes, 128, 327, vec![0; 64]).is_none());
        bytes[24] |= 0x80;
        assert!(parse_sidx(&bytes, 128, 328, vec![0; 64]).is_none());
    }

    #[test]
    fn slow_decoder_keeps_the_entire_range_after_http_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/paced", listener.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            for line in BufReader::new(&socket).lines() {
                if line.unwrap().is_empty() { break; }
            }
            write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{BLOCK}\r\nContent-Length: {BLOCK}\r\nConnection: close\r\n\r\n", BLOCK - 1).unwrap();
            socket.write_all(&vec![42; BLOCK as usize]).unwrap();
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let response = range_request(&client, &url, "test", RangeMode::Header, 0,
            BLOCK - 1, Duration::from_secs(2)).map_err(|e| e.message()).unwrap();
        let mut body = playback_body(response, BLOCK).unwrap();
        let mut first = [0; 1];
        body.read_exact(&mut first).unwrap();
        server.join().unwrap();
        thread::sleep(Duration::from_millis(2100));
        let mut data = first.to_vec();
        body.read_to_end(&mut data).unwrap();
        assert_eq!(data, vec![42; BLOCK as usize]);
    }

    #[test]
    fn interrupted_range_resumes_after_gateway_failure_but_stops_on_rate_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for (start, status) in [(4, 206), (7, 503), (7, 206), (1, 429)] {
                let (mut socket, _) = listener.accept().unwrap();
                let headers = BufReader::new(&socket).lines().map(Result::unwrap)
                    .take_while(|line| !line.is_empty()).collect::<Vec<_>>().join("\n");
                assert!(headers.to_ascii_lowercase().contains(&format!("range: bytes={start}-11")));
                if status == 206 {
                    write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-11/12\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", 12 - start).unwrap();
                    socket.write_all(if start == 4 { b"efg" } else { b"hijkl" }).unwrap();
                } else {
                    write!(socket, "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
            }
        });
        let remote = RemoteAudio {
            client: Client::new(), url: Url::parse(&format!("http://{address}/fixture")).unwrap(),
            user_agent: "Oryva test", length: 12, mode: RangeMode::Header,
            refusal: Default::default(), expired_read: Default::default(), denied_read: Default::default(),
            transfer_failed: Default::default(),
            cached: Arc::new(Mutex::new(None)), mp4_index: Arc::new(Mutex::new(None)),
        };
        let mut reader = remote.open(Arc::new(AtomicBool::new(false)));
        reader.seek(SeekFrom::Start(4)).unwrap();
        let mut bytes = [0; 8];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"efghijkl");
        reader.seek(SeekFrom::Start(1)).unwrap();
        assert!(reader.read(&mut bytes).unwrap_err().to_string().contains("HTTP 429"));
        assert!(remote.rate_limited());
        assert!(!remote.independent_reader().rate_limited());
        assert!(!remote.refresh_after_read(1000));
        server.join().unwrap();
    }

    #[test]
    fn temporary_read_ahead_starts_exactly_at_end_of_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/warm", listener.local_addr().unwrap())).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let request = BufReader::new(&socket).lines().map(Result::unwrap)
                .take_while(|line| !line.is_empty()).collect::<Vec<_>>().join("\n");
            tx.send(request.to_ascii_lowercase()).unwrap();
            write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 65536-65538/65539\r\nContent-Length: 3\r\nConnection: close\r\n\r\nend").unwrap();
        });
        let mut cache = RangeCache::new().unwrap();
        cache.record(0, &vec![0; STARTUP_BYTES as usize]).unwrap();
        let remote = RemoteAudio {
            client: Client::builder().no_proxy().build().unwrap(), url,
            user_agent: "Oryva test", length: STARTUP_BYTES + 3, mode: RangeMode::Header,
            cached: Arc::new(Mutex::new(Some(cache))), mp4_index: Default::default(),
            refusal: Default::default(), expired_read: Default::default(), denied_read: Default::default(),
            transfer_failed: Default::default(),
        };
        remote.fill_in_background(Default::default(), Default::default());
        assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap().contains("range: bytes=65536-65538"));
        server.join().unwrap();
    }

    #[test]
    fn exhausted_transient_ranges_refresh_only_the_failing_reader() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/interrupted", listener.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() { break; }
                }
                write!(socket, "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let remote = RemoteAudio {
            client: Client::builder().no_proxy().build().unwrap(), url,
            user_agent: "Oryva test", length: 6, mode: RangeMode::Header,
            cached: Default::default(), mp4_index: Default::default(),
            refusal: Default::default(), expired_read: Default::default(), denied_read: Default::default(),
            transfer_failed: Default::default(),
        };
        let other = remote.independent_reader();
        assert!(remote.open(Default::default()).read(&mut [0; 6]).is_err());
        server.join().unwrap();
        assert!(remote.refresh_after_read(1000));
        assert!(!other.refresh_after_read(1000));
        remote.refusal.set(429).unwrap();
        assert!(!remote.refresh_after_read(1000));
    }

    #[test]
    fn stalled_headers_leave_time_for_a_second_request_at_the_same_position() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/stall", listener.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            let mut stalled = None;
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let headers = BufReader::new(&socket).lines().map(Result::unwrap)
                    .take_while(|line| !line.is_empty()).collect::<Vec<_>>().join("\n");
                assert!(headers.to_ascii_lowercase().contains("range: bytes=3-5"));
                if attempt == 0 { stalled = Some(socket); continue; }
                write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\nConnection: close\r\n\r\ndef").unwrap();
            }
            drop(stalled);
        });
        let remote = RemoteAudio {
            client: Client::builder().no_proxy().build().unwrap(), url,
            user_agent: "Oryva test", length: 6, mode: RangeMode::Header,
            cached: Default::default(), mp4_index: Default::default(),
            refusal: Default::default(), expired_read: Default::default(), denied_read: Default::default(),
            transfer_failed: Default::default(),
        };
        let mut reader = remote.open(Default::default());
        reader.seek(SeekFrom::Start(3)).unwrap();
        let mut bytes = [0; 3];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"def");
        server.join().unwrap();
    }

    #[test]
    fn youtube_readers_share_the_initial_response_across_the_probe_boundary() {
        for partial in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = Url::parse(&format!("http://{}/once", listener.local_addr().unwrap())).unwrap();
            let bytes: Vec<u8> = (0..STARTUP_BYTES + BLOCK + 333).map(|i| (i % 251) as u8).collect();
            let served = bytes.clone();
            let (send, play) = std::sync::mpsc::channel();
            let server = thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                drop(listener); // No second request can succeed.
                let headers = BufReader::new(&socket).lines().map(Result::unwrap)
                    .take_while(|line| !line.is_empty()).collect::<Vec<_>>();
                assert!(headers.iter().any(|line| line.eq_ignore_ascii_case("range: bytes=0-")));
                let len = served.len();
                if partial {
                    write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{len}\r\n", len - 1).unwrap();
                } else {
                    write!(socket, "HTTP/1.1 200 OK\r\n").unwrap();
                }
                write!(socket, "Content-Type: audio/mp4\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n").unwrap();
                socket.write_all(&served[..STARTUP_BYTES as usize]).unwrap();
                play.recv_timeout(Duration::from_secs(3)).expect("probe waited for the whole file");
                socket.write_all(&served[STARTUP_BYTES as usize..]).unwrap();
            });
            let remote = RemoteAudio::probe_youtube(Client::builder().no_proxy().build().unwrap(),
                url, "test", Some(bytes.len() as u64), &AtomicBool::new(false), MEDIA_IO_TIMEOUT).unwrap();
            let mut reader = remote.open(Default::default());
            let mut data = vec![0; STARTUP_BYTES as usize];
            reader.read_exact(&mut data).unwrap();
            assert_eq!(data, &bytes[..STARTUP_BYTES as usize]);
            let mut parallel = remote.independent_reader().open(Default::default());
            parallel.seek(SeekFrom::Start(STARTUP_BYTES)).unwrap();
            let other = thread::spawn(move || {
                let mut tail = Vec::new();
                parallel.read_to_end(&mut tail).unwrap();
                tail
            });
            send.send(()).unwrap();
            reader.read_to_end(&mut data).unwrap();
            assert_eq!(data, bytes);
            assert_eq!(other.join().unwrap(), &bytes[STARTUP_BYTES as usize..]);
            assert!(remote.cached.lock().unwrap().as_ref().unwrap().complete(remote.len()));
            server.join().unwrap();
        }
    }

    #[test]
    fn seek_uses_the_open_body_when_the_server_ignores_or_refuses_ranges() {
        for partial in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = Url::parse(&format!("http://{}/seek", listener.local_addr().unwrap())).unwrap();
            let bytes: Vec<_> = (0..160_000).map(|i| (i % 251) as u8).collect();
            let served = bytes.clone();
            let server = thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() { break; }
                }
                if partial {
                    write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-159999/160000\r\n").unwrap();
                } else {
                    write!(socket, "HTTP/1.1 200 OK\r\n").unwrap();
                }
                write!(socket, "Content-Length: 160000\r\nConnection: close\r\n\r\n").unwrap();
                socket.write_all(&served[..65_536]).unwrap();
                if partial {
                    let (mut denied, _) = listener.accept().unwrap();
                    let headers = BufReader::new(&denied).lines().map(Result::unwrap)
                        .take_while(|line| !line.is_empty()).collect::<Vec<_>>();
                    assert!(headers.iter().any(|line| line.eq_ignore_ascii_case("range: bytes=120000-159999")));
                    write!(denied, "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
                drop(listener);
                socket.write_all(&served[65_536..]).unwrap();
            });
            let timeout = Duration::from_secs(1);
            let client = Client::builder().no_proxy().timeout(timeout).build().unwrap();
            let remote = RemoteAudio::probe_youtube(client, url, "test", Some(160_000),
                &AtomicBool::new(false), timeout).unwrap();
            // Prefetch may precede the decoder by much more than its I/O budget.
            if partial { thread::sleep(timeout + Duration::from_millis(50)); }
            let mut reader = remote.open(Default::default());
            reader.seek(SeekFrom::Start(120_000)).unwrap();
            let mut tail = Vec::new();
            reader.read_to_end(&mut tail).unwrap();
            assert_eq!(tail, &bytes[120_000..]);
            assert!(!remote.refresh_after_read(500));
            assert!(!remote.terminal_read());
            reader.seek(SeekFrom::Start(0)).unwrap();
            let mut replay = Vec::new();
            reader.read_to_end(&mut replay).unwrap();
            assert_eq!(replay, bytes);
            server.join().unwrap();
        }
    }

    #[test]
    fn interrupted_youtube_response_resumes_at_first_missing_byte_and_latches_refusal() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/broken", listener.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let headers = BufReader::new(&socket).lines().map(Result::unwrap)
                    .take_while(|line| !line.is_empty()).collect::<Vec<_>>();
                if attempt == 0 {
                    write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-69999/70000\r\nContent-Length: 70000\r\nConnection: close\r\n\r\n").unwrap();
                    socket.write_all(&vec![42; 66000]).unwrap();
                } else {
                    assert!(headers.iter().any(|line| line.eq_ignore_ascii_case("range: bytes=66000-69999")));
                    write!(socket, "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
            }
        });
        let remote = RemoteAudio::probe_youtube(Client::builder().no_proxy().build().unwrap(),
            url.clone(), "test", None, &AtomicBool::new(false), MEDIA_IO_TIMEOUT).unwrap();
        let mut reader = remote.open(Default::default());
        let mut data = Vec::new();
        assert!(reader.read_to_end(&mut data).unwrap_err().to_string().contains("HTTP 403"));
        assert_eq!(data, vec![42; 66000]);
        assert_eq!(remote.refused_url(), Some(&url));
        assert!(remote.refresh_after_read(100));
        assert!(!remote.refresh_after_read(0));
        assert!(reader.read(&mut [0]).unwrap_err().to_string().contains("HTTP 403"));
        assert!(!remote.cached.lock().unwrap().as_ref().unwrap().complete(remote.len()));
        server.join().unwrap();
    }

    #[test]
    fn youtube_open_rejects_mismatched_metadata_and_never_retries_refusals() {
        for (status, range, hint) in [
            (200, "", 7),
            (200, "Content-Range: bytes 0-5/6\r\n", 6),
            (206, "Content-Range: bytes 1-6/7\r\n", 7),
            (206, "Content-Range: bytes 0-6/7\r\n", 7),
            (206, "Content-Range: bytes 0-5/67108865\r\n", 6),
            (403, "", 6), (429, "", 6),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = Url::parse(&format!("http://{}/invalid", listener.local_addr().unwrap())).unwrap();
            let server = thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() { break; }
                }
                write!(socket, "HTTP/1.1 {status} Test\r\n{range}Content-Length: 6\r\nConnection: close\r\n\r\nID3abc").unwrap();
            });
            let error = RemoteAudio::probe_youtube(Client::builder().no_proxy().build().unwrap(),
                url, "test", Some(hint), &AtomicBool::new(false), MEDIA_IO_TIMEOUT).err().unwrap();
            if status >= 400 { assert_eq!(error, format!("Remote audio range: HTTP {status}")); }
            else { assert!(error.contains("verified byte ranges")); }
            server.join().unwrap();
        }
    }

    #[test]
    fn unknown_length_mp3_reuses_clipped_prefix() {
        short_mp3_from_one_request(None, 65535);
    }

    #[test]
    fn known_short_audio_survives_disconnect_after_probe() {
        short_mp3_from_one_request(Some(6), 5);
    }

    fn short_mp3_from_one_request(hint: Option<u64>, end: u64) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/mp3", listener.local_addr().unwrap())).unwrap();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let headers = BufReader::new(&socket).lines().map(Result::unwrap)
                .take_while(|line| !line.is_empty()).collect::<Vec<_>>().join("\n");
            let range = format!("range: bytes=0-{end}");
            assert!(headers.lines().any(|line| line.eq_ignore_ascii_case(&range)));
            write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-5/6\r\nContent-Length: 6\r\nConnection: close\r\n\r\nID3abc").unwrap();
        });
        let remote = RemoteAudio::probe(Client::builder().no_proxy().build().unwrap(), url,
            "Oryva test", hint, &AtomicBool::new(false)).unwrap();
        server.join().unwrap();
        let mut data = Vec::new();
        remote.open(Default::default()).read_to_end(&mut data).unwrap();
        assert_eq!(data, b"ID3abc");
    }

    #[test]
    fn progressive_range_reads_and_seeks_without_staging_the_file() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let data: Vec<u8> = (0..(BLOCK as usize * 3)).map(|i| (i % 251) as u8).collect();
        let served = data.clone();
        let server = thread::spawn(move || {
            // The first validated range is reused by the decoder; only a
            // later uncached seek should require a second request.
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                socket.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&socket);
                let mut interval = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                    if let Some(range) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (start, end) = range.trim().split_once('-').unwrap();
                        interval = Some((start.parse::<usize>().unwrap(), end.parse::<usize>().unwrap()));
                    }
                }
                drop(reader);
                let (start, end) = interval.unwrap();
                if start == 0 { assert_eq!(end + 1, STARTUP_BYTES as usize); }
                write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nContent-Type: audio/mp4\r\nConnection: close\r\n\r\n", served.len(), end - start + 1).unwrap();
                assert!(end - start + 1 <= BLOCK as usize);
                let _ = socket.write_all(&served[start..=end]);
            }
        });
        let remote = RemoteAudio::probe(Client::new(), Url::parse(&format!("http://{address}/fixture")).unwrap(),
            "Oryva test", Some(data.len() as u64), &AtomicBool::new(false)).unwrap();
        let seekable = Arc::new(AtomicBool::new(false));
        let mut reader = remote.open_with_seekability(Arc::new(AtomicBool::new(false)), seekable.clone());
        assert!(!reader.is_seekable());
        seekable.store(true, Ordering::Relaxed);
        assert!(reader.is_seekable());
        assert_eq!(reader.byte_len(), Some(data.len() as u64));
        let mut sample = [0u8; 16];
        reader.read_exact(&mut sample).unwrap();
        assert_eq!(&sample, &data[..16]);
        let seek = BLOCK as usize * 2 + 37;
        reader.seek(SeekFrom::Start(seek as u64)).unwrap();
        reader.read_exact(&mut sample).unwrap();
        assert_eq!(&sample, &data[seek..seek+16]);
        reader.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(reader.read(&mut sample).unwrap(), 0);
        server.join().unwrap();
    }
}
