use crate::{MainWindow, Settings, State, publish_player};
use oryva_core::{client_track::Track, playback_queue::PlaybackAction, player_state::Status};
use oryva_platform::connect::{self, Event, Health, Identity, Link, now};
use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};
mod mirror;
mod replay;
mod theme;
use theme::Theme;
pub(crate) use mirror::Mirror;

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum AudioChange {
    Mix { normalize: bool, level: u8, mono: bool, balance: i8 },
    Crossfade { seconds: u8 },
    Quality { index: u8 },
    Effects { enabled: bool, gains: [f32; 10], reverb: bool, wet: f64 },
}

fn sync_allowed(action: &Value, prefs: &oryva_core::player_state::Preferences) -> bool {
    match action["type"].as_str() {
        Some("quality") => prefs.sync_quality,
        Some("mix") => prefs.sync_mix,
        Some("crossfade") => prefs.sync_crossfade,
        Some("effects") => prefs.sync_effects,
        _ => true,
    }
}

impl AudioChange {
    pub(crate) fn effects(p: &oryva_core::player_state::Preferences) -> Self {
        Self::Effects { enabled: p.is_eq_enabled, gains: oryva_audio::normalize_eq_gains(&p.eq_gains),
            reverb: p.is_reverb_enabled, wet: p.reverb_level }
    }

    fn apply(self, state: &mut State) -> bool {
        let p = &mut state.desktop.player.preferences;
        match self {
            Self::Mix { normalize, level, mono, balance } if level <= 2 && (-100..=100).contains(&balance) => {
                p.normalize_volume = normalize;
                p.normalization_level = level;
                p.mono_audio = mono;
                p.channel_balance = balance;
                state.desktop.sync_mix();
            }
            Self::Crossfade { seconds } if seconds <= 20 && seconds % 5 == 0 => p.crossfade_seconds = seconds,
            Self::Quality { index } => {
                let Some(&quality) = crate::settings::QUALITY_MODES.get(index as usize) else { return false };
                state.desktop.apply_stream_quality(quality);
            }
            Self::Effects { enabled, gains, reverb, wet } if (0.0..=1.0).contains(&wet)
                && gains.iter().all(|v| (-12.0..=12.0).contains(v)) => {
                p.is_eq_enabled = enabled;
                p.eq_gains = oryva_audio::normalize_eq_gains(&gains).to_vec();
                p.is_reverb_enabled = reverb;
                p.reverb_level = wet;
                state.desktop.sync_effects();
            }
            _ => return false,
        }
        true
    }
}

struct Peer {
    queue_v2: bool,
    id: String,
    name: String,
    seen: u64,
    last_message: u64,
    phone: bool,
}

struct Session {
    owner: Option<String>,
    automatic: bool,
    link: Link,
    id: String,
    peers: Vec<Peer>,
    heartbeat: u64,
    last_sent: Cell<u64>,
    seq: u64,
    epoch: u64,
    clock: u64,
    last_session: Option<u64>,
    was_active: bool,
    last_state: Option<Value>,
    health: Health,
    started: Instant,
    restart_at: Option<Instant>,
    replay: replay::History,
    probe: Option<Instant>,
    reply_due: bool,
    identity: Option<Rc<Identity>>,
    device_name: String,
    outbox: RefCell<std::collections::VecDeque<Value>>,
    departed: Vec<(String, u64)>,
    theme: Theme,
    language: Option<(&'static str, u64)>,
    pending: Option<(String, u64, u64)>,
}

fn wire(track: &Track) -> Option<Value> {
    if track.id.starts_with("local:") || track.only_on_device.is_some() || track.catalog_unavailable == Some(true) {
        return None;
    }
    let cover = if track.cover_url.starts_with("https://")
        && track.cover_url.len() <= 384
        && !track.cover_url.contains(['?', '@'])
    {
        &track.cover_url
    } else {
        ""
    };
    Some(
        json!({"id":track.id,"title":track.title.chars().take(160).collect::<String>(),
            "artists":track.artists.chars().take(160).collect::<String>(),"coverUrl":cover,"durationMs":track.duration_ms,
            "explicit":track.explicit.unwrap_or(false)}),
    )
}

fn playing_wire(track: &Track, duration_ms: f64) -> Option<Value> {
    let mut value = wire(track)?;
    if duration_ms > 0. && duration_ms <= 86_400_000. {
        value["durationMs"] = json!(duration_ms);
    }
    Some(value)
}

fn remote_track(value: &Value) -> Option<Track> {
    let id = value["id"].as_str()?;
    if id.is_empty()
        || id.len() > 200
        || id.starts_with("local:")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
    {
        return None;
    }
    let duration_ms = value["durationMs"].as_f64()?;
    if !(0.0..=86_400_000.).contains(&duration_ms) {
        return None;
    }
    // Never use a peer-provided URL for file or network access.
    Some(Track {
        id: id.into(),
        title: value["title"].as_str()?.into(),
        artists: value["artists"].as_str()?.into(),
        duration_ms,
        explicit: value["explicit"].as_bool(),
        ..Default::default()
    })
}

fn apply_modes(state: &mut State, value: &Value) {
    use oryva_core::models::RepeatMode;
    if let Some(shuffle) = value["shuffle"].as_bool()
        && shuffle != state.desktop.player.queue().is_shuffled() {
        state.desktop.toggle_shuffle();
    }
    if let Some(&mode) = value["repeat"].as_u64().and_then(|i|
        [RepeatMode::Off, RepeatMode::All, RepeatMode::One].get(usize::try_from(i).ok()?)) {
        let _ = state.desktop.player.edit_queue(0., |q| {
            q.set_repeat(mode);
            PlaybackAction::Unchanged
        });
    }
}

impl Session {
    fn open(
        state: &State,
        previous: Option<&Self>,
        code: Option<&str>,
        settings: &Settings,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let owner = state.desktop.account_owner();
        let identity = match previous
            .filter(|s| s.owner.as_deref() == owner)
            .and_then(|s| s.identity.clone())
        {
            Some(identity) => identity,
            None => Rc::new(Identity::acquire(&crate::desktop::profile_dir()?, owner)?),
        };
        let link = match code {
            Some(code) => connect::start(code)?,
            None => connect::start_account(owner.ok_or("missing account")?)?,
        };
        let mut session = Self::new(state, link, code.is_none(), Some(identity));
        session.device_name = settings.get_device_name().to_string();
        session.probe(settings);
        Ok(session)
    }

    fn new(state: &State, link: Link, automatic: bool, identity: Option<Rc<Identity>>) -> Self {
        Self {
            owner: state.desktop.account_owner().map(str::to_owned),
            automatic,
            link,
            id: identity
                .as_ref()
                .map_or_else(|| "fixture-local".to_owned(), |id| id.id.clone()),
            identity,
            device_name: String::new(),
            outbox: RefCell::default(),
            departed: vec![],
            peers: vec![],
            health: Health::Connecting,
            started: Instant::now(),
            restart_at: None,
            replay: Default::default(),
            probe: None,
            reply_due: false,
            heartbeat: 0,
            last_sent: Cell::new(0),
            seq: 0,
            epoch: 0,
            clock: 0,
            last_session: None,
            was_active: false,
            last_state: None,
            theme: Theme::from(&state.desktop.player.preferences),
            language: None,
            pending: None,
        }
    }

    fn probe(&mut self, settings: &Settings) {
        if self
            .probe
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(if self.health == Health::Connected { 6 } else { 30 }))
            && self.send(settings, json!({"t":"hello","requestState":true}))
        {
            self.probe = Some(Instant::now());
        }
    }

    fn drain_outbox(&self) {
        let mut outbox = self.outbox.borrow_mut();
        while let Some(message) = outbox.pop_front() {
            use std::sync::mpsc::TrySendError::*;
            if let Err(Full(message) | Disconnected(message)) = self.link.send.try_send(message) {
                outbox.push_front(message);
                break;
            }
        }
    }

    fn send(&self, settings: &Settings, mut payload: Value) -> bool {
        // A single UI tick can flush two deliberate, identical skips. Give
        // each frame a distinct timestamp without changing the v1 envelope.
        let time = now().max(self.last_sent.get().saturating_add(1));
        payload["from"] = json!({"id":self.id,"name":settings.get_device_name().as_str(),"kind":crate::settings::connect_device().kind,"lastSeen":time,"queueV":2});
        if let Some((code, version)) = self.language {
            payload["from"]["language"] = json!(code);
            payload["from"]["languageVersion"] = json!(version);
        }
        payload["clock"] = json!(time.max(self.clock));
        if payload["t"] == "state" {
            if payload["state"]["queue"].is_array() && self.peers.iter().any(|peer| !peer.queue_v2) {
                let mut legacy = payload.clone();
                legacy["legacy"] = json!(true);
                if let Some(q) = legacy["state"]["queue"].as_array_mut() { q.truncate(8); }
                if let Some(s) = legacy["state"].as_object_mut() { s.remove("audio"); }
                if !connect::fit_message(&mut legacy) || self.outbox.borrow().len() >= 31 { return false; }
                self.outbox.borrow_mut().push_back(legacy);
                if !self.peers.iter().any(|p| p.queue_v2) {
                    self.last_sent.set(time);
                    self.drain_outbox();
                    return true;
                }
            }
        } else if payload["t"] == "takeover" || payload["action"]["type"] == "load" {
            let queue = if payload["t"] == "takeover" { &payload["queue"] } else { &payload["action"]["queue"] };
            if !self.peers.iter().any(|p| p.queue_v2 && payload["to"] == p.id)
                && (queue.as_array().is_some_and(|q| q.len() > 8) || !connect::fit_message(&mut payload.clone())) {
                return false;
            }
        }
        if self.outbox.borrow().len() >= 32 {
            return false;
        }
        self.last_sent.set(time);
        self.outbox.borrow_mut().push_back(payload);
        self.drain_outbox();
        true
    }

    fn refresh_epoch(&mut self, state: &State) {
        let p = &state.desktop.player;
        let active = matches!(p.status, Status::Playing | Status::Loading);
        let session = p.queue().session();
        if active && (!self.was_active || self.last_session != Some(session)) {
            self.clock = now().max(self.clock.saturating_add(1));
            self.epoch = self.clock;
        }
        self.was_active = active;
        self.last_session = Some(session);
    }

    fn broadcast(&mut self, settings: &Settings, state: &State, force: bool) {
        self.publish_state(settings, state, force, force);
    }

    fn publish_state(&mut self, settings: &Settings, state: &State, force: bool, full_queue: bool) {
        let discovering = self.peers.is_empty();
        if state.mirror.is_some() || (!force && discovering
            && !matches!(state.desktop.player.status, Status::Playing | Status::Loading)) {
            if (force || now().saturating_sub(self.heartbeat) >= 90_000)
                && self.send(settings, json!({"t":"hello","requestState":discovering}))
            {
                self.heartbeat = now();
            }
            return;
        }
        self.refresh_epoch(state);
        let time = now();
        let elapsed = time.saturating_sub(self.heartbeat);
        let p = &state.desktop.player;
        let new_playback = p.status == Status::Playing && self.last_state.as_ref().is_some_and(|old|
            old["status"] != "playing" || old["track"]["id"].as_str() != p.queue().current().map(|t| t.id.as_str()));
        if !force && !new_playback && elapsed < 1200 {
            return;
        }
        let track = p.queue().current().and_then(|t| playing_wire(t, p.duration_ms));
        let status = if track.is_none() {
            "idle"
        } else {
            match p.status {
                Status::Playing => "playing",
                Status::Loading => "loading",
                _ => "paused",
            }
        };
        let queue: Vec<_> = p
            .queue()
            .entries()
            .iter()
            .skip(p.queue().cursor().max(0) as usize)
            .enumerate()
            .filter_map(|(i,t)| if i == 0 { track.clone() } else { wire(t) })
            .take(connect::MAX_QUEUE)
            .collect();
        let audio = state.desktop.audio.as_ref().map(|a| {
            let f = a.metadata();
            let (average, current) = a.measured_bps();
            let (hz, bits) = a.backend_format();
            json!({"codec":f.codec,"container":f.container,"channels":f.channels,"hz":f.hz,"bits":f.bits,
                "kbps":f.kbps,"declared":f.declared_kbps,"current":current.saturating_add(500)/1000,
                "average":average.saturating_add(500)/1000,"outputHz":hz,"outputBits":bits})
        });
        let mut snapshot = json!({"track":track,"queue":queue,"queueWindow":true,"status":status,
            "shuffle":p.queue().is_shuffled(),"repeat":state.desktop.repeat_index(),"audio":audio,
            "positionMs":p.position_ms,"at":time,"volume":p.preferences.volume,
            "epoch":self.epoch,"rate":p.preferences.playback_rate,"pitch":p.preferences.pitch_semitones});
        let changed = self.last_state.as_ref().is_none_or(|old| {
            let expected = old["positionMs"].as_f64().unwrap_or(0.0)
                + if old["status"] == "playing" {
                    time.saturating_sub(old["at"].as_u64().unwrap_or(time)) as f64
                        * old["rate"].as_f64().unwrap_or(1.0)
                } else {
                    0.0
                };
            [
                "track", "queue", "status", "volume", "epoch", "rate", "pitch", "shuffle", "repeat",
            ]
            .iter()
            .any(|key| old[*key] != snapshot[*key])
                || old["audio"]["codec"] != snapshot["audio"]["codec"]
                || (expected - p.position_ms).abs() > 2500.0
        });
        if !force && !changed && elapsed < 60_000 {
            return;
        }
        self.seq = time.max(self.seq.saturating_add(1));
        snapshot["seq"] = json!(self.seq);
        let previous = self.last_state.as_ref().filter(|s| !discovering && !full_queue && self.peers.iter().all(|p| p.queue_v2)
            && s["queue"] == snapshot["queue"] && s["epoch"] == snapshot["epoch"])
            .and_then(|s| s["queueSeq"].as_u64());
        snapshot["queueSeq"] = json!(previous.unwrap_or(self.seq));
        let message = if snapshot["track"].is_null() {
            json!({"t":"hello","requestState":discovering})
        } else if previous.is_some() {
            let queue = snapshot["queue"].take();
            let message = json!({"t":"state","state":snapshot});
            snapshot["queue"] = queue;
            message
        } else {
            json!({"t":"state","state":snapshot.clone(),"requestState":discovering})
        };
        if self.send(settings, message) {
            self.heartbeat = time;
            // A device discovered later may have missed this queue entirely.
            if discovering { snapshot["queueSeq"] = Value::Null; }
            self.last_state = Some(snapshot);
        }
    }

    fn transfer(&mut self, settings: &Settings, state: &State, target: &str) {
        let p = &state.desktop.player;
        if p.queue().current().and_then(wire).is_none() {
            settings.set_pairing_status("Select a catalog track first.".into());
            return;
        }
        let queue: Vec<_> = p
            .queue()
            .entries()
            .iter()
            .skip(p.queue().cursor().max(0) as usize)
            .enumerate()
            .filter_map(|(i,t)| if i == 0 { playing_wire(t, p.duration_ms) } else { wire(t) })
            .take(connect::MAX_QUEUE)
            .collect();
        if !queue.is_empty()
            && self.send(
                settings,
                json!({"t":"takeover","to":target,"queue":queue,
            "shuffle":p.queue().is_shuffled(),"repeat":state.desktop.repeat_index(),
            "index":0,"positionMs":p.position_ms,"at":now(),"playing":matches!(p.status, Status::Playing | Status::Loading),"context":null}),
            )
        {
            self.pending = Some((target.to_owned(), p.queue().session(), now()));
            settings.set_pairing_status("Transferring…".into());
        } else {
            settings.set_pairing_status("Couldn’t complete this step. Try again.".into());
        }
    }

    fn show_remote(ui: &MainWindow, state: &mut State, remote: Mirror) {
        if remote.dirty.get() {
            let missing = remote.queue.iter().filter(|t| state.index_of(&t.id).is_none())
                .cloned().collect();
            state.register_tracks(missing);
            for track in &remote.queue {
                if let Some(index) = state.index_of(&track.id) { state.fill_queue_artwork(index); }
            }
        }
        state.mirror = Some(remote);
        publish_player(ui, state);
    }

    fn receive(&mut self, ui: &MainWindow, state: &mut State, value: Value) {
        let settings = ui.global::<Settings>();
        let from = &value["from"];
        let (Some(id), Some(name), Some(sent)) = (
            from["id"].as_str(),
            from["name"].as_str(),
            from["lastSeen"].as_u64(),
        ) else {
            return;
        };
        if id == self.id || id.is_empty() || id.len() > 100 || sent.abs_diff(now()) > 60_000 {
            return;
        }
        // A slower relay may deliver pre-disconnect presence after bye.
        self.departed
            .retain(|(_, at)| now().saturating_sub(*at) <= 60_000);
        if self
            .departed
            .iter()
            .any(|(peer, at)| peer == id && sent <= *at)
        {
            return;
        }
        let is_state = value["t"] == "state";
        if is_state && value["legacy"] == true { return; }
        if is_state
            && (!matches!(
                value["state"]["status"].as_str(),
                Some("playing" | "loading" | "paused")
            ) || remote_track(&value["state"]["track"]).is_none())
        {
            return;
        }
        let addressed = value["to"] == self.id;
        let sequence = value["state"]["queueSeq"].as_u64();
        let same_queue = is_state && sequence.is_some() && state.mirror.as_ref().is_some_and(|m|
            m.id == id && m.queue_seq == sequence && value["state"]["track"]["id"] == m.queue[0].id
            && value["state"]["epoch"].as_u64().unwrap_or(0) == m.epoch);
        if !self.replay.accept(id, sent, addressed, &value) {
            // Only fill the missing queue. The newer delta owns playback and position.
            if same_queue && state.mirror.as_ref().is_some_and(|m| m.waiting_for_queue)
                && value["state"]["queue"].is_array() && value["state"]["seq"].as_u64() == sequence
                && let Some(base) = Mirror::snapshot(id, 0, &value["state"])
                && let Some(mut remote) = state.mirror.take()
            {
                remote.queue.extend(base.queue.into_iter().skip(1));
                remote.waiting_for_queue = false;
                remote.dirty.set(true);
                Self::show_remote(ui, state, remote);
            }
            return;
        }
        if self.health == Health::Connected && let Some(local) = self.language {
            self.language = Some(newer_language(local, from, sent));
        }
        if let Some(peer) = self.peers.iter_mut().find(|peer| peer.id == id) {
            if sent < peer.last_message {
                // A heartbeat on the faster relay can overtake a snapshot.
                // Apply the snapshot without rolling back the device name.
                if !is_state {
                    return;
                }
            } else {
                peer.phone = from["kind"] == "phone";
                peer.queue_v2 = from["queueV"] == 2;
                peer.seen = now();
                peer.last_message = sent;
                peer.name = name.chars().take(40).collect();
            }
        } else if self.peers.len() < 32 {
            self.peers.push(Peer {
                queue_v2: from["queueV"] == 2,
                id: id.into(),
                name: name.chars().take(40).collect(),
                seen: now(),
                last_message: sent,
                phone: from["kind"] == "phone",
            });
        } else {
            return;
        }
        self.clock = self.clock.max(
            value["clock"]
                .as_u64()
                .filter(|v| *v <= now() + 60_000)
                .unwrap_or(0),
        );
        self.refresh_epoch(state);
        let playing = matches!(
            state.desktop.player.status,
            Status::Playing | Status::Loading
        );
        match value["t"].as_str().unwrap_or("") {
            "hello" => {
                if value["requestState"] != false {
                    if self.health != Health::Connected {
                        self.reply_due = true;
                        return;
                    }
                    self.broadcast(&settings, state, true);
                    self.send_theme(&settings);
                }
            }
            "bye" => {
                self.peers.retain(|p| p.id != id);
                self.replay.forget_state(id);
                if self.departed.len() == 32 {
                    self.departed.remove(0);
                }
                self.departed.push((id.into(), sent));
                if state.mirror.as_ref().is_some_and(|r| r.id == id) {
                    detach(ui, state);
                }
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|(target, _, _)| target == id)
                {
                    self.pending = None;
                    settings.set_pairing_status(
                        "The other device disconnected before playback transferred.".into(),
                    );
                }
            }
            "state" => {
                // The other device can publish but hasn't seen our initial hello.
                if value["requestState"] == true {
                    if self.health == Health::Connected {
                        self.send(&settings, json!({"t":"hello","requestState":false}));
                        self.heartbeat = now();
                    } else {
                        self.reply_due = true;
                    }
                }
                if playing && self.health != Health::Connected { return; }
                let remote_epoch = value["state"]["epoch"]
                    .as_u64()
                    .filter(|v| *v <= now() + 60_000)
                    .unwrap_or(0);
                self.clock = self.clock.max(remote_epoch);
                let confirmed = if let Some((target, session, start)) = &self.pending
                    && target == id
                    && *session == state.desktop.player.queue().session()
                    && sent >= *start
                    && now().saturating_sub(*start) < 20_000
                    && state
                        .desktop
                        .player
                        .queue()
                        .current()
                        .is_some_and(|t| value["state"]["track"]["id"] == t.id)
                {
                    // Do not cut the source audio until the target is actually playing.
                    if playing && value["state"]["status"] != "playing" {
                        return;
                    }
                    true
                } else {
                    false
                };
                let active = matches!(
                    value["state"]["status"].as_str(),
                    Some("playing" | "loading")
                );
                let follow = match &state.mirror {
                    Some(r) => {
                        (r.id == id && remote_epoch >= r.epoch)
                            || (active && (remote_epoch, id) > (r.epoch, r.id.as_str()))
                    }
                    None if playing => {
                        active && (remote_epoch, id) > (self.epoch, self.id.as_str())
                    }
                    None => active || state.desktop.player.queue().current().is_none(),
                };
                if confirmed { self.pending = None; }
                if (confirmed || follow)
                    && let Some(mut remote) = Mirror::snapshot(id, remote_epoch, &value["state"])
                {
                    remote.extended = from["queueV"] == 2;
                    if playing {
                        state.desktop.toggle();
                    }
                    self.was_active = false;
                    if remote.queue[0].duration_ms == 0. {
                        let key = &remote.queue[0].id;
                        let known = state.mirror.as_ref().map(|m| &m.queue[0])
                            .filter(|t| t.id == *key && t.duration_ms > 0.)
                            .or_else(|| state.index_of(key).and_then(|i| state.track(i)));
                        if let Some(t) = known { remote.queue[0].duration_ms = t.duration_ms; }
                    }
                    if let Some(old) = &mut state.mirror
                        && old.id == id
                    {
                        if same_queue && remote.waiting_for_queue {
                            std::mem::swap(&mut remote.queue, &mut old.queue);
                            remote.waiting_for_queue = old.waiting_for_queue;
                            remote.dirty.set(old.dirty.get());
                        }
                        remote.commands = std::mem::take(&mut old.commands);
                        remote.overloaded = old.overloaded;
                        remote.unmuted = old.unmuted;
                    }
                    if confirmed {
                        settings.set_pairing_status("Playback transferred.".into());
                        ui.global::<crate::App>().set_devices_open(false);
                    }
                    Self::show_remote(ui, state, remote);
                }
            }
            "theme-settings" => {
                let prefs = &mut state.desktop.player.preferences;
                if !theme::merge(prefs, &value["settings"]) { return; }
                self.theme = Theme::from(&*prefs);
            }
            "takeover" if addressed => {
                let Some(tracks) = value["queue"].as_array().filter(|q| q.len() <= connect::MAX_QUEUE) else {
                    return;
                };
                let Some(index) = value["index"]
                    .as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                else {
                    return;
                };
                let Some(queue) = tracks.iter().map(remote_track).collect::<Option<Vec<_>>>()
                else {
                    return;
                };
                if index >= queue.len() {
                    return;
                }
                let pos = value["positionMs"].as_f64().unwrap_or(0.0).max(0.0);
                let transit = if value["playing"] == true {
                    now()
                        .saturating_sub(value["at"].as_u64().unwrap_or_else(now))
                        .min(10_000) as f64
                } else {
                    0.0
                };
                self.was_active = false;
                detach(ui, state);
                apply_modes(state, &value);
                state
                    .desktop
                    .play_tracks_at(queue, index, "connect", pos + transit);
                if value["playing"] == false && state.desktop.player.status == Status::Loading {
                    state.desktop.toggle();
                }
                publish_player(ui, state);
                self.broadcast(&settings, state, true);
            }
            "cmd" if addressed && state.mirror.is_none() => {
                let action = &value["action"];
                match action["type"].as_str().unwrap_or("") {
                    "toggle" => state.desktop.toggle(),
                    "play" | "pause" => {
                        if playing != (action["type"] == "play") {
                            state.desktop.toggle();
                        }
                    }
                    "next" => state.desktop.skip(true, false),
                    "prev" => state.desktop.skip(false, false),
                    "seek" => {
                        if let Some(ms) = action["positionMs"].as_f64() {
                            let fraction = ms / state.desktop.player.timeline_duration_ms().max(1.);
                            state.desktop.seek(fraction.clamp(0., 1.) as f32);
                        }
                    }
                    "volume" => {
                        if let Some(v) = action["volume"].as_f64() {
                            state.desktop.set_volume(v.clamp(0., 1.) as f32);
                        }
                    }
                    "mix" | "crossfade" | "quality" | "effects" => {
                        if !sync_allowed(action, &state.desktop.player.preferences) { return; }
                        let Ok(change) = serde_json::from_value::<AudioChange>(action.clone()) else { return };
                        if !change.apply(state) { return; }
                        crate::settings::publish(ui, &state.desktop.player.preferences);
                        crate::effects::publish(ui, &state.desktop.player.preferences, &mut state.effects_view);
                        state.save_playback_preferences(ui);
                    }
                    "rate" | "pitch" => {
                        let p = &mut state.desktop.player.preferences;
                        if let Some(v) = action["rate"].as_f64() {
                            p.set_playback_rate(v);
                        }
                        if let Some(v) = action["semitones"].as_f64() {
                            p.set_pitch_semitones(v);
                        }
                        state.desktop.sync_effects();
                        crate::effects::publish(
                            ui,
                            &state.desktop.player.preferences,
                            &mut state.effects_view,
                        );
                        state.save_playback_preferences(ui);
                    }
                    "modes" => apply_modes(state, action),
                    "remove" | "select" => {
                        let queue = state.desktop.player.queue();
                        let Some(offset) = action["index"].as_u64().filter(|&n| n < connect::MAX_QUEUE as u64) else { return };
                        let Some((index, _)) = queue.entries().iter().enumerate()
                            .skip(queue.cursor().max(0) as usize).filter(|(_, t)| wire(t).is_some())
                            .nth(offset as usize).filter(|(_, t)| action["id"] == t.id) else { return };
                        if action["type"] == "select" {
                            state.desktop.play_queue_position(index as i32);
                        } else {
                            state.desktop.remove_queue_position(index as i32);
                        }
                        state.shown_queue_session = None;
                    }
                    "load" | "enqueue" => {
                        let Some(tracks) = action["queue"].as_array().filter(|q| !q.is_empty() && q.len() <= connect::MAX_QUEUE)
                        else {
                            return;
                        };
                        let Some(queue) =
                            tracks.iter().map(remote_track).collect::<Option<Vec<_>>>()
                        else {
                            return;
                        };
                        if action["type"] == "enqueue" {
                            let Some(next) = action["next"].as_bool() else { return };
                            if next && queue.len() != 1 { return; }
                            let current = state.desktop.player.queue();
                            let remaining = current.entries().len().saturating_sub(current.cursor().max(0) as usize);
                            if remaining + queue.len() > connect::MAX_QUEUE { return; }
                            state.desktop.enqueue_tracks(queue, next);
                            state.shown_queue_session = None;
                        } else {
                            let Some(index) = action["index"].as_u64()
                                .and_then(|i| usize::try_from(i).ok()).filter(|&i| i < queue.len())
                                else { return };
                            state.desktop.play_tracks(queue, index, "connect");
                        }
                    }
                    "reorder" => {
                        let Some(from) = action["fromIndex"]
                            .as_i64()
                            .and_then(|v| i32::try_from(v).ok())
                            .filter(|v| (0..connect::MAX_QUEUE as i32 - 1).contains(v))
                        else {
                            return;
                        };
                        let Some(to) = action["toIndex"]
                            .as_i64()
                            .and_then(|v| i32::try_from(v).ok())
                            .filter(|v| (0..connect::MAX_QUEUE as i32 - 1).contains(v))
                        else {
                            return;
                        };
                        let _ = state.desktop.player.edit_queue(0.0, |queue| {
                            let start = queue.cursor().saturating_add(1);
                            queue.reorder(start.saturating_add(from), start.saturating_add(to));
                            PlaybackAction::Unchanged
                        });
                        state.shown_queue_session = None;
                    }
                    "transfer" => {
                        if let Some(to) = action["to"].as_str()
                            && self.peers.iter().any(|p| p.id == to)
                        {
                            self.transfer(&settings, state, to);
                        }
                    }
                    _ => return,
                }
                publish_player(ui, state);
                // Acknowledge immediately; volume, pause and seek don't change the queue.
                self.publish_state(&settings, state, true, false);
            }
            _ => {}
        }
    }

    fn send_theme(&self, settings: &Settings) {
        if self.theme.preference_version > 0 {
            self.send(settings, json!({"t":"theme-settings","settings":self.theme}));
        }
    }

    fn select(&mut self, settings: &Settings, state: &State, index: i32) {
        let target = if index == -1 {
            self.id.clone()
        } else if let Some(peer) = self.peers.get(index as usize) {
            peer.id.clone()
        } else {
            return;
        };
        if let Some(remote) = &state.mirror {
            if target != remote.id {
                self.send(
                    settings,
                    json!({"t":"cmd","to":remote.id,"action":{"type":"transfer","to":target}}),
                );
            }
        } else if target != self.id {
            self.transfer(settings, state, &target);
        }
    }

    fn flush(&self, settings: &Settings, state: &mut State) {
        let Some(remote) = &mut state.mirror else { return };
        remote.commands.retain(|action| sync_allowed(action, &state.desktop.player.preferences));
        if std::mem::take(&mut remote.overloaded) {
            settings.set_pairing_status("Couldn’t complete this step. Try again.".into());
        }
        while let Some(action) = remote.commands.first() {
            if !self.send(settings, json!({"t":"cmd","to":remote.id,"action":action})) {
                settings.set_pairing_status(
                    "Unable to reach the server. Please check your connection.".into(),
                );
                break;
            }
            remote.commands.remove(0);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.identity.is_some() {
            // Never read a replacement account's preferences for the old channel.
            let time = now().max(self.last_sent.get().saturating_add(1));
            let _ = self
                .link
                .send
                .try_send(json!({"t":"bye", "clock":time.max(self.clock),
                "from":{"id":self.id,"name":self.device_name,"kind":crate::settings::connect_device().kind,"lastSeen":time}}));
        }
    }
}

fn newer_language(local: (&'static str, u64), from: &Value, sent: u64) -> (&'static str, u64) {
    if let Some(version) = from["languageVersion"].as_u64()
        && version > 0 && version <= sent.saturating_add(60_000)
        && let Some(code) = from["language"].as_str().filter(|s| s.len() <= 16)
        && let Some(known) = crate::locale::index(code).and_then(crate::locale::code)
        && known == code && (version, known) > (local.1, local.0)
    {
        return (known, version);
    }
    local
}

#[test]
fn language_sync_accepts_only_newer_supported_codes() {
    let local = ("ru", 10);
    let peer = |code: &str, version: u64| json!({"language":code,"languageVersion":version});
    assert_eq!(newer_language(local, &peer("uk", 11), 11), ("uk", 11));
    for row in [peer("en", 9), peer("ru-unknown", 12), peer("de", u64::MAX), json!({})] {
        assert_eq!(newer_language(local, &row, 12), local);
    }
}

fn detach(ui: &MainWindow, state: &mut State) {
    if state.mirror.take().is_some() {
        state.effects_view = Default::default();
        ui.global::<Settings>().set_playing_peer(-1);
        publish_player(ui, state);
    }
}

pub(super) fn clear(settings: &Settings) {
    settings.set_connect_channel("".into());
    settings.set_connect_linked(false);
    settings.set_peer_phones(ModelRc::default());
    settings.set_playing_peer(-1);
    settings.set_peers(ModelRc::default());
    settings.set_pairing_code("".into());
    settings.set_pairing_status("".into());
}

/// Exercise the production receiver and its state responses against the PCM
/// fixture without opening a network connection or using an account.
pub(super) fn exercise_transport(ui: &MainWindow, state: &mut State) {
    let (link, replies) = Link::fixture(8);
    let mut session = Session::new(state, link, false, None);
    session.health = Health::RateLimited;
    session.receive(ui, state, json!({"t":"hello","requestState":true,
        "from":{"id":"limited","name":"Waiting","lastSeen":now()}}));
    assert!(session.reply_due && session.peers.len() == 1 && replies.try_recv().is_err());
    session.receive(ui, state, json!({"t":"bye","from":{"id":"limited","name":"Waiting","lastSeen":now()}}));
    assert!(session.peers.is_empty());
    session.reply_due = false;
    session.health = Health::Connected;
    session.broadcast(&ui.global::<Settings>(), state, false);
    let solo = replies.try_recv().expect("playing before discovery");
    assert_eq!(solo["t"], "state");
    assert_eq!(solo["requestState"], true);
    assert_eq!(solo["state"]["queueWindow"], true);
    assert!(solo["state"]["queue"].as_array().unwrap().len() <= connect::MAX_QUEUE);
    session.last_state.as_mut().unwrap()["track"]["id"] = json!("previous");
    session.broadcast(&ui.global::<Settings>(), state, false);
    assert_eq!(replies.try_recv().unwrap()["state"]["track"], solo["state"]["track"]);
    session.broadcast(&ui.global::<Settings>(), state, false);
    assert!(replies.try_recv().is_err());
    let peer = json!({"id":"fixture","name":"Fixture","lastSeen":now(),"queueV":2});
    let local = session.id.clone();
    let command = |action: Value| json!({"t":"cmd","from":peer,"to":local,"action":action});
    let mut wrong = command(json!({"type":"pause"}));
    wrong["to"] = json!("elsewhere");
    session.receive(ui, state, wrong);
    assert!(replies.try_recv().is_err());
    assert_eq!(state.desktop.player.status, Status::Playing);
    let mut remote = json!({"t":"state","from":peer,"state":{
        "track":wire(state.desktop.player.queue().current().unwrap()),
        "status":"paused","seq":5,"epoch":now()+1000}});
    session.receive(ui, state, remote.clone());
    remote["state"]["status"] = json!("playing");
    remote["state"]["seq"] = json!(4);
    session.receive(ui, state, remote);
    assert_eq!(state.desktop.player.status, Status::Playing);
    let mut baseline = None;
    for action in [
        json!({"type":"pause"}),
        json!({"type":"pause"}),
        json!({"type":"volume","volume":0.25}),
        json!({"type":"mix","normalize":true,"level":2,"mono":false,"balance":-35}),
        json!({"type":"crossfade","seconds":10}),
        json!({"type":"quality","index":2}),
        json!({"type":"effects","enabled":true,"gains":[1,0,0,0,0,0,0,0,0,0],"reverb":false,"wet":0.5}),
        json!({"type":"seek","positionMs":3000}),
    ] {
        session.receive(ui, state, command(action));
        let reply = replies.try_recv().expect("missing Connect state response");
        assert_eq!(reply["state"]["status"], "paused");
        if let Some(seq) = baseline {
            assert!(reply["state"]["queue"].is_null());
            assert_eq!(reply["state"]["queueSeq"].as_u64(), Some(seq));
        } else {
            assert!(reply["state"]["queue"].is_array());
            baseline = Some(reply["state"]["queueSeq"].as_u64().unwrap());
        }
    }
    let app = ui.global::<crate::App>();
    assert!(!app.get_playing());
    let extra = json!({"id":"fixture:extra","title":"Extra","artists":"Fixture","durationMs":12000});
    let queue = state.desktop.player.queue();
    let count = queue.entries().len();
    let cursor = queue.cursor().max(0) as usize;
    if count - cursor >= connect::MAX_QUEUE {
        session.receive(ui, state, command(json!({"type":"enqueue","next":true,"queue":[extra]})));
        assert_eq!(state.desktop.player.queue().entries().len(), count);
        assert!(replies.try_recv().is_err());
        let effect = state.desktop.player.edit_queue(0., |queue| {
            for i in (cursor + connect::MAX_QUEUE - 1..count).rev() {
                queue.remove(i as i32);
            }
            PlaybackAction::Unchanged
        });
        assert!(matches!(effect, oryva_core::player_state::PlayerEffect::None));
        session.receive(ui, state, command(json!({"type":"enqueue","next":false,"queue":[extra, extra]})));
        assert!(replies.try_recv().is_err());
    }
    let mut add = command(json!({"type":"enqueue","next":true,"queue":[extra]}));
    add["clock"] = json!(now());
    session.receive(ui, state, add);
    let added = replies.try_recv().unwrap();
    assert_eq!(added["state"]["queue"][1]["id"], "fixture:extra");
    session.receive(ui, state, command(json!({"type":"remove","index":1,"id":"fixture:extra"})));
    let removed = replies.try_recv().unwrap();
    assert_ne!(removed["state"]["queue"][1]["id"], "fixture:extra");
    assert!((app.get_volume() - 0.25).abs() < 0.001);
    assert!(!AudioChange::Crossfade { seconds: 21 }.apply(state));
    state.desktop.player.preferences.sync_crossfade = false;
    session.receive(ui, state, command(json!({"type":"crossfade","seconds":15})));
    assert_eq!(state.desktop.player.preferences.crossfade_seconds, 10);
    state.desktop.player.preferences.sync_crossfade = true;
    assert!(!AudioChange::Mix { normalize: false, level: 0, mono: true, balance: 101 }.apply(state));
    let prefs = &state.desktop.player.preferences;
    assert_eq!((prefs.normalize_volume, prefs.normalization_level, prefs.channel_balance), (true, 2, -35));
    assert_eq!(prefs.crossfade_seconds, 10);
    assert_eq!(prefs.audio_quality, oryva_core::player_state::AudioQuality::Low);
    assert!(prefs.is_eq_enabled && prefs.eq_gains[0] == 1.);
    assert!((state.desktop.player.position_ms - 3000.).abs() < 2.);
    let settings = ui.global::<Settings>();
    let track =
        json!({"id":"fixture:phone","title":"Remote track","artists":"Fixture","durationMs":12000});
    let snapshot = json!({"t":"state","from":peer,"state":{
        "shuffle":true,"repeat":2,"audio":{"codec":"AAC","current":96,"average":97,"outputHz":44100,"outputBits":32},
        "track":track,"queue":[track,wire(state.desktop.player.queue().current().unwrap())],
        "positionMs":6000,"volume":0.75,"status":"playing","seq":6,"queueSeq":6,"epoch":now()+2000}});
    // A faster presence relay overtakes the snapshot after reconnection.
    session.peers.clear();
    let mut heartbeat = peer.clone();
    heartbeat["lastSeen"] = json!(peer["lastSeen"].as_u64().unwrap() + 1);
    heartbeat["name"] = json!("Renamed");
    session.receive(ui, state, json!({"t":"hello","from":heartbeat,"requestState":false}));
    let mut delta = snapshot.clone();
    delta["state"]["queue"] = Value::Null;
    delta["state"]["seq"] = json!(7);
    delta["requestState"] = json!(true);
    session.receive(ui, state, delta);
    let ack = replies.try_recv().unwrap();
    assert_eq!(ack["t"], "hello");
    assert_eq!(ack["requestState"], false);
    assert_eq!(app.get_now_title(), "Remote track");
    assert_eq!(state.mirror.as_ref().unwrap().queue.len(), 1);
    assert!(replies.try_recv().is_err(), "give the original queue time to arrive");
    let mut delayed = snapshot.clone();
    delayed["state"]["status"] = json!("paused");
    delayed["state"]["positionMs"] = json!(0);
    session.receive(ui, state, delayed);
    assert!(app.get_playing() && state.mirror.as_ref().unwrap().position() >= 6000.);
    assert_eq!(state.mirror.as_ref().unwrap().queue.len(), 2);
    session.receive(ui, state, snapshot.clone());
    assert_eq!(session.peers.len(), 1);
    assert_eq!(session.peers[0].name, "Renamed");
    assert_eq!(app.get_now_title(), "Remote track");
    assert!(app.get_shuffle() && app.get_repeat() == 2);
    assert_eq!(app.get_audio_codec(), "AAC");
    assert_eq!((app.get_audio_kbps(), app.get_average_kbps()), (96,97));
    assert!(app.get_playing());
    assert_eq!(state.mirror.as_ref().unwrap().queue.len(), 2);
    // The phone is the active device: Discord must follow it, not the local
    // queue that was paused when the snapshot arrived.
    let (device, track, transport) = crate::discord::active_snapshot(state).expect("discord presence");
    assert_eq!(device, "fixture");
    assert_eq!(track, "fixture:phone");
    assert_eq!(transport, crate::discord::PresenceState::Playing);
    let local_count = state.desktop.player.queue().entries().len();
    let local_session = state.desktop.player.queue().session();
    state.enqueue_selection(vec![Track { id: "local:test".into(), ..Track::default() }], true);
    assert!(state.remote_notice_until.is_some());
    state.play_selection(vec![Track { id: "local:test".into(), ..Track::default() }], 0, "local");
    assert!(state.mirror.as_ref().unwrap().commands.is_empty());
    let tracks = (0..30).map(|i| Track {
        id: format!("fixture:{i}"), title: "Test".into(), ..Track::default()
    }).collect();
    state.shuffle_selection(tracks, "mix");
    session.flush(&settings, state);
    let load = replies.try_recv().unwrap();
    assert_eq!(load["action"]["type"], "load");
    assert_eq!(load["action"]["queue"].as_array().unwrap().len(), 30);
    assert_eq!(state.desktop.player.queue().entries().len(), local_count);
    assert_eq!(state.desktop.player.queue().session(), local_session);
    let remote = state.mirror.as_mut().unwrap();
    remote.toggle();
    remote.seek(0.25);
    remote.seek(0.5);
    remote.volume(0.8);
    remote.audio(AudioChange::Crossfade { seconds: 5 });
    remote.audio(AudioChange::Crossfade { seconds: 10 });
    remote.audio(AudioChange::Quality { index: 1 });
    state.desktop.player.preferences.sync_quality = false;
    session.flush(&settings, state);
    state.desktop.player.preferences.sync_quality = true;
    for kind in ["pause", "seek", "volume", "crossfade"] {
        let cmd = replies.try_recv().unwrap();
        assert_eq!(cmd["to"], "fixture");
        assert_eq!(cmd["action"]["type"], kind);
        if kind == "crossfade" { assert_eq!(cmd["action"]["seconds"], 10); }
        if kind == "seek" {
            assert_eq!(cmd["action"]["positionMs"], 6000.);
        }
    }
    assert!(replies.try_recv().is_err());
    let mut paused = snapshot;
    paused["state"]["status"] = json!("paused");
    paused["state"]["seq"] = json!(8);
    session.receive(ui, state, paused);
    assert!(!app.get_playing() && state.mirror.is_some());
    let (device, track, transport) = crate::discord::active_snapshot(state).expect("discord presence");
    assert_eq!(device, "fixture", "a paused phone must not fall back to the stale local player");
    assert_eq!(track, "fixture:phone");
    assert_eq!(transport, crate::discord::PresenceState::Paused);
    session.select(&settings, state, -1);
    let request = replies.try_recv().unwrap();
    assert_eq!(request["to"], "fixture");
    assert_eq!(request["action"], json!({"type":"transfer","to":local}));
    session.receive(ui, state, json!({"t":"bye","from":heartbeat}));
    assert!(state.mirror.is_none());
    assert_eq!(crate::discord::active_snapshot(state).map(|(device, _, _)| device).as_deref(), Some("local"));
    session.receive(ui, state, json!({"t":"hello","from":peer}));
    assert!(
        session.peers.is_empty(),
        "delayed presence resurrected a departed peer"
    );
    for n in 0..12 {
        assert!(session.send(&settings, json!({"t":"cmd","action":{"type":"next","n":n}})));
    }
    for n in 0..12 {
        session.drain_outbox();
        assert_eq!(replies.try_recv().unwrap()["action"]["n"], n);
    }
    assert_eq!(app.get_now_index(), 1);
    assert!((app.get_volume() - 0.25).abs() < 0.001);
    assert!((state.desktop.player.position_ms - 3000.).abs() < 2.);
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>, allow_account: bool) -> Timer {
    let active = Rc::new(RefCell::new(None::<Session>));
    let settings = ui.global::<Settings>();
    settings.on_pair({
        let active = active.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        move |input| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<Settings>();
            if input.is_empty() {
                detach(&ui, &mut state.borrow_mut());
                active.borrow_mut().take();
                clear(&settings);
                return;
            }
            let Some(code) = connect::code(&input) else {
                settings.set_pairing_status("That code doesn't look right".into());
                return;
            };
            if settings.get_pairing_code().as_str() == code
                && active
                    .borrow()
                    .as_ref()
                    .is_some_and(|s| s.owner.as_deref() == state.borrow().desktop.account_owner())
            {
                return;
            }
            let Ok(session) = Session::open(
                &state.borrow(),
                active.borrow().as_ref(),
                Some(&code),
                &settings,
            ) else {
                settings.set_pairing_status(
                    "Unable to reach the server. Please check your connection.".into(),
                );
                return;
            };
            detach(&ui, &mut state.borrow_mut());
            clear(&settings);
            settings.set_pairing_code(code.into());
            settings.set_connect_channel(session.link.fingerprint.as_str().into());
            settings.set_pairing_status("Connecting…".into());
            *active.borrow_mut() = Some(session);
        }
    });
    settings.on_transfer({
        let active = active.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        move |index| {
            let mut active = active.borrow_mut();
            if let Some(session) = active.as_mut()
                && let Some(ui) = weak.upgrade()
                && session.health == Health::Connected
                && session.owner.as_deref() == state.borrow().desktop.account_owner()
            {
                session.select(&ui.global::<Settings>(), &state.borrow(), index);
            }
        }
    });
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut retry_at = 0;
    let refresh = Rc::new(std::cell::Cell::new(false));
    settings.on_refresh_connect({
        let refresh = refresh.clone();
        move || refresh.set(true)
    });
    timer.start(TimerMode::Repeated, Duration::from_millis(180), move || {
        let mut active = active.borrow_mut();
        let Some(ui) = weak.upgrade() else { return };
        let settings = ui.global::<Settings>();
        {
            let mut state = state.borrow_mut();
            let owner = state.desktop.account_owner().map(str::to_owned);
            let locked = state.session_restore_error || ui.global::<crate::Auth>().get_locked();
            // Like Electron, use the signed-in account unless a manual
            // session is active. Never join during restore or while locked.
            let auto = allow_account && owner.is_some() && !locked;
            if refresh.replace(false) && !locked {
                retry_at = 0;
                if let Some(session) = active.as_mut() && session.owner == owner {
                    if session.restart_at.is_some() {
                        session.restart_at = Some(Instant::now());
                    } else if session.health != Health::RateLimited {
                        session.probe(&settings);
                    }
                }
            }
            // Drop old event queues before draining anything for a new owner.
            if active.as_ref().is_some_and(|s| locked || s.owner != owner || (s.automatic && !auto)) {
                active.take();
                detach(&ui, &mut state);
                clear(&settings);
                retry_at = 0;
            }
            if auto && active.is_none() && now() >= retry_at {
                match Session::open(&state, None, None, &settings) {
                    Ok(session) => {
                        settings.set_connect_channel(session.link.fingerprint.as_str().into());
                        *active = Some(session);
                        settings.set_connect_linked(false);
                        settings.set_pairing_status("Connecting…".into());
                    }
                    Err(_) => {
                        settings.set_pairing_status("Unable to reach the server. Please check your connection.".into());
                        retry_at = now() + 30_000;
                    }
                }
            }
        }
        let Some(session) = active.as_mut() else { return };
        // A stopped worker is different from a transient relay outage. Reopen
        // the original channel only after the owner/lock checks above.
        if let Some(deadline) = session.restart_at {
            if Instant::now() < deadline {
                return;
            }
            let link = if session.automatic {
                let Some(owner) = session.owner.as_deref() else { return };
                connect::start_account(owner)
            } else {
                let code = settings.get_pairing_code();
                if code.is_empty() {
                    active.take();
                    clear(&settings);
                    return;
                }
                connect::start(code.as_str())
            };
            let Ok(link) = link else {
                session.restart_at = Some(Instant::now() + Duration::from_secs(30));
                return;
            };
            session.link = link;
            session.restart_at = None;
            session.health = Health::Connecting;
            session.started = Instant::now();
            session.probe = None;
            settings.set_pairing_status("Connecting…".into());
        }
        let language = ui.global::<crate::Language>();
        {
            let mut state = state.borrow_mut();
            let prefs = &mut state.desktop.player.preferences;
            session.language = None;
            if prefs.sync_language && let Some(code) = crate::locale::code(language.get_selected() as usize) {
                let edited = prefs.interface_language != code || prefs.language_version == 0;
                if edited {
                    prefs.interface_language = code.into();
                    prefs.language_version = now().max(prefs.language_version.saturating_add(1));
                    session.heartbeat = 0;
                }
                session.language = Some((code, prefs.language_version));
                if edited { state.save_playback_preferences(&ui); }
            }
        }
        let mut changed = false;
        session.drain_outbox();
        let mut sync = false;
        for _ in 0..32 {
            let event = match session.link.events.try_recv() {
                Ok(event) => event,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    session.restart_at = Some(Instant::now() + Duration::from_secs(6));
                    session.health = Health::Offline;
                    session.pending = None;
                    session.peers.clear();
                    session.outbox.get_mut().clear();
                    detach(&ui, &mut state.borrow_mut());
                    settings.set_connect_linked(false);
                    settings.set_peer_phones(ModelRc::default());
                    settings.set_peers(ModelRc::default());
                    settings.set_pairing_status("Offline · Retrying…".into());
                    return;
                }
            };
            match event {
                Event::Status(health) => {
                    changed |= health != session.health;
                    // A successful retry already used a publish slot. Do not
                    // immediately flood the same relay with discovery and state.
                    sync = health == Health::Connected && session.health != Health::RateLimited;
                    if session.health == Health::RateLimited && health == Health::Connected {
                        session.heartbeat = now();
                    }
                    session.health = health;
                    if health != Health::Connected {
                        session.pending = None;
                        // A relay cooldown isn't a peer departure. Keep the
                        // current mirror until bye, lock, owner change or TTL.
                    }
                }
                Event::Incoming(value) if session.health.accepts(&value) => {
                    let before = (value["t"] == "theme-settings")
                        .then(|| Theme::from(&state.borrow().desktop.player.preferences));
                    session.receive(&ui, &mut state.borrow_mut(), value);
                    if before.is_some_and(|theme| !theme.matches(&state.borrow().desktop.player.preferences)) {
                        crate::settings::apply_theme(&ui, &state, true);
                    }
                    changed = true;
                }
                Event::Incoming(_) => {}
            }
        }
        if session.health == Health::Connecting && session.started.elapsed() >= Duration::from_secs(12) {
            session.health = Health::Offline;
            changed = true;
        }
        let online = session.health == Health::Connected;
        // Timestamp commands when issued, even during a transient outage.
        // The relay queues enforce Retry-After and expire undelivered frames.
        session.flush(&settings, &mut state.borrow_mut());
        if !online && (session.health != Health::RateLimited
            || session.probe.is_none_or(|at| at.elapsed() >= Duration::from_secs(60))) {
            session.probe(&settings);
        } else if online {
            let name = settings.get_device_name();
            let reply = std::mem::take(&mut session.reply_due) && !session.peers.is_empty();
            if sync || reply || name.as_str() != session.device_name {
                session.device_name = name.to_string();
                // The probe that established POST already requested state.
                // Don't immediately send another request and an idle hello.
                if !reply && (!sync || session.probe.is_none_or(|at| at.elapsed() >= Duration::from_secs(6)))
                    && session.send(&settings, json!({"t":"hello","requestState":true}))
                {
                    session.probe = Some(Instant::now());
                }
                let state = state.borrow();
                if reply || (!session.peers.is_empty() && state.mirror.is_none() && state.desktop.player.queue().current().is_some()) {
                    session.broadcast(&settings, &state, true);
                } else {
                    session.heartbeat = now();
                }
                if !session.peers.is_empty() { session.send_theme(&settings); }
            }
            if let Some(remote) = &mut state.borrow_mut().mirror {
                if remote.needs_snapshot(session.probe) {
                    session.probe(&settings);
                }
            }
        }
        let old = session.peers.len();
        session.peers.retain(|p| now().saturating_sub(p.seen) < 150_000);
        let mut state = state.borrow_mut();
        if state.mirror.as_ref().is_some_and(|r| !session.peers.iter().any(|p| p.id == r.id)) {
            detach(&ui, &mut state);
        }
        if changed || old != session.peers.len() {
            settings.set_connect_linked(online);
            session.peers.sort_by_cached_key(|p| p.name.to_lowercase());
            settings.set_peer_phones(ModelRc::new(VecModel::from(session.peers.iter().map(|p| p.phone).collect::<Vec<_>>())));
            settings.set_peers(ModelRc::new(VecModel::from(session.peers.iter().map(|p| p.name.as_str().into()).collect::<Vec<_>>())));
            settings.set_pairing_status(if !online {
                match session.health {
                    Health::Connecting => "Connecting…",
                    Health::RateLimited => "Rate limited · Retrying…",
                    _ => "Offline · Retrying…",
                }
            } else if session.pending.is_some() {
                "Transferring…"
            } else if session.peers.is_empty() {
                if session.automatic { "No other devices online. Open Oryva on another device signed in to this account." }
                else { "Use the same code on all your devices. Anyone with the code can control your playback, so keep it to yourself." }
            } else { "Connected" }.into());
        }
        settings.set_playing_peer(state.mirror.as_ref().and_then(|r| session.peers.iter().position(|p| p.id == r.id)).map_or(-1, |i| i as i32));
        if session.pending.as_ref().is_some_and(|(_, _, start)| now().saturating_sub(*start) >= 20_000) {
            session.pending = None;
            settings.set_pairing_status("Couldn’t complete this step. Try again.".into());
        }
        if online {
            session.broadcast(&settings, &state, false);
        }
        let prefs = &state.desktop.player.preferences;
        if !session.theme.matches(prefs) {
            session.theme = Theme::from(prefs);
            if online { session.send_theme(&settings); }
        }
        if let Some((code, version)) = session.language && prefs.sync_language
            && (prefs.language_version != version || prefs.interface_language != code)
            && let Some(index) = crate::locale::index(code)
        {
            state.desktop.player.preferences.interface_language = code.into();
            state.desktop.player.preferences.language_version = version;
            state.save_playback_preferences(&ui);
            // Language.select refreshes the library and borrows State again.
            drop(state);
            language.invoke_select(index as i32);
        }
    });
    timer
}
