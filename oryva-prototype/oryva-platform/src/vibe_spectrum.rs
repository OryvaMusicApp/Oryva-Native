//! Web Audio AnalyserNode settings from Electron's audioAnalyser.ts.
//! Output copies mono PCM; a visible visualizer pulls the latest window.
use std::{f32::consts::TAU, time::Instant};

const N: usize = 1024;

#[derive(Clone)]
pub struct Window {
    pcm: [f32; N],
    next: usize,
    rate: u32,
    at: Option<Instant>,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            pcm: [0.; N],
            next: 0,
            rate: 0,
            at: None,
        }
    }
}

impl Window {
    pub fn push_frame(&mut self, mono: f32) {
        self.pcm[self.next] = mono;
        self.next = (self.next + 1) % N;
    }

    pub fn finish_block(&mut self, rate: u32) {
        self.rate = rate;
        self.at = Some(Instant::now());
    }

    pub fn push(&mut self, pcm: &[f32], channels: usize, rate: u32) {
        let start = pcm.len().saturating_sub(N * channels);
        for frame in pcm[start..].chunks_exact(channels) {
            self.push_frame(frame.iter().sum::<f32>() / channels as f32);
        }
        self.finish_block(rate);
    }
}

pub struct Spectrum {
    window: [f32; N],
    roots: [(f32, f32); N / 2],
    previous: [f32; N / 2],
}

impl Default for Spectrum {
    fn default() -> Self {
        Self {
            window: std::array::from_fn(|i| {
                let angle = TAU * i as f32 / N as f32;
                0.42 - 0.5 * angle.cos() + 0.08 * (2. * angle).cos()
            }),
            roots: std::array::from_fn(|i| (-TAU * i as f32 / N as f32).sin_cos()),
            previous: [0.; N / 2],
        }
    }
}

impl Spectrum {
    pub fn reset(&mut self) {
        self.previous.fill(0.);
    }

    pub fn levels(&mut self, input: &Window) -> (f32, f32) {
        if input.at.is_none_or(|at| at.elapsed().as_millis() > 250) {
            self.previous.fill(0.);
            return (0., 0.);
        }
        // Radix-2 FFT on the chronological Blackman-windowed samples.
        let mut bins = [(0., 0.); N];
        for i in 0..N {
            let j = i.reverse_bits() >> (usize::BITS - N.ilog2());
            bins[j].0 = self.window[i] * input.pcm[(input.next + i) % N];
        }
        let mut width = 2;
        while width <= N {
            for block in bins.chunks_exact_mut(width) {
                let (left, right) = block.split_at_mut(width / 2);
                for (i, (a, b)) in left.iter_mut().zip(right).enumerate() {
                    let (sin, cos) = self.roots[i * (N / width)];
                    let re = b.0 * cos - b.1 * sin;
                    let im = b.0 * sin + b.1 * cos;
                    *b = (a.0 - re, a.1 - im);
                    *a = (a.0 + re, a.1 + im);
                }
            }
            width *= 2;
        }
        let end = |hz: f32| ((hz * N as f32 / input.rate as f32).round() as usize).clamp(2, N / 2);
        let (bass_end, level_end) = (end(160.), end(8000.));
        let (mut bass, mut level) = (0., 0.);
        for (i, &(re, im)) in bins.iter().enumerate().take(level_end).skip(1) {
            let magnitude = (re * re + im * im).sqrt() / N as f32;
            let smoothed = 0.72 * self.previous[i] + 0.28 * magnitude;
            self.previous[i] = smoothed;
            // AnalyserNode defaults: -100 to -30 dB, quantized to bytes.
            let value = ((20. * smoothed.log10() + 100.) * (255. / 70.)) as u8 as f32;
            if i < bass_end {
                bass += value;
            }
            level += value;
        }
        (
            bass / ((bass_end - 1) * 255) as f32,
            level / ((level_end - 1) * 255) as f32,
        )
    }
}

#[test]
fn separates_bass_midrange_and_out_of_band_pcm() {
    let analyse = |bin: usize| {
        let mut input = Window::default();
        let pcm: Vec<_> = (0..N)
            .map(|i| 0.5 * (TAU * (i * bin) as f32 / N as f32).sin())
            .collect();
        for packet in pcm.chunks(137) {
            input.push(packet, 1, 48000);
        }
        Spectrum::default().levels(&input)
    };
    assert_eq!(analyse(0), (0., 0.));
    assert!(analyse(2).0 > 0.8);
    assert!(analyse(32).0 < 0.01 && analyse(32).1 > 0.01);
    assert!(analyse(256).1 < 0.001);
}
