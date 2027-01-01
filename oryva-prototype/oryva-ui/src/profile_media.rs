use crate::{App, Auth, MainWindow, State, account::Command};
use image::{DynamicImage, ImageDecoder, ImageReader, imageops::FilterType};
use oryva_platform::account::AccountClient;
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};
use std::{cell::RefCell, io::Cursor, rc::Rc, sync::mpsc::Sender};

pub(super) struct Action {
    banner: bool,
    bytes: Vec<u8>,
}

pub(super) type Response = Result<(bool, String), &'static str>;

pub(super) fn perform(client: &mut AccountClient, action: Action) -> Response {
    let url = if action.banner {
        client.upload_banner(&action.bytes)
    } else {
        client
            .upload_avatar(&action.bytes)
            .map(|user| user.avatar_url.unwrap_or_default())
    }
    .map_err(|e| e.message())?;
    Ok((action.banner, url))
}

fn decode(bytes: Vec<u8>, max_edge: u32) -> Option<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().ok();
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(value) = orientation {
        image.apply_orientation(value);
    }
    Some(if image.width().max(image.height()) > max_edge {
        image.thumbnail(max_edge, max_edge)
    } else {
        image
    })
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub(super) fn pick_image() -> (bool, Option<DynamicImage>) {
    let path = rfd::FileDialog::new()
        .add_filter("Image", &["png", "jpg", "jpeg", "webp"])
        .pick_file();
    let image = path.as_ref().and_then(|path| {
        use std::io::Read;
        let mut data = Vec::new();
        let file = std::fs::File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        file.take(20 * 1024 * 1024 + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() > 20 * 1024 * 1024 {
            return None;
        }
        decode(data, 2400)
    });
    (path.is_some(), image)
}

#[cfg(target_os = "android")]
thread_local! {
    pub(super) static PICKER_ACTIVITY: RefCell<Option<slint::android::AndroidApp>> = const { RefCell::new(None) };
}

#[cfg(target_os = "android")]
pub(super) fn pick_android(activity: slint::android::AndroidApp, max_edge: u32) -> (bool, Option<DynamicImage>) {
    match pick_document(activity, "pickImage") {
        Ok(None) => (false, None),
        Ok(Some(bytes)) => (true, decode(bytes, max_edge)),
        Err(_) => (true, None),
    }
}

#[cfg(target_os = "android")]
pub(super) fn pick_document(activity: slint::android::AndroidApp, method: &'static str) -> Result<Option<Vec<u8>>, &'static str> {
    use jni::objects::{JByteArray, JObject, JValue};
    // AndroidApp owns the VM and Activity references for this request.
    let Ok(vm) = (unsafe { jni::JavaVM::from_raw(activity.vm_as_ptr().cast()) }) else {
        return Err("File picker unavailable");
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return Err("File picker unavailable");
    };
    let object = unsafe { JObject::from_raw(activity.activity_as_ptr().cast()) };
    let result = env.with_local_frame(4, |env| -> jni::errors::Result<_> {
        let app = env.call_method(&object, "getApplication", "()Landroid/app/Application;", &[])?.l()?;
        let data = env.call_method(app, method, "(Landroid/app/Activity;)[B",
            &[JValue::Object(&object)])?.l()?;
        if data.is_null() {
            return Ok(None);
        }
        Ok(Some(env.convert_byte_array(JByteArray::from(data))?))
    });
    match result {
        Ok(data) => Ok(data),
        Err(_) => {
            let _ = env.exception_clear();
            Err("Could not read the file")
        }
    }
}

pub(super) fn display(image: &DynamicImage) -> Image {
    Image::from_rgba8(crop_pixels(image.to_rgba8()))
}

pub(super) fn crop_pixels(rgba: image::RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
    SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
    )
}

pub(super) fn reset(auth: &Auth) {
    auth.set_media_busy(false);
    auth.set_media_message("".into());
    auth.set_crop(Image::default());
}

#[test]
fn crops_preserve_position_padding_and_upload_limits() {
    let src = image::RgbaImage::from_fn(200, 100, |x, _| {
        if x < 100 {
            image::Rgba([255, 0, 0, 255])
        } else {
            image::Rgba([0, 0, 255, 255])
        }
    });
    for (target, dimensions) in [
        (Target::Profile(false), (256, 256)),
        (Target::Draft(3), (512, 512)),
        (Target::Playlist("fixture".into()), (512, 512)),
    ] {
        let bytes = encode(src.clone(), &target, [100., 0., 100., 100.]).unwrap();
        assert!(bytes.len() <= 180_000);
        let out = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert_eq!(out.dimensions(), dimensions);
        assert!(out.get_pixel(10, 10)[2] > 245);
    }
    let banner = encode(src.clone(), &Target::Profile(true), [-50., 0., 300., 100.]).unwrap();
    let out = image::load_from_memory(&banner).unwrap().to_rgb8();
    assert_eq!(out.dimensions(), (1200, 400));
    assert!(
        out.get_pixel(8, 8)[0] < 20
            && out.get_pixel(300, 10)[0] > 245
            && out.get_pixel(900, 10)[2] > 245
    );
    assert!(encode(src, &Target::Draft(0), [0., 0., f32::NAN, 0.]).is_none());
}

pub(super) fn apply(ui: &MainWindow, state: &mut State, response: Response) {
    let auth = ui.global::<Auth>();
    auth.set_media_busy(false);
    match response {
        Ok((banner, url)) => {
            let Some(catalog) = &state.catalog else {
                return;
            };
            let url = catalog.profile_media_url(&url);
            if url.is_empty() {
                auth.set_media_message("Could not load this image.".into());
                return;
            }
            let app = ui.global::<App>();
            let mut card = app.get_account_profile();
            if banner {
                card.banner_slot = state.register_cover(&format!("profile-banner:{url}"));
            } else {
                card.avatar_slot = state.register_avatar(&url);
            }
            app.set_account_profile(card);
            auth.set_crop(Image::default());
        }
        Err(error) => auth.set_media_message(error.into()),
    }
}

#[derive(Clone)]
enum Target {
    Profile(bool),
    Draft(i32),
    Playlist(String),
}

impl Target {
    fn valid(&self, ui: &MainWindow) -> bool {
        match self {
            Self::Profile(_) => {
                ui.global::<crate::Shell>().get_settings_open()
                    && ui.global::<crate::Settings>().get_page() == crate::SettingsPage::Profile
            }
            Self::Draft(revision) => {
                ui.get_draft_revision() == *revision && ui.global::<App>().get_creating_playlist()
            }
            Self::Playlist(id) => {
                ui.get_playlist_editable() && ui.get_playlist_identity().as_str() == id
            }
        }
    }
}

// Coordinates are in source pixels. At fit zoom the frame can extend past
// the image. Only resample the visible part, even for extreme panoramas.
fn encode(rgba: image::RgbaImage, target: &Target, frame: [f32; 4]) -> Option<Vec<u8>> {
    let [x, y, w, h] = frame;
    if !frame.iter().all(|v| v.is_finite()) || w <= 0. || h <= 0. {
        return None;
    }
    let (width, height, limit) = match target {
        Target::Profile(true) => (1200, 400, 500 * 1024),
        Target::Profile(false) => (256, 256, 180_000),
        _ => (512, 512, 180_000),
    };
    let axis = |start: f32, span: f32, input: u32, output: u32| {
        let a = start.max(0.);
        let b = (start + span).min(input as f32);
        if a >= b {
            return None;
        }
        let dest = |v: f32| {
            ((v - start) / span * output as f32)
                .round()
                .clamp(0., output as f32) as u32
        };
        Some((
            a.floor() as u32,
            b.ceil() as u32 - a.floor() as u32,
            dest(a),
            (dest(b) - dest(a)).max(1),
        ))
    };
    let (sx, sw, dx, dw) = axis(x, w, rgba.width(), width)?;
    let (sy, sh, dy, dh) = axis(y, h, rgba.height(), height)?;
    let visible = image::imageops::crop_imm(&rgba, sx, sy, sw, sh);
    let resized = image::imageops::resize(&*visible, dw, dh, FilterType::Lanczos3);
    let mut out = image::RgbaImage::from_pixel(width, height, image::Rgba([13, 13, 16, 255]));
    image::imageops::overlay(&mut out, &resized, dx.into(), dy.into());
    let rgb = DynamicImage::ImageRgba8(out).to_rgb8();
    for quality in [82, 75, 65, 52] {
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
            .encode_image(&rgb)
            .ok()?;
        if bytes.len() <= limit {
            return Some(bytes);
        }
    }
    None
}

pub(super) fn install(
    ui: &MainWindow,
    state: Rc<RefCell<State>>,
    commands: Sender<Command>,
    draft: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>>,
) {
    let auth = ui.global::<Auth>();
    auth.on_is_media_owner({
        let state = state.clone();
        move |owner| state.borrow().desktop.account_owner() == Some(owner.as_str())
    });
    let selection = Rc::new(RefCell::new(None::<(String, Target)>));
    let pick = {
        let weak = ui.as_weak();
        let state = state.clone();
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
        let selection = selection.clone();
        move |target: Target| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if auth.get_media_busy() || auth.get_locked() || !target.valid(&ui) {
                return;
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
            {
                auth.set_message("File picker not implemented on this platform".into());
                return;
            }
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
            {
                #[cfg(target_os = "android")]
                let Some(activity) = PICKER_ACTIVITY.with_borrow(Clone::clone) else { return };
                let Some(owner) = state.borrow().desktop.account_owner().map(str::to_owned) else {
                    return;
                };
                *selection.borrow_mut() = Some((owner.clone(), target.clone()));
                ui.set_choosing_art(matches!(target, Target::Draft(_)));
                auth.set_media_busy(true);
                auth.set_media_message("".into());
                let weak = weak.clone();
                let worker = std::thread::Builder::new()
                    .name("oryva-profile-picker".into())
                    .spawn(move || {
                        #[cfg(not(target_os = "android"))]
                        let (picked, image) = pick_image();
                        #[cfg(target_os = "android")]
                        let (picked, image) = pick_android(activity, match target {
                            Target::Profile(false) => 1536,
                            _ => 2400,
                        });
                        let pixels = image.map(|image| crop_pixels(image.into_rgba8()));
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            let auth = ui.global::<Auth>();
                            if !auth.invoke_is_media_owner(owner.into()) {
                                return;
                            }
                            auth.set_media_busy(false);
                            ui.set_choosing_art(false);
                            if !target.valid(&ui) {
                                return;
                            }
                            if let Some(pixels) = pixels {
                                auth.set_crop_banner(matches!(target, Target::Profile(true)));
                                auth.set_crop_cover(!matches!(target, Target::Profile(_)));
                                auth.set_crop(Image::from_rgba8(pixels));
                            } else if picked {
                                let message = if cfg!(target_os = "android") {
                                    "JPEG, PNG, WebP, GIF (≤ 20 MB)"
                                } else {
                                    "Choose a JPEG, PNG or WebP under 20 MB."
                                };
                                if matches!(target, Target::Profile(_)) {
                                    auth.set_media_message(message.into());
                                } else {
                                    auth.set_message(message.into());
                                }
                            }
                        });
                    });
                if worker.is_err() {
                    auth.set_media_busy(false);
                    ui.set_choosing_art(false);
                    auth.set_media_message("Could not load this image.".into());
                }
            }
        }
    };
    auth.on_pick_media({
        let pick = pick.clone();
        move |banner| pick(Target::Profile(banner))
    });
    ui.on_choose_playlist_art({
        let weak = ui.as_weak();
        let pick = pick.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                pick(Target::Draft(ui.get_draft_revision()));
            }
        }
    });
    ui.on_change_playlist_cover({
        let weak = ui.as_weak();
        let commands = commands.clone();
        move |reset| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            if !ui.get_playlist_editable() || auth.get_busy() || auth.get_locked() {
                return;
            }
            let id = ui.get_playlist_identity().to_string();
            if reset {
                let owner = ui.global::<App>().get_account_profile().owner.to_string();
                crate::account::begin(
                    &auth,
                    &commands,
                    Command::PlaylistCover(owner, id, None),
                    "Removing playlist cover…",
                );
            } else {
                pick(Target::Playlist(id));
            }
        }
    });
    auth.on_save_crop({
        let weak = ui.as_weak();
        move |x, y, w, h| {
            let Some(ui) = weak.upgrade() else { return };
            let auth = ui.global::<Auth>();
            let Some((owner, target)) = selection.borrow().clone() else {
                return;
            };
            if auth.get_media_busy()
                || auth.get_busy()
                || auth.get_locked()
                || !target.valid(&ui)
                || !auth.invoke_is_media_owner(owner.as_str().into())
            {
                return;
            }
            let Some(pixels) = auth.get_crop().to_rgba8() else {
                return;
            };
            auth.set_media_busy(true);
            auth.set_media_message("".into());
            let draft = draft.clone();
            let commands = commands.clone();
            let weak = weak.clone();
            let _ = std::thread::Builder::new()
                .name("oryva-profile-encode".into())
                .spawn(move || {
                    let result = (|| {
                        let rgba = image::RgbaImage::from_raw(
                            pixels.width(),
                            pixels.height(),
                            pixels.as_bytes().to_vec(),
                        )?;
                        encode(rgba, &target, [x, y, w, h])
                    })();
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        let auth = ui.global::<Auth>();
                        if !auth.invoke_is_media_owner(owner.as_str().into()) {
                            return;
                        }
                        auth.set_media_busy(false);
                        if !target.valid(&ui) || auth.get_crop().size().width == 0 {
                            return;
                        }
                        let Some(bytes) = result else {
                            auth.set_media_message("Could not save this image.".into());
                            return;
                        };
                        match target {
                            Target::Profile(banner) => {
                                if commands
                                    .send(Command::ProfileMedia(owner, Action { banner, bytes }))
                                    .is_ok()
                                {
                                    auth.set_media_busy(true);
                                } else {
                                    auth.set_media_message("Could not save this image.".into());
                                }
                            }
                            Target::Draft(_) => {
                                if let Ok(preview) = image::load_from_memory(&bytes) {
                                    *draft.lock().unwrap() = Some(bytes);
                                    ui.set_draft_art(display(&preview));
                                    auth.set_message("".into());
                                    auth.set_crop(Image::default());
                                } else {
                                    auth.set_media_message("Could not save this image.".into());
                                }
                            }
                            Target::Playlist(id) => {
                                if auth.get_busy() {
                                    return;
                                }
                                crate::account::begin(
                                    &auth,
                                    &commands,
                                    Command::PlaylistCover(owner, id, Some(bytes)),
                                    "Uploading playlist cover…",
                                );
                                auth.set_crop(Image::default());
                            }
                        }
                    });
                });
        }
    });
}
