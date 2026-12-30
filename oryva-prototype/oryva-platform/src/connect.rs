//! Oryva Connect manual and account channels. Only ciphertext and a derived topic
//! reach the relay. The pairing secret lives for the current session only.
use base64::{Engine, engine::general_purpose::STANDARD};
use rand::{RngCore, rngs::OsRng};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
// Electron MAX_SEALED = 3600 base64 characters, including IV and GCM tag.
const MAX_PLAINTEXT: usize = 3600 / 4 * 3 - 12 - 16;
pub const MAX_QUEUE: usize = 50;
const MAX_BODY: usize = 8 * 1024 * 1024;
const PART: usize = 1800;
const MAX_PARTS: usize = MAX_BODY / PART + 8;

// Keep the relay envelope unchanged. Compress before splitting so common
// artwork URLs and repeated metadata don't consume a post per few songs.
fn frames(value: Value) -> Option<Vec<Value>> {
    let body = serde_json::to_vec(&value).ok()?;
    if body.len() <= MAX_PLAINTEXT { return Some(vec![value]); }
    if body.len() > MAX_BODY { return None; }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
    gzip.write_all(&body).ok()?;
    let data = gzip.finish().ok()?;
    let group = rand::random::<u64>();
    let count = data.len().div_ceil(PART);
    if count > MAX_PARTS { return None; }
    Some(data.chunks(PART).enumerate().map(|(i, bytes)| serde_json::json!({
        "t":"queue-part", "group":group, "i":i, "n":count, "data":STANDARD.encode(bytes)
    })).collect())
}

// Apply the same track limit to snapshots and explicit queue commands.
fn publication_frames(mut value: Value) -> Option<Vec<Value>> {
    if value["queue"].as_array().is_some_and(|q| q.len() > MAX_QUEUE)
        || value["action"]["queue"].as_array().is_some_and(|q| q.len() > MAX_QUEUE) {
        return None;
    }
    if value["t"] == "state" && value["legacy"] != true
        && let Some(tracks) = value["state"]["queue"].as_array_mut()
    {
        tracks.truncate(MAX_QUEUE);
        for track in tracks {
            if let Some(fields) = track.as_object_mut() { fields.remove("coverUrl"); }
        }
    }
    frames(value)
}

struct Parts {
    group: u64,
    started: Instant,
    chunks: Vec<Option<Vec<u8>>>,
    remaining: usize,
}

#[derive(Default)]
struct Inbox {
    recent: VecDeque<String>,
    pending: VecDeque<Parts>,
    deferred: VecDeque<(Instant, Value)>,
}

impl Inbox {
    // Keep reading presence while POST is cooling down. Never execute controls
    // on a one-way connection, or replay them outside the protocol's TTL.
    fn deliver(&mut self, message: Value, health: Health, output: &mpsc::SyncSender<Event>) -> bool {
        if health.accepts(&message) {
            return output.send(Event::Incoming(message)).is_ok();
        }
        self.deferred.push_back((Instant::now(), message));
        true
    }

    fn connected(&mut self, output: &mpsc::SyncSender<Event>) {
        for (at, message) in self.deferred.drain(..) {
            if at.elapsed() < Duration::from_secs(60) && output.send(Event::Incoming(message)).is_err() {
                break;
            }
        }
    }

    fn assemble(&mut self, frame: Value) -> Option<Value> {
        self.pending.retain(|p| p.started.elapsed() < Duration::from_secs(60));
        if frame["t"] != "queue-part" { return Some(frame); }
        let group = frame["group"].as_u64()?;
        let n = usize::try_from(frame["n"].as_u64()?).ok()?;
        let i = usize::try_from(frame["i"].as_u64()?).ok()?;
        if n > MAX_PARTS || i >= n { return None; }
        let bytes = STANDARD.decode(frame["data"].as_str()?).ok()?;
        if bytes.is_empty() || bytes.len() > PART { return None; }
        let pos = self.pending.iter().position(|p| p.group == group).unwrap_or_else(|| {
            if self.pending.len() >= 4 { self.pending.pop_front(); }
            self.pending.push_back(Parts { group, started: Instant::now(), chunks: vec![None; n], remaining: n });
            self.pending.len() - 1
        });
        let parts = &mut self.pending[pos];
        if parts.chunks.len() != n || parts.chunks[i].is_some() { return None; }
        parts.chunks[i] = Some(bytes);
        parts.remaining -= 1;
        if parts.remaining != 0 { return None; }
        let compressed: Vec<u8> = self.pending.remove(pos)?.chunks.into_iter().flatten().flatten().collect();
        let mut body = Vec::new();
        flate2::read::GzDecoder::new(compressed.as_slice()).take(MAX_BODY as u64 + 1)
            .read_to_end(&mut body).ok()?;
        if body.len() > MAX_BODY { return None; }
        let message: Value = serde_json::from_slice(&body).ok()?;
        matches!(message["t"].as_str(), Some("state" | "cmd" | "takeover")).then_some(message)
    }
}

/// Fit the complete envelope, including UTF-8 device names and sender metadata.
/// A state already carries the current track; a takeover must retain it.
pub fn fit_message(value: &mut Value) -> bool {
    while !serde_json::to_vec(value).is_ok_and(|body| body.len() <= MAX_PLAINTEXT) {
        let (queue, minimum) = match value["t"].as_str() {
            Some("state") => (value["state"]["queue"].as_array_mut(), 0),
            Some("takeover") if value["index"] == 0 => (value["queue"].as_array_mut(), 1),
            Some("cmd") if value["action"]["type"] == "load" && value["action"]["index"] == 0 => {
                (value["action"]["queue"].as_array_mut(), 1)
            }
            _ => return false,
        };
        let Some(queue) = queue.filter(|q| q.len() > minimum) else {
            return false;
        };
        queue.pop();
    }
    true
}

pub fn code(input: &str) -> Option<String> {
    let bytes = if input == "+" {
        let mut bytes = [0; 16];
        OsRng.try_fill_bytes(&mut bytes).ok()?;
        bytes.map(|b| ALPHABET[b as usize % 32]).to_vec()
    } else {
        input
            .to_ascii_uppercase()
            .bytes()
            .filter(u8::is_ascii_alphanumeric)
            .collect()
    };
    if bytes.len() != 16 || !bytes.iter().all(|c| ALPHABET.contains(c)) {
        return None;
    }
    Some(
        bytes
            .chunks(4)
            .map(|p| std::str::from_utf8(p).unwrap())
            .collect::<Vec<_>>()
            .join("-"),
    )
}

struct Keys {
    topic: String,
    key: LessSafeKey,
}

// Electron v1 protocol tag, fixed on the wire and in both key derivations.
// Changing it requires a coordinated protocol upgrade on every paired client.
const CONNECT_V1_TAG: &str = "\x6c\x61\x6e\x65";

impl Keys {
    fn new(code: &str) -> Self {
        Self::derive(&format!("{CONNECT_V1_TAG}-code:{code}"))
    }

    fn account(owner: &str) -> Option<Self> {
        let ("hyprr" | "liner", id) = owner.split_once(':')? else {
            return None;
        };
        // Electron uses user.id, not the backend-prefixed local storage key.
        if id.trim().is_empty() {
            return None;
        }
        Some(Self::derive(&format!("{CONNECT_V1_TAG}-account:{id}")))
    }

    fn derive(channel: &str) -> Self {
        let digest = |kind| Sha256::digest(format!("{CONNECT_V1_TAG}-connect-{kind}:{channel}"));
        let topic = format!("{CONNECT_V1_TAG}_{:.40}", format!("{:x}", digest("topic")));
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &digest("key")).unwrap());
        Self { topic, key }
    }

    fn seal(&self, value: &Value) -> Option<String> {
        let mut iv = [0u8; 12];
        OsRng.try_fill_bytes(&mut iv).ok()?;
        let mut body = serde_json::to_vec(value).ok()?;
        if body.len() > MAX_PLAINTEXT {
            return None;
        }
        self.key
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(iv), Aad::empty(), &mut body)
            .ok()?;
        Some(STANDARD.encode([iv.as_slice(), &body].concat()))
    }

    fn open(&self, text: &str) -> Option<Value> {
        if text.len() > 4096 {
            return None;
        }
        let mut bytes = STANDARD.decode(text.trim()).ok()?;
        let (iv, body) = bytes.split_at_mut_checked(12)?;
        let nonce = Nonce::try_assume_unique_for_key(iv).ok()?;
        let data = self.key.open_in_place(nonce, Aad::empty(), body).ok()?;
        serde_json::from_slice(data).ok()
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Each concurrent instance leases a separate stable slot. OS locks are
/// released on crash; neither the filename nor the wire id contains the owner.
pub struct Identity {
    pub id: String,
    _lease: File,
}

impl Identity {
    pub fn acquire(profile: &Path, owner: Option<&str>) -> io::Result<Self> {
        let dir = profile.join("connect-devices");
        fs::create_dir_all(&dir)?;
        let scope = Sha256::digest(owner.unwrap_or("guest").as_bytes());
        for slot in 0..32 {
            let mut file = File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join(format!("{scope:x}-{slot}")))?;
            match file.try_lock() {
                Ok(()) => (),
                Err(std::fs::TryLockError::WouldBlock) => continue,
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
            let mut bytes = [0; 16];
            if file.metadata()?.len() == 16 {
                file.read_exact(&mut bytes)?;
            } else {
                OsRng
                    .try_fill_bytes(&mut bytes)
                    .map_err(|_| io::ErrorKind::Other)?;
                file.set_len(0)?;
                file.write_all(&bytes)?;
                file.sync_data()?;
            }
            return Ok(Self {
                id: format!("native-{:032x}", u128::from_be_bytes(bytes)),
                _lease: file,
            });
        }
        Err(io::ErrorKind::WouldBlock.into())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Health {
    #[default]
    Connecting,
    Connected,
    Offline,
    RateLimited,
}

impl Health {
    /// A valid subscription can still deliver snapshots during a publish
    /// cooldown. Commands and transfers require a bidirectional connection.
    pub fn accepts(self, frame: &Value) -> bool {
        self == Self::Connected || matches!(frame["t"].as_str(), Some("state" | "hello" | "bye"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum ResultCode {
    #[default]
    Pending,
    Ok,
    Timeout,
    Network,
    Http(u16),
    InvalidResponse,
}

#[derive(Default)]
struct Statuses([[ResultCode; 2]; 2]);

impl Statuses {
    fn health(&self) -> Health {
        if self.0.contains(&[ResultCode::Ok; 2]) {
            Health::Connected
        } else if self.0.iter().flatten().any(|v| *v == ResultCode::Http(429)) {
            Health::RateLimited
        } else if self
            .0
            .iter()
            .flatten()
            .any(|v| !matches!(v, ResultCode::Pending | ResultCode::Ok))
        {
            Health::Offline
        } else {
            Health::Connecting
        }
    }
}

pub enum Event {
    Status(Health),
    Incoming(Value),
}

fn response(
    result: reqwest::Result<reqwest::Response>,
) -> Result<reqwest::Response, (ResultCode, Duration)> {
    let delay = Duration::from_secs(5);
    let response = result.map_err(|e| {
        (
            if e.is_timeout() {
                ResultCode::Timeout
            } else {
                ResultCode::Network
            },
            delay,
        )
    })?;
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let minimum = if status == 429 { 30 } else { 5 };
    let delay = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.parse::<u64>().ok().or_else(|| {
                let at = chrono::DateTime::parse_from_rfc2822(v).ok()?.timestamp();
                u64::try_from(at).ok()?.checked_sub(now() / 1000)
            })
        })
        .unwrap_or_default()
        .max(minimum);
    let delay = Duration::from_secs(delay);
    Err((ResultCode::Http(status), delay))
}

pub struct Link {
    pub fingerprint: String,
    pub send: mpsc::SyncSender<Value>,
    pub events: mpsc::Receiver<Event>,
    closed: Arc<AtomicBool>,
}

impl Link {
    pub fn fixture(size: usize) -> (Self, mpsc::Receiver<Value>) {
        let (send, input) = mpsc::sync_channel(size);
        let (_, events) = mpsc::sync_channel(1);
        (
            Self {
                fingerprint: String::new(),
                send,
                events,
                closed: Arc::default(),
            },
            input,
        )
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Background { Discovery, Heartbeat, Legacy, Queue, Delta, Theme }

#[derive(Clone)]
struct Publication {
    parts: Arc<[String]>,
    index: usize,
    bye: bool,
    background: Option<Background>,
    queued: Instant,
    closed: Arc<AtomicBool>,
}

impl Publication {
    fn new(value: Value, keys: &Keys, closed: Arc<AtomicBool>) -> Option<Self> {
        let bye = value["t"] == "bye";
        // Classify before fragmentation. A queue is one pending snapshot, not
        // hundreds of independent control messages on a throttled relay.
        let background = match value["t"].as_str() {
            Some("hello") if value["requestState"] != false => Some(Background::Discovery),
            Some("hello") => Some(Background::Heartbeat),
            Some("state") if value["legacy"] == true => Some(Background::Legacy),
            Some("state") if value["state"]["queue"].is_array() => Some(Background::Queue),
            Some("state") => Some(Background::Delta),
            Some("theme-settings") => Some(Background::Theme),
            _ => None,
        };
        let queued = Instant::now();
        let mut parts = Vec::new();
        for frame in publication_frames(value)? {
            if !bye && closed.load(Ordering::Acquire) { return None; }
            parts.push(keys.seal(&frame)?);
        }
        Some(Self { parts: parts.into(), index: 0, bye, background, queued, closed })
    }
}

#[derive(Default)]
struct Pending(VecDeque<Arc<Publication>>);

impl Pending {
    fn push(&mut self, message: Arc<Publication>) {
        if let Some(kind) = message.background {
            // A delta needs its base, and v1 peers still need the legacy frame.
            self.0.retain(|p| p.background != Some(kind)
                && !(kind == Background::Queue && p.background == Some(Background::Delta)));
        }
        self.0.push_back(message);
    }

    fn prune(&mut self) {
        self.0.retain(|p| {
            (p.bye || !p.closed.load(Ordering::Acquire))
                && p.queued.elapsed() < Duration::from_secs(60)
        });
    }
}

fn retry_delay(code: ResultCode, failures: u32, minimum: Duration) -> Duration {
    let seconds = if code == ResultCode::Http(429) {
        30 << failures.min(3)
    } else {
        (1u64 << failures.min(8)).min(120)
    };
    minimum.max(Duration::from_secs(seconds))
}

#[test]
fn repeated_quota_errors_back_off_without_shortening_retry_after() {
    let limited = ResultCode::Http(429);
    for (n, seconds) in [30, 60, 120, 240, 240].into_iter().enumerate() {
        assert_eq!(retry_delay(limited, n as u32, Duration::ZERO).as_secs(), seconds);
    }
    assert_eq!(retry_delay(limited, 1, Duration::from_secs(300)).as_secs(), 300);
    assert_eq!(retry_delay(ResultCode::Network, 2, Duration::from_secs(5)).as_secs(), 5);
}

fn backoff(code: ResultCode, failures: &mut u32, minimum: Duration) -> Instant {
    let delay = retry_delay(code, *failures, minimum);
    *failures = failures.saturating_add(1);
    let jitter = Duration::from_millis(rand::random::<u64>() % 1000);
    let now = Instant::now();
    now.checked_add(delay.saturating_add(jitter))
        .unwrap_or_else(|| now + Duration::from_secs(365 * 86400))
}

// A single successful retry does not mean the relay's quota has recovered.
#[derive(Default)]
struct PublishPace {
    last_limit: Option<Instant>,
    slow_until: Option<Instant>,
}

impl PublishPace {
    fn limited(&mut self, now: Instant) {
        let repeated = self.last_limit.replace(now).is_some_and(|last| now.duration_since(last) < Duration::from_secs(90));
        self.slow_until = Some(now + Duration::from_secs(if repeated { 180 } else { 90 }));
    }

    fn next(&self, now: Instant) -> Instant {
        if self.slow_until.is_some_and(|until| now < until) { now + Duration::from_secs(30) }
        else { now + Duration::from_secs(1) }
    }
}

#[test]
fn pending_replaces_whole_fragmented_snapshots_and_keeps_commands() {
    let keys = Keys::new("fixture");
    let message = |value| Arc::new(Publication::new(value, &keys, Arc::default()).unwrap());
    let queue: Vec<_> = (0..MAX_QUEUE).map(|i| serde_json::json!({"id":i,
        "title":(0..32).map(|j| format!("{:x}", (i+1)*(j+17))).collect::<String>()})).collect();
    let full = serde_json::json!({"t":"state","state":{"queue":queue}});
    let mut pending = Pending::default();
    let base = message(full.clone());
    assert!(base.parts.len() > 1);
    pending.push(base.clone());
    pending.push(message(serde_json::json!({"t":"cmd"})));
    for seq in 1..5 {
        pending.push(message(serde_json::json!({"t":"state","state":{"queueSeq":1,"seq":seq}})));
    }
    assert_eq!(pending.0.len(), 3);
    assert!(Arc::ptr_eq(&pending.0[0], &base));
    let new = message(full);
    pending.push(new.clone());
    assert_eq!(pending.0.len(), 2);
    assert!(pending.0[0].background.is_none());
    assert!(Arc::ptr_eq(&pending.0[1], &new));
}

#[test]
fn repeated_limits_space_out_background_updates_then_recover() {
    let mut pace = PublishPace::default();
    let start = Instant::now();
    pace.limited(start);
    assert_eq!(pace.next(start), start + Duration::from_secs(30));
    let retry = start + Duration::from_secs(32);
    pace.limited(retry);
    assert_eq!(pace.next(retry), retry + Duration::from_secs(30));
    let later = retry + Duration::from_secs(181);
    assert_eq!(pace.next(later), later + Duration::from_secs(1));
}

const RELAYS: [&str; 2] = ["https://ntfy.sh", "https://ntfy.envs.net"];

fn relay_worker(
    relay: &str,
    keys: Arc<Keys>,
    index: usize,
    mut input: tokio::sync::mpsc::Receiver<Arc<Publication>>,
    output: mpsc::SyncSender<Event>,
    online: Arc<Mutex<Statuses>>,
    seen: Arc<Mutex<Inbox>>,
) {
    let report = |direction: usize, code: ResultCode| {
        if let Ok(mut statuses) = online.lock() {
            let old = statuses.0[index][direction];
            if old == code {
                return;
            }
            let previous = statuses.health();
            statuses.0[index][direction] = code;
            let current = statuses.health();
            eprintln!(
                "connect time_ms={} relay={index} {}={code:?} channel={current:?}",
                now(),
                ["GET", "POST"][direction]
            );
            // A second relay recovering must not trigger another full queue broadcast.
            if previous != current {
                let _ = output.send(Event::Status(current));
                if current == Health::Connected && let Ok(mut inbox) = seen.lock() {
                    inbox.connected(&output);
                }
            }
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        report(0, ResultCode::Network);
        return;
    };
    let _guard = runtime.enter();
    let builder = reqwest::Client::builder();
    #[cfg(test)]
    let builder = builder.no_proxy();
    let Ok(client) = builder
        .connect_timeout(Duration::from_secs(6))
        .read_timeout(Duration::from_secs(70))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        report(0, ResultCode::Network);
        return;
    };
    let url = format!("{relay}/{}", keys.topic);
    // Both futures run on this relay's thread. A successful response in
    // either direction cannot shorten a cooldown imposed by the other.
    let limited = std::cell::Cell::new(Instant::now());
    let publish = async {
        let mut pending = Pending::default();
        let mut failures = 0;
        let mut pace = PublishPace::default();
        let mut next_presence = Instant::now();
        loop {
            pending.prune();
            let wait = limited.get().saturating_duration_since(Instant::now());
            if pending.0.is_empty() || !wait.is_zero() {
                tokio::select! {
                    item = input.recv(), if pending.0.len() < 32 => match item {
                        Some(p) => pending.push(p),
                        None => return,
                    },
                    _ = tokio::time::sleep(wait.min(Duration::from_secs(1))), if !pending.0.is_empty() => {}
                }
                continue;
            }
            // A POST can reach a fully connected peer even when our own GET
            // has failed. Keep actions queued until this relay can reply.
            // Discovery and presence must still be able to establish POST.
            let subscribed = online.lock().is_ok_and(|s| s.0[index][0] == ResultCode::Ok);
            let ready = pending.0.iter().position(|p| p.background.is_none() && (subscribed || p.bye))
                .or_else(|| pending.0.iter().position(|p| p.background.is_some() && Instant::now() >= next_presence));
            let Some(pos) = ready else {
                tokio::select! {
                    item = input.recv(), if pending.0.len() < 32 => match item {
                        Some(p) => pending.push(p),
                        None => return,
                    },
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
                continue;
            };
            let mut message = pending.0.remove(pos).unwrap();
            let result = client
                .post(&url)
                .timeout(Duration::from_secs(6))
                .body(message.parts[message.index].clone())
                .send()
                .await;
            match response(result) {
                Ok(_) => {
                    failures = 0;
                    let now = Instant::now();
                    next_presence = if message.background.is_some() { pace.next(now) }
                        else { next_presence.max(now + Duration::from_secs(1)) };
                    report(1, ResultCode::Ok);
                    if message.index + 1 < message.parts.len() {
                        Arc::make_mut(&mut message).index += 1;
                        if message.background.is_some() && pace.slow_until.is_none_or(|t| t <= now) {
                            next_presence = now + Duration::from_millis(150);
                        }
                        pending.0.push_front(message);
                    }
                }
                Err((code, delay)) => {
                    if code == ResultCode::Http(429) { pace.limited(Instant::now()); }
                    limited.set(limited.get().max(backoff(code, &mut failures, delay)));
                    report(1, code);
                    if matches!(
                        code,
                        ResultCode::Timeout
                            | ResultCode::Network
                            | ResultCode::Http(408 | 429 | 500..=599)
                    ) {
                        // Retry identical ciphertext for cross-relay deduplication.
                        pending.0.push_front(message);
                    }
                }
            }
        }
    };
    let subscribe = async {
        let mut since = (now() / 1000).to_string();
        let mut failures = 0;
        loop {
            while Instant::now() < limited.get() {
                tokio::time::sleep_until(limited.get().into()).await;
            }
            let started = Instant::now();
            let attempt: Result<(), (ResultCode, Duration)> = async {
                let mut stream = response(
                    client
                        .get(format!("{url}/json"))
                        .query(&[("since", &since)])
                        .send()
                        .await,
                )?;
                let invalid = (ResultCode::InvalidResponse, Duration::from_secs(2));
                let mut line = Vec::new();
                let mut opened = false;
                loop {
                    let chunk = stream
                        .chunk()
                        .await
                        .map_err(|e| {
                            (
                                if e.is_timeout() {
                                    ResultCode::Timeout
                                } else {
                                    ResultCode::Network
                                },
                                Duration::from_secs(1),
                            )
                        })?
                        .ok_or(invalid)?;
                    for &byte in chunk.iter() {
                        if byte != b'\n' {
                            if line.len() >= 16 * 1024 {
                                return Err(invalid);
                            }
                            line.push(byte);
                            continue;
                        }
                        let row: Value = serde_json::from_slice(&line).map_err(|_| invalid)?;
                        line.clear();
                        let event = row["event"].as_str().ok_or(invalid)?;
                        if !matches!(event, "message" | "open" | "keepalive") {
                            continue;
                        }
                        if !opened {
                            opened = true;
                            report(0, ResultCode::Ok);
                        }
                        if event != "message" {
                            continue;
                        }
                        if let Some(id) = row["id"].as_str().filter(|s| s.len() <= 64) {
                            since = id.to_owned();
                        }
                        let Some(text) = row["message"].as_str() else {
                            continue;
                        };
                        let Some(message) = keys.open(text) else {
                            continue;
                        };
                        // Keep status and delivery ordered across both relay workers.
                        // Backpressure only when the deferred control queue is full.
                        let (statuses, mut recent) = loop {
                            {
                                let Ok(statuses) = online.lock() else { return Ok(()) };
                                let Ok(mut inbox) = seen.lock() else { return Ok(()) };
                                inbox.deferred.retain(|(at, _)| at.elapsed() < Duration::from_secs(60));
                                if inbox.deferred.len() < 32 || statuses.health().accepts(&message)
                                    || inbox.recent.iter().any(|previous| previous == text) {
                                    break (statuses, inbox);
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        };
                        if recent.recent.iter().any(|previous| previous == text) {
                            continue;
                        }
                        recent.recent.push_back(text.to_owned());
                        if recent.recent.len() > 300 { recent.recent.pop_front(); }
                        let Some(message) = recent.assemble(message) else { continue };
                        if !recent.deliver(message, statuses.health(), &output) {
                            return Ok(());
                        }
                    }
                }
            }
            .await;
            let Err((code, delay)) = attempt else { return };
            if started.elapsed() >= Duration::from_secs(70) {
                failures = 0;
            }
            report(0, code);
            let retry = backoff(code, &mut failures, delay);
            if matches!(code, ResultCode::Http(_)) {
                limited.set(limited.get().max(retry));
            }
            tokio::time::sleep_until(retry.into()).await;
        }
    };
    runtime.block_on(async {
        tokio::select! { _ = publish => {}, _ = subscribe => {} }
    });
}

pub fn start(code: &str) -> std::io::Result<Link> {
    start_link(Keys::new(code))
}

pub fn start_account(owner: &str) -> std::io::Result<Link> {
    let keys = Keys::account(owner).ok_or(std::io::ErrorKind::InvalidInput)?;
    start_link(keys)
}

fn start_link(keys: Keys) -> std::io::Result<Link> {
    // Same short display hint as Electron's topic.slice(5, 11).
    let fingerprint = keys.topic[5..11].to_owned();
    let keys = Arc::new(keys);
    let (send, input) = mpsc::sync_channel::<Value>(6);
    let (output, events) = mpsc::sync_channel(32);
    let online = Arc::new(Mutex::new(Statuses::default()));
    let seen = Arc::new(Mutex::new(Inbox::default()));
    let mut relays = Vec::new();
    for (index, relay) in RELAYS.into_iter().enumerate() {
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let (keys, output, online, seen) =
            (keys.clone(), output.clone(), online.clone(), seen.clone());
        std::thread::Builder::new()
            .name(format!("oryva-connect-{index}"))
            .spawn(move || relay_worker(relay, keys, index, rx, output, online, seen))?;
        relays.push(tx);
    }
    let closed = Arc::new(AtomicBool::new(false));
    let stopping = closed.clone();
    std::thread::Builder::new()
        .name("oryva-connect".into())
        .spawn(move || {
            while let Ok(value) = input.recv() {
                let bye = value["t"] == "bye";
                if stopping.load(Ordering::Acquire) && !bye {
                    continue;
                }
                if let Some(message) = Publication::new(value, &keys, stopping.clone()) {
                    let text = Arc::new(message);
                    // Fan out before waiting on a busy relay. Backpressure reaches the
                    // UI queue without silently dropping commands at the second hop.
                    let mut busy = Vec::new();
                    for relay in &relays {
                        if let Err(tokio::sync::mpsc::error::TrySendError::Full(text)) =
                            relay.try_send(text.clone())
                        {
                            busy.push((relay, text));
                        }
                    }
                    for (relay, text) in busy {
                        let _ = relay.blocking_send(text);
                    }
                }
            }
        })?;
    Ok(Link {
        fingerprint,
        send,
        events,
        closed,
    })
}

#[test]
fn identity_is_leased_per_installation_and_owner() {
    let profile = tempfile::tempdir().unwrap();
    let dir = profile.path();
    let first = Identity::acquire(&dir, Some("hyprr:synthetic")).unwrap();
    let second = Identity::acquire(&dir, Some("hyprr:synthetic")).unwrap();
    assert_ne!(first.id, second.id);
    let id = first.id.clone();
    drop(first);
    for owner in [Some("liner:synthetic"), Some("hyprr:other"), None] {
        assert_ne!(Identity::acquire(&dir, owner).unwrap().id, id);
    }
    assert_ne!(
        Identity::acquire(&dir.join("other"), Some("hyprr:synthetic"))
            .unwrap()
            .id,
        id
    );
    assert_eq!(
        Identity::acquire(&dir, Some("hyprr:synthetic")).unwrap().id,
        id
    );
    drop(second);
}

#[test]
fn publish_cooldown_allows_snapshots_but_not_remote_actions() {
    for kind in ["state", "cmd", "takeover", "theme-settings", "hello", "bye"] {
        let frame = serde_json::json!({"t": kind});
        assert!(Health::Connected.accepts(&frame));
        for health in [Health::RateLimited, Health::Offline, Health::Connecting] {
            assert_eq!(health.accepts(&frame), matches!(kind, "state" | "hello" | "bye"));
        }
    }
}

#[test]
fn publish_limit_does_not_block_discovery_behind_commands() {
    let (out, events) = mpsc::sync_channel(4);
    let mut inbox = Inbox::default();
    for kind in ["cmd", "hello", "state", "bye"] {
        assert!(inbox.deliver(serde_json::json!({"t":kind}), Health::RateLimited, &out));
    }
    for kind in ["hello", "state", "bye"] {
        assert!(matches!(events.try_recv(), Ok(Event::Incoming(v)) if v["t"] == kind));
    }
    assert!(events.try_recv().is_err());
    inbox.connected(&out);
    assert!(matches!(events.try_recv(), Ok(Event::Incoming(v)) if v["t"] == "cmd"));
    inbox.connected(&out);
    assert!(events.try_recv().is_err());
}

#[test]
fn both_directions_must_succeed_on_one_relay() {
    use ResultCode::{Http, Network, Ok, Timeout};
    let mut status = Statuses::default();
    assert_eq!(status.health(), Health::Connecting);
    status.0[0][0] = Timeout;
    assert_eq!(status.health(), Health::Offline);
    status.0 = [[Ok, Network], [Timeout, Ok]];
    assert_eq!(status.health(), Health::Offline);
    status.0[0][1] = Http(429);
    assert_eq!(status.health(), Health::RateLimited);
    status.0[1][0] = Ok;
    assert_eq!(status.health(), Health::Connected);
    status.0[1][0] = Http(429);
    assert_eq!(status.health(), Health::RateLimited);
    status.0[0][1] = Ok;
    assert_eq!(status.health(), Health::Connected);
}

#[test]
#[ignore = "real-time loopback: includes a 31-second Retry-After"]
fn streaming_cooldown_preserves_commands_and_coalesces_state() {
    use std::{net::TcpListener, thread};
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let relay = format!("http://{}", server.local_addr().unwrap());
    let (send, input) = tokio::sync::mpsc::channel(16);
    let (output, events) = mpsc::sync_channel(16);
    let keys = Arc::new(Keys::new("loopback"));
    let peer = keys.clone();
    let worker = thread::spawn(move || {
        relay_worker(
            &relay,
            keys,
            0,
            input,
            output,
            Arc::default(),
            Arc::default(),
        )
    });
    let enqueue = |text: &str, presence| {
        send.blocking_send(Arc::new(Publication {
            parts: Arc::from([text.into()]),
            index: 0,
            bye: false,
            background: if presence { Some(Background::Heartbeat) } else { None },
            queued: Instant::now(),
            closed: Arc::default(),
        }))
        .unwrap()
    };
    let start = Instant::now();
    let mut subscription = None;
    let mut posts = Vec::new();
    let mut limited = None;
    while posts.len() < 4 {
        assert!(start.elapsed() < Duration::from_secs(40));
        let Ok((mut client, _)) = server.accept() else {
            thread::sleep(Duration::from_millis(5));
            continue;
        };
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            client.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
        }
        if headers.starts_with(b"GET ") {
            assert!(subscription.is_none());
            enqueue("a", false);
            // A pending GET cannot authorize actions.
            thread::sleep(Duration::from_millis(250));
            assert!(matches!(server.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
            write!(
                client,
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{{\"event\":\"open\"}}\n"
            )
            .unwrap();
            subscription = Some(client);
            continue;
        }
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        posts.push(byte[0]);
        if let Some(at) = limited {
            assert!(Instant::now().duration_since(at) >= Duration::from_secs(31));
            write!(
                client,
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        } else {
            limited = Some(Instant::now());
            write!(client, "HTTP/1.1 429 Limited\r\nRetry-After: 31\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            enqueue("x", true);
            enqueue("b", false);
            enqueue("y", true);
        }
    }
    assert_eq!(posts, b"aaby");
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(2)),
        Ok(Event::Status(Health::RateLimited))
    ));
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(2)),
        Ok(Event::Status(Health::Connected))
    ));
    let message = serde_json::json!({"t":"cmd"});
    let text = peer.seal(&message).unwrap();
    let sent = Instant::now();
    for _ in 0..2 {
        writeln!(
            subscription.as_mut().unwrap(),
            "{{\"event\":\"message\",\"message\":\"{text}\"}}"
        )
        .unwrap();
    }
    assert!(
        matches!(events.recv_timeout(Duration::from_secs(2)), Ok(Event::Incoming(v)) if v == message)
    );
    eprintln!(
        "loopback: GET=1 POST=4 429=1 elapsed={:?} delivery={:?}",
        start.elapsed(),
        sent.elapsed()
    );
    assert!(events.recv_timeout(Duration::from_millis(150)).is_err());
    drop(send);
    worker.join().unwrap();
}

#[test]
fn loopback_relay_reports_first_failure_and_rejects_html_streams() {
    use std::{net::TcpListener, thread};
    for (post, get, body, expected) in [
        (200, 200, "{\"event\":\"open\"}\n", Health::Connected),
        (200, 200, "<html>", Health::Offline),
        (200, 503, "", Health::Offline),
        (429, 200, "{\"event\":\"open\"}\n", Health::RateLimited),
        (200, 429, "", Health::RateLimited),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // GET and POST race. If the first request returns 429, closing the
        // listener can reset its queued sibling before the worker reads 429.
        // Keep the socket bound until the first status has been observed.
        let listening = listener.try_clone().unwrap();
        let relay = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut subscription = None;
            for _ in 0..2 {
                let (mut client, _) = listener.accept().unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    client.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                let (status, data) = if request.starts_with(b"POST ") {
                    client.read_exact(&mut byte).unwrap();
                    (post, "")
                } else {
                    assert!(!String::from_utf8_lossy(&request).contains("poll="));
                    (get, body)
                };
                if data.starts_with('{') {
                    write!(client, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{data}").unwrap();
                    subscription = Some(client);
                    continue;
                }
                write!(client, "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{data}",data.len()).unwrap();
                if status != 200 || !data.is_empty() {
                    break;
                }
            }
            if let Some(mut stream) = subscription {
                let _ = stream.read(&mut [0]);
            }
        });
        let (send, input) = tokio::sync::mpsc::channel(1);
        let (output, events) = mpsc::sync_channel(4);
        send.blocking_send(Arc::new(Publication {
            parts: Arc::from(["x".into()]),
            index: 0,
            bye: false,
            background: Some(Background::Discovery),
            queued: Instant::now(),
            closed: Arc::default(),
        }))
        .unwrap();
        let worker = thread::spawn(move || {
            relay_worker(
                &relay,
                Arc::new(Keys::new("fixture")),
                0,
                input,
                output,
                Arc::default(),
                Arc::default(),
            )
        });
        assert!(
            matches!(events.recv_timeout(Duration::from_secs(8)), Ok(Event::Status(h)) if h == expected)
        );
        drop(listening);
        drop(send);
        worker.join().unwrap();
        server.join().unwrap();
    }
}

#[test]
fn queue_publication_sizes() {
    let keys = Keys::new("fixture");
    let mut seed = 42u64;
    let mut token = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        format!("{seed:016x}")
    };
    let tracks: Vec<_> = (0..4096).map(|i| serde_json::json!({
        "id":format!("yt:{}", token()), "title":format!("Песня {i} {}", token()),
        "artists":format!("Artist {}", token()), "durationMs":120000+i*31, "explicit":false,
        "coverUrl":format!("https://example.org/covers/{}/{}/600.jpg", token(), token())
    })).collect();
    for n in [8, 12, 16, 24, 32, 49, 50, 51, 64, 128, 256, 512, 1024, 2048, 4096] {
        let mut value = serde_json::json!({"t":"state","from":{"id":"fixture","name":"Android","queueV":2,"lastSeen":1798627164630u64},
            "state":{"track":tracks[0],"status":"playing","queue":tracks[..n],"seq":1,"queueSeq":1,
            "positionMs":3500,"audio":{"codec":"AAC","hz":44100,"channels":2,"kbps":256}}});
        let before = frames(value.clone()).unwrap().len();
        value["state"]["queueWindow"] = true.into();
        let message = Publication::new(value, &keys, Arc::default()).unwrap();
        let mut inbox = Inbox::default();
        let received = message.parts.iter().find_map(|part| {
            assert!(part.len() <= 3600);
            inbox.assemble(keys.open(part).unwrap())
        }).unwrap();
        let queue = received["state"]["queue"].as_array().unwrap();
        println!("queue={n} before={before} after={} visible={}", message.parts.len(), queue.len());
        assert_eq!(queue.len(), n.min(50));
        assert_eq!(received["state"]["track"], tracks[0]);
        for (i, row) in queue.iter().enumerate() { assert_eq!(row["id"], tracks[i]["id"]); }
    }
    for n in [50, 51] {
        for value in [serde_json::json!({"t":"takeover","queue":tracks[..n]}),
            serde_json::json!({"t":"cmd","action":{"type":"load","queue":tracks[..n]}}),
            serde_json::json!({"t":"cmd","action":{"type":"enqueue","queue":tracks[..n]}})] {
            assert_eq!(publication_frames(value).is_some(), n == 50);
        }
    }
}

#[test]
fn queue_frames_are_atomic_across_relays_and_fit_the_wire_limit() {
    let keys = Keys::new("fixture");
    let queue: Vec<_> = (0..500).map(|i| serde_json::json!({"id":i,"title":format!("Трек {i} 🎵")})).collect();
    for msg in [serde_json::json!({"t":"cmd","action":{"type":"load","queue":queue}}),
                serde_json::json!({"t":"takeover","queue":queue}),
                serde_json::json!({"t":"state","state":{"queue":queue}})] {
        let mut inbox = Inbox::default();
        let mut parts = frames(msg.clone()).unwrap();
        assert!(parts.len() > 1);
        let first = parts.remove(0);
        for part in parts.into_iter().rev() {
            let text = keys.seal(&part).unwrap();
            assert!(text.len() <= 3600);
            assert!(inbox.assemble(keys.open(&text).unwrap()).is_none());
            assert!(inbox.assemble(part).is_none());
        }
        assert_eq!(inbox.assemble(first), Some(msg));
    }
}

#[test]
fn relay_limit_keeps_the_current_track_and_accounts_for_utf8() {
    let keys = Keys::new("synthetic");
    let track = serde_json::json!({"id":"first", "title":"🎵".repeat(160)});
    let mut message = serde_json::json!({"t":"takeover","index":0,
        "from":{"name":"🎵".repeat(40)}, "queue":vec![track.clone();8]});
    assert!(keys.seal(&message).is_none());
    assert!(fit_message(&mut message));
    assert_eq!(message["queue"][0], track);
    let sealed = keys.seal(&message).unwrap();
    assert!(sealed.len() <= 3600);
    assert_eq!(keys.open(&sealed), Some(message.clone()));
    message["queue"][0]["title"] = Value::String("x".repeat(3000));
    assert!(!fit_message(&mut message));
    assert_eq!(message["queue"].as_array().unwrap().len(), 1);
}

#[test]
fn electron_account_channel_is_separate_from_manual_pairing() {
    // Generated with deriveKeys + seal from Electron 97a0c0f, synthetic id only.
    let sealed =
        "tTDJuy8YUD9iHvqMGBrpNG12DKQVoOG/tOs9YKqYQO4JpyiT9lr8uw6bPwI6UdhCnW0/s4dUVjSYcK61pw==";
    let keys = Keys::account("hyprr:synthetic-p0").unwrap();
    assert_eq!(keys.topic, format!("{CONNECT_V1_TAG}_9b6a6744575c3cf9675f09f2a7d6ddc46cc18c9c"));
    assert_eq!(
        keys.open(sealed),
        Some(serde_json::json!({"t":"hello","requestState":true}))
    );
    assert!(Keys::account("liner:other").unwrap().open(sealed).is_none());
    assert!(Keys::new("synthetic-p0").open(sealed).is_none());
    assert!(Keys::account("hyprr:").is_none());
    assert!(Keys::account("guest").is_none());
}

// Fixture generated by Node's AES-256-GCM using the original Electron
// connectService + connectCrypto derivation and a synthetic fixed nonce.
#[test]
fn electron_manual_pairing_wire_fixture() {
    let keys = Keys::new("ABCD-EFGH-JKLM-NPQR");
    assert_eq!(keys.topic, format!("{CONNECT_V1_TAG}_232ef9824317525b02d6478750c4f0ef71fe80ac"));
    assert_eq!(
        keys.open(
            "AAECAwQFBgcICQoL8O8h4GTp+yiwrTuULuqfeKTTJ29zDZb5WJbw15kEIKHYlkoolcTbKzGjKTlfqiLiqw=="
        ),
        Some(serde_json::json!({"t":"hello","requestState":true}))
    );
}

#[test]
fn pairing_and_aead_reject_wrong_code_and_tampering() {
    let code1 = code("abcd efgh-jklm-npqr").unwrap();
    assert_eq!(code1, "ABCD-EFGH-JKLM-NPQR");
    assert_eq!(code("0000-0000-0000-0000"), None);
    let keys = Keys::new(&code1);
    let original = serde_json::json!({"t":"hello"});
    let sealed = keys.seal(&original).unwrap();
    assert_eq!(keys.open(&sealed), Some(original));
    assert!(Keys::new("other").open(&sealed).is_none());
    let mut bytes = STANDARD.decode(sealed).unwrap();
    bytes[12] ^= 1;
    assert!(keys.open(&STANDARD.encode(bytes)).is_none());
}
