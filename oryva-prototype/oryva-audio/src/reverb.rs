//! Algorithmic stereo reverb, mirroring `pitchShifter.ts` reverb:
//! ~15 ms soft rise, decorrelated stereo diffusion, exponential decay,
//! progressive HF air damping, 120 Hz highpass to protect sub-bass.

/// A simple feedback delay network reverb (prototype).
pub struct Reverb {
    // Delay lines (different lengths for L/R to decorrelate stereo)
    delay_l: Vec<f32>,
    delay_r: Vec<f32>,
    write_pos_l: usize,
    write_pos_r: usize,

    // Feedback and damping
    feedback_l: f32,
    feedback_r: f32,
    damp_l: f32,
    damp_r: f32,

    // Early reflections (comb filters)
    comb_delays: [Vec<f32>; 4],
    comb_write_pos: [usize; 4],
    comb_feedback: [f32; 4],

    // Highpass for sub-bass protection (120 Hz)
    hp_l: f32,
    hp_r: f32,
    hp_x1_l: f32,
    hp_x1_r: f32,
    hp_y1_l: f32,
    hp_y1_r: f32,

    mix_level: f32,
}

impl Reverb {
    pub fn new(sample_rate: f32) -> Self {
        // Delay lengths in samples at 44.1k Hz (prime-ish numbers for diffusion)
        let dl_len = (sample_rate * 0.0297) as usize; // ~29.7 ms
        let dr_len = (sample_rate * 0.0371) as usize; // ~37.1 ms

        let mut comb_delays = [(); 4].map(|_| Vec::new());
        let comb_lengths = [
            (sample_rate * 0.0297) as usize,
            (sample_rate * 0.0371) as usize,
            (sample_rate * 0.0411) as usize,
            (sample_rate * 0.0437) as usize,
        ];
        for (i, &len) in comb_lengths.iter().enumerate() {
            comb_delays[i] = vec![0.0f32; len.max(1)];
        }

        // 120 Hz highpass coefficients (one-pole approximation)
        let fc = 2.0 * std::f32::consts::PI * 120.0 / sample_rate.max(1.0);
        let hp_a = 1.0 / (1.0 + fc);

        Self {
            delay_l: vec![0.0f32; dl_len.max(1)],
            delay_r: vec![0.0f32; dr_len.max(1)],
            write_pos_l: 0,
            write_pos_r: 0,
            feedback_l: 0.4,
            feedback_r: 0.42,
            damp_l: 0.0,
            damp_r: 0.0,
            comb_delays,
            comb_write_pos: [0; 4],
            comb_feedback: [0.6, 0.62, 0.58, 0.61],
            hp_l: hp_a,
            hp_r: hp_a,
            hp_x1_l: 0.0,
            hp_x1_r: 0.0,
            hp_y1_l: 0.0,
            hp_y1_r: 0.0,
            mix_level: 0.35,
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let mix = self.mix_level;
        *self = Self::new(sample_rate);
        self.set_mix(mix);
    }

    pub fn set_mix(&mut self, level: f32) {
        self.mix_level = if level.is_finite() { level.clamp(0.0, 1.0) } else { 0.35 };
    }

    /// Discard delayed audio on bypass without reallocating the delay lines.
    pub fn clear_history(&mut self) {
        self.delay_l.fill(0.);
        self.delay_r.fill(0.);
        self.write_pos_l = 0;
        self.write_pos_r = 0;
        for delay in &mut self.comb_delays {
            delay.fill(0.);
        }
        self.comb_write_pos.fill(0);
        self.damp_l = 0.;
        self.damp_r = 0.;
        self.hp_x1_l = 0.;
        self.hp_x1_r = 0.;
        self.hp_y1_l = 0.;
        self.hp_y1_r = 0.;
    }

    fn highpass(input: f32, x1: &mut f32, y1: &mut f32, a: f32) -> f32 {
        // Simple one-pole highpass: y[n] = a * (y[n-1] + x[n] - x[n-1])
        let output = a * (*y1 + input - *x1);
        *x1 = input;
        *y1 = output;
        output
    }

    pub fn process_frame(&mut self, left: f32, right: f32) -> (f32, f32) {
        // Protect sub-bass with 120 Hz highpass before reverb
        let hp_l = self.hp_l;
        let hp_r = self.hp_r;
        let l = Self::highpass(left, &mut self.hp_x1_l, &mut self.hp_y1_l, hp_l);
        let r = Self::highpass(right, &mut self.hp_x1_r, &mut self.hp_y1_r, hp_r);

        // Early reflections via parallel comb filters
        let mut comb_l = 0.0f32;
        let mut comb_r = 0.0f32;
        for i in 0..4 {
            let len = self.comb_delays[i].len();
            let wp = &mut self.comb_write_pos[i];
            let sample_l = self.comb_delays[i][*wp];
            let sample_r = self.comb_delays[i][(*wp + len / 2) % len]; // decorrelate R

            self.comb_delays[i][*wp] = l + sample_l * self.comb_feedback[i];
            // For simplicity use same buffer for R with different phase
            self.comb_delays[i][(*wp + len / 2) % len] = r + sample_r * self.comb_feedback[i];

            comb_l += sample_l * 0.25;
            comb_r += sample_r * 0.25;
            *wp = (*wp + 1) % len;
        }

        // Late reverb via feedback delay lines with damping
        let dl_len = self.delay_l.len();
        let dr_len = self.delay_r.len();

        let in_l = comb_l + self.delay_l[self.write_pos_l] * self.feedback_l;
        let in_r = comb_r + self.delay_r[self.write_pos_r] * self.feedback_r;

        // Apply damping (lowpass on feedback)
        self.damp_l = self.damp_l * 0.5 + in_l * 0.5;
        self.damp_r = self.damp_r * 0.5 + in_r * 0.5;

        self.delay_l[self.write_pos_l] = self.damp_l;
        self.delay_r[self.write_pos_r] = self.damp_r;

        let out_l = self.delay_l[(self.write_pos_l + dl_len / 2) % dl_len];
        let out_r = self.delay_r[(self.write_pos_r + dr_len / 2) % dr_len];

        self.write_pos_l = (self.write_pos_l + 1) % dl_len;
        self.write_pos_r = (self.write_pos_r + 1) % dr_len;

        // Wet signal: combine combs + delay lines
        let wet_l = (comb_l * 0.4 + out_l * 0.6) * self.mix_level;
        let wet_r = (comb_r * 0.4 + out_r * 0.6) * self.mix_level;

        (wet_l, wet_r)
    }
}

impl Default for Reverb {
    fn default() -> Self {
        Self::new(44100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverb_output_is_finite() {
        let mut rv = Reverb::new(44100.0);
        rv.set_mix(0.35);
        for i in 0..44100 {
            let (l, r) = rv.process_frame(
                (i as f32).sin() * 0.5,
                (i as f32 * 0.7).sin() * 0.5,
            );
            assert!(l.is_finite() && r.is_finite());
        }
    }
}
