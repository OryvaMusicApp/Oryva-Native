//! Desktop PCM output: CPAL uses WASAPI on Windows and CoreAudio on macOS.
//! The stream lives on the decoder thread; the OS callback only consumes a
//! bounded preallocated ring and never blocks on a mutex.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    thread,
    time::{Duration, Instant},
};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait}};
use super::{Shared, SEEK_NONE, OUTPUT_FAILED};

pub(super) struct NativeOutput {
    _stream: cpal::Stream,
    queue: Arc<Mutex<VecDeque<f32>>>,
    failed: Arc<AtomicBool>,
    max_samples: usize,
    resampler: Resampler,
    scratch: Vec<f32>,
}

impl NativeOutput {
    pub(super) fn open(rate: u32, channels: usize, shared: Arc<Shared>) -> Result<Self, String> {
        let started = Instant::now();
        let host = cpal::default_host();
        let device = if let Some(name) = shared.output_id.strip_prefix("cpal:") {
            host.output_devices().map_err(|error| error.to_string())?
                .find(|device| device.name().ok().as_deref() == Some(name)).ok_or("Audio output unavailable")?
        } else {
            host.default_output_device().ok_or("No default audio output device")?
        };
        crate::catalog::playback_debug(format_args!("stage=output_device elapsed_s={:.3}", started.elapsed().as_secs_f64()));
        let default = device.default_output_config().map_err(|e| format!("Audio device configuration: {e}"))?;
        let preferred = device.supported_output_configs().ok().and_then(|ranges| ranges
            .filter(|r| r.channels() == default.channels() && r.min_sample_rate().0 <= rate && rate <= r.max_sample_rate().0)
            .max_by_key(|r| (r.sample_format().is_float(), r.sample_format().sample_size().min(4)))
            .map(|r| r.with_sample_rate(cpal::SampleRate(rate))));
        if let Some(config) = preferred && config != default {
            if let Ok(output) = Self::build(&device, config, rate, channels, shared.clone()) { return Ok(output); }
        }
        Self::build(&device, default, rate, channels, shared)
    }

    fn build(device: &cpal::Device, supported: cpal::SupportedStreamConfig, rate: u32, channels: usize, shared: Arc<Shared>) -> Result<Self, String> {
        let started = Instant::now();
        let config: StreamConfig = supported.clone().into();
        let output_rate = config.sample_rate.0;
        let output_channels = usize::from(config.channels);
        if rate == 0 || output_rate == 0 || channels == 0 || output_channels == 0 || output_channels > 32 {
            return Err("Invalid audio device/source configuration".into());
        }
        let max_samples = (output_rate as usize / 5).max(1) * output_channels;
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(max_samples)));
        let failed = Arc::new(AtomicBool::new(false));
        macro_rules! build {
            ($sample:ty) => { build_stream::<$sample>(&device, &config, queue.clone(), failed.clone(), shared.clone()) };
        }
        let build_started = Instant::now();
        let stream = match supported.sample_format() {
            SampleFormat::F32 => build!(f32), SampleFormat::F64 => build!(f64),
            SampleFormat::I8 => build!(i8), SampleFormat::I16 => build!(i16),
            SampleFormat::I32 => build!(i32), SampleFormat::I64 => build!(i64),
            SampleFormat::U8 => build!(u8), SampleFormat::U16 => build!(u16),
            SampleFormat::U32 => build!(u32), SampleFormat::U64 => build!(u64),
            other => Err(format!("Unsupported audio device format: {other:?}")),
        }?;
        crate::catalog::playback_debug(format_args!("stage=output_build elapsed_s={:.3}", build_started.elapsed().as_secs_f64()));
        let play_started = Instant::now();
        stream.play().map_err(|e| format!("Start audio device: {e}"))?;
        shared.output_hz.store(output_rate, Ordering::Relaxed);
        shared.output_bits.store((supported.sample_format().sample_size() * 8) as u32, Ordering::Relaxed);
        crate::catalog::playback_debug(format_args!("stage=output_start elapsed_s={:.3} total_s={:.3}", play_started.elapsed().as_secs_f64(), started.elapsed().as_secs_f64()));
        Ok(Self {
            _stream: stream, queue, failed, max_samples,
            resampler: Resampler::new(rate, output_rate, channels, output_channels),
            scratch: Vec::new(),
        })
    }

    pub(super) fn write(&mut self, input: &[f32], shared: &Shared) -> Result<bool, String> {
        self.scratch.clear();
        self.resampler.convert(input, &mut self.scratch);
        self.enqueue(shared)
    }

    fn enqueue(&mut self, shared: &Shared) -> Result<bool, String> {
        let mut offset = 0;
        let mut progress = Instant::now();
        while offset < self.scratch.len() {
            if shared.stop.load(Ordering::Relaxed) || shared.seek_ms.load(Ordering::Relaxed) != SEEK_NONE {
                return Ok(false);
            }
            if self.failed.load(Ordering::Relaxed) { return Err("Audio output device failed".into()); }
            if !shared.playing.load(Ordering::Relaxed) {
                progress = Instant::now();
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            {
                let mut queue = self.queue.lock().map_err(|_| "Audio queue unavailable")?;
                let count = self.max_samples.saturating_sub(queue.len()).min(self.scratch.len() - offset);
                if count > 0 {
                    queue.extend(self.scratch[offset..offset + count].iter().copied());
                    offset += count;
                    progress = Instant::now();
                }
            }
            if progress.elapsed() > Duration::from_secs(5) { return Err("Audio device stopped consuming PCM".into()); }
            if offset < self.scratch.len() { thread::sleep(Duration::from_millis(3)); }
        }
        Ok(true)
    }

    pub(super) fn reset(&mut self) {
        if let Ok(mut queue) = self.queue.lock() { queue.clear(); }
        self.resampler.reset();
    }

    pub(super) fn drain(&mut self, shared: &Shared) -> Result<bool, String> {
        self.scratch.clear();
        self.resampler.finish(&mut self.scratch);
        if !self.enqueue(shared)? { return Ok(false); }
        let mut progress = Instant::now();
        let mut last = usize::MAX;
        loop {
            if shared.stop.load(Ordering::Relaxed) { return Ok(true); }
            if shared.seek_ms.load(Ordering::Relaxed) != SEEK_NONE { return Ok(false); }
            if self.failed.load(Ordering::Relaxed) { return Err("Audio device failed while draining".into()); }
            let len = self.queue.lock().map_err(|_| "Audio queue unavailable")?.len();
            if len == 0 { break; }
            if len < last || !shared.playing.load(Ordering::Relaxed) { progress = Instant::now(); }
            last = len;
            if progress.elapsed() > Duration::from_secs(5) { return Err("Audio output did not drain".into()); }
            thread::sleep(Duration::from_millis(5));
        }
        // CPAL reports consumption at callback submission, not the physical
        // speaker. Allow a short final hardware buffer tail.
        let end = Instant::now() + Duration::from_millis(120);
        while Instant::now() < end && !shared.stop.load(Ordering::Relaxed) {
            if shared.seek_ms.load(Ordering::Relaxed) != SEEK_NONE { return Ok(false); }
            thread::sleep(Duration::from_millis(5));
        }
        Ok(true)
    }
}

// Observe the resampled frames actually removed from the device queue, not
// the decoder's next packet (up to 200 ms ahead). Never wait on the analyser.
fn consume<T: SizedSample + FromSample<f32>>(
    queue: &mut VecDeque<f32>, output: &mut [T], channels: usize, rate: u32, shared: &Shared,
) {
    let count = queue.len().min(output.len()) / channels * channels;
    output[count..].fill(T::EQUILIBRIUM);
    if count == 0 { return; }
    shared.consumed_frames.fetch_add((count / channels) as u64, Ordering::Relaxed);
    let mut window = shared.vibe_window.try_lock().ok();
    let mut seed = shared.dither.load(Ordering::Relaxed);
    let mut uniform = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / 4294967296.
    };
    let retiring = shared.retiring.load(Ordering::Acquire);
    let start = if retiring { shared.transition_frames.fetch_add((count / channels) as u32, Ordering::Relaxed) } else { 0 };
    for (index, frame) in output[..count].chunks_exact_mut(channels).enumerate() {
        let gain = if retiring { (1. - (start as usize + index) as f32 / (rate as f32 * 0.04)).max(0.) } else { 1. };
        let mut sum = 0.0;
        for sample in frame {
            let value = queue.pop_front().unwrap_or_default() * gain;
            // TPDF at the last integer conversion only. Round before CPAL truncates.
            *sample = if std::mem::size_of::<T>() <= 2 {
                let scale = if std::mem::size_of::<T>() == 1 { 128. } else { 32768. };
                let code = (value * scale + (uniform() - uniform())).round();
                T::from_sample(code.clamp(-scale, scale - 1.) / scale)
            } else {
                T::from_sample(value.clamp(-1., 1.))
            };
            sum += value;
        }
        if let Some(window) = &mut window {
            window.push_frame(sum / channels.min(2) as f32);
        }
    }
    shared.dither.store(seed, Ordering::Relaxed);
    if let Some(mut window) = window { window.finish_block(rate); }
    shared.consumed_pcm();
}

fn build_stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device, config: &StreamConfig,
    queue: Arc<Mutex<VecDeque<f32>>>, failed: Arc<AtomicBool>, shared: Arc<Shared>,
) -> Result<cpal::Stream, String> {
    let error_state = shared.clone();
    let channels = usize::from(config.channels);
    let rate = config.sample_rate.0;
    device.build_output_stream(
        config,
        move |output: &mut [T], _| {
            if shared.stop.load(Ordering::Relaxed) || !shared.playing.load(Ordering::Relaxed)
                || shared.seek_ms.load(Ordering::Relaxed) != SEEK_NONE {
                output.fill(T::EQUILIBRIUM);
                return;
            }
            if let Ok(mut queue) = queue.try_lock() {
                consume(&mut queue, output, channels, rate, &shared);
            } else {
                output.fill(T::EQUILIBRIUM);
            }
        },
        move |_error| {
            failed.store(true, Ordering::Relaxed);
            error_state.outcome.store(OUTPUT_FAILED, Ordering::SeqCst);
        },
        None,
    ).map_err(|e| format!("Open audio output stream: {e}"))
}

/// Polyphase Blackman-windowed sinc, bypassed entirely at native rate. Handles
/// mono/stereo mapping without leaking a previous track's interpolation state.
/// Higher channel layouts map front L/R; additional channels are silent.
struct Resampler {
    src: u64,
    dst: u64,
    in_channels: usize,
    out_channels: usize,
    kernels: Vec<[f32; 64]>,
    history: [[f32; 2]; 64],
    index: u64,
    next: u64,
}
impl Resampler {
    fn new(src: u32, dst: u32, in_channels: usize, out_channels: usize) -> Self {
        let mut kernels = Vec::new();
        if src != dst {
            let cutoff = (dst as f64 / src as f64).min(1.) * 0.94;
            for phase in 0..256 {
                let mut taps = std::array::from_fn(|i| {
                    let x = std::f64::consts::PI * (i as f64 - 31. - phase as f64 / 256.);
                    let window = 0.42 + 0.5 * (x / 32.).cos() + 0.08 * (x / 16.).cos();
                    if x == 0. { cutoff as f32 } else { (window * (cutoff * x).sin() / x) as f32 }
                });
                let sum: f32 = taps.iter().sum();
                for tap in &mut taps { *tap /= sum; }
                kernels.push(taps);
            }
        }
        Self { src: src.into(), dst: dst.into(), in_channels, out_channels,
            kernels, history: [[0.; 2]; 64], index: 0, next: 0 }
    }
    fn reset(&mut self) { self.history.fill([0.; 2]); self.index = 0; self.next = 0; }
    fn append(&self, out: &mut Vec<f32>, [l,r]: [f32; 2]) {
        if self.out_channels == 1 { out.push((l + r) * 0.5); }
        else { out.push(l); out.push(r); for _ in 2..self.out_channels { out.push(0.0); } }
    }
    fn convert(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        for frame in samples.chunks_exact(self.in_channels) {
            let l = frame[0];
            let r = if self.in_channels > 1 { frame[1] } else { l };
            let current = [l,r];
            if self.src != self.dst {
                self.feed(current, out);
            } else {
                self.append(out, current);
            }
        }
    }
    fn feed(&mut self, frame: [f32; 2], out: &mut Vec<f32>) {
        self.history[self.index as usize % 64] = frame;
        self.index += 1;
        while self.next < self.index.saturating_sub(32) * self.dst {
            let taps = &self.kernels[((self.next % self.dst) * 256 / self.dst) as usize];
            let mut sum = [0.; 2];
            for (i, tap) in taps.iter().enumerate() {
                let frame = self.history[(self.index as usize + i) % 64];
                sum[0] += tap * frame[0];
                sum[1] += tap * frame[1];
            }
            self.append(out, sum);
            self.next += self.src;
        }
    }
    fn finish(&mut self, out: &mut Vec<f32>) {
        if self.index != 0 {
            for _ in 0..32 { self.feed([0.; 2], out); }
            self.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handoff_starts_on_first_consumption_and_fades_queued_audio() {
        let old = Shared::new();
        let new = Shared::new();
        new.predecessor.set(old.retiring.clone()).unwrap();
        let mut queue = VecDeque::from(vec![0.5; 101]);
        let mut out = [0f32; 50];
        consume(&mut queue, &mut out, 1, 1000, &old);
        assert_eq!(out, [0.5; 50]);
        new.consumed_pcm();
        consume(&mut queue, &mut out, 1, 1000, &old);
        assert_eq!((out[0],out[20],out[40]),(0.5,0.25,0.));
        assert!(out.windows(2).all(|s| (s[0] - s[1]).abs() < 0.013));
    }

    #[test]
    fn integer_dither_has_zero_mean_and_float_preserves_low_bits() {
        let shared = Shared::new();
        let mut zeros = VecDeque::from(vec![0.; 16384]);
        let mut pcm = [0i16; 16384];
        consume(&mut zeros, &mut pcm, 1, 48000, &shared);
        assert!(pcm.iter().all(|v| v.abs() <= 1));
        assert!(pcm.iter().filter(|v| **v != 0).count() > 3000);
        assert!(pcm.iter().map(|v| i32::from(*v)).sum::<i32>().abs() < 250);
        let values = [1f32 / 8388608., -1. / 2147483648., 0.99999988];
        let mut output = [0f32; 3];
        consume(&mut VecDeque::from(values), &mut output, 1, 192000, &shared);
        assert_eq!(output, values);
    }
    #[test]
    fn analyser_follows_device_not_queued_future_pcm_and_never_blocks_output() {
        let shared = Shared::new();
        let mut queue = VecDeque::from(vec![0.0; 2048]);
        for i in 0..1024 {
            let x = (std::f32::consts::TAU * i as f32 * 2.0 / 1024.0).sin();
            queue.extend([x, x]);
        }
        let mut out = [1.0f32; 2048];
        let levels = || shared.spectrum.lock().unwrap().levels(&shared.vibe_window.lock().unwrap());
        consume(&mut queue, &mut out, 2, 48000, &shared);
        assert_eq!(levels(), (0., 0.));
        assert_eq!(queue.len(), 2048);
        consume(&mut queue, &mut out, 2, 48000, &shared);
        assert!(levels().0 > 0.);
        let _busy = shared.vibe_window.lock().unwrap();
        queue.extend([0.25, -0.5]);
        consume(&mut queue, &mut out, 2, 48000, &shared);
        assert_eq!(&out[..2], &[0.25, -0.5]);
        assert!(out[2..].iter().all(|&x| x == 0.));
    }

    #[test]
    fn same_rate_stereo_and_mono_mapping() {
        let mut r = Resampler::new(48000, 48000, 2, 2);
        let mut out = Vec::new();
        r.convert(&[0.5, -0.5, 0.25, -0.25], &mut out);
        assert_eq!(out, [0.5,-0.5,0.25,-0.25]);
        let mut r = Resampler::new(48000, 48000, 1, 2);
        out.clear(); r.convert(&[0.5], &mut out);
        assert_eq!(out, [0.5,0.5]);
    }
    #[test]
    fn interpolation_continuity_across_packets_and_reset() {
        let mut r = Resampler::new(24000, 48000, 1, 1);
        let mut out = Vec::new();
        r.convert(&[0.5; 101], &mut out); r.convert(&[0.5; 99], &mut out);
        r.finish(&mut out);
        assert_eq!(out.len(), 400);
        assert!(out[70..330].iter().all(|v| (v - 0.5).abs() < 1e-6));
        r.convert(&[0.5; 31], &mut out);
        r.reset(); out.clear(); r.convert(&[0.; 100], &mut out);
        assert_eq!(out, [0.; 136]);
        let mut down = Resampler::new(192000, 48000, 1, 1);
        out.clear();
        down.convert(&[1., -1.].repeat(500), &mut out);
        assert!(out[10..].iter().all(|v| v.abs() < 1e-5));
    }
}
