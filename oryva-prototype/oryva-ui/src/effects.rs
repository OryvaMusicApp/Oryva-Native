//! Equalizer and reverb controls matching Electron playerStore/EqualizerPicker.
use std::{cell::RefCell, collections::HashSet, rc::Rc, time::Duration};
use oryva_audio::{clamp_eq_gain, normalize_eq_gains, EQ_MAX_CUSTOM_PRESETS, EQ_PRESET_NAME_MAX, RateConfig};
use oryva_core::player_state::Preferences;
use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use crate::{App, EqPreset, EqPresetGroup, MainWindow, State};

struct Preset {
    id: &'static str,
    name: &'static str,
    category: i32,
    gains: [f32; 10],
}
const PRESETS: &[Preset] = &[
    Preset { id: "hifi", name: "Hi-Fi", category: 0, gains: [2.0, 1.0, 0.0, -1.0, -0.5, 0.0, 1.0, 2.0, 2.0, 1.0] },
    Preset { id: "clarity", name: "Clarity", category: 0, gains: [0.0, -1.0, -1.0, -2.0, -1.0, 1.0, 2.0, 2.0, 1.0, 0.0] },
    Preset { id: "warmth", name: "Warmth", category: 0, gains: [1.0, 2.0, 2.0, 1.0, 0.0, 0.0, -1.0, -1.0, -2.0, -2.0] },
    Preset { id: "spacious", name: "Spacious", category: 0, gains: [1.0, 0.0, -1.0, -1.0, -2.0, -1.0, 1.0, 2.0, 1.0, 2.0] },
    Preset { id: "headphones", name: "Headphones", category: 0, gains: [2.0, 2.0, 0.0, -1.0, 0.0, 1.0, 2.0, 1.0, 0.0, 1.0] },
    Preset { id: "laptop", name: "Laptop", category: 0, gains: [-5.0, -3.0, 1.0, 3.0, 2.0, 0.0, 1.0, 2.0, 0.0, -1.0] },
    Preset { id: "night", name: "Night", category: 0, gains: [-3.0, -2.0, -1.0, 0.0, 1.0, 2.0, 1.0, 0.0, -2.0, -3.0] },
    Preset { id: "punch", name: "Punch", category: 0, gains: [0.0, 3.0, 2.0, -1.0, -2.0, 0.0, 2.0, 1.0, 0.0, 0.0] },
    Preset { id: "smooth", name: "Smooth", category: 0, gains: [1.0, 1.0, 0.0, 0.0, 0.0, -1.0, -2.0, -3.0, -1.0, 0.0] },
    Preset { id: "pop", name: "Pop", category: 1, gains: [1.0, 2.0, 1.0, 0.0, -1.0, 1.0, 2.0, 2.0, 1.0, 0.0] },
    Preset { id: "rock", name: "Rock", category: 1, gains: [2.0, 3.0, 1.0, -1.0, -2.0, 0.0, 2.0, 3.0, 2.0, 1.0] },
    Preset { id: "hiphop", name: "Hip-hop", category: 1, gains: [5.0, 4.0, 2.0, 0.0, -1.0, 0.0, 1.0, 0.0, 2.0, 1.0] },
    Preset { id: "electronic", name: "Electronic", category: 1, gains: [4.0, 3.0, 0.0, -1.0, -2.0, 1.0, 2.0, 1.0, 3.0, 2.0] },
    Preset { id: "jazz", name: "Jazz", category: 1, gains: [1.0, 2.0, 0.0, 1.0, 0.0, -1.0, 1.0, 2.0, 1.0, 1.0] },
    Preset { id: "classical", name: "Classical", category: 1, gains: [1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 2.0] },
    Preset { id: "bass", name: "Bass", category: 2, gains: [5.0, 6.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] },
    Preset { id: "vocal", name: "Vocal", category: 2, gains: [-3.0, -2.0, 0.0, 1.0, 3.0, 4.0, 3.0, 1.0, -1.0, -2.0] },
    Preset { id: "treble", name: "Treble", category: 2, gains: [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 3.0, 4.0, 4.0, 3.0] },
];

#[derive(Clone, Debug, PartialEq)]
struct Custom {
    id: String,
    name: String,
    gains: [f32; 10],
}

fn preset_name(name: &str) -> String {
    let name = name.trim();
    let end = name.char_indices().nth(EQ_PRESET_NAME_MAX).map_or(name.len(), |(i, _)| i);
    name[..end].trim_end().to_owned()
}

fn custom_presets(raw: &[Value]) -> Vec<Custom> {
    let mut seen = HashSet::new();
    raw.iter().filter_map(|value| {
        let id = value.get("id")?.as_str()?;
        let name = preset_name(value.get("name")?.as_str()?);
        if id.is_empty() || name.is_empty() || !seen.insert(id.to_owned()) { return None; }
        let gains = value.get("gains").and_then(Value::as_array).map(|values| {
            values.iter().take(10).map(|v| v.as_f64().unwrap_or(0.0) as f32).collect::<Vec<_>>()
        }).unwrap_or_default();
        Some(Custom { id: id.into(), name, gains: normalize_eq_gains(&gains) })
    }).take(EQ_MAX_CUSTOM_PRESETS).collect()
}

fn persist_custom(prefs: &mut Preferences, custom: &[Custom]) {
    prefs.eq_custom_presets = custom.iter().map(|p| json!({"id": p.id, "name": p.name, "gains": p.gains})).collect();
}

fn apply_preset(prefs: &mut Preferences, id: &str, custom: bool) -> bool {
    let gains = if custom {
        custom_presets(&prefs.eq_custom_presets).into_iter().find(|preset| preset.id == id).map(|preset| preset.gains)
    } else {
        PRESETS.iter().find(|preset| preset.id == id).map(|preset| preset.gains)
    };
    let Some(gains) = gains else { return false };
    prefs.eq_gains = gains.to_vec();
    prefs.is_eq_enabled = true;
    true
}

fn save_custom(prefs: &mut Preferences, name: &str) -> bool {
    let name = preset_name(name);
    if name.is_empty() { return false; }
    let mut custom = custom_presets(&prefs.eq_custom_presets);
    let key = name.to_lowercase();
    let gains = normalize_eq_gains(&prefs.eq_gains);
    // Electron replaces the first matching name in place, even at capacity.
    if let Some(preset) = custom.iter_mut().find(|p| p.name.to_lowercase() == key) {
        preset.name = name;
        preset.gains = gains;
    } else {
        if custom.len() >= EQ_MAX_CUSTOM_PRESETS { return false; }
        let id = loop {
            let id = format!("eq-{:016x}", fastrand::u64(..));
            if !custom.iter().any(|preset| preset.id == id) { break id; }
        };
        custom.push(Custom { id, name, gains });
    }
    persist_custom(prefs, &custom);
    true
}

fn remove_custom(prefs: &mut Preferences, id: &str) -> bool {
    let mut custom = custom_presets(&prefs.eq_custom_presets);
    let len = custom.len();
    custom.retain(|p| p.id != id);
    if custom.len() == len { return false; }
    persist_custom(prefs, &custom);
    true
}

fn edit_band(prefs: &mut Preferences, index: i32, value: f32) -> bool {
    let Ok(index) = usize::try_from(index) else { return false };
    let mut gains = normalize_eq_gains(&prefs.eq_gains);
    let Some(gain) = gains.get_mut(index) else { return false };
    let value = clamp_eq_gain(value);
    if *gain == value && prefs.is_eq_enabled { return false; }
    *gain = value;
    prefs.eq_gains = gains.to_vec();
    prefs.is_eq_enabled = true;
    true
}

#[derive(Default)]
pub(crate) struct ViewCache {
    enabled: bool,
    gains: Option<[f32; 10]>,
    gain_model: Option<Rc<VecModel<f32>>>,
    reverb: Option<(bool, f32)>,
    rate: Option<(RateConfig, bool)>,
    custom: Vec<Value>,
    custom_gains: Vec<[f32; 10]>,
}

pub(crate) fn publish(ui: &MainWindow, prefs: &Preferences, cache: &mut ViewCache) {
    let app = ui.global::<App>();
    let rate = RateConfig::new(prefs.playback_rate as f32, prefs.pitch_semitones as f32, prefs.is_pitch_linked);
    if cache.rate != Some((rate, prefs.keep_speed_across_tracks)) {
        app.set_playback_rate(rate.rate);
        app.set_pitch_semitones(rate.pitch);
        app.set_pitch_linked(rate.linked);
        app.set_keep_speed(prefs.keep_speed_across_tracks);
        cache.rate = Some((rate, prefs.keep_speed_across_tracks));
    }
    let gains = normalize_eq_gains(&prefs.eq_gains);
    let changed = cache.gains != Some(gains) || cache.enabled != prefs.is_eq_enabled;
    if changed {
        app.set_eq_enabled(prefs.is_eq_enabled);
        app.set_eq_active(prefs.is_eq_enabled && gains.iter().any(|g| g.abs() > 0.01));
        if let Some(model) = &cache.gain_model {
            for (index, gain) in gains.iter().copied().enumerate() {
                if model.row_data(index) != Some(gain) { model.set_row_data(index, gain); }
            }
        } else {
            let model = Rc::new(VecModel::from(gains.to_vec()));
            app.set_eq_gains(ModelRc::new(model.clone()));
            cache.gain_model = Some(model);
        }
    }
    let wet = if prefs.reverb_level.is_finite() { prefs.reverb_level.clamp(0.0, 1.0) as f32 } else { 0.35 };
    let reverb = (prefs.is_reverb_enabled, wet);
    if cache.reverb != Some(reverb) {
        app.set_reverb_enabled(reverb.0);
        app.set_reverb_level(reverb.1);
        cache.reverb = Some(reverb);
    }
    // Most drag steps move between two non-preset curves. Keep the Slint
    // repeaters intact unless an active badge or the preset list changes.
    let active_changed = |curve: &[f32; 10]| {
        (cache.enabled && cache.gains.as_ref() == Some(curve))
            != (prefs.is_eq_enabled && gains == *curve)
    };
    let custom_changed = cache.custom != prefs.eq_custom_presets;
    if cache.gains.is_none() || custom_changed || (changed && (
        PRESETS.iter().any(|p| active_changed(&p.gains))
            || cache.custom_gains.iter().any(active_changed)
    )) {
        let custom = custom_presets(&prefs.eq_custom_presets);
        let group = |presets: Vec<EqPreset>| EqPresetGroup { presets: ModelRc::new(VecModel::from(presets)) };
        let mut groups: Vec<_> = (0..3).map(|category| {
            group(PRESETS.iter().filter(|p| p.category == category).map(|p| EqPreset {
                id: p.id.into(), name: p.name.into(), active: prefs.is_eq_enabled && gains == p.gains, custom: false,
            }).collect())
        }).collect();
        groups.push(group(custom.iter().map(|p| EqPreset {
            id: p.id.as_str().into(), name: p.name.as_str().into(), active: prefs.is_eq_enabled && gains == p.gains, custom: true,
        }).collect()));
        app.set_eq_preset_groups(ModelRc::new(VecModel::from(groups)));
        if custom_changed {
            cache.custom.clone_from(&prefs.eq_custom_presets);
            cache.custom_gains = custom.iter().map(|p| p.gains).collect();
        }
    }
    cache.gains = Some(gains);
    cache.enabled = prefs.is_eq_enabled;
}

pub(crate) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) {
    let app = ui.global::<App>();
    macro_rules! callback {
        ($name:ident, |$($arg:ident),*| $body:expr $(, $save:ident)? $(; $remote:expr)?) => {{
            let weak = ui.as_weak();
            let state = state.clone();
            app.$name(move |$($arg),*| {
                let Some(ui) = weak.upgrade() else { return };
                let mut state = state.borrow_mut();
                let state = &mut *state;
                $(if let Some(remote) = &mut state.mirror {
                    ($remote)(remote);
                    remote.publish(&ui.global::<App>());
                    return;
                })?
                let prefs = &mut state.desktop.player.preferences;
                let before = state.mirror.as_ref().map(|_| crate::connect::AudioChange::effects(prefs));
                ($body)(prefs);
                if let (Some(remote), Some(before)) = (&mut state.mirror, before) {
                    let after = crate::connect::AudioChange::effects(prefs);
                    if before != after { remote.audio(after); }
                }
                state.desktop.sync_effects();
                publish(&ui, &state.desktop.player.preferences, &mut state.effects_view);
                $(state.$save(&ui);)?
            });
        }};
    }
    callback!(on_set_eq_enabled, |enabled| |prefs: &mut Preferences| {
        prefs.is_eq_enabled = enabled;
    }, save_playback_preferences);
    app.on_set_eq_band({
        let weak = ui.as_weak();
        let state = state.clone();
        let save = Timer::default();
        move |index, value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut borrowed = state.borrow_mut();
            let current = &mut *borrowed;
            if !edit_band(&mut current.desktop.player.preferences, index, value) { return; }
            if let Some(remote) = &mut current.mirror {
                remote.audio(crate::connect::AudioChange::effects(&current.desktop.player.preferences));
            }
            current.desktop.sync_effects();
            publish(&ui, &current.desktop.player.preferences, &mut current.effects_view);

            // Apply audio immediately, but don't snapshot the entire queue for every drag step.
            let owner = current.desktop.account_owner().map(str::to_owned);
            let state = state.clone();
            let weak = weak.clone();
            save.start(TimerMode::SingleShot, Duration::from_millis(200), move || {
                let Some(ui) = weak.upgrade() else { return };
                let mut state = state.borrow_mut();
                if state.desktop.account_owner() == owner.as_deref() {
                    state.save_playback_preferences(&ui);
                }
            });
        }
    });
    callback!(on_apply_eq_preset, |id,custom| |prefs: &mut Preferences| {
        apply_preset(prefs, id.as_str(), custom);
    }, save_playback_preferences);
    app.on_save_eq_preset({
        let weak = ui.as_weak();
        let state = state.clone();
        move |name| {
            let Some(ui) = weak.upgrade() else { return false };
            let mut state = state.borrow_mut();
            let state = &mut *state;
            if !save_custom(&mut state.desktop.player.preferences, name.as_str()) {
                return false;
            }
            publish(&ui, &state.desktop.player.preferences, &mut state.effects_view);
            state.save_playback_preferences(&ui);
            true
        }
    });
    callback!(on_delete_eq_preset, |id| |prefs: &mut Preferences| {
        remove_custom(prefs, id.as_str());
    }, save_playback_preferences);
    callback!(on_reset_eq, | | |prefs: &mut Preferences| {
        prefs.eq_gains = vec![0.0; 10];
    }, save_playback_preferences);
    callback!(on_set_reverb_enabled, |enabled| |prefs: &mut Preferences| {
        if enabled && (!prefs.reverb_level.is_finite() || prefs.reverb_level < 0.1) { prefs.reverb_level = 0.4; }
        prefs.is_reverb_enabled = enabled;
    });
    callback!(on_set_reverb_level, |level| |prefs: &mut Preferences| {
        if level.is_finite() { prefs.reverb_level = f64::from(level.clamp(0.0, 1.0)); }
    });
    callback!(on_set_playback_rate, |value| |prefs: &mut Preferences| {
        prefs.set_playback_rate(f64::from(value));
    }; |remote: &mut crate::connect::Mirror| remote.rate(value));
    callback!(on_set_pitch, |value| |prefs: &mut Preferences| {
        prefs.set_pitch_semitones(f64::from(value));
    }; |remote: &mut crate::connect::Mirror| remote.pitch(value));
    callback!(on_set_pitch_linked, |value| |prefs: &mut Preferences| prefs.set_pitch_linked(value));
    callback!(on_set_keep_speed, |value| |prefs: &mut Preferences| prefs.keep_speed_across_tracks = value);
    callback!(on_reset_speed, | | |prefs: &mut Preferences| {
        prefs.playback_rate = 1.0; prefs.pitch_semitones = 0.0;
    }; |remote: &mut crate::connect::Mirror| { remote.rate(1.); remote.pitch(0.); });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_presets_and_apply_enable_eq() {
        assert_eq!(PRESETS.len(), 18);
        let mut prefs = Preferences::default();
        assert!(apply_preset(&mut prefs, "rock", false));
        assert!(prefs.is_eq_enabled);
        assert_eq!(prefs.eq_gains, [2.0,3.0,1.0,-1.0,-2.0,0.0,2.0,3.0,2.0,1.0]);
        assert!(!apply_preset(&mut prefs, "missing", false));
    }

    #[test]
    fn band_edits_enable_eq_and_preserve_other_bands() {
        let mut prefs = Preferences::default();
        prefs.eq_gains = vec![2.0, -3.0];
        assert!(!edit_band(&mut prefs, -1, 4.0));
        assert!(!edit_band(&mut prefs, 10, 4.0));
        assert!(!prefs.is_eq_enabled);
        assert!(edit_band(&mut prefs, 9, 15.0));
        assert!(prefs.is_eq_enabled);
        assert_eq!(prefs.eq_gains, [2.0, -3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0]);
        assert!(!edit_band(&mut prefs, 9, 12.5));
        assert!(edit_band(&mut prefs, 1, 0.0));
        assert_eq!(prefs.eq_gains[1], 0.0);
        assert_eq!(prefs.eq_gains[9], 12.0);
    }

    #[test]
    fn saving_the_same_name_replaces_in_place_even_at_capacity() {
        let mut prefs = Preferences::default();
        assert!(save_custom(&mut prefs, " Бас "));
        let id = custom_presets(&prefs.eq_custom_presets)[0].id.clone();
        for i in 1..EQ_MAX_CUSTOM_PRESETS {
            assert!(save_custom(&mut prefs, &format!("mix {i}")));
        }
        prefs.eq_gains = vec![3.5, -2.0];
        assert!(save_custom(&mut prefs, "  БАС  "));
        let presets = custom_presets(&prefs.eq_custom_presets);
        assert_eq!(presets.len(), EQ_MAX_CUSTOM_PRESETS);
        assert_eq!(presets[0].id, id);
        assert_eq!(presets[0].name, "БАС");
        assert!(!prefs.is_eq_enabled);
        prefs.eq_gains.clear();
        assert!(apply_preset(&mut prefs, &id, true));
        assert_eq!(prefs.eq_gains[..2], [3.5, -2.0]);
    }

    #[test]
    fn custom_preset_cap_dedup_validation_and_delete() {
        let mut prefs = Preferences::default();
        prefs.eq_gains = vec![99.0, -99.0, 0.25];
        prefs.eq_custom_presets = vec![json!({"id":"a", "name":" Old ", "gains":[1]}),
            json!({"id":"a","name":"duplicate","gains":[4]}), json!({"id":"b","name":" "})];
        assert!(!save_custom(&mut prefs, "  "));
        assert!(save_custom(&mut prefs, "123456789012345678901234567890"));
        let custom = custom_presets(&prefs.eq_custom_presets);
        assert_eq!(custom.len(), 2);
        assert_eq!(custom[1].name.chars().count(), 24);
        assert_eq!(custom[1].gains[..3], [12.0, -12.0, 0.5]);
        assert!(apply_preset(&mut prefs, &custom[1].id, true));
        assert!(remove_custom(&mut prefs, &custom[1].id));
        for index in 1..EQ_MAX_CUSTOM_PRESETS { assert!(save_custom(&mut prefs, &format!("preset {index}"))); }
        assert!(!save_custom(&mut prefs, "extra"));
    }
}
