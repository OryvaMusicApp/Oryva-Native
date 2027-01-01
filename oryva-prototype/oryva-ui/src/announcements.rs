use crate::MainWindow;
use slint::ComponentHandle;
use std::{
    collections::HashSet,
    path::PathBuf,
    time::{Duration, Instant},
};

fn marker(id: &str) -> Option<PathBuf> {
    // Encode case as well: two server IDs must stay distinct on Windows.
    let name: String = id.bytes().map(|b| format!("{b:02x}")).collect();
    Some(
        crate::desktop::profile_dir()
            .ok()?
            .join("announcements")
            .join(name),
    )
}

pub fn poller(ui: &MainWindow) -> impl FnMut() + use<> {
    let weak = ui.as_weak();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(HashSet::<String>::new()));
    let mut last = None::<Instant>;
    move || {
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(900)) {
            return;
        }
        let Some(ui) = weak.upgrade() else { return };
        if !cfg!(target_os = "android") && (!ui.window().is_visible() || ui.window().is_minimized()) {
            return;
        }
        last = Some(Instant::now());
        let weak = weak.clone();
        let seen = seen.clone();
        std::thread::spawn(move || {
            let Some(note) = oryva_platform::client_policy::fetch().and_then(|p| p.announcement)
            else {
                return;
            };
            let path = marker(&note.id);
            if path.as_ref().is_some_and(|p| p.is_file()) {
                return;
            }
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if (!cfg!(target_os = "android") && (!ui.window().is_visible() || ui.window().is_minimized()))
                    || !seen.lock().unwrap().insert(note.id)
                {
                    return;
                }
                #[cfg(target_os = "android")]
                crate::android_media::alert(&note.title, &note.text, crate::android_media::Alert::News);
                ui.set_announcement_title(note.title.into());
                ui.set_announcement_text(note.text.into());
                ui.set_announcement_visible(true);
                if let Some(path) = path {
                    std::thread::spawn(move || {
                        if let Some(dir) = path.parent() {
                            let _ = std::fs::create_dir_all(dir);
                            let _ = std::fs::File::create_new(path);
                        }
                    });
                }
            });
        });
    }
}
