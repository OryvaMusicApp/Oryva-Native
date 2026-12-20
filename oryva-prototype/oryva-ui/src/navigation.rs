use crate::{App, Auth, CollectionRow, MainWindow, State};
use slint::{ComponentHandle, SharedString};
use std::{cell::RefCell, rc::Rc};

#[derive(Clone)]
enum Route {
    Page(i32),
    Playlist(SharedString),
    Detail(CollectionRow),
    Mix(i32),
    Offline(SharedString),
}

impl Route {
    fn current(ui: &MainWindow, page: i32) -> Self {
        let app = ui.global::<App>();
        match page {
            8 => Self::Playlist(ui.get_playlist_identity()),
            9 => Self::Detail(app.get_detail()),
            6 if app.get_active_mix() >= 0 => Self::Mix(app.get_active_mix()),
            6 => Self::Offline(app.get_offline_collection()),
            _ => Self::Page(page),
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Page(a), Self::Page(b)) | (Self::Mix(a), Self::Mix(b)) => a == b,
            (Self::Playlist(a), Self::Playlist(b)) | (Self::Offline(a), Self::Offline(b)) => a == b,
            (Self::Detail(a), Self::Detail(b)) =>
                a.kind == b.kind && a.id == b.id && (!a.id.is_empty() || a.title == b.title),
            _ => false,
        }
    }
}

pub(super) struct History {
    entries: Vec<Route>,
    index: usize,
}

impl History {
    fn new() -> Self {
        Self { entries: vec![Route::Page(0)], index: 0 }
    }

    fn publish(&self, app: &App) {
        app.set_can_back(self.index > 0);
        app.set_can_forward(self.index + 1 < self.entries.len());
    }

    pub fn visit(&mut self, ui: &MainWindow, page: i32) {
        self.push(Route::current(ui, page));
        self.publish(&ui.global::<App>());
    }

    fn push(&mut self, route: Route) {
        // Reopening a history entry also invokes nav, after we moved the cursor.
        if self.entries[self.index].same(&route) { return; }
        self.entries.truncate(self.index + 1);
        self.entries.push(route);
        if self.entries.len() > 64 { self.entries.remove(0); }
        self.index = self.entries.len() - 1;
    }

    fn step(&mut self, forward: bool) -> Option<Route> {
        let next = if forward { self.index + 1 } else { self.index.checked_sub(1)? };
        let target = self.entries.get(next)?.clone();
        self.index = next;
        Some(target)
    }
}

pub(super) fn install(ui: &MainWindow, state: Rc<RefCell<State>>) -> Rc<RefCell<History>> {
    let history = Rc::new(RefCell::new(History::new()));
    let app = ui.global::<App>();
    let weak = ui.as_weak();
    let reset = history.clone();
    app.on_clear_navigation(move || {
        *reset.borrow_mut() = History::new();
        if let Some(ui) = weak.upgrade() { reset.borrow().publish(&ui.global::<App>()); }
    });
    let weak = ui.as_weak();
    let routes = history.clone();
    app.on_navigate_history(move |forward| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.global::<Auth>().get_locked() { return; }
        let app = ui.global::<App>();
        let target = routes.borrow_mut().step(forward);
        routes.borrow().publish(&app);
        match target {
            Some(Route::Page(page)) => app.invoke_nav(page),
            Some(Route::Detail(row)) => app.invoke_open_collection(row),
            Some(Route::Playlist(id)) => {
                let position = state.borrow().playlists.iter().position(|p| p.id == id.as_str());
                if let Some(index) = position { ui.invoke_open_playlist(index as i32); }
                else { app.invoke_nav(3); }
            }
            Some(Route::Mix(number)) => {
                if state.borrow().mixes.iter().any(|mix| mix.index == number) {
                    app.invoke_open_mix(number);
                } else {
                    app.invoke_nav(0);
                }
            }
            Some(Route::Offline(message)) => {
                app.set_active_mix(-1);
                app.set_offline_collection(message);
                app.invoke_nav(6);
            }
            None => {}
        }
    });
    history
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_and_forward_preserve_details_until_a_new_visit() {
        let mut history = History::new();
        let artist = |id: &str| Route::Detail(CollectionRow {
            kind: crate::collections::ARTIST, id: id.into(), ..Default::default()
        });
        history.push(artist("a"));
        history.push(artist("b"));
        assert!(history.step(false).unwrap().same(&artist("a")));
        history.push(artist("a"));
        assert!(history.step(true).unwrap().same(&artist("b")));
        history.step(false);
        history.push(Route::Playlist("fixture".into()));
        assert!(history.step(true).is_none());
        assert!(history.step(false).unwrap().same(&artist("a")));
        assert!(history.step(false).unwrap().same(&Route::Page(0)));
        assert!(history.step(false).is_none());
    }
}
