//! One instance per signed-in player. Only seed IDs and language verdicts
//! survive a restart, in the same owner-scoped snapshot as the queue.
use super::{Language, Mood, Track, vibe_taste::track_key};
use crate::{account::Command, vibe_language_filter::Store};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}, mpsc},
    time::{Duration, Instant},
};

const SIGNAL_TTL: Duration = Duration::from_secs(300);
const POOL_TTL: Duration = Duration::from_secs(600);

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct SavedMemory {
    recent_seeds: Vec<String>,
    languages: Vec<(String, String)>,
}

#[derive(Default)]
pub(crate) struct Signals {
    pub liked: Vec<Track>,
    pub history: Vec<Track>,
}

#[derive(Default)]
struct SignalCache {
    pending: Option<(Instant, mpsc::Receiver<Signals>)>,
    last: Option<(Instant, Arc<Signals>)>,
}

impl SignalCache {
    fn request(&mut self, owner: &str, commands: &mpsc::Sender<Command>) {
        if self.last.as_ref().is_some_and(|(at, _)| at.elapsed() < SIGNAL_TTL)
            || self.pending.as_ref().is_some_and(|(at, _)| at.elapsed() < SIGNAL_TTL) { return; }
        let (send, receive) = mpsc::sync_channel(1);
        let at = Instant::now();
        if commands.send(Command::VibeSignals {
            owner: owner.to_owned(), deadline: at + Duration::from_secs(10),
            continuation: None, result: send,
        }).is_ok() { self.pending = Some((at, receive)); }
    }
}

type Pools = HashMap<(Mood, Language), (Instant, Vec<Track>)>;

#[derive(Default)]
pub(crate) struct Memory {
    recent_seeds: Mutex<Vec<String>>,
    pub(super) languages: Arc<Store>,
    pools: Mutex<Pools>,
    signals: Mutex<SignalCache>,
}

// Serialization runs on the session writer. Keep the UI checkpoint cheap even
// when the per-listener language cache is full.
impl Serialize for Memory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.saved().serialize(serializer)
    }
}

impl Memory {
    pub fn restore(saved: SavedMemory) -> Self {
        let mut seen = HashSet::new();
        let recent = saved.recent_seeds.into_iter()
            .filter(|id| !id.is_empty() && id.len() <= 200 && seen.insert(id.clone()))
            .take(30).collect();
        Self {
            recent_seeds: Mutex::new(recent),
            languages: Arc::new(Store::restore(saved.languages)),
            ..Default::default()
        }
    }

    pub fn saved(&self) -> SavedMemory {
        SavedMemory {
            recent_seeds: self.recent_seeds.lock().map(|ids| ids.clone()).unwrap_or_default(),
            languages: self.languages.saved(),
        }
    }

    pub(super) fn recent(&self) -> HashSet<String> {
        self.recent_seeds.lock().map(|ids| ids.iter().cloned().collect()).unwrap_or_default()
    }

    pub(super) fn remember(&self, seeds: &[Track]) {
        if let Ok(mut ids) = self.recent_seeds.lock() {
            let mut seen = HashSet::new();
            *ids = seeds.iter().map(|t| track_key(&t.id)).chain(ids.iter().map(String::as_str))
                .filter(|id| seen.insert(*id)).take(30).map(str::to_owned).collect();
        }
    }

    pub(super) fn pool(&self, mood: Mood, language: Language) -> Option<Vec<Track>> {
        let pools = self.pools.lock().ok()?;
        let (at, items) = pools.get(&(mood, language))?;
        (at.elapsed() < POOL_TTL).then(|| items.clone())
    }

    pub(super) fn cache_pool(&self, mood: Mood, language: Language, tracks: &[Track]) {
        if tracks.is_empty() { return; }
        let Ok(mut pools) = self.pools.lock() else { return };
        pools.retain(|_, (time, _)| time.elapsed() < POOL_TTL);
        pools.insert((mood, language), (Instant::now(), tracks[..tracks.len().min(60)].to_vec()));
        if pools.len() > 8 && let Some(&key) = pools.iter().min_by_key(|(_, (time, _))| *time).map(|(key, _)| key) {
            pools.remove(&key);
        }
    }

    // Called after the first PCM. Never block the UI on a pending refill.
    pub(super) fn prefetch(&self, owner: &str, commands: &mpsc::Sender<Command>) {
        if let Ok(mut cache) = self.signals.try_lock() { cache.request(owner, commands); }
    }

    /// Only the batch worker may wait for a response.
    pub(super) fn signals(&self, owner: &str, commands: &mpsc::Sender<Command>,
        budget: Duration, cancelled: &AtomicBool) -> Option<Arc<Signals>> {
        let deadline = Instant::now() + budget;
        let mut cache = self.signals.lock().ok()?;
        if let Some((at, signals)) = &cache.last && at.elapsed() < SIGNAL_TTL {
            return Some(signals.clone());
        }
        cache.request(owner, commands);
        while !cancelled.load(Ordering::Relaxed) {
            let wait = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(50));
            let (at, receive) = cache.pending.as_ref()?;
            let at = *at;
            match receive.recv_timeout(wait) {
                Ok(signals) => {
                    cache.pending = None;
                    let signals = Arc::new(signals);
                    cache.last = Some((at, signals.clone()));
                    return Some(signals);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    cache.pending = None;
                    return None;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vibe_language::Verdict;

    #[test]
    fn memory_keeps_only_recent_seeds_and_verdicts_across_restarts() {
        let cache = Memory::default();
        let songs = (0..35).map(|i| Track {
            id: format!("seed{i}"), title: "Not persisted".into(), ..Default::default()
        }).collect::<Vec<_>>();
        cache.remember(&songs);
        cache.remember(&songs[29..]);
        cache.languages.remember("seed34".into(), Verdict::Language(Language::from_key("es")));
        cache.cache_pool(Mood::Calm, Language::default(), &songs);
        assert!(cache.pool(Mood::Sad, Language::default()).is_none());
        assert!(cache.pool(Mood::Calm, Language::from_key("english")).is_none());
        let saved = serde_json::to_string(&cache.saved()).unwrap();
        assert!(!saved.contains("Not persisted"));
        let restored = Memory::restore(serde_json::from_str(&saved).unwrap());
        assert!(restored.pool(Mood::Calm, Language::default()).is_none());
        assert_eq!(restored.recent().len(), 30);
        assert!(restored.recent().contains("seed34"));
        assert!(!restored.recent().contains("seed28"));
        assert_eq!(restored.languages.saved(), [("seed34".into(), "es".into())]);
        assert!(Memory::default().recent().is_empty());
    }

    #[test]
    fn pooled_metadata_is_bounded_even_across_many_language_changes() {
        let memory = Memory::default();
        let songs = vec![Track::default(); 90];
        for i in 0..24 {
            memory.cache_pool(Mood::Calm, Language::from_index(i), &songs);
        }
        let pools = memory.pools.lock().unwrap();
        assert_eq!(pools.len(), 8);
        assert!(pools.values().all(|(_, songs)| songs.len() == 60));
    }

    #[test]
    fn signal_refresh_is_coalesced_bounded_and_separate_for_each_owner() {
        let (send, receive) = mpsc::channel();
        let flag = AtomicBool::new(false);
        let a = Memory::default();
        let b = Memory::default();
        assert!(a.signals("fixture:a", &send, Duration::ZERO, &flag).is_none());
        let Command::VibeSignals { owner, result, .. } = receive.try_recv().unwrap() else { panic!() };
        assert_eq!(owner, "fixture:a");
        assert!(a.signals("fixture:a", &send, Duration::ZERO, &flag).is_none());
        assert!(receive.try_recv().is_err());
        result.send(Signals { history: vec![Track::default(); 2], ..Default::default() }).unwrap();
        assert_eq!(a.signals("fixture:a", &send, Duration::ZERO, &flag).unwrap().history.len(), 2);
        assert!(a.signals("fixture:a", &send, Duration::ZERO, &flag).is_some());
        assert!(receive.try_recv().is_err());
        assert!(b.signals("fixture:b", &send, Duration::ZERO, &flag).is_none());
        assert!(matches!(receive.try_recv(), Ok(Command::VibeSignals { owner, .. }) if owner == "fixture:b"));
    }
}
