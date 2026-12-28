use std::collections::VecDeque;
use symphonia::core::{formats::Packet, units::TimeBase};

#[derive(Clone, Copy, Default)]
pub(super) struct Payload {
    pub bits: f64,
    pub seconds: f64,
}

impl Payload {
    pub fn packet(packet: &Packet, base: TimeBase, rate: u32, decoded: usize, skip: usize) -> Self {
        let tick = f64::from(base.numer) / f64::from(base.denom);
        let timed = packet.dur() as f64 * tick;
        let pcm = decoded as f64 / f64::from(rate);
        // Some Matroska packets have no duration, or use coarse millisecond ticks.
        // Decoders may already have removed Opus pre-skip or gapless padding.
        let duration = if timed == 0. { pcm } else { timed.min(pcm) };
        let coded = (packet.block_dur() as f64 * tick).max(pcm);
        let seconds = (duration - skip as f64 / f64::from(rate)).max(0.);
        if seconds <= 0. || !coded.is_finite() { return Self::default(); }
        Self { bits: packet.buf().len() as f64 * 8. * seconds / coded, seconds }
    }

    pub fn bps(self) -> u32 {
        if self.seconds <= 0. { return 0; }
        (self.bits / self.seconds).round() as u32
    }

    pub fn add(&mut self, part: Self) {
        self.bits += part.bits;
        self.seconds += part.seconds;
    }
}

#[derive(Default)]
pub(super) struct Meter {
    total: Payload,
    window: Payload,
    packets: VecDeque<Payload>,
    last_submission_ms: u64,
    pending: VecDeque<(u64, u32, u32)>,
}

impl Meter {
    pub fn push(&mut self, packet: Payload) {
        if packet.seconds <= 0. { return; }
        self.total.add(packet);
        self.window.add(packet);
        // Bound memory even for adversarial sub-millisecond packets.
        if self.packets.len() == 4096 {
            let first = self.packets.pop_front().unwrap();
            self.packets.front_mut().unwrap().add(first);
        }
        self.packets.push_back(packet);
        while let Some(first) = self.packets.front_mut() {
            let excess = self.window.seconds - 5.;
            if excess <= 0. { break; }
            if excess < first.seconds {
                let bits = first.bits * excess / first.seconds;
                first.bits -= bits;
                first.seconds -= excess;
                self.window.bits -= bits;
                self.window.seconds = 5.;
                break;
            }
            self.window.bits -= first.bits;
            self.window.seconds -= first.seconds;
            self.packets.pop_front();
        }
    }

    pub fn progress(&mut self, submitted: u64, consumed: u64) -> Option<(u32,u32)> {
        if submitted.saturating_sub(self.last_submission_ms) >= 500 {
            self.last_submission_ms = submitted;
            if self.pending.len() == 8 { self.pending.pop_front(); }
            self.pending.push_back((submitted, self.total.bps(), self.window.bps()));
        }
        let mut ready = None;
        while self.pending.front().is_some_and(|p| p.0 <= consumed) {
            let (_, average, current) = self.pending.pop_front().unwrap();
            ready = Some((average, current));
        }
        ready
    }

    pub fn rates(&self) -> (u32,u32) { (self.total.bps(), self.window.bps()) }
}

#[test]
fn cbr_time_base_gapless_and_partial_seek() {
    let ms = TimeBase::new(1,1000);
    let opus = Packet::new_from_slice(1,0,20,&[0; 320]);
    let part = Payload::packet(&opus, ms, 48000, 648, 48);
    assert_eq!(part.bps(),128000);
    assert!((part.seconds - 0.0125).abs() < 1e-9);
    let aac = Packet::new_trimmed_from_slice(1,0,768,128,128,&[0; 256]);
    let samples = TimeBase::new(1,48000);
    let part = Payload::packet(&aac,samples,48000,768,0);
    assert_eq!(part.bps(),96000);
    assert_eq!(part.seconds,0.016);
    assert_eq!(Payload::packet(&aac,samples,48000,768,768).bps(),0);
    assert_eq!(Payload::packet(&aac,samples,48000,0,0).bps(),0);
}

#[test]
fn publish_every_half_second_only_after_output_consumes_it() {
    let mut meter = Meter::default();
    for frame in 1..=24 {
        let ms = frame * 250;
        meter.push(Payload { bits: if frame <= 20 { 250. } else { 750. }, seconds: 0.25 });
        assert_eq!(meter.progress(ms, ms - 1), None);
        let ready = meter.progress(ms, ms);
        assert_eq!(ready.is_some(), ms % 500 == 0);
        if ms == 6000 { assert_eq!(ready, Some((1333, 1400))); }
    }
}

#[test]
fn vbr_silence_to_signal_partial_window_and_playout_gate() {
    let mut meter = Meter::default();
    meter.push(Payload { bits: 5000., seconds: 5. });
    assert_eq!(meter.progress(5000,4800), None);
    assert_eq!(meter.progress(5000,5000), Some((1000,1000)));
    meter.push(Payload { bits: 30000., seconds: 3. });
    assert_eq!(meter.rates(), (4375,6400));
    meter.push(Payload { bits: 2500., seconds: 0.25 });
    assert_eq!(meter.rates(), (4545,6850));
}
