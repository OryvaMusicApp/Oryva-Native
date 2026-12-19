//! Mobile liked-song filters. The result channel and its cancellation flag
//! belong to one account only; never let a late response reach a new owner.
use super::{App, MainWindow, State, refresh_likes};
use oryva_core::track_tags::TrackTag;
use oryva_platform::track_tags::{Candidate, Classifier};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Lookup {
    job: Option<Job>,
    started: bool,
    last_update: Option<Instant>,
}

struct Job {
    owner: String,
    cancelled: Arc<AtomicBool>,
    results: mpsc::Receiver<(String, Vec<TrackTag>)>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn start(state: &State, owner: String) -> Option<Job> {
    let cache = &state.desktop.player.preferences.track_tags;
    let todo: Vec<_> = state
        .liked_rows()
        .filter_map(|index| state.track(index))
        .filter(|t| {
            !t.id.is_empty()
                && !t.id.starts_with("local:")
                && !t.title.is_empty()
                && t.only_on_device.is_none()
                && !cache.contains_key(&t.id)
        })
        .map(|t| Candidate {
            id: t.id.clone(),
            title: t.title.clone(),
            artist: t
                .artist_list
                .as_ref()
                .and_then(|list| list.first())
                .map(|a| a.name.clone())
                .unwrap_or_else(|| {
                    t.artists
                        .split(',')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_owned()
                }),
        })
        .collect();
    if todo.is_empty() {
        return None;
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = cancelled.clone();
    let (send, results) = mpsc::sync_channel(32);
    std::thread::Builder::new()
        .name("oryva-track-tags".into())
        .spawn(move || {
            let Ok(mut classifier) = Classifier::new() else {
                return;
            };
            for candidate in todo {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                // Retry transport errors on the next visit, never cache as "no tags".
                let Ok(tags) = classifier.classify(&candidate, &stop) else {
                    break;
                };
                if send.send((candidate.id, tags)).is_err() {
                    break;
                }
            }
        })
        .ok()?;
    Some(Job {
        owner,
        cancelled,
        results,
    })
}

pub(super) fn tick(ui: &MainWindow, state: &mut State) {
    let app = ui.global::<App>();
    let visible = app.get_page() == 1 && app.get_track_count() > 0 && app.get_likes_ready();
    let owner = state.desktop.account_owner();
    if state
        .tags
        .job
        .as_ref()
        .is_some_and(|job| Some(job.owner.as_str()) != owner)
    {
        state.tags = Lookup::default();
    }
    if visible && !state.tags.started {
        counts(ui, state);
    }
    if visible && !state.tags.started && state.tags.job.is_none() {
        if cfg!(feature = "android-fixture") {
            // Offline fixture: exercise the same projection without sending test titles.
            let cache = &mut state.desktop.player.preferences.track_tags;
            cache.insert("fixture-0002".into(), vec![TrackTag::Fast, TrackTag::Rap]);
            cache.insert("fixture-0004".into(), vec![TrackTag::Fast]);
            cache.insert("fixture-0003".into(), vec![TrackTag::Slow]);
            refresh_likes(ui, state);
        } else if let Some(owner) = owner {
            state.tags.job = start(state, owner.to_owned());
        }
    }
    state.tags.started = visible;
    let Some(job) = &state.tags.job else { return };
    if state
        .tags
        .last_update
        .is_some_and(|time| time.elapsed() < Duration::from_millis(900))
    {
        return;
    }
    state.tags.last_update = Some(Instant::now());
    let mut changed = false;
    loop {
        match job.results.try_recv() {
            Ok((id, tags)) => {
                state.desktop.player.preferences.track_tags.insert(id, tags);
                changed = true;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                state.tags.job = None;
                break;
            }
            Err(mpsc::TryRecvError::Empty) => break,
        }
    }
    if changed && visible {
        if app.get_liked_tag() == 0 {
            counts(ui, state);
        } else {
            refresh_likes(ui, state);
        }
    }
}

fn counts(ui: &MainWindow, state: &State) -> [i32; 10] {
    let mut counts = [0; 10];
    let cache = &state.desktop.player.preferences.track_tags;
    for track in state.liked_rows().filter_map(|i| state.track(i)) {
        if let Some(tags) = cache.get(&track.id) {
            for tag in tags {
                counts[*tag as usize + 1] += 1;
            }
        }
    }
    ui.global::<App>()
        .set_tag_counts(ModelRc::new(VecModel::from(counts.to_vec())));
    counts
}

pub(super) fn filter(ui: &MainWindow, state: &State, rows: &mut Vec<usize>) {
    let app = ui.global::<App>();
    let counts = counts(ui, state);
    let Some(tag) = TrackTag::from_filter(app.get_liked_tag()) else {
        return;
    };
    if counts[tag as usize + 1] == 0 {
        app.set_liked_tag(0);
        return;
    }
    let cache = &state.desktop.player.preferences.track_tags;
    rows.retain(|&i| {
        state
            .track(i)
            .and_then(|t| cache.get(&t.id))
            .is_some_and(|tags| tags.contains(&tag))
    });
}
