use super::*;
use oryva_core::player_state::AudioQuality;

pub(super) struct Preparation {
    id: String,
    quality: AudioQuality,
    stage: Stage,
}

enum Stage {
    Fetch(AudioDownload),
    Open(AudioOpening),
    Failed,
}

// Keep at least half of short tracks outside the outgoing fade.
fn window(seconds: u8, duration: f64, position: f64, rate: f64) -> Option<(f64, f64)> {
    if !matches!(seconds, 5 | 10 | 15 | 20) || rate <= 0.0 { return None; }
    let remaining = (duration - position) / rate;
    let length = (seconds as f64 * 1000.).min(duration / rate / 2.);
    (remaining >= 100. && remaining <= length * 1.5 + 3000.).then_some((remaining, length))
}

// Zero is the queue switch, when the incoming audio starts.
fn artwork_progress(output_ms: f64, duration_ms: f64) -> f32 {
    (output_ms / duration_ms.max(1.) + 0.5).clamp(0., 1.) as f32
}

fn preview_progress(remaining: f64, length: f64) -> f32 {
    // Hold the midpoint if the next audio stream is still opening.
    artwork_progress((length - remaining).min(0.), length)
}

impl Desktop {
    pub(crate) fn upcoming_artwork(&self) -> Option<(&str, f32)> {
        let queue = self.player.queue();
        if !matches!(self.player.status, Status::Playing | Status::Paused)
            || queue.repeat() == RepeatMode::One || self.outgoing.is_some() { return None; }
        let prefs = &self.player.preferences;
        let audio = self.audio.as_ref()?;
        if audio.failed() || audio.is_seeking() || prefs.playback_rate <= 0. { return None; }
        let prep = self.transition.as_ref()?;
        if matches!(prep.stage, Stage::Failed) { return None; }
        let (remaining, length) = window(prefs.crossfade_seconds, self.player.duration_ms,
            audio.position().as_millis() as f64, prefs.playback_rate)?;
        let next = queue.entries().get(queue.next_index(true)? as usize)?;
        if next.id != prep.id || next.id == queue.current()?.id { return None; }
        Some((&next.id, preview_progress(remaining, length)))
    }

    pub(crate) fn crossfade_progress(&self) -> Option<f32> {
        if self.crossfade_output_ms <= 0. { return None; }
        let audio = self.audio.as_ref()?;
        let Some(start) = audio.first_output_at() else { return Some(0.5) };
        let elapsed = (audio.submitted_ms() as f64).min(start.elapsed().as_secs_f64() * 1000.);
        let progress = artwork_progress(elapsed, self.crossfade_output_ms);
        (progress < 1.).then_some(progress)
    }

    fn cancel_preparation(&mut self) {
        if let Some(prep) = self.transition.take() {
            match prep.stage {
                Stage::Fetch(download) => self.audio_downloads.retire(download),
                Stage::Open(pending) => self.audio_lifecycle.cancel(pending),
                Stage::Failed => {}
            }
        }
    }

    pub(super) fn cancel_transition(&mut self) {
        self.crossfade_output_ms = 0.;
        self.finish_overlap();
    }

    fn finish_overlap(&mut self) {
        self.cancel_preparation();
        if let Some(old) = self.outgoing.take() {
            self.audio_lifecycle.retire(old);
            if let Some(audio) = &self.audio { audio.set_fade_ms(0); }
        }
    }

    fn prepare_next(&mut self, track: &Track) -> Stage {
        let id = Path::new(&track.id);
        let path = if track.id.starts_with("local:") {
            crate::local_media::root().and_then(|root| oryva_platform::local_media::audio_path(&root, &track.id))
        } else {
            self.audio_dir.as_ref().filter(|_| id.file_name() == Some(id.as_os_str()))
                .map(|dir| dir.join(id).with_extension("m4a")).filter(|p| p.is_file())
                .or_else(|| self.audio_fixture.clone().filter(|_| self.indices.contains_key(&track.id)))
        };
        if let Some(path) = path {
            return Stage::Open(self.audio_lifecycle.open(AudioSource { path, file: None },
                &self.player.preferences, self.player.queue().session(), 0., true));
        }
        if let Some(p) = self.prefetch.take() {
            if p.id == track.id && p.quality == self.player.preferences.audio_quality && !self.skip_public_prefetch(&track.id) {
                return Stage::Fetch(p.download);
            }
            self.audio_downloads.retire(p.download);
        }
        self.fetch_next(track)
    }

    fn fetch_next(&mut self, track: &Track) -> Stage {
        if track.id.starts_with("local:") || !self.audio_downloads.can_start() { return Stage::Failed; }
        self.spawn_audio_download(Some(self.player.queue().session()), track.clone(), Arc::new(AtomicU8::new(3)))
            .map_or(Stage::Failed, Stage::Fetch)
    }

    pub(super) fn crossfade(&mut self, advance: bool) -> bool {
        if let Some(old) = &self.outgoing {
            if old.audio.failed() || self.player.status == Status::Error {
                self.cancel_transition();
            } else if old.audio.finished() {
                self.finish_overlap();
            }
            return false;
        }
        let prefs = &self.player.preferences;
        let queue = self.player.queue();
        if !advance || prefs.crossfade_seconds == 0 || self.reopen_output || queue.repeat() == RepeatMode::One {
            self.cancel_preparation();
            return false;
        }
        if self.player.status != Status::Playing { return false; }
        let Some(audio) = self.audio.as_ref().filter(|a| !a.failed() && !a.finished() && !a.is_seeking()) else { return false };
        let Some((remaining, length)) = window(prefs.crossfade_seconds, self.player.duration_ms,
            audio.position().as_millis() as f64, prefs.playback_rate) else {
            self.cancel_preparation();
            return false;
        };
        let Some(next) = queue.next_index(true).and_then(|i| queue.entries().get(i as usize))
            .filter(|t| queue.current().is_some_and(|c| c.id != t.id)).cloned() else {
            self.cancel_preparation();
            return false;
        };
        let quality = prefs.audio_quality;
        if self.transition.as_ref().is_none_or(|p| p.id != next.id || p.quality != quality) {
            self.cancel_preparation();
            self.transition = Some(Preparation { id: next.id.clone(), quality, stage: self.prepare_next(&next) });
        }
        let mut prep = self.transition.take().unwrap();
        if let Stage::Fetch(download) = &prep.stage {
            let result = download.result.try_recv();
            if !matches!(result, Err(TryRecvError::Empty)) {
                let speculative = download.session.is_none();
                let Stage::Fetch(done) = prep.stage else { unreachable!() };
                self.audio_downloads.retired.push(done);
                prep.stage = match result {
                    Ok(Ok(file)) => Stage::Open(self.audio_lifecycle.open(
                        AudioSource { path: file.path().to_owned(), file: Some(file) },
                        &self.player.preferences, self.player.queue().session(), 0., true)),
                    Ok(Err(error)) if speculative && !rate_limited(&error) => self.fetch_next(&next),
                    _ => Stage::Failed,
                };
            }
        }
        if remaining <= length && let Stage::Open(pending) = &prep.stage
            && let Some(result) = pending.take_ready() {
            // Do not change the queue or attenuate the old track on a failed open.
            if let Ok(ready) = result {
                if ready.audio.output_id == self.player.preferences.audio_output_id && !ready.audio.failed() {
                    let Stage::Open(pending) = prep.stage else { unreachable!() };
                    self.checkpoint_history(true, true, true);
                    let effect = self.advance_queue(true, true);
                    if !matches!(effect, PlayerEffect::Load { .. }) || self.player.queue().current().is_none_or(|t| t.id != next.id) {
                        self.audio_lifecycle.retire(ready);
                        self.apply(effect);
                        return true;
                    }
                    let old = self.audio.take().unwrap();
                    old.set_fade_ms(-(remaining as i32));
                    ready.audio.set_fade_ms(remaining as i32);
                    self.crossfade_output_ms = length;
                    self.outgoing = Some(AudioReady { audio: old, file: self.remote_file.take() });
                    self.source_retry_new_history = None;
                    self.output_retried = false;
                    self.failed_load = None;
                    self.accept_opened(pending, Ok(ready));
                    return true;
                }
                self.audio_lifecycle.retire(ready);
            }
            prep.stage = Stage::Failed;
        }
        self.transition = Some(prep);
        false
    }
}

#[test]
#[ignore = "requires a configured output device (CI uses ALSA null)"]
fn actual_output_transport_crossfade() {
    let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
    desktop.audio_fixture = Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/data/oryva-fixture.wav"));
    desktop.audio_dir = None;
    desktop.player.preferences.crossfade_seconds = 5;
    desktop.player.preferences.autoplay_similar = false;
    let tracks = ["first", "next"].into_iter().enumerate().map(|(i, id)| {
        desktop.indices.insert(id.into(), i);
        Track { id: id.into(), duration_ms: 15000., ..Default::default() }
    }).collect();
    desktop.play_tracks_at(tracks, 0, "test", 9000.);
    let start = Instant::now();
    let mut previewed = false;
    loop {
        desktop.tick(true);
        if let Some((id, progress)) = desktop.upcoming_artwork() {
            assert_eq!(id, "next");
            assert_eq!(desktop.player.queue().current().unwrap().id, "first");
            previewed |= progress > 0. && progress < 0.5;
        }
        assert_ne!(desktop.player.status, Status::Error, "{:?}", desktop.player.error);
        if desktop.outgoing.is_some() && desktop.player.status == Status::Playing { break; }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(previewed);
    assert_eq!(desktop.player.queue().current().unwrap().id, "next");
    assert!(desktop.crossfade_progress().is_some_and(|p| (0.5..1.0).contains(&p)));
    let position = desktop.outgoing.as_ref().unwrap().audio.position().as_millis();
    assert!((10000..12000).contains(&position), "{position}");
    desktop.toggle();
    assert!(!desktop.outgoing.as_ref().unwrap().audio.is_playing());
    desktop.toggle();
    assert!(desktop.outgoing.as_ref().unwrap().audio.is_playing());
    desktop.seek(0.1);
    assert!(desktop.outgoing.is_none());
    assert_eq!(desktop.crossfade_progress(), None);
}

#[test]
#[ignore = "requires a configured output device (CI uses ALSA null)"]
fn actual_output_transport_artwork_without_overlap() {
    let mut desktop = Desktop::open(Path::new("."), None, false, None, false).unwrap();
    desktop.audio_fixture = Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/data/oryva-fixture.wav"));
    desktop.audio_dir = None;
    desktop.player.preferences.crossfade_seconds = 0;
    desktop.player.preferences.autoplay_similar = false;
    let tracks = ["first", "next"].into_iter().enumerate().map(|(i, id)| {
        desktop.indices.insert(id.into(), i);
        Track { id: id.into(), duration_ms: 15000., ..Default::default() }
    }).collect();
    desktop.play_tracks_at(tracks, 0, "test", 12000.);
    let start = Instant::now();
    loop {
        desktop.tick(true);
        assert_eq!(desktop.upcoming_artwork(), None);
        assert_eq!(desktop.crossfade_progress(), None);
        if desktop.player.queue().current().unwrap().id == "next" {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(6));
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn timing_respects_speed_and_short_tracks() {
    assert_eq!(window(0, 60000., 59000., 1.), None);
    for s in [5, 10, 15, 20] {
        let ms = s as f64 * 1000.;
        let (remaining, length) = window(s, 120000., 120000. - 1.5 * ms, 1.).unwrap();
        assert_eq!(preview_progress(remaining, length), 0.);
        assert!(preview_progress(remaining - 250., length) > 0.);
        assert_eq!(preview_progress(ms, length), 0.5);
        assert_eq!(preview_progress(ms - 250., length), 0.5);
        assert_eq!(artwork_progress(-ms / 2., ms), 0.);
        assert_eq!(preview_progress(ms * 1.25, length), 0.25);
        assert_eq!(artwork_progress(-ms * 0.25, ms), 0.25);
        assert_eq!(artwork_progress(0., ms), 0.5);
        assert_eq!(artwork_progress(ms * 0.25, ms), 0.75);
        assert_eq!(artwork_progress(ms / 2., ms), 1.);
        assert_eq!(artwork_progress(11000., ms), 1.);
        assert!(window(s, 120000., 120000. - ms * 1.5, 1.).is_some());
        assert_eq!(window(s, 120000., 120000. - ms * 2., 2.), Some((ms, ms)));
    }
    assert_eq!(window(20, 8000., 4000., 1.), Some((4000., 4000.)));
    assert_eq!(window(20, 0., 0., 1.), None);
}
