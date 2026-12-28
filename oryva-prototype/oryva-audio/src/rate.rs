//! Streaming time stretch and independent pitch (Signalsmith Stretch Rust port).
use audio_stretch::Stretch;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateConfig {
    pub rate: f32,
    pub pitch: f32,
    pub linked: bool,
}
impl Default for RateConfig {
    fn default() -> Self { Self::new(1.0, 0.0, false) }
}
impl RateConfig {
    pub fn new(rate: f32, pitch: f32, linked: bool) -> Self {
        Self {
            rate: if rate.is_finite() { rate.clamp(0.5, 2.0) } else { 1.0 },
            pitch: if pitch.is_finite() { pitch.clamp(-12.0, 12.0) } else { 0.0 },
            linked,
        }
    }
    pub fn effective_pitch(self) -> f32 {
        if self.linked { 12.0 * self.rate.log2() } else { self.pitch }
    }
    pub fn is_dry(self) -> bool { self.rate == 1.0 && self.effective_pitch() == 0.0 }
}

/// One instance per decoded stream. Never runs on the device callback thread.
pub struct RateProcessor {
    sample_rate: f32,
    channels: usize,
    stretch: Option<Stretch>,
    config: RateConfig,
    fraction: f64,
    delay: usize,
    remaining_delay: usize,
    output: Vec<f32>,
}
impl RateProcessor {
    pub fn new(sample_rate: f32, channels: usize) -> Self {
        Self { sample_rate, channels, stretch: None, config: RateConfig::default(),
            fraction: 0.0, delay: 0, remaining_delay: 0, output: Vec::new() }
    }
    pub fn is_idle(&self) -> bool { self.stretch.is_none() }
    pub fn process(&mut self, input: &[f32], config: RateConfig, result: &mut Vec<f32>) {
        result.clear();
        if config.is_dry() {
            self.flush(result);
            result.extend_from_slice(input);
            return;
        }
        let frames = input.len() / self.channels;
        if frames == 0 { return; }
        let stretch = self.stretch.get_or_insert_with(|| {
            let mut s = Stretch::with_seed(1234);
            s.preset_default(self.channels, self.sample_rate, false);
            self.delay = (s.output_seek_length(config.rate) as f32 / config.rate).round() as usize;
            self.remaining_delay = self.delay;
            s
        });
        if self.config != config {
            stretch.set_transpose_semitones(config.effective_pitch(), 0.0);
            self.config = config;
        }
        let exact = frames as f64 / f64::from(config.rate) + self.fraction;
        let output_frames = exact.floor() as usize;
        self.fraction = exact - output_frames as f64;
        self.output.resize(output_frames * self.channels, 0.0);
        stretch.process_interleaved(input, frames, &mut self.output, output_frames);
        let discard = self.remaining_delay.min(output_frames);
        self.remaining_delay -= discard;
        result.extend(self.output[discard * self.channels..].iter().copied());
    }
    /// Append the delayed tail; preserve the calculated output duration even
    /// for a clip shorter than the initial algorithmic delay.
    pub fn flush(&mut self, result: &mut Vec<f32>) {
        if let Some(mut stretch) = self.stretch.take() {
            let mut tail = vec![vec![0.0; self.delay]; self.channels];
            stretch.flush_with_rate(&mut tail, self.delay, self.config.rate);
            for frame in self.remaining_delay..self.delay {
                result.extend(tail.iter().map(|channel| channel[frame]));
            }
        }
        self.fraction = 0.0;
        self.delay = 0;
        self.remaining_delay = 0;
        self.config = RateConfig::default();
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    fn tone(rate: f32, pitch: f32, linked: bool) -> (usize, f32) {
        let sr = 16_000.0;
        let input: Vec<f32> = (0..32_000).map(|i| 0.3 * (std::f32::consts::TAU * 440.0 * i as f32 / sr).sin()).collect();
        let mut processor = RateProcessor::new(sr, 1);
        let mut all = Vec::new();
        let mut packet = Vec::new();
        for block in input.chunks(512) {
            processor.process(block, RateConfig::new(rate, pitch, linked), &mut packet);
            all.extend_from_slice(&packet);
        }
        processor.flush(&mut all);
        let mid = &all[4000..all.len()-4000];
        let crossings = mid.windows(2).filter(|s| s[0] <= 0. && s[1] > 0.).count();
        (all.len(), crossings as f32 * sr / mid.len() as f32)
    }
    #[test]
    fn tempo_pitch_and_link_are_independent() {
        for (rate, pitch, linked, frequency) in [(1.5,0.0,false,440.0),(1.0,12.0,false,880.0),(1.5,0.0,true,660.0),(0.75,0.0,false,440.0)] {
            let (len, hz) = tone(rate, pitch, linked);
            assert!((len as f32 - 32000.0/rate).abs() <= 2.0, "length {len}");
            assert!((hz-frequency).abs() < 30.0, "rate {rate} pitch {pitch}: {hz}Hz expected {frequency}");
        }
    }
    #[test]
    fn dry_is_exact_and_short_tail_has_expected_duration() {
        let mut processor = RateProcessor::new(48000.0, 2);
        let input = vec![0.123f32,-0.456].repeat(100);
        let mut out = Vec::new();
        processor.process(&input, RateConfig::default(), &mut out);
        assert_eq!(out,input);
        assert!(processor.is_idle());
        processor.process(&input, RateConfig::new(0.5,0.0,false), &mut out);
        processor.flush(&mut out);
        assert_eq!(out.len(),input.len()*2);
        assert!(processor.is_idle());
    }
}
