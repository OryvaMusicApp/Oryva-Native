//! Only local playback owns Android media controls. Connect stays in the app.
use super::{App, Auth, MainWindow, State, Status};
use jni::objects::{GlobalRef, JObject, JValue};
use jni::{JNIEnv, JavaVM, NativeMethod};
use slint::{ComponentHandle, Model};
use std::{cell::RefCell, time::Instant};

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

struct Session {
    vm: JavaVM,
    controls: GlobalRef,
    ui: slint::Weak<MainWindow>,
    last: Option<Snapshot>,
}

struct Snapshot {
    cover: i32,
    art_sent: bool,
    like: i32,
    repeat: i32,
    id: String,
    title: String,
    artist: String,
    status: i32,
    duration: i64,
    position: i64,
    speed: f32,
    at: Instant,
}

// NativeActivity dlopens the library; register against the application class
// loader rather than relying on System.loadLibrary or FindClass on a Rust thread.
pub struct Guard;

pub fn install(activity: &slint::android::AndroidApp, ui: &MainWindow) -> Option<Guard> {
    let vm = unsafe { JavaVM::from_raw(activity.vm_as_ptr().cast()) }.ok()?;
    let object = unsafe { JObject::from_raw(activity.activity_as_ptr().cast()) };
    let mut env = vm.attach_current_thread().ok()?;
    let controls = env
        .with_local_frame(8, |env| -> jni::errors::Result<_> {
            let sdk = env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?.i()?;
            ui.set_system_clipboard_feedback(sdk >= 33);
            let app = env
                .call_method(
                    &object,
                    "getApplication",
                    "()Landroid/app/Application;",
                    &[],
                )?
                .l()?;
            let controls = env
                .call_method(
                    app,
                    "playbackControls",
                    "()Lapp/oryva/PlaybackControls;",
                    &[],
                )?
                .l()?;
            let class = env.get_object_class(&controls)?;
            env.call_method(&controls, "requestNotifications", "(Landroid/app/Activity;)V",
                &[JValue::Object(&object)])?;
            env.register_native_methods(
                class,
                &[NativeMethod {
                    name: "command".into(),
                    sig: "(IJ)V".into(),
                    fn_ptr: command as *mut std::ffi::c_void,
                }],
            )?;
            env.new_global_ref(controls)
        })
        .map_err(|error| {
            let _ = env.exception_clear();
            eprintln!("Android media controls unavailable: {error}");
        })
        .ok()?;
    drop(env);
    SESSION.replace(Some(Session {
        vm,
        controls,
        ui: ui.as_weak(),
        last: None,
    }));
    Some(Guard)
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(session) = SESSION.take()
            && let Ok(mut env) = session.vm.attach_current_thread()
            && env
                .call_method(&session.controls, "close", "()V", &[])
                .is_err()
        {
            let _ = env.exception_clear();
        }
    }
}

extern "system" fn command(env: JNIEnv, source: JObject, key: i32, ms: i64) {
    let Ok(source) = env.new_global_ref(source) else {
        return;
    };
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = SESSION.with_borrow(|slot| {
            let session = slot.as_ref()?;
            let env = session.vm.attach_current_thread().ok()?;
            if !env.is_same_object(&source, &session.controls).ok()? {
                return None;
            }
            session.ui.upgrade()
        }) else {
            return;
        };
        let app = ui.global::<App>();
        if ui.global::<Auth>().get_locked() || app.get_mirroring() || app.get_now_index() < 0 {
            return;
        }
        let active = app.get_playing() || app.get_player_loading();
        match key {
            -1 => app.invoke_cycle_repeat(),
            -2 => {
                let speed = app.get_playback_rate();
                let next = [0.5, 0.75, 1., 1.25, 1.5, 1.75, 2.].into_iter()
                    .find(|rate| *rate > speed + 0.001).unwrap_or(0.5);
                app.invoke_set_playback_rate(next);
            }
            174 if app.get_likes_ready() && !ui.global::<Auth>().get_busy() => {
                app.invoke_toggle_like(app.get_now_index());
            }
            126 if !active => app.invoke_play_pause(),
            127 if active => app.invoke_play_pause(),
            87 => app.invoke_next_track(),
            88 => app.invoke_prev_track(),
            90 if app.get_duration_seconds() > 0.0 => {
                app.invoke_seek((ms as f32 / 1000.0 / app.get_duration_seconds()).clamp(0.0, 1.0));
            }
            _ => {}
        }
    });
}

fn with_controls<T>(f: impl FnOnce(&mut JNIEnv, &GlobalRef) -> jni::errors::Result<T>) -> Option<T> {
    SESSION.with_borrow(|slot| {
        let session = slot.as_ref()?;
        let mut env = session.vm.attach_current_thread().ok()?;
        f(&mut env, &session.controls).map_err(|_| { let _ = env.exception_clear(); }).ok()
    })
}

pub fn app_version() -> Option<String> {
    control_string("appVersion")
}

pub fn install_update() -> bool {
    with_controls(|env, controls| env.call_method(controls, "installUpdate", "()Z", &[])?.z())
        .unwrap_or(false)
}

pub fn device_model() -> Option<String> {
    control_string("deviceModel")
}

fn control_string(method: &str) -> Option<String> {
    with_controls(|env, controls| env.with_local_frame(4, |env| {
        let version = jni::objects::JString::from(env.call_method(controls, method, "()Ljava/lang/String;", &[])?.l()?);
        let text = env.get_string(&version)?.into();
        Ok(text)
    }))
}

pub fn clear() {
    with_controls(|env, controls| env.call_method(controls, "clear", "()V", &[]).map(|_| ()));
    SESSION.with_borrow_mut(|slot| {
        if let Some(session) = slot { session.last = None; }
    });
}

pub fn take_release() -> Option<String> {
    control_string("takeRelease").filter(|text| !text.is_empty())
}

pub enum Alert<'a> { News, Release(&'a str), Follower }

pub fn alert(title: &str, body: &str, kind: Alert<'_>) {
    with_controls(|env, controls| env.with_local_frame(4, |env| {
        let title = env.new_string(title)?;
        let body = env.new_string(body)?;
        let release = env.new_string(match kind { Alert::Release(payload) => payload, _ => "" })?;
        env.call_method(controls, "alert", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Z)V",
            &[JValue::Object(&title), JValue::Object(&body), JValue::Object(&release),
              JValue::Bool(matches!(kind, Alert::Follower).into())])?;
        Ok(())
    }));
}

pub fn shortcut(ui: &MainWindow) {
    if ui.get_loading() { return; }
    let Some(page @ (0 | 1 | 2 | 4)) = with_controls(|env, controls| {
        env.call_method(controls, "takeShortcut", "()I", &[])?.i()
    }) else { return };
    if ui.global::<Auth>().get_locked() { return; }
    let app = ui.global::<App>();
    let shell = ui.global::<crate::Shell>();
    if app.get_fullscreen_player() { app.invoke_close_fullscreen(); }
    shell.set_queue_open(false);
    if !(page == 2 && shell.get_search_open() || page == 4 && shell.get_settings_open()) {
        app.invoke_nav(page);
    }
    if page == 2 { ui.invoke_focus_search(); }
    if page == 0 {
        app.set_scroll_offset(0.);
        app.set_return_home_offset(0.);
        app.invoke_start_vibe();
    }
}

pub fn publish(ui: &MainWindow, state: &mut State) {
    SESSION.with_borrow_mut(|slot| {
        let Some(session) = slot else { return };
        let app = ui.global::<App>();
        let local = state.mirror.is_none() && !ui.global::<Auth>().get_locked();
        let current = state.desktop.player.queue().current().filter(|_| local);
        let index = current.and_then(|t| state.index_of(&t.id));
        let like = if app.get_likes_ready() && !ui.global::<Auth>().get_locked() && index.is_some() {
            i32::from(current.is_some_and(|t| state.liked_ids.contains(&t.id)))
        } else { -1 };
        let cover = index.and_then(|i| state.track_cover_slots.row_data(i)).unwrap_or(0);
        let reset_art = session.last.as_ref().is_none_or(|last| {
            last.cover != cover || current.is_none_or(|t| last.id != t.id)
        });
        let sent = !reset_art && session.last.as_ref().is_some_and(|last| last.art_sent);
        let pixels = if cover > 0 && !sent {
            let key = crate::CoverKey { cover: cover as usize - 1, size: 256, corner_radius: 0, blurred: false };
            state.cover_image(key);
            state.covers.pixels(key).filter(|p| p.width() == 256 && p.height() == 256)
        } else { None };
        let player = &state.desktop.player;
        let active = matches!(player.status, Status::Playing | Status::Loading);
        let track = player.queue().current().filter(|_| local);
        let status = match (track.is_some(), player.status) {
            (false, _) => 0,
            (_, Status::Playing) => 3,
            (_, Status::Loading) => 6,
            _ => 2,
        };
        let duration = player.timeline_duration_ms() as i64;
        let position = player.position_ms as i64;
        let speed = player.preferences.playback_rate as f32;
        let repeat = state.desktop.repeat_index();
        let (id, title, artist) = track.map_or(("", "", ""), |t| {
            (t.id.as_str(), t.title.as_str(), t.artists.as_str())
        });
        // Android extrapolates position. No JNI, strings or binder traffic on normal ticks.
        if let Some(last) = &session.last {
            let elapsed = if status == 3 {
                last.at.elapsed().as_secs_f32() * speed * 1000.0
            } else {
                0.0
            };
            if last.status == status
                && (status == 0
                    || (last.id == id
                        && !reset_art && pixels.is_none() && last.like == like && last.repeat == repeat
                        && last.title == title
                        && last.artist == artist
                        && last.duration == duration
                        && last.speed == speed
                        && (last.position + elapsed as i64).abs_diff(position) < 300))
            {
                return;
            }
        } else if status == 0 {
            return;
        }
        let Ok(mut env) = session.vm.attach_current_thread() else {
            return;
        };
        let result = env.with_local_frame(6, |env| -> jni::errors::Result<bool> {
            let name = env.new_string(title)?;
            let by = env.new_string(artist)?;
            let art = match &pixels {
                Some(p) => JObject::from(env.byte_array_from_slice(p.as_bytes())?),
                None => JObject::null(),
            };
            env.call_method(
                &session.controls,
                "update",
                "(Ljava/lang/String;Ljava/lang/String;JJIFZIZ[BII)Z",
                &[
                    JValue::Object(&name),
                    JValue::Object(&by),
                    JValue::Long(duration),
                    JValue::Long(position),
                    JValue::Int(status),
                    JValue::Float(speed),
                    JValue::Bool(false.into()),
                    JValue::Int(0),
                    JValue::Bool(reset_art.into()),
                    JValue::Object(&art),
                    JValue::Int(like),
                    JValue::Int(repeat),
                ],
            )?
            .z()
        });
        match result {
            Ok(true) => {
                session.last = Some(Snapshot {
                    cover,
                    art_sent: sent || pixels.is_some(),
                    like,
                    repeat,
                    id: id.into(),
                    title: title.into(),
                    artist: artist.into(),
                    status,
                    duration,
                    position,
                    speed,
                    at: Instant::now(),
                })
            }
            Ok(false) if active => state.desktop.toggle(),
            Err(error) => {
                let _ = env.exception_clear();
                eprintln!("Android media update failed: {error}");
            }
            _ => {}
        }
    });
}
