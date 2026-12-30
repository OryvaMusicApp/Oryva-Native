use super::{Track, Value, json, now, remote_track, wire};
use crate::{App, time_text};
use std::cell::Cell;

// A peer's player is a view, never the local audio queue or saved preferences.
pub(crate) struct Mirror {
    pub(super) id: String,
    pub(super) epoch: u64,
    pub(super) commands: Vec<Value>,
    pub(super) overloaded: bool,
    pub(crate) queue: Vec<Track>,
    pub(crate) dirty: Cell<bool>,
    received: std::time::Instant,
    at: u64,
    position_ms: f64,
    playing: bool,
    loading: bool,
    volume: f32,
    pub(super) unmuted: f32,
    rate: f32,
    pitch: f32,
    shuffle: bool,
    repeat: i32,
    pub(super) extended: bool,
    pub(super) queue_seq: Option<u64>,
    pub(super) waiting_for_queue: bool,
    queue_window: bool,
    pub(crate) format: oryva_platform::streaming::StreamFormat,
    rates: [i32; 4],
}

impl Mirror {
    pub(super) fn snapshot(id: &str, epoch: u64, data: &Value) -> Option<Self> {
        let track = remote_track(&data["track"])?;
        let mut queue = vec![track];
        if let Some(items) = data["queue"].as_array() {
            let start = items.iter().take(oryva_platform::connect::MAX_QUEUE)
                .position(|t| t["id"] == queue[0].id).map_or(0, |i| i + 1);
            queue.extend(items.iter().skip(start).take(oryva_platform::connect::MAX_QUEUE - 1)
                .map(remote_track).collect::<Option<Vec<_>>>()?);
        }
        let audio = &data["audio"];
        let number = |key: &str, max| u32::try_from(audio[key].as_u64()?).ok().filter(|n| *n <= max);
        let format = oryva_platform::streaming::StreamFormat {
            codec: audio["codec"].as_str().unwrap_or("").chars().take(32).collect(),
            container: ["WAV", "MP3", "MP4", "WebM", "Matroska/WebM", "FLAC", "Ogg"].into_iter()
                .find(|&s| audio["container"] == s).unwrap_or(""),
            kbps: number("kbps", 100000).unwrap_or_default(),
            declared_kbps: number("declared", 100000).unwrap_or_default(),
            hz: number("hz", 768000), bits: number("bits", 64), channels: number("channels", 32),
            ..Default::default()
        };
        let time = now();
        Some(Self {
            shuffle: data["shuffle"] == true,
            repeat: data["repeat"].as_u64().filter(|&n| n <= 2).unwrap_or_default() as i32,
            extended: false, format,
            queue_seq: data["queueSeq"].as_u64(),
            waiting_for_queue: data["queueSeq"].is_u64() && data["queue"].is_null(),
            queue_window: data["queueWindow"] == true,
            rates: [("current",100000), ("average",100000), ("outputHz",768000), ("outputBits",64)]
                .map(|(key,max)| number(key,max).unwrap_or_default() as i32),
            id: id.into(), epoch, queue, dirty: Cell::new(true), commands: vec![], overloaded: false,
            received: std::time::Instant::now(),
            at: data["at"].as_u64().unwrap_or(time).clamp(time.saturating_sub(5000), time),
            position_ms: data["positionMs"].as_f64().unwrap_or_default().max(0.0),
            playing: data["status"] == "playing", loading: data["status"] == "loading",
            volume: data["volume"].as_f64().unwrap_or(1.).clamp(0., 1.) as f32,
            unmuted: 1.,
            rate: data["rate"].as_f64().unwrap_or(1.).clamp(0.25, 4.) as f32,
            pitch: data["pitch"].as_f64().unwrap_or(0.).clamp(-24., 24.) as f32,
        })
    }

    // Local seek/rate updates change `at` but are not proof of peer activity.
    pub(super) fn needs_snapshot(&self, last_probe: Option<std::time::Instant>) -> bool {
        let stale = std::time::Duration::from_secs(if self.loading { 5 }
            else if self.waiting_for_queue { 10 } else { 90 });
        self.received.elapsed() >= stale
            && last_probe.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(60))
    }

    pub(crate) fn position(&self) -> f64 {
        let elapsed = if self.playing { now().saturating_sub(self.at) as f64 * self.rate as f64 } else { 0. };
        let duration = self.queue[0].duration_ms;
        if duration > 0. { (self.position_ms + elapsed).min(duration) }
        else { self.position_ms + elapsed }
    }

    /// The remote device's authoritative transport for integrations such as
    /// Discord RPC. The local player is deliberately paused while a mirror is
    /// active, so its queue/status must never be used instead of this view.
    pub(crate) fn now_playing(&self) -> (Track, bool, bool, f64, f32) {
        (self.queue[0].clone(), self.playing, self.loading, self.position(), self.rate)
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn publish(&self, app: &App) {
        let position = self.position();
        let duration = self.queue[0].duration_ms;
        app.set_elapsed(time_text(position).into());
        app.set_duration_text(if duration > 0. { time_text(duration).into() } else { "–:––".into() });
        app.set_duration_seconds((duration / 1000.) as f32);
        app.set_progress(if duration > 0. { (position / duration) as f32 } else { 0. });
        app.set_playing(self.playing);
        app.set_player_loading(self.loading);
        app.set_volume(self.volume);
        app.set_playback_rate(self.rate);
        app.set_pitch_semitones(self.pitch);
        app.set_shuffle(self.shuffle);
        app.set_repeat(self.repeat);
        app.set_remote_queue(self.extended);
        if app.get_audio_codec().as_str() != self.format.codec { app.set_audio_codec(self.format.codec.as_str().into()); }
        app.set_audio_kbps(self.rates[0]);
        app.set_average_kbps(self.rates[1]);
        app.set_declared_kbps(self.format.declared_kbps as i32);
        app.set_backend_hz(self.rates[2]);
        app.set_backend_bits(self.rates[3]);
    }

    fn reserve(&mut self, kind: &str) -> bool {
        // A skip/load changes the meaning of a seek; coalesce only within
        // the trailing batch of slider commands.
        let slider = |s: &str| matches!(s, "seek" | "volume" | "rate" | "pitch" | "mix" | "effects" | "crossfade" | "quality");
        if slider(kind) {
            let start = self.commands.iter().rposition(|a| !slider(a["type"].as_str().unwrap_or("")))
                .map_or(0, |i| i + 1);
            if let Some(i) = self.commands[start..].iter().position(|a| a["type"] == kind) {
                self.commands.remove(start + i);
            }
        }
        if self.commands.len() >= 32 {
            self.overloaded = true;
            return false;
        }
        true
    }

    pub(crate) fn audio(&mut self, change: super::AudioChange) {
        let Ok(action) = serde_json::to_value(change) else { return };
        if self.reserve(action["type"].as_str().unwrap_or_default()) {
            self.commands.push(action);
        }
    }

    pub(crate) fn toggle(&mut self) {
        if !self.reserve("toggle") { return; }
        self.position_ms = self.position();
        self.at = now();
        self.playing = !(self.playing || self.loading);
        self.loading = false;
        self.commands.push(json!({"type": if self.playing { "play" } else { "pause" }}));
    }

    pub(crate) fn skip(&mut self, next: bool) {
        if !self.reserve("skip") { return; }
        self.commands.push(json!({"type": if next { "next" } else { "prev" }}));
    }

    pub(crate) fn seek(&mut self, fraction: f32) {
        if self.queue[0].duration_ms <= 0. { return; }
        if !self.reserve("seek") { return; }
        self.position_ms = fraction.clamp(0., 1.) as f64 * self.queue[0].duration_ms;
        self.at = now();
        self.commands.push(json!({"type":"seek","positionMs":self.position_ms}));
    }

    pub(crate) fn volume(&mut self, value: f32) {
        if !self.reserve("volume") { return; }
        if self.volume > 0. { self.unmuted = self.volume; }
        self.volume = value.clamp(0., 1.);
        self.commands.push(json!({"type":"volume","volume":self.volume}));
    }

    pub(crate) fn mute(&mut self) {
        self.volume(if self.volume > 0. { 0. } else { self.unmuted });
    }

    pub(crate) fn rate(&mut self, value: f32) {
        if !self.reserve("rate") { return; }
        self.position_ms = self.position();
        self.at = now();
        self.rate = value;
        self.commands.push(json!({"type":"rate","rate":value}));
    }

    pub(crate) fn pitch(&mut self, value: f32) {
        if !self.reserve("pitch") { return; }
        self.pitch = value;
        self.commands.push(json!({"type":"pitch","semitones":value}));
    }

    pub(crate) fn load(&mut self, tracks: &[Track], start: usize) -> bool {
        if tracks.get(start).and_then(wire).is_none() || !self.reserve("load") { return false; }
        let queue: Vec<_> = tracks.iter().skip(start).filter_map(wire)
            .take(if self.extended { oryva_platform::connect::MAX_QUEUE } else { 8 }).collect();
        self.commands.push(json!({"type":"load","queue":queue,"index":0,"context":null}));
        true
    }

    pub(crate) fn enqueue(&mut self, tracks: &[Track], next: bool) -> bool {
        if !self.extended || !self.reserve("enqueue") { return false; }
        let available = oryva_platform::connect::MAX_QUEUE.saturating_sub(self.queue.len());
        let queue: Vec<_> = tracks.iter().take(if next { 1 } else { tracks.len() })
            .filter_map(wire).take(available).collect();
        if queue.is_empty() { return false; }
        self.commands.push(json!({"type":"enqueue","next":next,"queue":queue}));
        true
    }

    pub(crate) fn remove(&mut self, position: i32) {
        if !self.extended || !self.reserve("remove") { return; }
        if let Some(track) = self.queue.get(position as usize) {
            self.commands.push(json!({"type":"remove","index":position,"id":track.id}));
        }
    }

    pub(crate) fn mode(&mut self, shuffle: bool) -> bool {
        if !self.extended || !self.reserve("modes") { return false; }
        if shuffle {
            self.shuffle = !self.shuffle;
            self.commands.push(json!({"type":"modes","shuffle":self.shuffle}));
        } else {
            self.repeat = (self.repeat + 1) % 3;
            self.commands.push(json!({"type":"modes","repeat":self.repeat}));
        }
        true
    }

    pub(crate) fn select(&mut self, position: i32) {
        if position == 0 { self.toggle(); }
        else if self.queue_window {
            // Loading a visible suffix would discard tracks beyond the window.
            if self.reserve("select") && let Some(track) = self.queue.get(position as usize) {
                self.commands.push(json!({"type":"select","index":position,"id":track.id}));
            }
        } else if let Some(queue) = self.queue.get(position as usize..) {
            self.load(&queue.to_vec(), 0);
        }
    }

    pub(crate) fn reorder(&mut self, from: i32, to: i32) {
        if from <= 0 || to <= 0 || from.max(to) as usize >= self.queue.len() { return; }
        if !self.reserve("reorder") { return; }
        let track = self.queue.remove(from as usize);
        self.queue.insert(to as usize, track);
        self.dirty.set(true);
        self.commands.push(json!({"type":"reorder","fromIndex":from-1,"toIndex":to-1}));
    }
}

#[test]
fn selecting_from_a_window_keeps_the_rest_of_the_source_queue() {
    let track = json!({"id":"a","title":"A","artists":"A","durationMs":1000});
    let mut next = track.clone();
    next["id"] = json!("b");
    let mut m = Mirror::snapshot("peer", 1, &json!({"track":track,"queue":[track,next],"queueWindow":true})).unwrap();
    m.select(1);
    assert_eq!(m.commands, vec![json!({"type":"select","index":1,"id":"b"})]);
}

#[test]
fn missing_catalog_duration_does_not_freeze_remote_time() {
    let data = json!({"track":{"id":"phone:1","title":"Remote","artists":"Artist","durationMs":0},
        "positionMs":3000,"status":"playing","at":now()-1000});
    let mut mirror = Mirror::snapshot("phone", 1, &data).unwrap();
    assert!(mirror.position() >= 4000.);
    mirror.seek(0.5);
    assert!(mirror.commands.is_empty());
    assert_eq!(super::playing_wire(&mirror.queue[0], 123000.).unwrap()["durationMs"], 123000.);
}

#[test]
fn now_playing_exposes_remote_transport() {
    let data = json!({"track":{"id":"phone:1","title":"Remote","artists":"Artist","durationMs":12000},
        "positionMs":3000,"status":"playing","rate":1.5,"at":now()});
    let mirror = Mirror::snapshot("phone", 1, &data).unwrap();
    let (track, playing, loading, position, rate) = mirror.now_playing();
    assert_eq!(track.id, "phone:1");
    assert!(playing && !loading);
    assert!(position >= 3000.0 && position <= 30100.0);
    assert_eq!(rate, 1.5);
    assert_eq!(mirror.id(), "phone");
}

#[test]
fn extended_queue_keeps_order_duplicates_modes_and_remote_format() {
    let rows: Vec<_> = (0..100).map(|i| json!({"id":format!("item:{}",i%30),
        "title":"Test","artists":"Artist","durationMs":12000})).collect();
    let data = json!({"track":rows[0],"queue":rows,"status":"playing","shuffle":true,"repeat":2,
        "audio":{"codec":"Opus","container":"WebM","hz":48000,"channels":2,
            "current":128,"average":122,"outputHz":44100,"outputBits":32}});
    let mut m = Mirror::snapshot("fixture", 1, &data).unwrap();
    m.extended = true;
    assert_eq!(m.queue.len(), 50);
    assert_eq!(m.queue[49].id, "item:19");
    assert!(m.shuffle && m.repeat == 2);
    assert_eq!(m.format.codec, "Opus");
    assert_eq!(m.format.hz, Some(48000));
    assert_eq!(m.rates, [128,122,44100,32]);
    m.remove(39);
    assert_eq!(m.commands[0], json!({"type":"remove","index":39,"id":"item:9"}));
    assert!(!m.enqueue(&[m.queue[0].clone()], false));
    m.queue.pop();
    assert!(m.enqueue(&m.queue.clone(), false));
    assert_eq!(m.commands[1]["type"], "enqueue");
    assert_eq!(m.commands[1]["queue"].as_array().unwrap().len(), 1);
    assert!(m.mode(true) && m.mode(false));
    assert!(!m.shuffle && m.repeat == 0);
    let tracks = rows.iter().map(|row| remote_track(row).unwrap()).collect::<Vec<_>>();
    assert!(m.load(&tracks, 5));
    assert_eq!(m.commands[4]["queue"].as_array().unwrap().len(), 50);
    assert_eq!(m.commands[4]["queue"][0]["id"], "item:5");
}

#[test]
fn audio_changes_coalesce_per_setting_and_preserve_transport_order() {
    use super::AudioChange;
    let data = json!({"track":{"id":"fixture:1","title":"Test","artists":"A","durationMs":12000},
                      "status":"playing"});
    let mut m = Mirror::snapshot("fixture", 1, &data).unwrap();
    m.audio(AudioChange::Crossfade { seconds: 5 });
    m.audio(AudioChange::Quality { index: 1 });
    m.audio(AudioChange::Crossfade { seconds: 10 });
    m.skip(true);
    m.audio(AudioChange::Crossfade { seconds: 15 });
    assert_eq!(m.commands.len(), 4);
    assert_eq!(m.commands[0]["type"], "quality");
    assert_eq!(m.commands[1]["seconds"], 10);
    assert_eq!(m.commands[2]["type"], "next");
    assert_eq!(m.commands[3]["seconds"], 15);
}

#[test]
fn delayed_snapshot_and_command_backpressure_preserve_transport_order() {
    use std::time::{Duration, Instant};
    let data = json!({"track":{"id":"fixture:1","title":"Test","artists":"A","durationMs":12000},
                      "status":"loading"});
    let mut m = Mirror::snapshot("fixture", 1, &data).unwrap();
    assert!(!m.needs_snapshot(None));
    m.received -= Duration::from_secs(6);
    m.seek(0.25);
    m.skip(true);
    m.seek(0.5);
    m.seek(0.75);
    assert!(m.needs_snapshot(None));
    assert!(!m.needs_snapshot(Some(Instant::now())));
    assert!(!m.needs_snapshot(Some(Instant::now() - Duration::from_secs(30))));
    assert!(m.needs_snapshot(Some(Instant::now() - Duration::from_secs(61))));
    assert_eq!(m.commands.len(), 3);
    assert_eq!(m.commands[0]["positionMs"], 3000.);
    assert_eq!(m.commands[2]["positionMs"], 9000.);
    for _ in 3..32 { m.skip(true); }
    m.toggle();
    assert!(m.loading && m.overloaded);
    assert_eq!(m.commands.len(), 32);
}
