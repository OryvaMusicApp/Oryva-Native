//! Android transport is a projection of the local Rust player, never a Connect peer.
use super::{App, Auth, MainWindow, State, Status};
use jni::objects::{GlobalRef, JObject, JValue};
use jni::{JNIEnv, JavaVM, NativeMethod};
use slint::ComponentHandle;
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

pub fn publish(state: &mut State) {
    SESSION.with_borrow_mut(|slot| {
        let Some(session) = slot else { return };
        let player = &state.desktop.player;
        let active = matches!(player.status, Status::Playing | Status::Loading);
        let track = player
            .queue()
            .current()
            .filter(|_| state.mirror.is_none() || active);
        let status = match (track.is_some(), player.status) {
            (false, _) => 0,
            (_, Status::Playing) => 3,
            (_, Status::Loading) => 6,
            _ => 2,
        };
        let duration = player.duration_ms as i64;
        let position = player.position_ms as i64;
        let speed = player.preferences.playback_rate as f32;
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
            env.call_method(
                &session.controls,
                "update",
                "(Ljava/lang/String;Ljava/lang/String;JJIF)Z",
                &[
                    JValue::Object(&name),
                    JValue::Object(&by),
                    JValue::Long(duration),
                    JValue::Long(position),
                    JValue::Int(status),
                    JValue::Float(speed),
                ],
            )?
            .z()
        });
        match result {
            Ok(true) => {
                session.last = Some(Snapshot {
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
