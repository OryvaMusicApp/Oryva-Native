//! Streaming audio playback for the native prototype.
//!
//! Decoding is done in-process with Symphonia, pulling packets from the file
//! on demand. CPAL provides desktop PCM output (ALSA on Linux, WASAPI on
//! Windows and CoreAudio on macOS). Linux retains explicit/fallback PipeWire
//! output through `pw-cat`; mobile output remains separate work.

use std::fs::File;
#[path = "bitrate.rs"]
mod bitrate;
#[path = "mp4_delay.rs"]
mod mp4_delay;
use bitrate::{Meter, Payload};
#[cfg(any(target_os = "linux", test))]
use std::io::Write;
use std::sync::mpsc;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
#[path = "desktop_output.rs"]
mod desktop_output;
use std::path::{Path, PathBuf};
use std::process::Child;
#[cfg(any(target_os = "linux", all(test, unix)))]
use std::process::Command;
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use oryva_audio::{Equalizer, Limiter, Reverb, normalize_eq_gains, RateConfig, RateProcessor};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, Track as AudioTrack};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

struct RemoteSeek {
    audio: crate::remote_audio::RemoteAudio,
    cancelled: Arc<AtomicBool>,
    index: RemoteIndex,
}

enum RemoteIndex {
    Standard,
    FragmentedMp4,
    Deferred(&'static str),
}

const SEEK_NONE: u64 = u64::MAX;
const ACTIVE: u32 = 0;
const EOF: u32 = 1;
const FAILED: u32 = 2;
const OUTPUT_FAILED: u32 = 3;
const REFRESH_READ: u32 = 4;
const DENIED_RANGE: u32 = 5;
const RATE_LIMITED: u32 = 6;
pub const EXPIRED_PROGRESSIVE_SOURCE: &str = "Progressive audio URL expired";
pub const RATE_LIMITED_SOURCE: &str = "Remote audio: HTTP 429";

struct Shared {
    predecessor: std::sync::OnceLock<Arc<AtomicBool>>,
    retiring: Arc<AtomicBool>,
    transition_frames: AtomicU32,
    media_start: u64,
    output_hz: AtomicU32,
    output_bits: AtomicU32,
    dither: AtomicU32,
    consumed_frames: AtomicU64,
    rates: AtomicU64,
    output_id: String,
    opened_at: std::time::Instant,
    first_output_us: AtomicU64,
    last_output: AtomicU64,
    playing: AtomicBool,
    volume: AtomicU32,
    fade_ms: AtomicI32,
    vibe_window: Mutex<crate::vibe_spectrum::Window>,
    spectrum: Mutex<crate::vibe_spectrum::Spectrum>,
    effects: Mutex<PcmEffectsConfig>,
    rate: Mutex<RateConfig>,
    seek_ms: AtomicU64,
    seeking: Arc<AtomicBool>,
    position_ms: AtomicU64,
    submitted_ms: AtomicU64,
    stop: AtomicBool,
    outcome: AtomicU32,
}

impl Shared {
    fn publish(&self, (average, current): (u32, u32)) {
        self.rates.store((u64::from(average) << 32) | u64::from(current), Ordering::Release);
    }

    fn needs_refresh(&self, remote: &crate::remote_audio::RemoteAudio) -> bool {
        // A seek on a restored session can be the first read outside the
        // startup prefix. Keep its target even if no new samples played yet.
        let progress = self.submitted_ms.load(Ordering::Relaxed).max(self.position_ms.load(Ordering::SeqCst));
        remote.refresh_after_read(progress)
    }

    fn consumed_pcm(&self) {
        let elapsed = self.opened_at.elapsed();
        if self.first_output_us.load(Ordering::Relaxed) == 0 {
            if let Some(old) = self.predecessor.get() { old.store(true, Ordering::Release); }
            self.first_output_us.store(elapsed.as_micros() as u64 + 1, Ordering::Release);
        }
        self.last_output.store(elapsed.as_millis() as u64 + 1, Ordering::Release);
    }

    fn recent_pcm(&self) -> bool {
        let last = self.last_output.load(Ordering::Acquire);
        last != 0 && (self.opened_at.elapsed().as_millis() as u64 + 1).saturating_sub(last) < 750
    }

    fn new() -> Self {
        Self {
            output_id: String::new(),
            media_start: 0,
            predecessor: Default::default(),
            retiring: Default::default(),
            transition_frames: AtomicU32::new(0),
            opened_at: std::time::Instant::now(),
            output_hz: AtomicU32::new(0),
            output_bits: AtomicU32::new(0),
            dither: AtomicU32::new(0x641f91dd),
            consumed_frames: AtomicU64::new(0),
            rates: AtomicU64::new(0),
            first_output_us: AtomicU64::new(0),
            last_output: AtomicU64::new(0),
            playing: AtomicBool::new(true),
            volume: AtomicU32::new(0.8f32.to_bits()),
            fade_ms: AtomicI32::new(0),
            vibe_window: Mutex::default(),
            spectrum: Mutex::default(),
            effects: Mutex::new(PcmEffectsConfig::default()),
            rate: Mutex::new(RateConfig::default()),
            seek_ms: AtomicU64::new(SEEK_NONE),
            seeking: Arc::new(AtomicBool::new(false)),
            position_ms: AtomicU64::new(0),
            submitted_ms: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            outcome: AtomicU32::new(ACTIVE),
        }
    }
}

struct AudioSource {
    media_start: u64,
    container: &'static str,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    sample_rate: u32,
    channels: usize,
    duration: Duration,
}

/// Pick a supported audio stream, not merely the first non-null codec in a
/// container (which may be video or another unsupported stream).
fn open_source(path: &Path) -> Result<AudioSource, String> {
    let file = File::open(path).map_err(|error| format!("open audio: {error}"))?;
    let mut source = open_media_source(Box::new(file), path.extension().and_then(|value| value.to_str()))?;
    if source.container == "MP4"
        && let Some(track) = source.format.tracks().iter().find(|t| t.id == source.track_id)
        && track.codec_params.codec == symphonia::core::codecs::CODEC_TYPE_AAC
        && let Some(base) = track.codec_params.time_base
        && let Ok(mut reader) = File::open(path)
        && let Ok(meta) = reader.metadata()
        && let Some(start) = mp4_delay::media_start(&mut reader, meta.len())
        && start > 0 && track.codec_params.n_frames.is_some_and(|n| n > start) {
        source.media_start = start;
        source.duration = source.duration.saturating_sub(Duration::from(base.calc_time(start)));
    }
    Ok(source)
}

fn codecs() -> &'static symphonia::core::codecs::CodecRegistry {
    static REGISTRY: std::sync::OnceLock<symphonia::core::codecs::CodecRegistry> = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = symphonia::core::codecs::CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_all::<symphonia_adapter_libopus::OpusDecoder>();
        registry
    })
}

/// Import and playback must agree on both the codec registry and the track.
pub(crate) fn decodable_track(tracks: &[AudioTrack]) -> Option<(&AudioTrack, Box<dyn Decoder>)> {
    tracks.iter().filter(|track| track.codec_params.codec != CODEC_TYPE_NULL)
        .find_map(|track| {
            codecs().make(&track.codec_params, &DecoderOptions::default())
                .ok().map(|decoder| (track, decoder))
        })
}

// Symphonia 0.5 can panic on a truncated WebM seek table. Discard the
// parser on unwind; never continue reading from its partially updated state.
fn guard_audio_reader<T>(read: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read))
        .map_err(|_| "Audio reader failed on invalid or incomplete media".to_owned())?
}

fn open_media_source(source: Box<dyn MediaSource>, extension: Option<&str>) -> Result<AudioSource, String> {
    guard_audio_reader(|| probe_media_source(source, extension))
}

fn probe_media_source(source: Box<dyn MediaSource>, extension: Option<&str>) -> Result<AudioSource, String> {
    use symphonia::core::io::{ReadBytes, SeekBuffered};
    let mut stream = MediaSourceStream::new(source, Default::default());
    let mut header = [0; 12];
    stream.read_buf_exact(&mut header).map_err(|e| format!("probe header: {e}"))?;
    stream.seek_buffered(0);
    let container = match &header[..4] {
        b"RIFF" if &header[8..] == b"WAVE" => "WAV",
        b"fLaC" => "FLAC",
        b"OggS" => "Ogg",
        b"\x1a\x45\xdf\xa3" => "Matroska/WebM",
        _ if &header[4..8] == b"ftyp" => "MP4",
        _ => "",
    };
    let mut hint = Hint::new();
    if let Some(extension) = extension {
        hint.with_extension(extension);
    }
    let format = symphonia::default::get_probe()
        .format(&hint, stream, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
        .map_err(|error| format!("probe audio: {error}"))?.format;
    let (track, decoder) = decodable_track(format.tracks()).ok_or("no supported audio track")?;
    let sample_rate = track.codec_params.sample_rate.unwrap_or(44_100);
    if sample_rate == 0 || sample_rate > 768_000 { return Err("unsupported audio sample rate".into()); }
    let channels = channel_count(&track.codec_params).unwrap_or(2) as usize;
    // WebM usually counts milliseconds, even for 48 kHz Opus. Using the PCM
    // rate here would clamp a resumed track to 1/48 of its actual duration.
    let time_base = track.codec_params.time_base.unwrap_or_else(|| TimeBase::new(1, sample_rate));
    let duration = track.codec_params.n_frames
        .map(|ticks| Duration::from(time_base.calc_time(ticks))).unwrap_or_default();
    let track_id = track.id;
    let container = if container.is_empty() && track.codec_params.codec == symphonia::core::codecs::CODEC_TYPE_MP3 { "MP3" } else { container };
    Ok(AudioSource { format, decoder, track_id, sample_rate, channels, duration, container, media_start: 0 })
}

// Symphonia seeks to the tail for WebM cues, Ogg duration or MP4 atoms
// during construction. Start with the accepted response and build the
// optional seek index only if the user actually requests random access.
fn open_remote_source(remote: &mut RemoteSeek, extension: Option<&str>) -> Result<AudioSource, String> {
    let hint = match extension {
        Some("m4a") => RemoteIndex::FragmentedMp4,
        Some("webm") => RemoteIndex::Deferred("webm"),
        Some("ogg") => RemoteIndex::Deferred("ogg"),
        _ => return open_media_source(Box::new(remote.audio.open(remote.cancelled.clone())), extension),
    };
    let seekable = Arc::new(AtomicBool::new(false));
    let reader = remote.audio.open_with_seekability(remote.cancelled.clone(), seekable.clone());
    match open_media_source(Box::new(reader), extension) {
        Ok(source) => {
            seekable.store(true, Ordering::Relaxed);
            remote.index = hint;
            Ok(source)
        }
        Err(error) if remote.audio.terminal_read() => Err(error),
        Err(error) => {
            // Some files store required metadata after the audio data.
            crate::catalog::playback_debug(format_args!("stage=stream_probe_seekable_fallback error={error}"));
            open_media_source(Box::new(remote.audio.open(remote.cancelled.clone())), extension)
        }
    }
}

/// Verify that downloaded/cached data actually contains decodable PCM before
/// reporting a successful transfer. No device is opened; probe work is bounded
/// and a valid first packet is not a claim that the entire recording is intact.
pub fn validate_audio_file(path: &Path) -> Result<(), String> {
    validate_audio_file_at(path, 0)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamFormat {
    pub id: u32,
    pub channels: Option<u32>,
    pub container: &'static str,
    pub declared_kbps: u32,
    pub codec: String,
    pub kbps: u32,
    pub bits: Option<u32>,
    pub hz: Option<u32>,
}

fn channel_count(params: &symphonia::core::codecs::CodecParameters) -> Option<u32> {
    params.channels.or_else(|| params.channel_layout.map(|l| l.into_channels()))
        .map(|c| c.count() as u32).filter(|n| *n > 0).or_else(|| {
            let data = params.extra_data.as_deref()?;
            // AAC-LC AudioSpecificConfig, indexed sample rate and explicit mono/stereo.
            if params.codec == symphonia::core::codecs::CODEC_TYPE_AAC && data.len() >= 2
                && data[0] >> 3 == 2 && ((data[0] & 7) << 1 | (data[1] >> 7)) < 13 {
                let count = (data[1] >> 3) & 15;
                return (1..=2).contains(&count).then_some(count.into());
            }
            None
        })
}

impl StreamFormat {
    fn decoded(params: &symphonia::core::codecs::CodecParameters) -> Self {
        let name = codecs().get_codec(params.codec).map_or("?", |c| c.short_name).to_ascii_uppercase();
        let codec = match name.as_str() {
            "OPUS" => "Opus",
            "VORBIS" => "Vorbis",
            pcm if pcm.starts_with("PCM_") && !pcm.contains("LAW") => "PCM",
            other => other,
        };
        let mut info = Self { codec: codec.into(), hz: params.sample_rate,
            channels: channel_count(params), ..Default::default() };
        if info.lossless_codec() {
            info.bits = params.bits_per_sample.filter(|n| (1..=64).contains(n));
        }
        if codec == "ALAC" {
            // Same ALACSpecificConfig cookie accepted by the decoder.
            if let Some(cookie) = params.extra_data.as_deref()
                && matches!(cookie.len(), 24 | 48) && matches!(cookie[5], 16 | 20 | 24 | 32) {
                info.bits = Some(cookie[5].into());
                info.channels = Some(cookie[9].into());
            }
        }
        info
    }

    // Transport encoding alone provides no evidence about the master.
    pub fn lossless_codec(&self) -> bool {
        matches!(self.codec.as_str(), "FLAC" | "ALAC" | "PCM")
    }

    pub fn rank(&self) -> (bool, u32, u32, u32, u32) {
        let lossless = self.lossless_codec();
        // A preference heuristic, not a claim about perceptual equivalence.
        let efficiency = match self.codec.as_str() { "Opus" => 125, "AAC" | "Vorbis" => 110, _ => 100 };
        let depth = self.bits.unwrap_or(0).min(24);
        let rate = self.hz.unwrap_or(0).min(96000);
        let channels = self.channels.unwrap_or(0).min(2);
        if lossless { (true, depth, rate, channels, 0) }
        else { (false, self.kbps.min(320) * efficiency, channels, rate, self.kbps) }
    }
}

pub(crate) fn cached_format(path: &Path) -> Option<StreamFormat> {
    guard_audio_reader(|| inspect_cached(path)).ok()
}

fn inspect_cached(path: &Path) -> Result<StreamFormat, String> {
    let mut source = open_source(path)?;
    let track = source.format.tracks().iter().find(|t| t.id == source.track_id).ok_or("missing track")?;
    let params = &track.codec_params;
    let mut info = StreamFormat { container: source.container, ..StreamFormat::decoded(params) };
    let base = params.time_base.unwrap_or_else(|| TimeBase::new(1, source.sample_rate));
    let mut total = Payload::default();
    let mut valid = false;
    let mut timed = true;
    let mut payload_bytes = 0usize;
    loop {
        let packet = match source.format.next_packet() {
            Ok(p) if p.track_id() == source.track_id => p,
            Ok(_) => continue,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.to_string()),
        };
        if !valid {
            match source.decoder.decode(&packet) {
                Ok(audio) => valid = audio.frames() > 0,
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        // Never delay opening large cache entries for an exhaustive VBR scan.
        // Return unknown instead of extrapolating a prefix to the whole track.
        payload_bytes = payload_bytes.saturating_add(packet.buf().len());
        if payload_bytes > 8 * 1024 * 1024 && valid {
            if info.codec == "PCM" && let (Some(bits), Some(count)) = (info.bits, info.channels) {
                info.kbps = (source.sample_rate * count * bits + 500) / 1000;
            }
            return Ok(info);
        }
        if packet.block_dur() == 0 && (!valid || info.codec == "Vorbis" && total.seconds == 0.) { continue; }
        if packet.ts().saturating_add(packet.dur()) <= source.media_start && source.media_start != 0 { continue; }
        if packet.block_dur() == 0 { timed = false; }
        total.add(Payload { bits: packet.buf().len() as f64 * 8.,
            seconds: packet.block_dur() as f64 * f64::from(base.numer) / f64::from(base.denom) });
    }
    if !valid { return Err("No decodable audio samples found".into()); }
    if timed { info.kbps = total.bps().saturating_add(500) / 1000; }
    Ok(info)
}

#[cfg(test)]
pub(crate) fn validate_element_reader(reader: Box<dyn MediaSource>, ext: &str, position: u64) -> Result<(), String> {
    let source = open_media_source(reader, Some(ext))?;
    validate_source_at(source, position)
}

fn seek_ms(format: &mut dyn FormatReader, track_id: u32, ms: u64) -> Result<u64, String> {
    let time = Time::from(Duration::from_millis(ms));
    format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(track_id) })
        .map(|seeked| seeked.required_ts).map_err(|error| error.to_string())
}

fn preroll_frames(target: u64, packet_ts: u64, base: TimeBase, rate: u64, frames: usize) -> usize {
    let delta = u128::from(target.saturating_sub(packet_ts));
    let skip = (delta * u128::from(base.numer) * u128::from(rate)).div_ceil(u128::from(base.denom));
    skip.min(frames as u128) as usize
}

// A replacement must decode at the interrupted position. A decodable intro
// alone would win the resolver race and then immediately end playback.
pub(crate) fn validate_audio_file_at(path: &Path, position_ms: u64) -> Result<(), String> {
    let source = open_source(path)?;
    guard_audio_reader(|| validate_source_at(source, position_ms))
}

fn validate_source_at(source: AudioSource, position_ms: u64) -> Result<(), String> {
    let AudioSource { mut format, mut decoder, track_id, sample_rate, duration, .. } = source;
    let time_base = format.tracks().iter().find(|track| track.id == track_id)
        .and_then(|track| track.codec_params.time_base).unwrap_or_else(|| TimeBase::new(1, sample_rate));
    let target = if position_ms == 0 { 0 } else {
        if !duration.is_zero() && Duration::from_millis(position_ms) >= duration {
            return Err("Audio ends before the resume position".into());
        }
        let target = seek_ms(format.as_mut(), track_id, position_ms)
            .map_err(|error| format!("audio seek failed: {error}"))?;
        decoder.reset();
        target
    };
    for _ in 0..128 {
        let packet = format.next_packet().map_err(|error| format!("read audio packet: {error}"))?;
        if packet.track_id() != track_id { continue; }
        match decoder.decode(&packet) {
            Ok(audio) if audio.frames() > preroll_frames(target, packet.ts(), time_base, sample_rate.into(), audio.frames()) => return Ok(()),
            Ok(_) | Err(SymphoniaError::DecodeError(_)) => {}
            Err(error) => return Err(format!("decode audio packet: {error}")),
        }
    }
    Err("No decodable audio samples found".into())
}

pub struct StreamingPlayer {
    info: StreamFormat,
    pub codec: String,
    pub bits: Option<u32>,
    pub source_hz: Option<u32>,
    pub output_id: String,
    shared: Arc<Shared>,
    child: Option<Arc<Mutex<Option<Child>>>>,
    thread: Option<JoinHandle<()>>,
    path: Option<PathBuf>,
    duration: Duration,
    remote_cancel: Option<Arc<AtomicBool>>,
}

impl StreamingPlayer {
    pub fn stream_format(&self) -> StreamFormat {
        self.info.clone()
    }

    pub fn measured_bps(&self) -> (u32, u32) {
        if self.is_seeking() { return (0,0); }
        let rates = self.shared.rates.load(Ordering::Acquire);
        ((rates >> 32) as u32, rates as u32)
    }
    pub fn kbps(&self) -> u32 { self.measured_bps().1.saturating_add(500) / 1000 }
    pub fn metadata(&self) -> &StreamFormat { &self.info }
    pub fn backend_format(&self) -> (u32,u32) {
        (self.shared.output_hz.load(Ordering::Relaxed), self.shared.output_bits.load(Ordering::Relaxed))
    }

    pub fn new() -> Result<Self, String> {
        Ok(Self {
            info: StreamFormat::default(),
            codec: String::new(),
            bits: None,
            source_hz: None,
            output_id: String::new(),
            shared: Arc::new(Shared::new()),
            child: None,
            thread: None,
            path: None,
            duration: Duration::ZERO,
            remote_cancel: None,
        })
    }

    /// Open a file and start streaming it. Only metadata is read up front.
    pub fn play_file(&mut self, path: &Path) -> Result<(), String> {
        self.play_file_at(path, 0)
    }

    /// Queue the initial seek before starting the decoder, so a restored session
    /// cannot briefly submit the beginning of a track to the device.
    pub fn play_file_at(&mut self, path: &Path, position_ms: u64) -> Result<(), String> {
        self.open_file_at(path, position_ms, true)
    }

    /// Initialize a device off the UI thread without emitting PCM before the
    /// caller accepts this session. A superseded load must never be audible.
    pub fn prepare_file_at(&mut self, path: &Path, position_ms: u64) -> Result<(), String> {
        self.open_file_at(path, position_ms, false)
    }

    /// Open remote media without waiting for the whole track.
    pub fn prepare_audio_file_at(&mut self, file: &crate::catalog::AudioFile, position_ms: u64) -> Result<(), String> {
        self.prepare_audio_file_cancellable(file, position_ms, Arc::default())
    }

    pub fn prepare_audio_file_cancellable(&mut self, file: &crate::catalog::AudioFile, position_ms: u64, cancelled: Arc<AtomicBool>) -> Result<(), String> {
        self.prepare_source(file, position_ms, cancelled)?;
        if let Some(label) = file.current_format() {
            self.info.id = label.id;
            if self.info.codec == label.codec {
                self.info.kbps = label.kbps;
                self.info.declared_kbps = label.declared_kbps;
            }
        }
        Ok(())
    }

    fn prepare_source(&mut self, file: &crate::catalog::AudioFile, position_ms: u64, cancelled: Arc<AtomicBool>) -> Result<(), String> {
        use crate::catalog::AudioStream;
        if cancelled.load(Ordering::Acquire) { return Err("Audio startup cancelled".into()); }
        let remote = match &file.1 {
            None | Some(AudioStream::Cached { .. }) => return self.prepare_file_at(file.path(), position_ms),
            Some(AudioStream::Element(audio)) => {
                self.stop_thread();
                let extension=file.path().extension().and_then(|s|s.to_str());
                let mut source=open_media_source(audio.reader(cancelled.clone()),extension)?;
                if source.duration.is_zero() && audio.duration>0. {
                    source.duration=Duration::from_secs_f64(audio.duration/1000.);
                }
                self.remote_cancel=Some(cancelled);
                return self.start_source(file.path(),position_ms,false,source,None);
            }
            Some(AudioStream::Hls(hls)) => {
                self.stop_thread();
                let seekable = Arc::new(AtomicBool::new(false));
                let reader = hls.open(&file.0, cancelled.clone(), seekable.clone())?;
                let mut source = open_media_source(Box::new(reader), Some("m4a"))?;
                seekable.store(true, Ordering::Relaxed);
                // Fragmented initialization often has a zero-length sample table.
                source.duration = hls.duration;
                self.remote_cancel = Some(cancelled);
                return self.start_source(file.path(), position_ms, false, source, None);
            }
            Some(AudioStream::Ranges(remote, ..)) => remote.independent_reader(),
        };
        self.stop_thread();
        let extension = file.path().extension().and_then(|value| value.to_str());
        let started = std::time::Instant::now();
        let mut remote = RemoteSeek { audio: remote, cancelled: cancelled.clone(), index: RemoteIndex::Standard };
        let source = open_remote_source(&mut remote, extension).map_err(|error| {
            if remote.audio.rate_limited() { RATE_LIMITED_SOURCE.into() }
            else if remote.audio.refresh_after_read(0) { EXPIRED_PROGRESSIVE_SOURCE.into() }
            else { error }
        })?;
        crate::catalog::playback_debug(format_args!("stage=stream_probe_incremental elapsed_ms={}", started.elapsed().as_millis()));
        self.remote_cancel = Some(cancelled);
        self.start_source(file.path(), position_ms, false, source, Some(remote))
    }

    fn open_file_at(&mut self, path: &Path, position_ms: u64, playing: bool) -> Result<(), String> {
        self.stop_thread();
        let source = open_source(path)?;
        self.start_source(path, position_ms, playing, source, None)
    }

    fn start_source(&mut self, path: &Path, position_ms: u64, playing: bool, source: AudioSource, remote_seek: Option<RemoteSeek>) -> Result<(), String> {
        let AudioSource { format, decoder, track_id, sample_rate, channels, duration, container, media_start } = source;
        if let Some(track) = format.tracks().iter().find(|t| t.id == track_id) {
            let params = &track.codec_params;
            let info = StreamFormat::decoded(params);
            self.info = StreamFormat { container, ..info };
            if self.info.codec == "PCM" {
                if let (Some(bits), Some(count)) = (self.info.bits, self.info.channels) {
                    self.info.kbps = (sample_rate * count * bits + 500) / 1000;
                }
            }
            self.codec = self.info.codec.clone();
            self.bits = self.info.bits;
            self.source_hz = params.sample_rate;
        }
        let child = Arc::new(Mutex::new(None));
        let worker_child = child.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        // Fragmented media can have a seekable timeline without a declared duration.
        let start_ms = if duration.is_zero() { position_ms } else { position_ms.min(duration.as_millis() as u64) };

        // A timed-out startup must never be able to affect the next track.
        let previous = self.shared.clone();
        let fresh = Arc::new(Shared { output_id: self.output_id.clone(), media_start, ..Shared::new() });
        fresh.volume.store(previous.volume.load(Ordering::Relaxed), Ordering::Relaxed);
        if let (Ok(config), Ok(mut target)) = (previous.effects.lock(), fresh.effects.lock()) {
            *target = *config;
        }
        if let (Ok(config), Ok(mut target)) = (previous.rate.lock(), fresh.rate.lock()) { *target = *config; }
        self.shared = fresh;
        let shared = self.shared.clone();
        shared.stop.store(false, Ordering::SeqCst);
        shared.playing.store(playing, Ordering::SeqCst);
        shared.position_ms.store(start_ms, Ordering::SeqCst);
        shared.submitted_ms.store(0, Ordering::SeqCst);
        shared.seek_ms.store(if start_ms == 0 { SEEK_NONE } else { start_ms }, Ordering::SeqCst);
        shared.outcome.store(ACTIVE, Ordering::SeqCst);
        let thread = std::thread::Builder::new()
            .name("oryva-audio-decode".into())
            .spawn(move || {
                let output_started = std::time::Instant::now();
                let progressive = remote_seek.as_ref().map(|remote| remote.audio.clone());
                let result = match OutputSink::open(worker_child, sample_rate, channels, &shared) {
                    Ok(mut output) => {
                        crate::catalog::playback_debug(format_args!("stage=output_open elapsed_s={:.3}", output_started.elapsed().as_secs_f64()));
                        if ready_tx.send(Ok(())).is_err() { return; }
                        guard_audio_reader(|| decode_loop(format, decoder, track_id, sample_rate.into(), &mut output, &shared, remote_seek))
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.clone()));
                        Err(error)
                    }
                };
                if shared.stop.load(Ordering::SeqCst) {
                    return;
                }
                let outcome = match result {
                    Ok(()) => EOF,
                    Err(error) => {
                        if progressive.as_ref().is_some_and(|remote| remote.rate_limited()) {
                            RATE_LIMITED
                        } else if let Some(remote) = progressive.filter(|remote| shared.needs_refresh(remote)) {
                            crate::catalog::playback_debug(format_args!("stage=stream_interrupted error={error}"));
                            if remote.range_denied() { DENIED_RANGE } else { REFRESH_READ }
                        } else {
                            eprintln!("audio stream failed: {error}");
                            FAILED
                        }
                    }
                };
                // Preserve a device failure already reported by the callback or writer.
                let _ = shared.outcome.compare_exchange(ACTIVE, outcome, Ordering::SeqCst, Ordering::SeqCst);
            });
        let thread = thread.map_err(|error| format!("spawn decoder: {error}"))?;
        self.child = Some(child);
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.thread = Some(thread);
                self.stop_thread();
                return Err(error);
            }
            Err(_) => {
                self.shared.stop.store(true, Ordering::SeqCst);
                // The worker may still be inside a driver initialization.
                // The cancelled session owns independent state and will exit
                // when the driver returns; never block the UI on joining it.
                self.stop_thread();
                drop(thread);
                return Err("audio device initialization timed out".into());
            }
        }
        self.thread = Some(thread);
        self.path = Some(path.to_path_buf());
        self.duration = duration;
        Ok(())
    }

    /// Signal cancellation immediately; the blocking device teardown belongs
    /// on the audio lifecycle worker, never in the window event loop.
    pub fn request_stop(&self) {
        if let Some(cancelled) = &self.remote_cancel { cancelled.store(true, Ordering::Relaxed); }
        self.shared.playing.store(false, Ordering::SeqCst);
        self.shared.stop.store(true, Ordering::SeqCst);
        // The next track waits for this decoder to retire, even on a cache hit.
        if let Some(worker) = &self.thread { worker.thread().unpark(); }
    }

    fn stop_thread(&mut self) {
        self.request_stop();
        if let Some(child) = self.child.as_ref() {
            if let Ok(mut slot) = child.lock() {
                if let Some(mut child) = slot.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.child = None;
        self.remote_cancel = None;
        self.path = None;
        self.duration = Duration::ZERO;
        self.shared.position_ms.store(0, Ordering::SeqCst);
    }

    pub fn toggle(&self) {
        let playing = !self.shared.playing.load(Ordering::SeqCst);
        self.shared.playing.store(playing, Ordering::SeqCst);
    }

    pub fn play(&self) {
        self.shared.playing.store(true, Ordering::SeqCst);
    }

    pub fn pause(&self) {
        self.shared.playing.store(false, Ordering::SeqCst);
    }

    pub fn is_playing(&self) -> bool {
        self.thread.is_some()
            && self.shared.playing.load(Ordering::SeqCst)
            && !self.shared.stop.load(Ordering::SeqCst)
            && self.shared.outcome.load(Ordering::SeqCst) == ACTIVE
    }

    /// True once the decoder reached the end of the stream.
    pub fn finished(&self) -> bool {
        self.shared.outcome.load(Ordering::SeqCst) == EOF
    }

    pub fn failed(&self) -> bool {
        matches!(self.shared.outcome.load(Ordering::SeqCst), FAILED | OUTPUT_FAILED | REFRESH_READ | DENIED_RANGE | RATE_LIMITED)
    }

    pub fn needs_source_refresh(&self) -> bool {
        matches!(self.shared.outcome.load(Ordering::SeqCst), REFRESH_READ | DENIED_RANGE)
    }

    pub fn range_denied(&self) -> bool {
        self.shared.outcome.load(Ordering::SeqCst) == DENIED_RANGE
    }

    pub fn rate_limited(&self) -> bool {
        self.shared.outcome.load(Ordering::SeqCst) == RATE_LIMITED
    }

    pub fn output_failed(&self) -> bool {
        self.shared.outcome.load(Ordering::SeqCst) == OUTPUT_FAILED
    }

    pub fn position(&self) -> Duration {
        Duration::from_millis(self.shared.position_ms.load(Ordering::SeqCst))
    }

    pub fn submitted_ms(&self) -> u64 { self.shared.submitted_ms.load(Ordering::Relaxed) }

    /// CPAL consumed queued PCM, or the external pipe accepted a write.
    /// Neither is a measurement at the physical speaker.
    /// First non-empty callback (CPAL) or successful pipe submission. This
    /// precedes the UI's next tick and does not measure speaker latency.
    pub fn first_output_at(&self) -> Option<std::time::Instant> {
        let us = self.shared.first_output_us.load(Ordering::Acquire).checked_sub(1)?;
        Some(self.shared.opened_at + Duration::from_micros(us))
    }

    pub fn output_active(&self) -> bool {
        !self.is_seeking() && self.shared.recent_pcm()
    }

    pub fn is_seeking(&self) -> bool { self.shared.seeking.load(Ordering::Relaxed) }

    pub fn vibe_levels(&self) -> (f32, f32) {
        if !self.is_playing() || self.is_seeking() { return (0., 0.); }
        // Release the callback's window before running the FFT.
        let window = match self.shared.vibe_window.try_lock() {
            Ok(window) => window.clone(),
            Err(_) => return (0., 0.),
        };
        let Ok(mut spectrum) = self.shared.spectrum.try_lock() else { return (0., 0.); };
        spectrum.levels(&window)
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    pub fn seek(&self, fraction: f32) -> Result<(), String> {
        if self.duration.is_zero() {
            return Err("unknown duration".into());
        }
        self.seek_to_ms((self.duration.as_millis() as f32 * fraction.clamp(0.0, 1.0)) as u64);
        Ok(())
    }

    /// Fragmented AAC or an incremental Ogg probe can lack a declared
    /// duration. The desktop already knows the target on the catalog timeline.
    pub fn seek_to_ms(&self, position_ms: u64) {
        let target = if self.duration.is_zero() { position_ms } else {
            position_ms.min(self.duration.as_millis() as u64)
        };
        self.shared.seeking.store(true, Ordering::SeqCst);
        self.shared.publish((0,0));
        self.shared.seek_ms.store(target, Ordering::SeqCst);
        self.shared.position_ms.store(target, Ordering::SeqCst);
        crate::catalog::playback_debug(format_args!("stage=seek_request position_ms={target}"));
    }

    /// Positive duration fades in, negative fades out, zero restores normal gain.
    pub fn set_fade_ms(&self, duration: i32) {
        self.shared.fade_ms.store(duration, Ordering::Relaxed);
    }

    pub fn replace_after_first_pcm(&self, old: &Self) {
        let _ = self.shared.predecessor.set(old.shared.retiring.clone());
        self.set_fade_ms(40);
    }

    pub fn cancel_replacement(&self) {
        self.shared.retiring.store(false, Ordering::Release);
        self.shared.transition_frames.store(0, Ordering::Relaxed);
        self.set_fade_ms(0);
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared
            .volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::SeqCst);
    }

    /// Apply rate/pitch at the next decoded packet boundary.
    pub fn set_rate(&self, rate: f32, pitch: f32, linked: bool) {
        if let Ok(mut config) = self.shared.rate.lock() { *config = RateConfig::new(rate, pitch, linked); }
    }

    /// Apply EQ/reverb at the next decoded packet boundary.
    pub fn set_mix(&self, mono: bool, balance: i8, normalization: Option<u8>) {
        if let Ok(mut config) = self.shared.effects.lock() {
            config.mono = mono;
            config.balance = f32::from(balance.clamp(-100, 100)) / 100.;
            config.normalization = normalization;
        }
    }

    pub fn set_effects(&self, eq_enabled: bool, gains: &[f32], reverb_enabled: bool, reverb_level: f32) {
        if let Ok(mut config) = self.shared.effects.lock() {
            *config = PcmEffectsConfig {
                gains: if eq_enabled { normalize_eq_gains(gains) } else { [0.0; 10] },
                wet: if reverb_enabled && reverb_level.is_finite() { reverb_level.clamp(0.0, 1.0) } else { 0.0 },
                ..*config
            };
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

impl Drop for StreamingPlayer {
    fn drop(&mut self) {
        self.stop_thread();
    }
}

#[cfg(target_os = "linux")]
fn spawn_sink(sample_rate: u32, channels: usize, output_id: &str) -> Result<Child, String> {
    let mut command = Command::new("pw-cat");
    if let Some(target) = output_id.strip_prefix("pw:").map(std::ffi::OsString::from).or_else(|| std::env::var_os("ORYVA_UI_PIPEWIRE_TARGET")) {
        command.arg("--target").arg(target);
    }
    command.args([
            "--playback",
            "--raw",
            "--format",
            "f32",
            "--rate",
            &sample_rate.to_string(),
            "--channels",
            &channels.to_string(),
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn pw-cat: {error}"))
}

enum OutputSink {
    #[cfg(test)]
    Test(Arc<Mutex<Vec<f32>>>),
    #[cfg(any(target_os = "linux", all(test, unix)))]
    Pipe { stdin: Option<std::process::ChildStdin>, child: Arc<Mutex<Option<Child>>>, rate: u32, channels: usize },
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    Native(desktop_output::NativeOutput),
}

impl OutputSink {
    fn open(child: Arc<Mutex<Option<Child>>>, rate: u32, channels: usize, shared: &Arc<Shared>) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            let force_pipe = shared.output_id.starts_with("pw:") || shared.output_id.is_empty() && (std::env::var_os("ORYVA_UI_PIPEWIRE_TARGET").is_some()
                || std::env::var_os("ORYVA_AUDIO_BACKEND").as_deref() == Some(std::ffi::OsStr::new("pipewire")));
            let native_error = if force_pipe { None } else {
                match desktop_output::NativeOutput::open(rate, channels, shared.clone()) {
                    Ok(output) => return Ok(Self::Native(output)),
                    Err(error) if shared.output_id.starts_with("cpal:") => return Err(error),
                    Err(error) => Some(error),
                }
            };
            if shared.stop.load(Ordering::Acquire) { return Err("Audio startup cancelled".into()); }
            let result = Self::open_pipe(child, rate, channels, shared);
            return result.map_err(|error| native_error.map_or(error.clone(), |native| format!("{native}; PipeWire fallback: {error}")));
        }
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "android"))]
        { let _ = child; return desktop_output::NativeOutput::open(rate, channels, shared.clone()).map(Self::Native); }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
        { let _ = (child, rate, channels, shared); Err("Audio output is not yet available on this platform".into()) }
    }

    #[cfg(target_os = "linux")]
    fn open_pipe(child: Arc<Mutex<Option<Child>>>, rate: u32, channels: usize, shared: &Shared) -> Result<Self, String> {
        let mut slot = child.lock().map_err(|_| "audio sink lock poisoned")?;
        if shared.stop.load(Ordering::Acquire) { return Err("Audio startup cancelled".into()); }
        let mut process = spawn_sink(rate, channels, &shared.output_id)?;
        let stdin = process.stdin.take().ok_or("missing audio pipe")?;
        *slot = Some(process);
        drop(slot);
        Ok(Self::Pipe { stdin: Some(stdin), child, rate, channels })
    }

    fn write(&mut self, samples: &[f32], shared: &Shared) -> Result<bool, String> {
        self.write_pcm(samples, shared).inspect_err(|_| {
            shared.outcome.store(OUTPUT_FAILED, Ordering::SeqCst);
        })
    }

    fn write_pcm(&mut self, samples: &[f32], shared: &Shared) -> Result<bool, String> {
        match self {
            #[cfg(test)]
            Self::Test(samples_out) => {
                samples_out.lock().unwrap().extend_from_slice(samples);
                shared.consumed_pcm();
                Ok(true)
            }
            #[cfg(any(target_os = "linux", all(test, unix)))]
            Self::Pipe { stdin, channels, rate, .. } => {
                stdin.as_mut().ok_or("audio pipe closed")?.write_all(bytemuck_f32(samples))
                    .map_err(|error| format!("write PCM: {error}"))?;
                // pw-cat has no consumption callback; submission is the closest clock.
                if let Ok(mut window) = shared.vibe_window.try_lock() {
                    window.push(samples, *channels, *rate);
                }
                shared.consumed_pcm();
                Ok(true)
            }
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
            Self::Native(output) => output.write(samples, shared),
        }
    }

    fn reset(&mut self, shared: &Shared) -> Result<(), String> {
        #[cfg(not(target_os = "linux"))]
        let _ = shared;
        match self {
            #[cfg(test)]
            Self::Test(samples) => samples.lock().unwrap().clear(),
            #[cfg(target_os = "linux")]
            Self::Pipe { stdin, child, rate, channels } => {
                // A raw PipeWire pipe has no flush/seek command. Close the old
                // stream so audio queued before the seek cannot play afterwards.
                let mut slot = child.lock().map_err(|_| "audio sink lock poisoned")?;
                stdin.take();
                if let Some(mut old) = slot.take() {
                    let _ = old.kill();
                    let _ = old.wait();
                }
                if shared.stop.load(Ordering::SeqCst) { return Ok(()); }
                let mut fresh = spawn_sink(*rate, *channels, &shared.output_id)?;
                let fresh_stdin = fresh.stdin.take().ok_or("missing audio pipe")?;
                *slot = Some(fresh);
                *stdin = Some(fresh_stdin);
            }
            #[cfg(all(test, unix, not(target_os = "linux")))]
            Self::Pipe { .. } => {}
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
            Self::Native(output) => output.reset(),
        }
        Ok(())
    }

    fn drain(&mut self, shared: &Shared) -> Result<bool, String> {
        match self {
            #[cfg(test)]
            Self::Test(_) => Ok(true),
            #[cfg(any(target_os = "linux", all(test, unix)))]
            Self::Pipe { stdin, child, .. } => {
                if let Some(mut stdin) = stdin.take() {
                    stdin.flush().map_err(|error| format!("flush PCM: {error}"))?;
                }
                wait_for_sink(child, shared)
            }
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
            Self::Native(output) => output.drain(shared),
        }
    }
}

/// Poll without holding a lock across the wait: stop_thread must be able to
/// terminate the sink even while it drains or the device has disappeared.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn wait_for_sink(child: &Mutex<Option<Child>>, shared: &Shared) -> Result<bool, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !shared.stop.load(Ordering::SeqCst) {
        if shared.seek_ms.load(Ordering::SeqCst) != SEEK_NONE { return Ok(false); }
        let status = {
            let mut slot = child.lock().map_err(|_| "audio sink lock poisoned")?;
            let Some(process) = slot.as_mut() else { return Ok(true); };
            process.try_wait().map_err(|error| format!("wait for audio sink: {error}"))?
        };
        if let Some(status) = status {
            return if status.success() { Ok(true) } else { Err(format!("audio sink exited: {status}")) };
        }
        if std::time::Instant::now() >= deadline {
            return Err("audio sink did not finish draining".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PcmEffectsConfig {
    gains: [f32; 10],
    wet: f32,
    mono: bool,
    balance: f32,
    normalization: Option<u8>,
}

impl PcmEffectsConfig {
    fn reverb_active(self) -> bool { self.wet > 0.01 }
}

/// Per-decoder effect state, never shared across tracks or stereo channels.
/// An entirely flat, dry signal follows the old PCM path unchanged.
struct PcmEffects {
    eq: Equalizer,
    reverb: Reverb,
    limiter: Limiter,
    config: PcmEffectsConfig,
    boost: bool,
    sample_rate: f32,
    energy: f64,
    measured: u64,
    gain: f32,
}

impl PcmEffects {
    fn new(sample_rate: f32) -> Self {
        Self {
            eq: Equalizer::new(sample_rate),
            reverb: Reverb::new(sample_rate),
            limiter: Limiter::new(),
            config: PcmEffectsConfig::default(),
            boost: false,
            sample_rate,
            energy: 0.,
            measured: 0,
            gain: 1.,
        }
    }

    fn configure(&mut self, config: PcmEffectsConfig) {
        if self.config == config { return; }
        if config.normalization.is_none() {
            self.energy = 0.;
            self.measured = 0;
            self.gain = 1.;
        }
        self.eq.set_enabled(config.gains.iter().any(|gain| *gain != 0.0));
        self.eq.set_gains(config.gains);
        self.boost = config.gains.iter().any(|gain| *gain > 0.0);
        if self.config.reverb_active() && !config.reverb_active() {
            self.reverb.clear_history();
        }
        self.reverb.set_mix(config.wet);
        self.config = config;
    }

    fn process(&mut self, samples: &mut [f32], channels: usize) {
        let mix = self.config;
        if !(channels == 1 || channels == 2) ||
            (!self.eq.is_active() && !mix.reverb_active() && mix.normalization.is_none() && !mix.mono && mix.balance == 0.) { return; }
        let mut step = 0.;
        if let Some(level) = mix.normalization && !samples.is_empty() {
            // Running track RMS, gated below -60 dBFS. Never scan ahead or amplify silence.
            let power = samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>();
            if power > samples.len() as f64 * 1e-6 {
                self.energy += power;
                self.measured += samples.len() as u64;
                let rms = (self.energy / self.measured as f64).sqrt() as f32;
                // Normal preserves mastered levels; Loud adds 3 dB before peak limiting.
                let normal = (0.2512 / rms).clamp(1., 4.);
                let target = match level {
                    0 => (0.0631 / rms).clamp(0.1, 2.),
                    2 => normal * 1.4125,
                    _ => normal,
                };
                let ramp = if target < self.gain { 0.08 } else { 0.5 };
                step = (target - self.gain) / (self.sample_rate * ramp).max((samples.len() / channels) as f32);
            }
        }
        let balance = if mix.mono { 0. } else { mix.balance };
        let left = 1. - balance.max(0.);
        let right = 1. + balance.min(0.);
        for frame in samples.chunks_exact_mut(channels) {
            let mut l = frame[0];
            let mut r = if channels == 2 { frame[1] } else { l };
            if channels == 2 {
                let mut left = [l];
                let mut right = [r];
                self.eq.process_stereo(&mut left, &mut right);
                l = left[0]; r = right[0];
            } else {
                l = self.eq.process_mono(l); r = l;
            }
            if mix.reverb_active() {
                let (wet_l, wet_r) = self.reverb.process_frame(l, r);
                l += wet_l; r += wet_r;
            }
            if mix.mono && channels == 2 { l = (l + r) * 0.5; r = l; }
            self.gain += step;
            l *= self.gain;
            r *= self.gain;
            if channels == 2 { l *= left; r *= right; }
            if self.boost || mix.normalization.is_some() {
                (l, r) = self.limiter.process_stereo(l, r);
            }
            if channels == 1 { l = (l + r) * 0.5; }
            frame[0] = l;
            if channels == 2 { frame[1] = r; }
        }
    }
}

// Open only the chosen indexed segment, while retaining the original byte
// coordinates and AAC initialization. Symphonia sees its timeline as relative
// to this segment, so translate the requested timestamp before accurate seek.
fn indexed_seek(remote: &RemoteSeek, target_ms: u64, track_id: u32, sample_rate: u64)
    -> Result<Option<(AudioSource, u64, u64)>, String> {
    let RemoteSeek { audio: remote, cancelled, index: RemoteIndex::FragmentedMp4 } = remote else { return Ok(None); };
    let seekable = Arc::new(AtomicBool::new(false));
    let Some((source, base_ms)) = remote.indexed_mp4_at(target_ms, cancelled.clone(), seekable.clone())? else { return Ok(None); };
    let mut source = open_media_source(Box::new(source), Some("m4a"))?;
    seekable.store(true, Ordering::Relaxed);
    if source.track_id != track_id || u64::from(source.sample_rate) != sample_rate {
        return Err("Indexed MP4 track parameters changed".into());
    }
    let target = seek_ms(source.format.as_mut(), track_id, target_ms.saturating_sub(base_ms))
        .map_err(|error| format!("Indexed MP4 seek failed: {error}"))?;
    Ok(Some((source, target, base_ms)))
}

fn pace_output(shared: &Shared, started: std::time::Instant, target_ms: u64) {
    let deadline = Duration::from_millis(target_ms.saturating_sub(150));
    while !shared.stop.load(Ordering::SeqCst) {
        let Some(left) = deadline.checked_sub(started.elapsed()) else { break };
        // A stop between the check and park leaves an unpark token. Recheck
        // the clock after spurious wakeups to preserve the same lead.
        std::thread::park_timeout(left);
    }
}

// Count output frames so pauses freeze the envelope and both channels share
// the same gain. Apply after effects and time stretching, including their tail.
#[derive(Default)]
struct Fade {
    command: i32,
    elapsed: u64,
}

impl Fade {
    fn apply(&mut self, shared: &Shared, samples: &mut [f32], channels: usize, rate: u64) {
        let volume = f32::from_bits(shared.volume.load(Ordering::SeqCst));
        let command = if shared.output_hz.load(Ordering::Relaxed) == 0 && shared.retiring.load(Ordering::Acquire) {
            -40
        } else { shared.fade_ms.load(Ordering::Relaxed) };
        if self.command != command {
            self.command = command;
            self.elapsed = 0;
        }
        let length = u64::from(command.unsigned_abs()) * rate / 1000;
        if self.elapsed >= length {
            if command < 0 {
                samples.fill(0.);
            } else if (volume - 1.0).abs() > f32::EPSILON {
                for sample in samples { *sample *= volume; }
            }
            return;
        }
        for frame in samples.chunks_exact_mut(channels) {
            let t = self.elapsed.min(length) as f32 / length as f32;
            let gain = volume * if command < 0 { 1.0 - t } else { t };
            for sample in frame { *sample *= gain; }
            self.elapsed += 1;
        }
    }
}

#[test]
fn complementary_fades_span_packets_and_preserve_master_volume() {
    let shared = Shared::new();
    shared.volume.store(0.5f32.to_bits(), Ordering::Relaxed);
    for (duration, expected) in [(5000, [0, 100, 200, 300, 400, 500]), (-5000, [500, 400, 300, 200, 100, 0])] {
        let mut fade = Fade::default();
        shared.fade_ms.store(duration, Ordering::Relaxed);
        let mut pcm = [1.; 12];
        for packet in pcm.chunks_mut(4) { fade.apply(&shared, packet, 2, 1); }
        for (frame, value) in pcm.chunks_exact(2).zip(expected) {
            assert_eq!(frame[0], frame[1]);
            assert!((frame[0] - value as f32 / 1000.).abs() <= 0.000001);
        }
        shared.fade_ms.store(0, Ordering::Relaxed);
        pcm.fill(1.);
        fade.apply(&shared, &mut pcm, 2, 1);
        assert_eq!(pcm, [0.5; 12]);
    }
}

fn decode_loop(
    mut format: Box<dyn FormatReader>,
    mut decoder: Box<dyn Decoder>,
    track_id: u32,
    sample_rate: u64,
    output: &mut OutputSink,
    shared: &Shared,
    mut remote_seek: Option<RemoteSeek>,
) -> Result<(), String> {
    let mut using_index = false;
    let mut seek_started: Option<std::time::Instant> = None;
    let mut written_frames: u64 = 0;
    let mut submitted_frames: u64 = 0;
    let mut meter = Meter::default();
    let mut output_started = false;
    let time_base = format.tracks().iter().find(|track| track.id == track_id)
        .and_then(|track| track.codec_params.time_base)
        .unwrap_or_else(|| symphonia::core::units::TimeBase::new(1, sample_rate as u32));
    let mut seek_target_ts = (shared.media_start > 0).then_some(shared.media_start);
    let mut buffer: Option<(SampleBuffer<f32>, symphonia::core::audio::SignalSpec)> = None;
    let mut started = std::time::Instant::now();
    let mut pace_frames: u64 = 0;
    let mut rate_processor: Option<(usize, RateProcessor)> = None;
    let mut rate = RateConfig::default();
    let mut stretched = Vec::new();
    let mut pause_started: Option<std::time::Instant> = None;
    let mut effects = PcmEffects::new(sample_rate.max(1) as f32);
    let mut fade = Fade::default();

    loop {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let seek = shared.seek_ms.swap(SEEK_NONE, Ordering::SeqCst);
        if seek != SEEK_NONE {
            if output_started { output.reset(shared)?; }
            shared.consumed_frames.store(0, Ordering::Relaxed);
            meter = Meter::default();
            shared.publish((0,0));
            shared.last_output.store(0, Ordering::Release);
            let seek_start = std::time::Instant::now();
            if let Some(remote) = &mut remote_seek && let RemoteIndex::Deferred(extension) = remote.index {
                let reader = remote.audio.open(remote.cancelled.clone());
                let source = open_media_source(Box::new(reader), Some(extension))?;
                if source.track_id != track_id || u64::from(source.sample_rate) != sample_rate {
                    return Err("Remote audio track parameters changed".into());
                }
                format = source.format;
                decoder = source.decoder;
                remote.index = RemoteIndex::Standard;
            }
            let fast = match remote_seek.as_ref() {
                Some(remote) => match indexed_seek(remote, seek, track_id, sample_rate) {
                    Ok(result) => result,
                    Err(error) if shared.stop.load(Ordering::Relaxed) || remote.audio.terminal_read() || error.contains("HTTP 429") => return Err(error),
                    Err(error) => {
                        crate::catalog::playback_debug(format_args!("stage=seek_index_failed error={error}"));
                        None
                    }
                },
                None => None,
            };
            let result: Result<u64, String> = if let Some((source, target_ts, base_ms)) = fast {
                format = source.format;
                decoder = source.decoder;
                using_index = true;
                crate::catalog::playback_debug(format_args!("stage=seek_index position_ms={seek} fragment_ms={base_ms} elapsed_ms={}", seek_start.elapsed().as_millis()));
                Ok(target_ts)
            } else {
                if using_index {
                    // The current reader's timestamps are fragment-relative.
                    // Restore the full timeline before a normal fallback seek.
                    if let Some(RemoteSeek { audio: remote, cancelled, .. }) = &remote_seek {
                        let seekable = Arc::new(AtomicBool::new(false));
                        let source = open_media_source(Box::new(remote.open_with_seekability(cancelled.clone(), seekable.clone())), Some("m4a"))
                            .or_else(|_| open_media_source(Box::new(remote.open(cancelled.clone())), Some("m4a")))?;
                        seekable.store(true, Ordering::Relaxed);
                        format = source.format;
                        decoder = source.decoder;
                    }
                    using_index = false;
                }
                crate::catalog::playback_debug(format_args!("stage=seek_fallback position_ms={seek}"));
                seek_ms(format.as_mut(), track_id, seek)
            };
            if let Ok(target_ts) = result {
                seek_target_ts = Some(target_ts.saturating_add(shared.media_start));
                seek_started = Some(seek_start);
                decoder.reset();
                effects = PcmEffects::new(sample_rate.max(1) as f32);
                if let Ok(mut window) = shared.vibe_window.try_lock() { *window = Default::default(); }
                if let Ok(mut spectrum) = shared.spectrum.try_lock() { spectrum.reset(); }
                written_frames = seek * sample_rate / 1000;
                if shared.seek_ms.load(Ordering::SeqCst) == SEEK_NONE {
                    shared.position_ms.store(seek, Ordering::SeqCst);
                }
                if !shared.playing.load(Ordering::SeqCst) && shared.seek_ms.load(Ordering::SeqCst) == SEEK_NONE {
                    shared.seeking.store(false, Ordering::SeqCst);
                }
                crate::catalog::playback_debug(format_args!("stage=seek_ready position_ms={seek} elapsed_ms={}", seek_start.elapsed().as_millis()));
                pace_frames = 0;
                rate_processor = None;
                started = std::time::Instant::now();
                pause_started = None;
            } else if let Err(error) = result {
                // Keep the user's requested position if a missing range
                // interrupted a seek and the replacement will perform it.
                if shared.seek_ms.load(Ordering::SeqCst) == SEEK_NONE
                    && !remote_seek.as_ref().is_some_and(|remote| shared.needs_refresh(&remote.audio)) {
                    shared.position_ms.store(written_frames * 1000 / sample_rate.max(1), Ordering::SeqCst);
                }
                return Err(format!("audio seek failed: {error}"));
            }
        }
        if shared.seek_ms.load(Ordering::SeqCst) != SEEK_NONE { continue; }
        if !shared.playing.load(Ordering::SeqCst) {
            if pause_started.is_none() {
                pause_started = Some(std::time::Instant::now());
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if let Some(paused) = pause_started.take() {
            started += paused.elapsed();
        }
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                if let Some((channels, processor)) = rate_processor.as_mut() {
                    stretched.clear();
                    processor.flush(&mut stretched);
                    effects.process(&mut stretched, *channels);
                    fade.apply(shared, &mut stretched, *channels, sample_rate);
                    if !stretched.is_empty() {
                        output_started = true;
                        if !output.write(&stretched, shared)? { continue; }
                        submitted_frames += (stretched.len() / *channels) as u64;
                        shared.submitted_ms.store(submitted_frames * 1000 / sample_rate.max(1), Ordering::Relaxed);
                    }
                }
                if shared.seek_ms.load(Ordering::SeqCst) == SEEK_NONE {
                    shared.position_ms.store(written_frames * 1000 / sample_rate.max(1), Ordering::SeqCst);
                }
                if output.drain(shared)? {
                    if !shared.stop.load(Ordering::Acquire) { shared.publish(meter.rates()); }
                    break;
                }
                continue;
            }
            // A new seek supersedes a failed packet read. Reposition the
            // demuxer rather than retrying a partially consumed packet.
            Err(SymphoniaError::IoError(_)) if shared.seek_ms.load(Ordering::SeqCst) != SEEK_NONE
                && remote_seek.as_ref().is_some_and(|remote| !remote.audio.terminal_read()) => continue,
            Err(error) => return Err(format!("read packet: {error}")),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(audio) => {
                let spec = *audio.spec();
                let total_frames = audio.frames();
                #[cfg(test)]
                if std::env::var_os("ORYVA_PACKET_TRACE").is_some() {
                    use sha2::{Digest, Sha256};
                    eprintln!("PACKET {} {} {} {} {} {} {} {} {:x}", packet.ts(), packet.dur(), packet.buf().len(),
                        total_frames, packet.trim_start(), packet.trim_end(), time_base.numer, time_base.denom, Sha256::digest(packet.buf()));
                }
                let capacity = audio.capacity();
                if buffer.as_ref().is_none_or(|(buffer, previous_spec)| {
                    *previous_spec != spec || buffer.capacity() < capacity * spec.channels.count()
                }) {
                    buffer = Some((SampleBuffer::<f32>::new(capacity as u64, spec), spec));
                }
                let (buffer, _) = buffer.as_mut().unwrap();
                buffer.copy_interleaved_ref(audio);
                let channels = spec.channels.count().max(1);
                if let Ok(config) = shared.effects.try_lock() { effects.configure(*config); }
                // Accurate seek reaches the packet at/before the requested
                // timestamp, not necessarily its exact first sample. Discard
                // decoder preroll before submitting PCM to the output stream.
                let skip = seek_target_ts.map_or(0, |target|
                    preroll_frames(target, packet.ts(), time_base, sample_rate, total_frames));
                let part = Payload::packet(&packet, time_base, spec.rate, total_frames, skip);
                if skip >= total_frames || part.seconds <= 0. { continue; }
                seek_target_ts = None;
                let frames = ((part.seconds * f64::from(spec.rate)).round() as usize).min(total_frames - skip);
                if frames == 0 { continue; }
                meter.push(part);
                let samples = &mut buffer.samples_mut()[skip * channels..(skip + frames) * channels];
                if let Ok(config) = shared.rate.try_lock() { rate = *config; }
                let samples = if !rate.is_dry() || rate_processor.as_ref().is_some_and(|(_, p)| !p.is_idle()) {
                    if rate_processor.as_ref().is_none_or(|(c, _)| *c != channels) {
                        rate_processor = Some((channels, RateProcessor::new(sample_rate as f32, channels)));
                    }
                    rate_processor.as_mut().unwrap().1.process(samples, rate, &mut stretched);
                    stretched.as_mut_slice()
                } else { samples };
                let output_frames = samples.len() / channels;
                if output_frames == 0 {
                    written_frames += frames as u64;
                    continue;
                }
                effects.process(samples, channels);
                fade.apply(shared, samples, channels, sample_rate);
                if shared.seek_ms.load(Ordering::SeqCst) != SEEK_NONE { continue; }
                output_started = true;
                if !output.write(samples, shared)? { continue; }
                if let Some(seek_start) = seek_started.take() {
                    if shared.seek_ms.load(Ordering::SeqCst) == SEEK_NONE {
                        shared.seeking.store(false, Ordering::SeqCst);
                    }
                    crate::catalog::playback_debug(format_args!("stage=seek_pcm elapsed_ms={}", seek_start.elapsed().as_millis()));
                }
                if submitted_frames == 0 {
                    crate::catalog::playback_debug(format_args!("stage=first_pcm frames={output_frames} sample_rate={sample_rate} channels={channels}"));
                    if let Some(remote) = &remote_seek {
                        remote.audio.fill_in_background(remote.cancelled.clone(), shared.seeking.clone());
                    }
                }
                written_frames += frames as u64;
                submitted_frames += output_frames as u64;
                pace_frames += output_frames as u64;
                shared.submitted_ms.store(submitted_frames * 1000 / sample_rate.max(1), Ordering::Relaxed);
                let played_ms = written_frames * 1000 / sample_rate.max(1);
                if shared.seek_ms.load(Ordering::SeqCst) == SEEK_NONE {
                    shared.position_ms.store(played_ms, Ordering::SeqCst);
                }
                // Keep the submission close to real time so the pipe cannot
                // swallow a whole track ahead of playback.
                let target = pace_frames * 1000 / sample_rate.max(1);
                pace_output(shared, started, target);
                let backend = shared.output_hz.load(Ordering::Relaxed);
                let consumed = if backend == 0 { target.min(started.elapsed().as_millis() as u64) }
                    else { shared.consumed_frames.load(Ordering::Relaxed) * 1000 / u64::from(backend) };
                if let Some(rates) = meter.progress(target, consumed) { shared.publish(rates); }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                if let Some((channels, processor)) = rate_processor.as_mut() {
                    stretched.clear();
                    processor.flush(&mut stretched);
                    effects.process(&mut stretched, *channels);
                    fade.apply(shared, &mut stretched, *channels, sample_rate);
                    if !stretched.is_empty() {
                        output_started = true;
                        if !output.write(&stretched, shared)? { continue; }
                        submitted_frames += (stretched.len() / *channels) as u64;
                        shared.submitted_ms.store(submitted_frames * 1000 / sample_rate.max(1), Ordering::Relaxed);
                    }
                }
                if shared.seek_ms.load(Ordering::SeqCst) == SEEK_NONE {
                    shared.position_ms.store(written_frames * 1000 / sample_rate.max(1), Ordering::SeqCst);
                }
                if output.drain(shared)? {
                    if !shared.stop.load(Ordering::Acquire) { shared.publish(meter.rates()); }
                    break;
                }
                continue;
            }
            Err(error) => return Err(format!("decode packet: {error}")),
        }
    }
    Ok(())
}

/// Zero-copy view of a float slice as bytes (no additional allocation).
#[cfg(any(target_os = "linux", all(test, unix)))]
fn bytemuck_f32(samples: &[f32]) -> &[u8] {
    // Safety: f32 has no padding and the slice is contiguous; the returned
    // byte slice borrows the same memory for the same lifetime.
    unsafe {
        std::slice::from_raw_parts(samples.as_ptr() as *const u8, std::mem::size_of_val(samples))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires ORYVA_PACKET_FIXTURES and a configured audio sink"]
    fn audit_packet_fixtures() {
        let root = PathBuf::from(std::env::var_os("ORYVA_PACKET_FIXTURES").unwrap());
        let mut player = StreamingPlayer::new().unwrap();
        player.set_volume(0.);
        for name in ["ref.m4a","ref.webm","ref.flac","ref-alac.m4a","ref.mp3","ref.ogg","ref.wav","from-aac.flac"] {
            eprintln!("FIXTURE {name}");
            let path = root.join(name);
            let cache = cached_format(&path).unwrap();
            player.prepare_file_at(&path,0).unwrap();
            assert_eq!(player.measured_bps(), (0,0));
            let label = player.stream_format();
            player.play();
            let start = std::time::Instant::now();
            while !player.finished() && !player.failed() && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(player.finished(), "{name}");
            assert_eq!(player.stream_format(), label);
            let (avg, current) = player.measured_bps();
            eprintln!("AUDIT {name} avg={avg} current={current} cache={} {:?} backend={:?} first_us={:?}", cache.kbps, label, player.backend_format(), player.shared.first_output_us.load(Ordering::Relaxed));
            assert!(avg > 0);
            assert_eq!(avg, current);
            assert_eq!(label.bits, label.lossless_codec().then_some(16));
            assert_eq!(label.channels, Some(2));
        }
    }

    #[test]
    #[ignore = "requires FFmpeg with libmp3lame and an audio sink"]
    fn measured_mp3_320_and_flac_format() {
        for (ext, codec) in [("mp3", "libmp3lame"), ("flac", "flac")] {
            let file = tempfile::Builder::new().suffix(&format!(".{ext}")).tempfile().unwrap();
            let mut command = std::process::Command::new("ffmpeg");
            command.args(["-loglevel", "error", "-y", "-f", "lavfi", "-i",
                "anoisesrc=duration=3:sample_rate=44100:seed=42:amplitude=0.01", "-ac", "2",
                "-sample_fmt", if ext == "mp3" { "s16p" } else { "f32" }, "-c:a", codec]);
            if ext == "mp3" { command.args(["-b:a", "320k"]); }
            assert!(command.arg(file.path()).status().unwrap().success());
            let mut player = StreamingPlayer::new().unwrap();
            player.set_volume(0.);
            player.play_file(file.path()).unwrap();
            let start = std::time::Instant::now();
            while player.kbps() == 0 && !player.finished() && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(10));
            }
            eprintln!("{} {} kbps {:?} bit {:?} Hz", player.codec, player.kbps(), player.bits, player.source_hz);
            assert_eq!(player.source_hz, Some(44100));
            assert_eq!(player.codec, ext.to_ascii_uppercase());
            if ext == "mp3" { assert_eq!(player.kbps(), 320); }
            else { assert_eq!(player.bits, Some(16)); }
        }
    }

    use super::*;

    #[test]
    fn stopping_wakes_a_decoder_waiting_for_its_next_packet() {
        let mut player = StreamingPlayer::new().unwrap();
        let shared = player.shared.clone();
        let (ready, waiting) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        player.thread = Some(std::thread::spawn(move || {
            ready.send(()).unwrap();
            pace_output(&shared, std::time::Instant::now(), 5000);
            let _ = done.send(());
        }));
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        player.request_stop();
        finished.recv_timeout(Duration::from_secs(1)).expect("decoder remained parked");
    }

    #[test]
    fn truncated_webm_seek_table_returns_an_error_without_unwinding() {
        let file = tempfile::Builder::new().suffix(".webm").tempfile().unwrap();
        let bytes = include_bytes!("test-silence.webm");
        std::fs::write(file.path(), &bytes[..111]).unwrap();
        assert!(validate_audio_file(file.path()).is_err());
        assert!(validate_audio_file_at(file.path(), 80).is_err());
        assert!(open_source(file.path()).is_err());
        std::fs::write(file.path(), bytes).unwrap();
        validate_audio_file_at(file.path(), 80).unwrap();
    }

    #[test]
    fn native_decoder_accepts_synthetic_webm_opus() {
        // 150 ms stereo silence generated with ffmpeg anullsrc + libopus.
        let mut file = tempfile::Builder::new().suffix(".webm").tempfile().unwrap();
        file.write_all(include_bytes!("test-silence.webm")).unwrap();
        file.flush().unwrap();
        validate_audio_file(file.path()).unwrap();
        assert_eq!(open_source(file.path()).unwrap().duration.as_millis(), 158);
        validate_audio_file_at(file.path(), 80).unwrap();
        assert!(validate_audio_file_at(file.path(), 200).is_err());
    }

    #[test]
    fn webm_starts_without_requesting_the_cues_at_the_end() {
        let bytes = include_bytes!("test-silence.webm");
        // The SeekHead points to Cues after the first audio cluster. A
        // speculative read of that tail was refused, but the intro is valid.
        let cues = bytes.windows(4).rposition(|b| b == b"\x1c\x53\xbb\x6b").unwrap();
        let audio = crate::remote_audio::tests::cached_prefix(&bytes[..cues], bytes.len() as u64, Some(403));
        let mut remote = RemoteSeek { audio, cancelled: Default::default(), index: RemoteIndex::Standard };
        let mut source = open_remote_source(&mut remote, Some("webm")).unwrap();
        let packet = source.format.next_packet().unwrap();
        assert!(source.decoder.decode(&packet).unwrap().frames() > 0);
        assert!(!remote.audio.terminal_read());
        assert!(matches!(remote.index, RemoteIndex::Deferred("webm")));
        assert_eq!(source.duration.as_millis(), 158);
    }

    #[test]
    fn track_selection_skips_a_stream_the_decoder_cannot_open() {
        use symphonia::core::{audio::Channels, codecs::{CodecParameters, CODEC_TYPE_PCM_S16LE}};
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_PCM_S16LE);
        let first = AudioTrack::new(1, params.clone());
        params.with_sample_rate(48000).with_channels(Channels::FRONT_LEFT)
            .with_bits_per_sample(16).with_max_frames_per_packet(1024);
        let tracks = [first, AudioTrack::new(2, params)];
        assert_eq!(decodable_track(&tracks).unwrap().0.id, 2);
    }

    #[test]
    fn native_decoder_accepts_synthetic_ogg_opus() {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode("T2dnUwACAAAAAAAAAAA0F4I/AAAAAIvomloBE09wdXNIZWFkAQI4AYC7AAAAAABPZ2dTAAAAAAAAAAAAADQXgj8BAAAAO2D4bQE9T3B1c1RhZ3MMAAAATGF2ZjYxLjcuMTAzAQAAAB0AAABlbmNvZGVyPUxhdmM2MS4xOS4xMDEgbGlib3B1c09nZ1MABPgTAAAAAAAANBeCPwIAAADuSsr3BgMDAwMDA/z//vz//vz//vz//vz//vz//g==").unwrap();
        for suffix in [".ogg", ".oga"] {
            let mut file = tempfile::Builder::new().suffix(suffix).tempfile().unwrap();
            file.write_all(&bytes).unwrap();
            file.flush().unwrap();
            validate_audio_file(file.path()).unwrap();
            let library = tempfile::tempdir().unwrap();
            let record = crate::local_media::import(library.path(), file.path()).unwrap();
            let stored = crate::local_media::audio_path(library.path(), &record.track.id).unwrap();
            validate_audio_file(&stored).unwrap();
        }
    }


    #[test]
    fn indexed_mp4_seeks_directly_to_fragment_and_back() {
        use base64::Engine;
        use std::{io::{BufRead, BufReader}, net::TcpListener};
        // Synthetic 600 ms stereo silence, ffmpeg global_sidx + empty_moov.
        let bytes = base64::engine::general_purpose::STANDARD.decode(
            "AAAAHGZ0eXBpc281AAACAGlzbzVpc282bXA0MQAAArxtb292AAAAbG12aGQAAAAAAAAAAAAAAAAAAAPoAAAAAAABAAABAAAAAAAAAAAAAAAAAQAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACAAABv3RyYWsAAABcdGtoZAAAAAMAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAQEAAAAAAQAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAVttZGlhAAAAIG1kaGQAAAAAAAAAAAAAAAAAAKxEAAAAAFXEAAAAAAAtaGRscgAAAAAAAAAAc291bgAAAAAAAAAAAAAAAFNvdW5kSGFuZGxlcgAAAAEGbWluZgAAABBzbWhkAAAAAAAAAAAAAAAkZGluZgAAABxkcmVmAAAAAAAAAAEAAAAMdXJsIAAAAAEAAADKc3RibAAAAH5zdHNkAAAAAAAAAAEAAABubXA0YQAAAAAAAAABAAAAAAAAAAAAAgAQAAAAAKxEAAAAAAA2ZXNkcwAAAAADgICAJQABAASAgIAXQBUAAAAAAPoAAAD6AAWAgIAFEhBW5QAGgICAAQIAAAAUYnRydAAAAAAAAPoAAAD6AAAAABBzdHRzAAAAAAAAAAAAAAAQc3RzYwAAAAAAAAAAAAAAFHN0c3oAAAAAAAAAAAAAAAAAAAAQc3RjbwAAAAAAAAAAAAAAKG12ZXgAAAAgdHJleAAAAAAAAAABAAAAAQAAAAAAAAAAAAAAAAAAAGF1ZHRhAAAAWW1ldGEAAAAAAAAAIWhkbHIAAAAAAAAAAG1kaXJhcHBsAAAAAAAAAAAAAAAALGlsc3QAAAAkqXRvbwAAABxkYXRhAAAAAQAAAABMYXZmNjEuNy4xMDMAAABwc2lkeAEAAAAAAAABAACsRAAAAAAAAAAAAAAAAAAAAAAAAAAGAAAArwAAFACAAAAAAAAAigAAFACAAAAAAAAAigAAFACAAAAAAAAAigAAFACAAAAAAAAAigAAFACAAAAAAAAAgAAAB1yAAAAAAAAAeG1vb2YAAAAQbWZoZAAAAAAAAAABAAAAYHRyYWYAAAAcdGZoZAACADgAAAABAAAEAAAAABcCAAAAAAAAFHRmZHQBAAAAAAAAAAAAAAAAAAAodHJ1bgAAAgEAAAAFAAAAgAAAABcAAAAGAAAABgAAAAYAAAAGAAAAN21kYXTeAgBMYXZjNjEuMTkuMTAxAEIgCMEYOCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHAAAAGRtb29mAAAAEG1maGQAAAAAAAAAAgAAAEx0cmFmAAAAHHRmaGQAAgA4AAAAAQAABAAAAAAGAgAAAAAAABR0ZmR0AQAAAAAAAAAAABQAAAAAFHRydW4AAAABAAAABQAAAGwAAAAmbWRhdCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHAAAAGRtb29mAAAAEG1maGQAAAAAAAAAAwAAAEx0cmFmAAAAHHRmaGQAAgA4AAAAAQAABAAAAAAGAgAAAAAAABR0ZmR0AQAAAAAAAAAAACgAAAAAFHRydW4AAAABAAAABQAAAGwAAAAmbWRhdCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHAAAAGRtb29mAAAAEG1maGQAAAAAAAAABAAAAEx0cmFmAAAAHHRmaGQAAgA4AAAAAQAABAAAAAAGAgAAAAAAABR0ZmR0AQAAAAAAAAAAADwAAAAAFHRydW4AAAABAAAABQAAAGwAAAAmbWRhdCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHAAAAGRtb29mAAAAEG1maGQAAAAAAAAABQAAAEx0cmFmAAAAHHRmaGQAAgA4AAAAAQAABAAAAAAGAgAAAAAAABR0ZmR0AQAAAAAAAAAAAFAAAAAAFHRydW4AAAABAAAABQAAAGwAAAAmbWRhdCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHCEQBGCMHAAAAGxtb29mAAAAEG1maGQAAAAAAAAABgAAAFR0cmFmAAAAHHRmaGQAAgA4AAAAAQAABAAAAAAGAgAAAAAAABR0ZmR0AQAAAAAAAAAAAGQAAAAAHHRydW4AAAEBAAAAAgAAAHQAAAQAAAADXAAAABRtZGF0IRAEYIwcIRAEYIwcAAAAom1mcmEAAACKdGZyYQEAAAAAAAABAAAAAAAAAAYAAAAAAAAAAAAAAAAAAANIAQEBAAAAAAAAFAAAAAAAAAAD9wEBAQAAAAAAACgAAAAAAAAABIEBAQEAAAAAAAA8AAAAAAAAAAULAQEBAAAAAAAAUAAAAAAAAAAFlQEBAQAAAAAAAGQAAAAAAAAABh8BAQEAAAAQbWZybwAAAAAAAACi"
        ).unwrap();
        // Keep both fragments outside the cached 64 KiB probe. Insert a
        // valid free box before sidx so its relative offsets stay intact.
        let mut bytes = bytes;
        let sidx = bytes.windows(4).position(|w| w == b"sidx").unwrap() - 4;
        let padding = 65536usize - 840;
        let mut free = vec![0; padding];
        free[..4].copy_from_slice(&(padding as u32).to_be_bytes());
        free[4..8].copy_from_slice(b"free");
        bytes.splice(sidx..sidx, free);
        let size = bytes.len() as u64;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let observed = ranges.clone();
        let server = std::thread::spawn(move || {
            // The two seeks must use the cached initialization and jump
            // directly to their selected fragments, not preceding fragments.
            for _ in 0..3 {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let (mut socket, _) = loop {
                    match listener.accept() {
                        Ok(pair) => break pair,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                        Err(error) => panic!("synthetic range request missing: {error}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                socket.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&socket);
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (start, end) = value.trim().split_once('-').unwrap();
                        range = Some((start.parse::<usize>().unwrap(), end.parse::<usize>().unwrap()));
                    }
                }
                drop(reader);
                let (start, end) = range.unwrap();
                observed.lock().unwrap().push(start);
                write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nContent-Type: audio/mp4\r\nConnection: close\r\n\r\n", bytes.len(), end - start + 1).unwrap();
                let _ = socket.write_all(&bytes[start..=end]);
            }
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let remote = crate::remote_audio::RemoteAudio::probe(reqwest::blocking::Client::new(),
            reqwest::Url::parse(&format!("http://{address}/synthetic")).unwrap(), "Oryva test", Some(size), &cancel).unwrap();
        let remote = RemoteSeek { audio: remote, cancelled: cancel, index: RemoteIndex::FragmentedMp4 };
        for (ms, expected_base) in [(500, 464), (50, 0)] {
            let (mut source, _, base) = indexed_seek(&remote, ms, 0, 44100).unwrap().unwrap();
            assert_eq!(base, expected_base);
            let packet = source.format.next_packet().unwrap();
            assert!(source.decoder.decode(&packet).unwrap().frames() > 0);
        }
        server.join().unwrap();
        assert_eq!(*ranges.lock().unwrap(), vec![0, padding + 1429, padding + 840]);
    }


    fn fragmented_aac_fixture() -> Vec<u8> {
        use base64::Engine;
        // 250 ms of synthetic stereo silence, generated with ffmpeg's
        // empty_moov + default_base_moof + fragmented MP4 muxer.
        base64::engine::general_purpose::STANDARD.decode(
            "AAAAHGZ0eXBpc281AAACAGlzbzVpc282bXA0MQAAArxtb292AAAAbG12aGQAAAAAAAAAAAAAAAAAAAPoAAAAAAABAAABAAAAAAAAAAAAAAAAAQAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACAAABv3RyYWsAAABcdGtoZAAAAAMAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAQEAAAAAAQAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAVttZGlhAAAAIG1kaGQAAAAAAAAAAAAAAAAAAKxEAAAAAFXEAAAAAAAtaGRscgAAAAAAAAAAc291bgAAAAAAAAAAAAAAAFNvdW5kSGFuZGxlcgAAAAEGbWluZgAAABBzbWhkAAAAAAAAAAAAAAAkZGluZgAAABxkcmVmAAAAAAAAAAEAAAAMdXJsIAAAAAEAAADKc3RibAAAAH5zdHNkAAAAAAAAAAEAAABubXA0YQAAAAAAAAABAAAAAAAAAAAAAgAQAAAAAKxEAAAAAAA2ZXNkcwAAAAADgICAJQABAASAgIAXQBUAAAAAAPoAAAD6AAWAgIAFEhBW5QAGgICAAQIAAAAUYnRydAAAAAAAAPoAAAD6AAAAABBzdHRzAAAAAAAAAAAAAAAQc3RzYwAAAAAAAAAAAAAAFHN0c3oAAAAAAAAAAAAAAAAAAAAQc3RjbwAAAAAAAAAAAAAAKG12ZXgAAAAgdHJleAAAAAAAAAABAAAAAQAAAAAAAAAAAAAAAAAAAGF1ZHRhAAAAWW1ldGEAAAAAAAAAIWhkbHIAAAAAAAAAAG1kaXJhcHBsAAAAAAAAAAAAAAAALGlsc3QAAAAkqXRvbwAAABxkYXRhAAAAAQAAAABMYXZmNjEuNy4xMDMAAAB4bW9vZgAAABBtZmhkAAAAAAAAAAEAAABgdHJhZgAAABx0ZmhkAAIAOAAAAAEAAAQAAAAAFwIAAAAAAAAUdGZkdAEAAAAAAAAAAAAAAAAAACh0cnVuAAACAQAAAAUAAACAAAAAFwAAAAYAAAAGAAAABgAAAAYAAAA3bWRhdN4CAExhdmM2MS4xOS4xMDEAQiAIwRg4IRAEYIwcIRAEYIwcIRAEYIwcIRAEYIwcAAAAZG1vb2YAAAAQbWZoZAAAAAAAAAACAAAATHRyYWYAAAAcdGZoZAACADgAAAABAAAEAAAAAAYCAAAAAAAAFHRmZHQBAAAAAAAAAAAAFAAAAAAUdHJ1bgAAAAEAAAAFAAAAbAAAACZtZGF0IRAEYIwcIRAEYIwcIRAEYIwcIRAEYIwcIRAEYIwcAAAAbG1vb2YAAAAQbWZoZAAAAAAAAAADAAAAVHRyYWYAAAAcdGZoZAACADgAAAABAAAEAAAAAAYCAAAAAAAAFHRmZHQBAAAAAAAAAAAAKAAAAAAcdHJ1bgAAAQEAAAACAAAAdAAABAAAAAMRAAAAFG1kYXQhEARgjBwhEARgjBwAAABpbWZyYQAAAFF0ZnJhAQAAAAAAAAEAAAAAAAAAAwAAAAAAAAAAAAAAAAAAAtgBAQEAAAAAAAAUAAAAAAAAAAOHAQEBAAAAAAAAKAAAAAAAAAAEEQEBAQAAABBtZnJvAAAAAAAAAGk="
        ).unwrap()
    }

    #[test]
    fn hls_decodes_before_tail_arrives_then_seeks_across_fragments() {
        let bytes = fragmented_aac_fixture();
        let split = bytes.windows(4).enumerate().filter(|(_, s)| *s == b"moof").nth(1).unwrap().0 - 4;
        let mut file = tempfile::Builder::new().suffix(".m4a").tempfile().unwrap();
        file.write_all(&bytes[..split]).unwrap();
        validate_audio_file(file.path()).unwrap();
        let (hls, finish) = crate::soundcloud::HlsAudio::fixture(split as u64);
        let seekable = Arc::new(AtomicBool::new(false));
        let reader = hls.open(&file, Arc::default(), seekable.clone()).unwrap();
        let (tx, rx) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            rx.recv_timeout(Duration::from_secs(3)).expect("decoder waited for the tail");
            file.write_all(&bytes[split..]).unwrap();
            finish(Ok(bytes.len() as u64));
            file
        });
        let mut source = open_media_source(Box::new(reader), Some("m4a")).unwrap();
        seekable.store(true, Ordering::Relaxed);
        let packet = source.format.next_packet().unwrap();
        assert!(source.decoder.decode(&packet).unwrap().frames() > 0);
        tx.send(()).unwrap();
        for millis in [150, 0] {
            source.format.seek(symphonia::core::formats::SeekMode::Accurate,
                symphonia::core::formats::SeekTo::Time {
                    time: Time::new(0, millis as f64 / 1000.0), track_id: Some(source.track_id),
                }).unwrap();
            source.decoder.reset();
            let packet = source.format.next_packet().unwrap();
            assert!(source.decoder.decode(&packet).unwrap().frames() > 0);
        }
        let file = producer.join().unwrap();
        validate_audio_file(file.path()).unwrap();
        validate_audio_file_at(file.path(), 150).unwrap();
        assert!(validate_audio_file_at(file.path(), 1_000).is_err());
    }

    #[test]
    fn fragmented_mp4_incremental_probe_decodes_and_seeks() {
        use std::io::{Cursor, Read, Seek, SeekFrom};
        let mut bytes = fragmented_aac_fixture();
        // A trailing free atom makes a complete-file metadata scan observable.
        bytes.extend_from_slice(&(512_u32 * 1024).to_be_bytes());
        bytes.extend_from_slice(b"free");
        bytes.resize(bytes.len() + 512 * 1024 - 8, 0);
        struct ProbeSource {
            data: Cursor<Vec<u8>>,
            seekable: Arc<AtomicBool>,
            furthest: Arc<AtomicU64>,
        }
        impl Read for ProbeSource {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let read = self.data.read(out)?;
                self.furthest.fetch_max(self.data.position(), Ordering::Relaxed);
                Ok(read)
            }
        }
        impl Seek for ProbeSource {
            fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
                let pos = self.data.seek(to)?;
                self.furthest.fetch_max(pos, Ordering::Relaxed);
                Ok(pos)
            }
        }
        impl MediaSource for ProbeSource {
            fn is_seekable(&self) -> bool { self.seekable.load(Ordering::Relaxed) }
            fn byte_len(&self) -> Option<u64> { Some(self.data.get_ref().len() as u64) }
        }
        let seekable = Arc::new(AtomicBool::new(false));
        let furthest = Arc::new(AtomicU64::new(0));
        let source = ProbeSource { data: Cursor::new(bytes), seekable: seekable.clone(), furthest: furthest.clone() };
        let mut opened = open_media_source(Box::new(source), Some("m4a")).unwrap();
        assert!(furthest.load(Ordering::Relaxed) < 128 * 1024, "probe must not scan the tail");
        seekable.store(true, Ordering::Relaxed);
        let packet = opened.format.next_packet().unwrap();
        assert!(opened.decoder.decode(&packet).unwrap().frames() > 0);
        for millis in [150, 0] {
            opened.format.seek(symphonia::core::formats::SeekMode::Accurate,
                symphonia::core::formats::SeekTo::Time {
                    time: Time::new(0, millis as f64 / 1000.0), track_id: Some(opened.track_id),
                }).unwrap();
            opened.decoder.reset();
            let packet = opened.format.next_packet().unwrap();
            assert!(opened.decoder.decode(&packet).unwrap().frames() > 0);
        }
    }


    #[test]
    fn queued_samples_are_not_device_consumption() {
        let mut shared = Shared::new();
        shared.submitted_ms.store(100, Ordering::Relaxed);
        assert!(!shared.recent_pcm());
        shared.consumed_pcm();
        assert!(shared.recent_pcm());
        shared.opened_at -= Duration::from_secs(1);
        assert!(!shared.recent_pcm());
        shared.consumed_pcm();
        assert!(shared.recent_pcm());
    }

    #[test]
    fn preflight_requires_decodable_pcm_not_just_a_mime_type() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../oryva-ui/assets/data/oryva-fixture.wav");
        validate_audio_file(&fixture).unwrap();
        let mut invalid = tempfile::NamedTempFile::new().unwrap();
        invalid.write_all(b"<html>not an audio stream</html>").unwrap();
        assert!(validate_audio_file(invalid.path()).is_err());
        let mut truncated = tempfile::NamedTempFile::new().unwrap();
        truncated.write_all(&std::fs::read(fixture).unwrap()[..44]).unwrap();
        assert!(validate_audio_file(truncated.path()).is_err());
    }

    #[test]
    fn stereo_mix_balance_normalization_and_silence() {
        let mut effects = PcmEffects::new(48000.);
        let mut stereo = [0.75, -0.25, 0.0625, 0.1875];
        effects.configure(PcmEffectsConfig { mono: true, balance: -0.75, ..Default::default() });
        effects.process(&mut stereo, 2);
        assert_eq!(stereo, [0.25, 0.25, 0.125, 0.125]);
        for (balance, expected) in [(1., [0., 0.75]), (-1., [0.75, 0.])] {
            let mut frame = [0.75, 0.75];
            effects.configure(PcmEffectsConfig { balance, ..Default::default() });
            effects.process(&mut frame, 2);
            assert_eq!(frame, expected);
        }
        for input in [300., 2000., 16000.].map(|s| s / 32768.) {
            let mut fx = PcmEffects::new(48000.);
            let mut previous = 0.;
            for level in 0..=2 {
                fx.configure(PcmEffectsConfig { normalization: Some(level), ..Default::default() });
                let mut silence = [0.; 128];
                fx.process(&mut silence, 2);
                assert_eq!(silence, [0.; 128]);
                let mut samples = vec![input; 48000];
                fx.process(&mut samples, 1);
                let output = samples[47999];
                assert!(output > previous, "input={input} level={level} output={output}");
                if level == 1 { assert!(output >= input - 10. / 32768.); }
                if level == 2 { assert!((f32::from(output) / f32::from(previous) - 1.4125).abs() < 0.01); }
                previous = output;
            }
        }
    }

    #[test]
    fn bypass_discards_the_reverb_tail_but_adjusting_the_mix_keeps_it() {
        for wet in [0., 0.01, 0.3] {
            let mut effects = PcmEffects::new(48000.);
            let active = PcmEffectsConfig { wet: 0.6, ..Default::default() };
            effects.configure(active);
            effects.process(&mut [0.8, 0.8], 2);
            effects.configure(PcmEffectsConfig { wet, ..active });
            effects.process(&mut [0.; 256], 2);
            effects.configure(active);
            let mut silence = vec![0.; 8192];
            effects.process(&mut silence, 2);
            assert_eq!(silence.iter().any(|s| s.abs() > 0.00001), wet > 0.01);
        }
    }

    #[test]
    fn dry_pcm_is_bit_exact_and_eq_keeps_channels_separate() {
        let mut effects = PcmEffects::new(44100.0);
        let mut original = [-1., 0., 0.99999988, 1. / 8388608.];
        let copy = original;
        effects.process(&mut original, 2);
        assert_eq!(original, copy);
        let mut gains = [0.0; 10];
        gains[5] = 12.0;
        effects.configure(PcmEffectsConfig { gains, ..Default::default() });
        let mut impulse = [0f32; 512];
        impulse[0] = 0.4;
        effects.process(&mut impulse, 2);
        assert!(impulse[2..].iter().step_by(2).any(|sample| *sample != 0.));
        assert!(impulse[1..].iter().step_by(2).all(|sample| *sample == 0.));
    }

    #[test]
    fn pcm_precision_through_decode_dsp_and_sink() {
        for (rate, bits) in [(44100u32,16u16),(48000,24),(96000,24),(192000,24),(96000,32)] {
            let width = bits / 8;
            let values = [1i32, -1, 257, -257, 12345, -12345, 0];
            let bytes = values.len() as u32 * u32::from(width);
            let mut wav = Vec::new();
            wav.extend(b"RIFF"); wav.extend((36 + bytes).to_le_bytes()); wav.extend(b"WAVEfmt ");
            wav.extend(16u32.to_le_bytes()); wav.extend(1u16.to_le_bytes()); wav.extend(1u16.to_le_bytes());
            wav.extend(rate.to_le_bytes()); wav.extend((rate * u32::from(width)).to_le_bytes());
            wav.extend(width.to_le_bytes()); wav.extend(bits.to_le_bytes());
            wav.extend(b"data"); wav.extend(bytes.to_le_bytes());
            for v in values { wav.extend(&v.to_le_bytes()[..width as usize]); }
            let src = open_media_source(Box::new(std::io::Cursor::new(wav)), Some("wav")).unwrap();
            let shared = Shared::new();
            shared.playing.store(true, Ordering::Relaxed);
            shared.volume.store(1f32.to_bits(), Ordering::Relaxed);
            let samples = Arc::new(Mutex::new(Vec::new()));
            decode_loop(src.format, src.decoder, src.track_id, rate.into(), &mut OutputSink::Test(samples.clone()), &shared, None).unwrap();
            assert_eq!(*samples.lock().unwrap(), values.map(|v| v as f32 / (1u32 << (bits - 1)) as f32));
            let expected = rate * u32::from(bits);
            assert_eq!(shared.rates.load(Ordering::Acquire), (u64::from(expected) << 32) | u64::from(expected));
        }
    }

    #[test]
    fn wav_seek_while_paused_decodes_requested_samples_at_volume() {
        let mut file = tempfile::tempfile().unwrap();
        let frames = 1600u32;
        let bytes = frames * 2;
        let mut wav = Vec::new();
        wav.extend(b"RIFF"); wav.extend((36 + bytes).to_le_bytes()); wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes()); wav.extend(1u16.to_le_bytes()); wav.extend(1u16.to_le_bytes());
        wav.extend(8000u32.to_le_bytes()); wav.extend(16000u32.to_le_bytes());
        wav.extend(2u16.to_le_bytes()); wav.extend(16u16.to_le_bytes());
        wav.extend(b"data"); wav.extend(bytes.to_le_bytes());
        for i in 0..frames { wav.extend(if i < 800 { 1000i16 } else { -2000i16 }.to_le_bytes()); }
        file.write_all(&wav).unwrap();
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(0)).unwrap();
        let source = MediaSourceStream::new(Box::new(file), Default::default());
        let format = symphonia::default::get_probe().format(&Hint::new(), source, &FormatOptions::default(), &MetadataOptions::default()).unwrap().format;
        let track = format.default_track().unwrap();
        let track_id = track.id;
        let decoder = codecs().make(&track.codec_params, &DecoderOptions::default()).unwrap();
        let shared = Arc::new(Shared::new());
        shared.playing.store(false, Ordering::SeqCst);
        shared.seek_ms.store(100, Ordering::SeqCst);
        shared.volume.store(0.5f32.to_bits(), Ordering::SeqCst);
        let samples = Arc::new(Mutex::new(Vec::new()));
        let worker = shared.clone(); let output = samples.clone();
        let thread = std::thread::spawn(move || decode_loop(format, decoder, track_id, 8000, &mut OutputSink::Test(output), &worker, None));
        let start = std::time::Instant::now();
        while shared.position_ms.load(Ordering::SeqCst) != 100 && start.elapsed() < Duration::from_secs(2) { std::thread::sleep(Duration::from_millis(5)); }
        let position = shared.position_ms.load(Ordering::SeqCst);
        let paused_samples = samples.lock().unwrap().len();
        shared.playing.store(true, Ordering::SeqCst);
        thread.join().unwrap().unwrap();
        assert_eq!(position, 100);
        assert_eq!(paused_samples, 0);
        let samples = samples.lock().unwrap();
        assert_eq!(samples.len(), 800);
        assert!(samples.iter().all(|sample| *sample == -1000. / 32768.));
        assert_eq!(shared.position_ms.load(Ordering::SeqCst), 200);
        assert_eq!(shared.submitted_ms.load(Ordering::SeqCst), 100);
    }

    #[test]
    fn decoder_rate_changes_pcm_duration_not_track_timeline() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../oryva-ui/assets/data/oryva-fixture.wav");
        let AudioSource { format, decoder, track_id, sample_rate, channels, duration, .. } = open_source(&file).unwrap();
        let shared = Shared::new();
        *shared.rate.lock().unwrap() = RateConfig::new(2.0, 0.0, false);
        let samples = Arc::new(Mutex::new(Vec::new()));
        decode_loop(format, decoder, track_id, sample_rate.into(), &mut OutputSink::Test(samples.clone()), &shared, None).unwrap();
        let samples = samples.lock().unwrap();
        let expected = duration.as_millis() as u64;
        assert!(shared.position_ms.load(Ordering::SeqCst).abs_diff(expected) <= 1);
        assert!(shared.submitted_ms.load(Ordering::SeqCst).abs_diff(expected / 2) <= 1);
        assert!(samples.iter().any(|sample| sample.abs() > 100. / 32768.));
        assert_eq!(samples.len() % channels, 0);
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    #[test]
    #[ignore = "requires a configured output device (CI uses ALSA null)"]
    fn actual_output_transport() {
        fn wait_for(player: &StreamingPlayer, predicate: impl Fn() -> bool) {
            let start = std::time::Instant::now();
            while !predicate() && start.elapsed() < Duration::from_secs(5) {
                assert!(!player.failed(), "audio decoder or device failed");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(predicate(), "playback timed out at {:?}", player.position());
        }
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../oryva-ui/assets/data/oryva-fixture.wav");
        let mut player = StreamingPlayer::new().unwrap();
        player.prepare_file_at(&file, 1000).expect("prepare actual desktop audio output");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!player.is_playing());
        assert_eq!(player.submitted_ms(), 0, "preparation must be silent");
        assert!(player.first_output_at().is_none());
        assert_eq!(player.position(), Duration::from_secs(1));
        let started = std::time::Instant::now();
        player.play_file(&file).expect("open actual desktop audio output");
        assert!(player.is_playing());
        wait_for(&player, || player.submitted_ms() >= 400 && player.kbps() > 0);
        assert_eq!(player.measured_bps(), (128000,128000));
        assert!(player.position() >= Duration::from_millis(400));
        wait_for(&player, || player.first_output_at().is_some());
        let first = player.first_output_at().unwrap();
        assert!(first >= started && first <= std::time::Instant::now());
        player.pause();
        std::thread::sleep(Duration::from_millis(200));
        let paused = player.position();
        std::thread::sleep(Duration::from_millis(220));
        assert_eq!(player.position(), paused, "paused output advanced");
        player.seek(0.5).unwrap();
        assert_eq!(player.measured_bps(), (0,0));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(player.position(), player.duration() / 2);
        player.play();
        wait_for(&player, || player.position() > player.duration() / 2 + Duration::from_millis(250));
        for fraction in [0.25, 0.9] {
            let target = player.duration().mul_f32(fraction);
            player.seek(fraction).unwrap();
            assert_eq!(player.measured_bps(), (0,0));
            wait_for(&player, || !player.is_seeking() && player.output_active()
                && player.position().abs_diff(target) < Duration::from_millis(700));
            assert_eq!(player.first_output_at(), Some(first));
        }
        player.play_file(&file).expect("switch source on actual audio output");
        wait_for(&player, || player.submitted_ms() >= 400);
        assert!(player.position() < Duration::from_secs(3), "old playback session leaked into next track");
        wait_for(&player, || player.first_output_at().is_some_and(|at| at > first));
        player.set_rate(1.5, 3.0, false);
        player.play_file(&file).expect("start rate-processed audio");
        wait_for(&player, || player.submitted_ms() >= 400);
        assert!(player.position().as_millis() as u64 > player.submitted_ms());
        player.seek(0.98).unwrap();
        wait_for(&player, || player.finished());
        assert!(!player.failed());
    }

    #[cfg(unix)]
    #[test]
    fn closed_pipe_reports_output_failure_without_losing_position() {
        let player = StreamingPlayer::new().unwrap();
        player.shared.position_ms.store(42000, Ordering::SeqCst);
        let mut sink = OutputSink::Pipe {
            stdin: None, child: Arc::new(Mutex::new(None)), rate: 48000, channels: 2,
        };
        assert!(sink.write(&[0., 0.], &player.shared).is_err());
        assert!(player.failed() && player.output_failed());
        assert_eq!(player.position(), Duration::from_secs(42));
    }

    #[cfg(unix)]
    #[test]
    fn sink_drain_can_be_interrupted_by_seek() {
        let shared = Shared::new();
        let child = Mutex::new(Some(Command::new("sleep").arg("30").spawn().unwrap()));
        shared.seek_ms.store(1000, Ordering::SeqCst);
        assert_eq!(wait_for_sink(&child, &shared).unwrap(), false);
        let mut child = child.into_inner().unwrap().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn sink_exit_status_is_not_decoder_eof() {
        let shared = Shared::new();
        let ok = Mutex::new(Some(Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap()));
        assert!(wait_for_sink(&ok, &shared).is_ok());
        let failed = Mutex::new(Some(Command::new("sh").args(["-c", "exit 7"]).spawn().unwrap()));
        assert!(wait_for_sink(&failed, &shared).is_err());
    }
}
