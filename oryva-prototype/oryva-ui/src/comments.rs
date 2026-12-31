use crate::{App, CommentRow, Comments, MainWindow, State, account::Command};

fn comment_time(value: &serde_json::Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let text = value.as_str().unwrap_or_default();
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|t| t.to_utc()).or_else(|| {
        let n = value.as_i64().or_else(|| text.parse().ok())?;
        if n >= 1_000_000_000_000 { chrono::DateTime::from_timestamp_millis(n) }
        else { chrono::DateTime::from_timestamp(n, 0) }
    })
}

fn relative_time(seconds: i64, language: usize) -> String {
    let (unit, count) = match seconds {
        ..60 => return crate::locale::lookup(language, "Just now").into(),
        ..3600 => ("{count} min ago", seconds / 60),
        ..86400 => ("{count} h ago", seconds / 3600),
        ..604800 => ("{count} d ago", seconds / 86400),
        ..2592000 => ("{count} wk ago", seconds / 604800),
        ..31536000 => ("{count} mo ago", (seconds / 2592000).min(11)),
        _ => ("{count} yr ago", seconds / 31536000),
    };
    if unit == "{count} yr ago" && matches!(crate::locale::code(language), Some("ru" | "ru-x-flip")) {
        let suffix = if matches!(count % 100, 11..=14) || !matches!(count % 10, 1..=4) { "л" } else { "г" };
        return format!("{count} {suffix} назад");
    }
    crate::locale::lookup(language, unit).replace("{count}", &count.to_string())
}
use oryva_platform::account::comments::{Action, Comment, Update, supported};
use slint::{ComponentHandle, Model, VecModel};
use std::{cell::RefCell, rc::Rc, sync::mpsc};

type Pixels = slint::SharedPixelBuffer<slint::Rgba8Pixel>;
type Prepared = (Pixels, Vec<u8>);
type Reply = mpsc::Receiver<Result<Update, &'static str>>;

fn author_name<'a>(display: &'a str, username: &'a str, saved: &'a str) -> &'a str {
    [display.trim(), username.trim()].into_iter().find(|s| !s.is_empty()).unwrap_or(saved)
}

fn comment_row(c: &Comment, ui: &MainWindow, state: &mut State, image: Option<&slint::Image>) -> CommentRow {
    let card = ui.global::<App>().get_account_profile();
    let own = c.mine && state.desktop.account_owner() == Some(card.owner.as_str());
    let author = if own { author_name(&card.display_name, &card.username, &c.author) } else { &c.author };
    let avatar = if own {
        card.avatar_slot
    } else {
        c.avatar.as_deref().and_then(|url| {
            let url = url.trim();
            if url.starts_with("/v1/") {
                Some(format!("https://lane-app.site{url}"))
            } else {
                Some(state.catalog.as_ref()?.profile_media_url(url))
            }
        }).map_or(0, |url| state.register_cover(&url))
    };
    let date = comment_time(&c.created_at);
    let language = ui.global::<crate::Language>().get_selected() as usize;
    CommentRow {
        id: c.id.to_string().into(), author: author.into(), avatar,
        initial: author.trim().chars().next().unwrap_or('?').to_uppercase().to_string().into(),
        date: date.map(|t| t.with_timezone(&chrono::Local).format("%d.%m.%Y %H:%M").to_string()).unwrap_or_default().into(),
        relative: date.map(|t| relative_time(chrono::Utc::now().timestamp() - t.timestamp(), language)).unwrap_or_default().into(),
        body: c.text.as_str().into(),
        mine: c.mine, photo: c.has_photo,
        attachment: image.cloned().unwrap_or_default(), fetched: image.is_some(),
    }
}

fn decode_photo(bytes: Vec<u8>) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::with_format(
        std::io::Cursor::new(bytes),
        image::ImageFormat::Jpeg,
    );
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(512);
    limits.max_image_height = Some(512);
    reader.limits(limits);
    reader.decode().ok()
}

fn prepare_photo(image: image::DynamicImage) -> Option<Prepared> {
    let mut rgba = image
        .resize(512, 512, image::imageops::FilterType::Triangle)
        .into_rgba8();
    for pixel in rgba.pixels_mut() {
        let a = u32::from(pixel[3]);
        for channel in &mut pixel.0[..3] {
            *channel = ((u32::from(*channel) * a + 255 * (255 - a)) / 255) as u8;
        }
        pixel[3] = 255;
    }
    let image = image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(rgba).into_rgb8());
    for quality in [84, 68, 50] {
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
            .encode_image(&image)
            .ok()?;
        if bytes.len() <= 164_982 {
            return Some((crate::profile_media::crop_pixels(image.into_rgba8()), bytes));
        }
    }
    None
}

#[derive(Default)]
struct Discussion {
    navigate: Option<(String, String)>,
    key: Option<(String, String)>,
    pending: Option<Reply>,
    enrichment: Option<(u64, bool, Reply)>,
    decoding: Option<(u64, mpsc::Receiver<Option<Pixels>>)>,
    photos: std::collections::HashMap<u64, slint::Image>,
    checked: std::collections::HashSet<u64>,
    items: Vec<Comment>,
    before: Option<u64>,
    loaded: bool,
    photo: Option<Vec<u8>>,
    picker: Option<mpsc::Receiver<Result<Option<Prepared>, ()>>>,
}

impl Discussion {
    fn next_photo(&self, limit: usize) -> Option<&Comment> {
        self.items.iter().take(limit).find(|c| c.has_photo && !self.photos.contains_key(&c.id))
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Page(page) => {
                self.before = page.next;
                let mut ids: std::collections::HashSet<_> =
                    self.items.iter().map(|c| c.id).collect();
                self.items
                    .extend(page.items.into_iter().filter(|c| ids.insert(c.id)));
                self.loaded = true;
            }
            Update::Posted(item) => {
                self.items.retain(|c| c.id != item.id);
                self.items.insert(0, item);
            }
            Update::Deleted(id) => {
                self.items.retain(|c| c.id != id);
                self.photos.remove(&id);
            }
            Update::Photo(_) => {}
            Update::Profile(p) => self.navigate = Some((p.backend, p.social.username)),
        }
    }

    fn refresh(&mut self, ui: &MainWindow, state: &mut State, action: Option<Action>) {
        let panel = ui.global::<Comments>();
        let index = ui.global::<App>().get_now_index();
        let track = usize::try_from(index).ok().and_then(|i| state.track(i));
        let key = state
            .desktop
            .account_owner()
            .zip(track)
            .filter(|(_, track)| panel.get_active() && supported(&track.id))
            .map(|(owner, track)| (owner.to_owned(), track.id.clone()));
        let changed = self.key != key;
        if changed || !panel.get_active() {
            // Dropping the receiver invalidates every reply for the previous owner/track.
            *self = Self {
                key,
                ..Default::default()
            };
            panel.set_rows(Default::default());
            panel.set_exact_dates(false);
            panel.set_preview(Default::default());
            panel.set_attached(false);
            panel.set_viewer(Default::default());
            panel.set_draft("".into());
            panel.set_confirm("".into());
            panel.set_error("".into());
            panel.set_more(false);
            panel.set_busy(false);
            panel.set_uploading(false);
            panel.set_refreshing_authors(false);
            panel.set_available(false);
        }
        if !panel.get_active() {
            return;
        }
        let Some((owner, track)) = &self.key else {
            panel.set_error(
                if state.desktop.account_owner().is_none() {
                    "Sign in to leave a comment"
                } else {
                    "Comments are unavailable for this track"
                }
                .into(),
            );
            return;
        };
        if let Some(rx) = &self.picker {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Ok(Ok(Some((image, bytes)))) => {
                    panel.set_error("".into());
                    panel.set_preview(slint::Image::from_rgba8(image));
                    self.photo = Some(bytes);
                    panel.set_attached(true);
                }
                Ok(Ok(None)) => {}
                _ => panel.set_error("Could not load or prepare the photo.".into()),
            }
            self.picker = None;
            panel.set_busy(false);
            return;
        }
        if let Some(rx) = &self.pending {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("Account unavailable"),
            };
            self.pending = None;
            panel.set_busy(false);
            panel.set_uploading(false);
            match result {
                Ok(update) => {
                    if let Update::Posted(item) = &update {
                        if item.has_photo && self.photo.is_some() {
                            self.photos.insert(item.id, panel.get_preview());
                        }
                        panel.set_draft("".into());
                        self.photo = None;
                        panel.set_preview(Default::default());
                        panel.set_attached(false);
                    }
                    self.apply(update);
                    panel.set_available(self.loaded);
                    panel.set_more(self.before.is_some());
                    let rows = self.items.iter().map(|c| comment_row(c, ui, state, self.photos.get(&c.id))).collect::<Vec<_>>();
                    panel.set_rows(Rc::new(VecModel::from(rows)).into());
                    panel.set_refreshing_authors(true);
                }
                Err(error) => {
                    if !self.loaded { panel.set_available(false); }
                    panel.set_error(error.into());
                }
            }
            return;
        }
        let action = if changed {
            Action::Read(None)
        } else if let Some(Action::Photo(id)) = action {
            self.photos.remove(&id);
            panel.set_refreshing_authors(true);
            return;
        } else if let Some(action) = action {
            action
        } else {
            // Resolve one attachment or profile at a time without disabling the composer.
            if let Some((id, rx)) = &self.decoding {
                let rgba = match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => return,
                    result => result.ok().flatten(),
                };
                if let Some((i, c)) = self.items.iter().enumerate().find(|(_, c)| c.id == *id) {
                    let image = rgba.map(slint::Image::from_rgba8);
                    self.photos.insert(*id, image.unwrap_or_default());
                    panel.get_rows().set_row_data(i, comment_row(c, ui, state, self.photos.get(id)));
                }
                self.decoding = None;
            }
            if let Some((id, photo, rx)) = &self.enrichment {
                let result = rx.try_recv();
                if matches!(result, Err(mpsc::TryRecvError::Empty)) { return; }
                if let Some((i, c)) = self.items.iter_mut().enumerate().find(|(_, c)| c.id == *id) {
                    if *photo {
                        if let Ok(Ok(Update::Photo(bytes))) = result {
                            let (tx, rx) = mpsc::sync_channel(1);
                            self.decoding = Some((*id, rx));
                            let _ = std::thread::Builder::new().name("comment-photo".into()).spawn(move || {
                                let _ = tx.send(decode_photo(bytes).map(|image| crate::profile_media::crop_pixels(image.into_rgba8())));
                            });
                            self.enrichment = None;
                            return;
                        }
                        self.photos.insert(*id, Default::default());
                    } else if let Ok(Ok(Update::Profile(p))) = result {
                        c.author = author_name(p.display_name.as_deref().unwrap_or_default(),
                            &p.social.username, &c.author).to_owned();
                        c.avatar = p.avatar_url;
                    }
                    panel.get_rows().set_row_data(i, comment_row(c, ui, state, self.photos.get(id)));
                }
                self.enrichment = None;
            }
            let collapsed = ui.global::<crate::Shell>().get_mobile() && !ui.global::<App>().get_open_comments();
            let limit = if collapsed { 1 } else { self.items.len() };
            let photo = self.next_photo(limit).map(|c| c.id);
            let author = || self.items.iter().take(limit).find(|c| !c.mine && !self.checked.contains(&c.id)).map(|c| c.id);
            if let Some(id) = photo.or_else(author) {
                let (result, rx) = mpsc::sync_channel(1);
                let action = if photo.is_some() { Action::Photo(id) } else { Action::Profile(id) };
                let command = Command::Comments { owner: owner.clone(), track: track.clone(), action, result };
                if state.account_commands.as_ref().is_some_and(|tx| tx.send(command).is_ok()) {
                    if photo.is_none() { self.checked.insert(id); }
                    self.enrichment = Some((id, photo.is_some(), rx));
                }
            }
            panel.set_refreshing_authors(self.enrichment.is_some());
            return;
        };
        let action = match action {
            Action::Read(_) if self.loaded && self.before.is_none() => return,
            Action::Read(_) => Action::Read(self.before),
            Action::Delete(id) if !self.items.iter().any(|c| c.id == id && c.mine) => return,
            Action::Profile(id) if !self.items.iter().any(|c| c.id == id) => return,
            Action::Post(_, _) if !self.loaded => return,
            Action::Post(text, _) => {
                if (text.trim().is_empty() && self.photo.is_none())
                    || text.encode_utf16().count() > 500
                {
                    return;
                }
                Action::Post(text, self.photo.clone())
            }
            other => other,
        };
        panel.set_confirm("".into());
        let uploading = matches!(action, Action::Post(_, Some(_)));
        let (result, rx) = mpsc::sync_channel(1);
        let command = Command::Comments {
            owner: owner.clone(),
            track: track.clone(),
            action,
            result,
        };
        if state
            .account_commands
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok())
        {
            self.pending = Some(rx);
            panel.set_uploading(uploading);
            panel.set_error("".into());
            panel.set_busy(true);
        } else {
            panel.set_error("Account unavailable".into());
        }
    }
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) {
    let panel = ui.global::<Comments>();
    let discussion = Rc::new(RefCell::new(Discussion::default()));
    panel.on_update_dates({
        let weak = ui.as_weak();
        let discussion = discussion.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let rows = ui.global::<Comments>().get_rows();
            let language = ui.global::<crate::Language>().get_selected() as usize;
            let now = chrono::Utc::now().timestamp();
            for (i, c) in discussion.borrow().items.iter().enumerate() {
                let Some(t) = comment_time(&c.created_at) else { continue };
                let Some(mut row) = rows.row_data(i) else { continue };
                let relative = relative_time(now - t.timestamp(), language);
                if row.relative.as_str() != relative {
                    row.relative = relative.into();
                    rows.set_row_data(i, row);
                }
            }
        }
    });
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    panel.on_attach({
        let discussion = discussion.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let panel = ui.global::<Comments>();
            if panel.get_busy() || !panel.get_available() {
                return;
            }
            let mut d = discussion.borrow_mut();
            if d.photo.take().is_some() {
                panel.set_attached(false);
                panel.set_preview(Default::default());
                return;
            }
            #[cfg(target_os = "android")]
            let Some(activity) = crate::profile_media::PICKER_ACTIVITY.with_borrow(Clone::clone) else {
                panel.set_error("Could not load or prepare the photo.".into());
                return;
            };
            let (send, receive) = mpsc::sync_channel(1);
            panel.set_busy(true);
            d.picker = Some(receive);
            std::thread::spawn(move || {
                #[cfg(target_os = "android")]
                let (picked, image) = crate::profile_media::pick_android(activity, 1024);
                #[cfg(not(target_os = "android"))]
                let (picked, image) = crate::profile_media::pick_image();
                let result = if picked {
                    image.and_then(prepare_photo).map(Some).ok_or(())
                } else {
                    Ok(None)
                };
                let _ = send.send(result);
            });
        }
    });
    let weak = ui.as_weak();
    let run = move |action| {
        if let Some(ui) = weak.upgrade() {
            discussion
                .borrow_mut()
                .refresh(&ui, &mut state.borrow_mut(), action);
            let target = discussion.borrow_mut().navigate.take();
            if let Some((backend, username)) = target {
                let app = ui.global::<App>();
                ui.global::<crate::Shell>().set_queue_open(false);
                app.set_fullscreen_queue_open(false);
                if app.get_fullscreen_player() {
                    app.invoke_close_fullscreen();
                }
                app.invoke_open_collection(crate::collections::row(
                    crate::collections::USER,
                    &format!("{backend}:{username}"),
                    &username,
                    "",
                    "",
                ));
            }
        }
    };
    let tick = run.clone();
    panel.on_refresh(move || tick(None));
    let load = run.clone();
    panel.on_load(move || load(Some(Action::Read(None))));
    let post = run.clone();
    panel.on_post(move |text| post(Some(Action::Post(text.to_string(), None))));
    let photo = run.clone();
    let profile = run.clone();
    panel.on_profile(move |id| {
        if let Ok(id) = id.parse() {
            profile(Some(Action::Profile(id)));
        }
    });
    panel.on_photo(move |id| {
        if let Ok(id) = id.parse() {
            photo(Some(Action::Photo(id)));
        }
    });
    panel.on_remove(move |id| {
        if let Ok(id) = id.parse() {
            run(Some(Action::Delete(id)));
        }
    });
    panel.on_valid(move |text, attached| {
        (attached || !text.trim().is_empty()) && text.encode_utf16().count() <= 500
    });
}

#[test]
fn current_comment_name_precedes_saved_snapshot() {
    assert_eq!(author_name(" Новое ", "handle", "old"), "Новое");
    assert_eq!(author_name(" ", "handle", "old"), "handle");
    assert_eq!(author_name("", "", "old"), "old");
}

#[test]
fn comment_age_and_timestamp_formats() {
    let ru = crate::locale::index("ru").unwrap();
    for (seconds, expected) in [(0, "Только что"), (60, "1 мин назад"), (7200, "2 ч назад"),
        (86400, "1 д назад"), (604800, "1 нед назад"), (2592000, "1 мес назад"),
        (31536000, "1 г назад"), (157680000, "5 л назад"), (347896800, "11 л назад")] {
        assert_eq!(relative_time(seconds, ru), expected);
    }
    let instant = comment_time(&serde_json::json!("2023-11-14T22:13:20Z")).unwrap();
    for n in [1700000000_i64, 1700000000000] {
        assert_eq!(comment_time(&serde_json::json!(n)), Some(instant));
    }
    assert!(comment_time(&serde_json::Value::Null).is_none());
}

#[test]
fn photo_preview_composites_transparency_and_preserves_aspect_ratio() {
    let (preview, jpg) = prepare_photo(image::DynamicImage::new_rgba8(32, 16)).unwrap();
    assert_eq!((preview.width(), preview.height()), (512, 256));
    assert!(jpg.len() <= 164_982);
    let decoded = decode_photo(jpg).unwrap().to_rgb8();
    assert_eq!(decoded.get_pixel(0, 0).0, [255; 3]);
}

#[test]
fn overlapping_comment_pages_keep_order_and_remove_only_acknowledged_id() {
    use oryva_platform::account::comments::Feed;
    let item = |id| Comment {
        created_at: Default::default(),
        id,
        author: "Test".into(),
        avatar: None,
        text: "Text".into(),
        mine: true,
        has_photo: false,
    };
    let mut discussion = Discussion::default();
    discussion.apply(Update::Page(Feed {
        items: vec![item(5), item(4)],
        next: Some(4),
    }));
    discussion.apply(Update::Page(Feed {
        items: vec![item(4), item(3)],
        next: None,
    }));
    discussion.items[1].has_photo = true;
    assert!(discussion.next_photo(1).is_none());
    assert_eq!(discussion.next_photo(3).unwrap().id, 4);
    discussion.apply(Update::Posted(Comment { has_photo: true, ..item(6) }));
    assert_eq!(discussion.next_photo(1).unwrap().id, 6);
    discussion.photos.insert(6, Default::default());
    assert!(discussion.next_photo(1).is_none());
    discussion.photos.insert(4, Default::default());
    discussion.apply(Update::Deleted(4));
    assert!(!discussion.photos.contains_key(&4));
    assert_eq!(
        discussion.items.iter().map(|c| c.id).collect::<Vec<_>>(),
        [6, 5, 3]
    );
    assert!(discussion.before.is_none());
}
