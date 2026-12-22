//! Single background owner of blocking audio device initialization and teardown.
//! Jobs are coalesced by cancellation; prepared audio is silent until accepted.
use std::{path::PathBuf, sync::{Arc, Mutex, mpsc}, thread, time::Instant};
use oryva_core::player_state::Preferences;
use oryva_platform::{catalog::AudioFile, streaming::StreamingPlayer};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Source {
    pub path: PathBuf,
    pub file: Option<Arc<AudioFile>>,
}
pub struct Ready {
    pub audio: StreamingPlayer,
    pub file: Option<Arc<AudioFile>>,
}
struct Config {
    output_id: String,
    volume: f32, eq_enabled: bool, gains: Vec<f32>,
    reverb: bool, reverb_level: f32, rate: f32, pitch: f32, linked: bool,
}
impl From<&Preferences> for Config {
    fn from(p: &Preferences) -> Self {
        Self { output_id: p.audio_output_id.clone(), volume: p.volume as f32, eq_enabled: p.is_eq_enabled, gains: p.eq_gains.clone(),
            reverb: p.is_reverb_enabled, reverb_level: p.reverb_level as f32,
            rate: p.playback_rate as f32, pitch: p.pitch_semitones as f32, linked: p.is_pitch_linked }
    }
}

enum Slot { Pending, Cancelled, Done(Result<Ready, String>) }
pub struct Pending {
    cancelled: Arc<AtomicBool>,
    slot: Arc<Mutex<Slot>>,
    pub session: u64,
    pub position_ms: f64,
    pub new_history: bool,
}
impl Pending {
    pub fn take_ready(&self) -> Option<Result<Ready, String>> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*slot, Slot::Done(_)) {
            if let Slot::Done(result) = std::mem::replace(&mut *slot, Slot::Cancelled) { return Some(result); }
        }
        None
    }
    fn cancel(&self) -> Option<Ready> {
        self.cancelled.store(true, Ordering::Release);
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *slot, Slot::Cancelled) {
            Slot::Done(Ok(ready)) => Some(ready), _ => None,
        }
    }
}

enum Job {
    Open { slot: Arc<Mutex<Slot>>, cancelled: Arc<AtomicBool>, source: Source, config: Config, position: u64, session: u64, queued: Instant, wake: Wake },
    Retire(Ready),
}
#[derive(Default, Clone)]
pub struct Wake(Option<slint::Weak<crate::MainWindow>>);
impl Wake {
    pub fn notify(&self) {
        if let Some(ui) = &self.0 {
            // Only signal readiness. Ownership, session and cancellation
            // checks stay on the UI thread, exactly as for the fallback tick.
            let _ = ui.upgrade_in_event_loop(|ui| ui.invoke_audio_ready());
        }
    }
}
pub struct Lifecycle { send: mpsc::Sender<Job>, pub wake: Wake }
impl Lifecycle {
    pub fn listen(&mut self, ui: slint::Weak<crate::MainWindow>) {
        self.wake = Wake(Some(ui));
    }
    pub fn new() -> Self {
        let (send, receive) = mpsc::channel::<Job>();
        thread::Builder::new().name("oryva-audio-lifecycle".into()).spawn(move || {
            while let Ok(job) = receive.recv() {
                match job {
                    Job::Retire(ready) => { drop(ready.audio); drop(ready.file); }
                    Job::Open { slot, cancelled, source, config, position, session, queued, wake } => {
                        if matches!(*slot.lock().unwrap_or_else(|e| e.into_inner()), Slot::Cancelled) { continue; }
                        oryva_platform::catalog::playback_debug(format_args!("stage=lifecycle_wait session={session} elapsed_s={:.3}", queued.elapsed().as_secs_f64()));
                        let started = Instant::now();
                        let result = StreamingPlayer::new().and_then(|mut audio| {
                            audio.output_id = config.output_id;
                            audio.set_volume(config.volume);
                            audio.set_effects(config.eq_enabled, &config.gains, config.reverb, config.reverb_level);
                            audio.set_rate(config.rate, config.pitch, config.linked);
                            if let Some(file) = &source.file {
                                audio.prepare_audio_file_cancellable(file, position, cancelled)?;
                            } else {
                                audio.prepare_file_at(&source.path, position)?;
                            }
                            Ok(Ready { audio, file: source.file })
                        });
                        oryva_platform::catalog::playback_debug(format_args!("stage=lifecycle_prepare session={session} elapsed_s={:.3} success={}", started.elapsed().as_secs_f64(), result.is_ok()));
                        let mut target = slot.lock().unwrap_or_else(|e| e.into_inner());
                        if matches!(*target, Slot::Pending) {
                            *target = Slot::Done(result);
                            drop(target);
                            wake.notify();
                        }
                        else {
                            // Drop the lock before potentially blocking driver teardown.
                            drop(target);
                            drop(result);
                        }
                    }
                }
            }
        }).expect("start audio lifecycle worker");
        Self { send, wake: Wake::default() }
    }
    pub fn open(&self, source: Source, prefs: &Preferences, session: u64, position_ms: f64, new_history: bool) -> Pending {
        let slot = Arc::new(Mutex::new(Slot::Pending));
        let cancelled = Arc::new(AtomicBool::new(false));
        if self.send.send(Job::Open { slot: slot.clone(), cancelled: cancelled.clone(), source, config: prefs.into(), position: position_ms.max(0.0) as u64, session, queued: Instant::now(), wake: self.wake.clone() }).is_err() {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Slot::Done(Err("Audio lifecycle worker stopped".into()));
        }
        Pending { slot, cancelled, session, position_ms, new_history }
    }
    pub fn cancel(&self, pending: Pending) {
        if let Some(ready) = pending.cancel() { self.retire(ready); }
    }
    pub fn retire(&self, ready: Ready) {
        ready.audio.request_stop();
        // Receiver owns the resources until the decoder has exited. This also
        // keeps the temporary audio file alive during teardown on Windows.
        if let Err(error) = self.send.send(Job::Retire(ready)) {
            // Worker failure is exceptional; never make the UI join a decoder.
            thread::spawn(move || drop(error));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pending(slot: Slot) -> Pending {
        Pending { slot: Arc::new(Mutex::new(slot)), cancelled: Default::default(), session: 42, position_ms: 0.0, new_history: true }
    }
    #[test]
    fn result_is_consumed_once() {
        let request = pending(Slot::Done(Err("device unavailable".into())));
        assert!(matches!(request.take_ready(), Some(Err(message)) if message == "device unavailable"));
        assert!(request.take_ready().is_none());
    }
    #[test]
    fn cancellation_discards_unaccepted_result() {
        let request = pending(Slot::Done(Err("old request".into())));
        assert!(request.cancel().is_none());
        assert!(request.cancelled.load(Ordering::Acquire));
        assert!(request.take_ready().is_none());
        assert!(matches!(*request.slot.lock().unwrap(), Slot::Cancelled));
    }
}
