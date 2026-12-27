//! Worker-only snapshots. Never select a directory until the server identifies the owner.
use super::{AccountClient, DetailKind, Duration, Error, Event, Events, Instant, LikedLibrary,
    SearchResult, UserPlaylist, UserPlaylistDetails, electron_art};
use oryva_core::library::LikedSnapshot;
use oryva_core::account::Pin;
use oryva_platform::artwork_cache::ArtworkCache;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Preview {
    pub id: String,
    pub updated: String,
    pub revision: f64,
    pub count: usize,
    pub covers: Vec<String>,
}

#[derive(Default)]
pub(super) struct LibraryCache {
    pub(super) disk: Option<ArtworkCache>,
    index: Vec<UserPlaylist>,
    checked: Option<Instant>,
    dirty: bool,
}

impl LibraryCache {
    pub fn open(owner: &str) -> Self {
        Self {
            disk: crate::desktop::profile_dir().ok()
                .map(|dir| ArtworkCache::library(&dir, owner)),
            ..Self::default()
        }
    }

    fn load<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let bytes = self.disk.as_ref()?.read(key, Duration::MAX)?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn save(&self, key: &str, value: &impl serde::Serialize) {
        if let Some(disk) = &self.disk && let Ok(bytes) = serde_json::to_vec(value) {
            let _ = disk.store(key, &bytes);
        }
    }

    pub fn restore(&self, library: &mut LikedLibrary, events: &Events) {
        if let Some(snapshot) = self.load::<LikedSnapshot>("likes") {
            let token = library.begin_refresh(None);
            if library.restore(token, snapshot) {
                let _ = events.send(Event::Likes(library.visible().to_vec(), false));
            }
            library.cancel_refresh(token);
        }
        if let Some(rows) = self.load::<Vec<UserPlaylist>>("owned") {
            let _ = events.send(self.playlists_event(library.owner(), rows));
        }
        if let Some(pins) = self.load::<Vec<Pin>>("sidebar-pins") {
            let _ = events.send(Event::Pins(pins));
        }
        for kind in [DetailKind::Playlist, DetailKind::Album, DetailKind::Artist] {
            if let Some(rows) = self.load(kind.endpoint()) {
                let _ = events.send(Event::SavedCollections(kind, rows));
            }
        }
    }

    pub fn saved(&self, kind: DetailKind, rows: Vec<(SearchResult, i64)>) -> Option<Event> {
        let key = kind.endpoint();
        if self.load(key).as_ref() != Some(&rows) {
            self.save(key, &rows);
        } else if !self.dirty {
            return None;
        }
        Some(Event::SavedCollections(kind, rows))
    }

    pub fn index(&mut self, rows: Vec<UserPlaylist>, owner: &str) -> Option<Event> {
        self.checked = Some(Instant::now());
        self.index.clone_from(&rows);
        if self.load("owned").as_ref() != Some(&rows) {
            self.save("owned", &rows);
        } else if !self.dirty {
            return None;
        }
        Some(self.playlists_event(owner, rows))
    }

    fn playlists_event(&self, owner: &str, rows: Vec<UserPlaylist>) -> Event {
        let art = electron_art::read(owner, &rows);
        let previews = rows.iter().filter(|row| !super::is_local_likes(&row.title))
            .filter_map(|row| self.load::<Preview>(&format!("preview:{}", row.id))
                .filter(|p| p.id == row.id && p.updated == row.updated_at && !p.updated.is_empty()
                    && p.revision == row.revision && p.covers.len() <= 4))
            .collect();
        Event::Playlists(owner.into(), rows, art, previews)
    }

    pub fn invalidate_index(&mut self) {
        self.dirty = true;
        self.checked = None;
    }

    pub fn synced(&mut self) {
        self.dirty = false;
    }

    pub fn playlist(&mut self, client: &mut AccountClient, id: &str) -> Result<UserPlaylistDetails, Error> {
        let Some(disk) = &self.disk else { return client.playlist(id) };
        // Check the lightweight revision list once per burst of preview requests.
        if self.checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
            match client.playlists() {
                Ok(rows) => self.index = rows,
                Err(_) if client.has_session() => self.index.clear(),
                Err(error) => return Err(error),
            }
            self.checked = Some(Instant::now());
        }
        match self.index.iter().find(|row| row.id == id) {
            Some(summary) => client.display_playlist(summary, disk),
            None => client.playlist(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_start_restores_only_owner_data_and_invalidates_changed_preview() {
        let root = std::env::temp_dir().join(format!("oryva-library-{:016x}", fastrand::u64(..)));
        let cache = |owner| LibraryCache {
            disk: Some(ArtworkCache::library(&root, owner)),
            ..Default::default()
        };
        let mut row = UserPlaylist {
            id: "p".into(), title: "Test".into(), is_public: false,
            created_at: "today".into(), updated_at: "today".into(), revision: 1.,
            description: None, owner: None, owner_id: None,
        };
        let a = cache("fixture:a");
        a.save("likes", &LikedSnapshot::Record { tracks: vec![], revision: Some("r1".into()) });
        a.save("owned", &vec![row.clone()]);
        let pin = |id: &str| Pin {
            kind: oryva_core::account::PinKind::Playlist, id: id.into(),
            title: id.into(), image_url: None, href: format!("/library/playlist?id={id}"),
        };
        a.save("sidebar-pins", &vec![pin("b"), pin("a")]);
        a.save("preview:p", &Preview {
            id: row.id.clone(), updated: row.updated_at.clone(), revision: 1., count: 42, covers: vec![],
        });
        let mut library = LikedLibrary::default();
        let (sender, rx) = std::sync::mpsc::channel();
        let events = Events { sender, window: Default::default(), signing_out: Default::default() };
        library.set_owner("fixture:b".into());
        cache("fixture:b").restore(&mut library, &events);
        assert!(library.snapshot().is_none() && rx.try_recv().is_err());
        library.set_owner("fixture:a".into());
        let mut reopened = cache("fixture:a");
        reopened.restore(&mut library, &events);
        assert_eq!(library.snapshot().unwrap().revision(), Some("r1"));
        assert!(matches!(rx.try_recv(), Ok(Event::Likes(..))));
        assert!(matches!(rx.try_recv(), Ok(Event::Playlists(_, _, _, p)) if p[0].count == 42));
        assert!(matches!(rx.try_recv(), Ok(Event::Pins(p)) if p.len() == 2 && p[0].id == "b" && p[1].id == "a"));
        reopened.save("sidebar-pins", &Vec::<Pin>::new());
        assert!(cache("fixture:a").load::<Vec<Pin>>("sidebar-pins").unwrap().is_empty());
        assert!(reopened.index(vec![row.clone()], "fixture:a").is_none());
        row.revision += 1.;
        assert!(matches!(reopened.index(vec![row], "fixture:a"),
            Some(Event::Playlists(_, _, _, p)) if p.is_empty()));
        std::fs::remove_dir_all(root).unwrap();
    }
}
