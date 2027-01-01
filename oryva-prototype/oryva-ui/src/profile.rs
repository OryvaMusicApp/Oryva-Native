//! Public identity and music come from the share service. Only the account
//! worker may read relationships, and only for the signed-in backend.
use crate::{
    App, Auth, CollectionRow, MainWindow, ProfileCard, State, account, collections, publish_player,
};
use oryva_core::account::{Privacy, Profile};
use oryva_platform::catalog::{ProfileCustomization, PublicProfile};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{cell::RefCell, collections::HashSet, rc::Rc, sync::mpsc, time::{Duration, Instant}};

pub struct Loaded {
    profile: PublicProfile,
    can_follow: bool,
}

pub fn follow_id<'a>(viewer: &str, target: &'a str) -> Option<&'a str> {
    let (a, me) = viewer.split_once(':')?;
    let (b, id) = target.split_once(':')?;
    (a == b && !me.is_empty() && !id.is_empty() && me != id).then_some(id)
}

fn check_social(public: &Profile, social: &Profile) -> Result<(), String> {
    if social.id != public.id
        || social.is_public == Some(false)
        || social.privacy.as_ref().and_then(|p| p.is_public) == Some(false)
    {
        return Err("Profile unavailable".into());
    }
    Ok(())
}

pub fn load(state: &State, target: &str) -> mpsc::Receiver<Result<Loaded, String>> {
    let catalog = state.catalog.clone();
    let viewer = state.desktop.account_owner().unwrap_or_default().to_owned();
    let commands = state.account_commands.clone();
    let target = target.to_owned();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let read = |id: &str| {
            let (send, receive) = mpsc::sync_channel(1);
            commands
                .as_ref()?
                .send(account::Command::ReadProfile(
                    viewer.clone(),
                    id.into(),
                    send,
                ))
                .ok()?;
            receive.recv_timeout(std::time::Duration::from_secs(8)).ok().flatten()
        };
        let fetch = || {
            let catalog = catalog.ok_or("Profile unavailable")?;
            let own_backend = viewer.split_once(':').map(|(backend, _)| backend);
            // Search rows carry backend:username; older user pins may carry a bare ID.
            let (backend, username, pinned) = if let Some((backend, name)) = target.split_once(':') {
                (backend, name.to_owned(), None)
            } else {
                let pinned = read(&target)
                    .filter(|p| p.id == target)
                    .ok_or("Profile unavailable")?;
                (
                    own_backend.ok_or("Profile unavailable")?,
                    pinned.username.clone(),
                    Some(pinned),
                )
            };
            let mut profile = catalog
                .public_profile(&username, backend, true)?
                .ok_or("Profile unavailable")?;
            let owner = format!("{backend}:{}", profile.social.id);
            let mut enabled = false;
            if own_backend == Some(backend)
                && let Some(mut social) = pinned.or_else(|| read(&profile.social.id))
            {
                check_social(&profile.social, &social)?;
                if social.username.is_empty() {
                    social.username = profile.social.username;
                }
                social.followers_count = social.followers_count.or(profile.social.followers_count);
                social.following_count = social.following_count.or(profile.social.following_count);
                social.liked_tracks_count = social.liked_tracks_count.or(profile.social.liked_tracks_count);
                social.listened_duration_ms = social.listened_duration_ms.or(profile.social.listened_duration_ms);
                profile.social = social;
                enabled = follow_id(&viewer, &owner).is_some();
            }
            Ok(Loaded {
                profile,
                can_follow: enabled,
            })
        };
        let _ = tx.send(fetch());
    });
    rx
}

fn count(value: Option<u64>) -> SharedString {
    value.map_or_else(|| "—".into(), |n| n.to_string().into())
}

pub fn stats(card: &mut ProfileCard, profile: &Profile) {
    card.followers = count(profile.followers_count);
    card.following_count = count(profile.following_count);
    card.likes = count(profile.liked_tracks_count);
    card.listened = profile
        .listened_duration_ms
        .filter(|ms| ms.is_finite() && *ms >= 0.0)
        .map_or_else(
            || "—".into(),
            |ms| ((ms / 60_000.0) as u64).to_string().into(),
        );
}

pub fn privacy(app: &App, privacy: &Privacy) {
    if let Some(public) = privacy.is_public {
        let mut card = app.get_account_profile();
        card.can_share = public;
        app.set_account_profile(card);
    }
}

pub fn music(state: &mut State, card: &mut ProfileCard, music: ProfileCustomization) {
    let Some(catalog) = state.catalog.clone() else {
        return;
    };
    let mut tracks = music.tracks();
    // The share service normalizes legacy selections to one song OR artist.
    tracks.truncate(1);
    for track in &mut tracks {
        track.cover_url = catalog.profile_media_url(&track.cover_url);
    }
    let indices = state.register_tracks(tracks);
    card.tracks = ModelRc::new(VecModel::from(
        indices
            .into_iter()
            .map(|i| state.track_row(i))
            .collect::<Vec<_>>(),
    ));
    card.artist = music
        .artist
        .filter(|a| !a.id.is_empty() && card.tracks.row_count() == 0)
        .map(|artist| CollectionRow {
            kind: collections::ARTIST,
            id: artist.id.into(),
            title: artist.name.into(),
            cover_slot: state.register_cover(&catalog.profile_media_url(&artist.cover_url)),
            ..Default::default()
        })
        .unwrap_or_default();
    let url = catalog.profile_media_url(music.banner.as_deref().unwrap_or_default());
    card.banner_slot = if url.is_empty() {
        0
    } else {
        state.register_cover(&format!("profile-banner:{url}"))
    };
}

impl Loaded {
    pub fn into_card(self, state: &mut State) -> ProfileCard {
        let p = self.profile;
        let mut card = ProfileCard {
            owner: format!("{}:{}", p.backend, p.social.id).into(),
            display_name: p.display_name.unwrap_or_default().into(),
            username: p.social.username.as_str().into(),
            bio: p.bio.unwrap_or_default().into(),
            avatar_slot: state.register_avatar(p.avatar_url.as_deref().unwrap_or_default()),
            following: p.social.is_following.unwrap_or(false),
            can_follow: self.can_follow,
            can_share: true,
            ..Default::default()
        };
        stats(&mut card, &p.social);
        music(state, &mut card, p.customization);
        card
    }
}

use oryva_platform::catalog::{BioPreview as LinkPreview, SHARE_PREFIX, share_token as bio_token};

fn bio_parts(bio: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for line in bio.lines() {
        let lowered = line.to_ascii_lowercase();
        let mut start = 0;
        for (offset, _) in lowered.match_indices(SHARE_PREFIX) {
            let end = offset + SHARE_PREFIX.len() + 22;
            let Some(link) = line.get(offset..end) else { continue };
            let suffix = &line[end..];
            let after_link = suffix.chars().next().is_some_and(|c| {
                !c.is_whitespace() && !")]}>\",.!;:»?#".contains(c) && suffix != "/"
            });
            if line[..offset].chars().next_back().is_some_and(|c| !c.is_whitespace() && !"([{<'\"«,;".contains(c))
                || after_link {
                continue;
            }
            if bio_token(link).is_none() { continue; }
            let before = line[start..offset].trim();
            if !before.is_empty() { parts.push(before); }
            parts.push(link);
            start = end;
        }
        let rest = line[start..].trim();
        if !rest.is_empty() || line.is_empty() { parts.push(rest); }
    }
    parts
}

fn preview_tokens(bio: &str) -> Vec<String> {
    if bio.encode_utf16().take(501).count() > 500 { return Vec::new(); }
    let mut seen = std::collections::HashSet::new();
    bio_parts(bio).into_iter().filter_map(bio_token)
        .filter(|id| seen.insert(*id)).map(str::to_owned).collect()
}

fn install_bio(ui: &MainWindow, state: &Rc<RefCell<State>>) {
    let Some(catalog) = state.borrow().catalog.clone() else { return };
    let weak = ui.as_weak();
    let playback = state.clone();
    ui.global::<App>().on_activate_bio(move |row| {
        let Some(ui) = weak.upgrade() else { return };
        match row.kind {
            -2 => {
                if bio_token(&row.id).is_some() { let _ = webbrowser::open(&row.id); }
            }
            -1 => {
                let mut state = playback.borrow_mut();
                let indices = state.register_tracks(vec![oryva_core::client_track::Track {
                    id: row.id.into(), title: row.title.into(), artists: row.subtitle.into(),
                    cover_url: row.cover_url.into(), ..Default::default()
                }]);
                state.play_catalog(&indices, 0, "profile:bio");
                publish_player(&ui, &mut state);
            }
            _ => {
                ui.global::<crate::Shell>().set_settings_open(false);
                ui.global::<App>().invoke_open_collection(row);
            }
        }
    });
    let state = state.clone();
    install_bio_with(ui, move |viewer| {
        crate::desktop::profile_dir().ok().filter(|_| !viewer.is_empty())
            .map(|root| oryva_platform::artwork_cache::ArtworkCache::new(&root, viewer))
    }, move |token| catalog.bio_preview(token), move |avatar| state.borrow_mut().register_avatar(avatar));
}

pub(super) fn install_bio_with(
    ui: &MainWindow,
    cache_for: impl Fn(&str) -> Option<oryva_platform::artwork_cache::ArtworkCache> + Send + 'static,
    resolve: impl Fn(&str) -> Option<LinkPreview> + Send + 'static,
    register: impl Fn(&str) -> i32 + 'static,
) {
    use std::sync::{Arc, Mutex};
    let app = ui.global::<App>();
    let weak = ui.as_weak();
    let (send, receive) = mpsc::sync_channel(2);
    // Keep only the latest pending bio per view; repeated navigation must
    // never spawn a thread per profile or queue an unbounded list of URLs.
    let pending = Arc::new(Mutex::new([None, None]));
    let jobs = pending.clone();
    let (wake, requests) = mpsc::sync_channel::<bool>(2);
    // Keep resolved chips on the UI thread, including links whose signed image
    // URLs must never be serialized. Cover slots belong to a single viewer.
    use std::time::{Duration, Instant};
    const TTL: Duration = Duration::from_secs(900);
    let rows = Rc::new(RefCell::new(std::collections::HashMap::<
        (String, String), (Instant, CollectionRow)
    >::new()));
    let cached = rows.clone();
    let reset = rows.clone();
    app.on_clear_bio_cache(move || reset.borrow_mut().clear());
    app.on_resolve_bio(move |own, owner, bio| {
        let Some(ui) = weak.upgrade() else { return };
        let viewer = ui.global::<App>().get_account_profile().owner.to_string();
        let mut tokens = preview_tokens(&bio);
        if !tokens.is_empty() {
            let app = ui.global::<App>();
            let mut card = if own { app.get_account_profile() } else { app.get_public_profile() };
            if card.owner != owner || card.bio != bio { return; }
            let mut rows = cached.borrow_mut();
            let now = Instant::now();
            rows.retain(|(id, _), (until, _)| id == &viewer && *until > now);
            let get = |token: &str| rows.get(&(viewer.clone(), token.to_owned())).map(|(_, row)| row.clone());
            card.bio_lines = render_bio(&bio, |token, _| get(token).unwrap_or_else(|| collections::row(0, "", "…", "", "")));
            // Only missing links need a disk lookup or a network request.
            tokens.retain(|token| get(token).is_none());
            drop(rows);
            if own { app.set_account_profile(card); } else { app.set_public_profile(card); }
        }
        let mut jobs = pending.lock().unwrap();
        let slot = &mut jobs[own as usize];
        let notify = slot.is_none();
        *slot = Some((viewer, owner.to_string(), bio.to_string(), tokens));
        if notify { let _ = wake.try_send(own); }
    });
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        while let Ok(own) = requests.recv() {
            let Some((viewer, owner, bio, tokens)) = jobs.lock().unwrap()[own as usize].take() else { continue };
            if tokens.is_empty() { continue; }
            let cache = cache_for(&viewer);
            let mut profiles = std::collections::HashMap::new();
            for token in &tokens {
                if jobs.lock().unwrap()[own as usize].is_some() { break; }
                profiles.entry(token.to_owned()).or_insert_with(|| {
                    let key = format!("bio:oryva.ink:{token}");
                    if let Some(cache) = &cache
                        && let Some(entry) = cache.lookup(&key, TTL)
                        && let Ok(preview) = serde_json::from_slice::<LinkPreview>(&entry.bytes)
                    {
                        return Some((Instant::now() + (TTL - entry.age), preview));
                    }
                    let preview = resolve(token)?;
                    if let Some(cache) = &cache
                        && preview.avatar.as_deref().is_none_or(|url| !url.contains(['?', '#', '@']))
                        && let Ok(bytes) = serde_json::to_vec(&preview) {
                        let _ = cache.store(&key, &bytes);
                    }
                    Some((Instant::now() + TTL, preview))
                });
            }
            if jobs.lock().unwrap()[own as usize].is_some() { continue; }
            if send.send((viewer, own, owner, bio, profiles)).is_err() { break; }
            let _ = weak.upgrade_in_event_loop(|ui| ui.global::<App>().invoke_bio_ready());
        }
    });
    let weak = ui.as_weak();
    app.on_bio_ready(move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        while let Ok((viewer, own, owner, bio, profiles)) = receive.try_recv() {
            if app.get_account_profile().owner != viewer.as_str() { continue; }
            let mut card = if own { app.get_account_profile() } else { app.get_public_profile() };
            if card.owner != owner.as_str() || card.bio != bio.as_str() { continue; }
            card.bio_lines = render_bio(&bio, |token, link| {
                let key = (viewer.clone(), token.to_owned());
                let Some(Some((until, profile))) = profiles.get(token) else {
                    return rows.borrow().get(&key).map(|(_, row)| row.clone())
                        .unwrap_or_else(|| collections::row(-2, link, link, "", ""));
                };
                let kind = match profile.kind.as_str() {
                    "profile" => collections::USER,
                    "artist" => collections::ARTIST,
                    "album" => collections::ALBUM,
                    "playlist" => collections::PLAYLIST,
                    "track" => -1,
                    _ => return collections::row(-2, link, link, "", ""),
                };
                let avatar = profile.avatar.as_deref().unwrap_or_default();
                let mut row = collections::row(kind, &profile.target, &profile.title, &profile.subtitle, avatar);
                row.cover_slot = register(avatar);
                let mut rows = rows.borrow_mut();
                if rows.len() >= 128 && let Some(oldest) = rows.iter()
                    .min_by_key(|(_, (until, _))| *until).map(|(key, _)| key.clone()) {
                    rows.remove(&oldest);
                }
                rows.insert(key, (*until, row.clone()));
                row
            });
            if own { app.set_account_profile(card); } else { app.set_public_profile(card); }
        }
    });
}

fn render_bio(bio: &str, mut preview: impl FnMut(&str, &str) -> CollectionRow) -> ModelRc<ModelRc<CollectionRow>> {
    let lines = bio_rows(bio).into_iter().map(|parts| {
        ModelRc::new(VecModel::from(parts.into_iter().map(|line| match bio_token(line) {
            Some(id) => preview(id, line),
            None => CollectionRow { title: line.into(), ..Default::default() },
        }).collect::<Vec<_>>()))
    }).collect::<Vec<_>>();
    ModelRc::new(VecModel::from(lines))
}

fn bio_rows(bio: &str) -> Vec<Vec<&str>> {
    let mut rows = Vec::new();
    for line in bio.lines() {
        let parts = bio_parts(line);
        if parts.is_empty() {
            rows.push(vec![""]);
        } else {
            rows.extend(parts.chunks(4).map(|row| row.to_vec()));
        }
    }
    rows
}

fn selectable_track(t: &oryva_core::client_track::Track) -> bool {
    !t.id.is_empty() && t.catalog_unavailable != Some(true) && !t.id.starts_with("local:")
        && t.only_on_device.is_none() && t.duration_ms > 0.0 && t.duration_ms.is_finite()
}

fn liked_matches<'a>(
    tracks: impl Iterator<Item = (usize, &'a oryva_core::client_track::Track)>,
    query: &str,
) -> impl Iterator<Item = (usize, &'a oryva_core::client_track::Track)> {
    let filter = crate::track_search::Query::new(query);
    let mut seen = std::collections::HashSet::new();
    tracks.filter(move |&(_, t)| selectable_track(t) && filter.matches(t) && seen.insert(t.id.as_str()))
}

#[test]
fn profile_starts_with_shareable_likes_and_matches_the_first_character() {
    use oryva_core::client_track::Track;
    let song = Track { id: "yt:song".into(), title: "Звёзды".into(), artists: "Singer".into(),
        duration_ms: 144000., ..Default::default() };
    let tracks = [song.clone(), song.clone(), Track { id: "local:file".into(), ..song.clone() },
        Track { id: "other".into(), title: "Rain".into(), ..song }];
    let indices = |q: &str| liked_matches(tracks.iter().enumerate(), q).map(|(i, _)| i).collect::<Vec<_>>();
    assert_eq!(indices(""), [0, 3]);
    assert_eq!(indices("з"), [0]);
    assert_eq!(indices("SINGER rain"), [3]);
    assert!(indices("missing").is_empty());
}

#[test]
#[ignore = "public profile picker search; requires network access"]
fn live_profile_picker_sha() {
    let catalog = oryva_platform::catalog::Catalog::new().unwrap();
    for artists in [false, true] {
        let batches = crate::remote::profile_music_search(catalog.clone(), "sha".into(), artists, true);
        let mut count = 0;
        let mut complete = false;
        for batch in batches {
            complete |= batch.complete;
            count += if artists {
                batch.collections.iter().filter(|item| matches!(item,
                    oryva_core::catalog::SearchResult::Artist(a) if !a.id.is_empty())).count()
            } else { batch.tracks.iter().filter(|t| selectable_track(t)).count() };
        }
        eprintln!("sha artists={artists} eligible={count} complete={complete}");
        assert!(complete && count > 0);
    }
}

fn install_picker(ui: &MainWindow, state: &Rc<RefCell<State>>) {
    use oryva_core::catalog::SearchResult;
    use serde_json::json;
    #[derive(Clone)]
    enum Choice {
        Liked(usize, String),
        Catalog(serde_json::Value),
    }
    let app = ui.global::<App>();
    let generation = Rc::new(std::cell::Cell::new(0u64));
    let choices = Rc::new(RefCell::new(Vec::new()));
    type Cached = (String, String, Vec<CollectionRow>, Vec<(String, Choice)>);
    let cache: Rc<RefCell<[Option<Cached>; 2]>> = Default::default();
    let last = cache.clone();
    let (tx, rx) = mpsc::channel();
    let weak = ui.as_weak();
    let model = state.clone();
    let request = generation.clone();
    let pending = choices.clone();
    app.on_find_favorite(move |query, online| {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let id = request.get() + 1;
        request.set(id);
        pending.borrow_mut().clear();
        app.set_favorite_status("".into());
        if !app.get_favorite_open() || ui.global::<Auth>().get_locked() {
            *last.borrow_mut() = Default::default();
            app.set_favorite_results(ModelRc::default());
            return;
        }
        let query: String = query.trim().chars().take(200).collect();
        let state = model.borrow();
        let Some(owner) = state.desktop.account_owner() else {
            app.set_favorite_results(ModelRc::default());
            return;
        };
        let artists = app.get_favorite_artists();
        let mut rows = Vec::new();
        if !artists {
            let mut values = pending.borrow_mut();
            let tracks = state.liked_rows().filter_map(|i| Some((i, state.track(i)?)));
            for (index, t) in liked_matches(tracks, &query) {
                values.push((owner.to_owned(), Choice::Liked(index, t.id.clone())));
                rows.push(CollectionRow {
                    id: t.id.as_str().into(), title: t.title.as_str().into(), subtitle: t.artists.as_str().into(),
                    cover_slot: state.track_cover_slots.row_data(index).unwrap_or_default(), ..Default::default()
                });
            }
        }
        if ui.get_mobile() && let Some((viewer, text, cached, values)) = &last.borrow()[artists as usize]
            && viewer == owner && text == &query {
            for (row, value) in cached.iter().zip(values) {
                if !rows.iter().any(|saved| saved.id == row.id) {
                    rows.push(row.clone());
                    pending.borrow_mut().push(value.clone());
                }
            }
            app.set_favorite_results(ModelRc::new(VecModel::from(rows)));
            return;
        }
        let empty = rows.is_empty();
        app.set_favorite_results(ModelRc::new(VecModel::from(rows)));
        if query.encode_utf16().count() < 2 {
            if empty { app.set_favorite_status("Enter at least two characters to search.".into()); }
            return;
        }
        if empty { app.set_favorite_status("Searching…".into()); }
        if !online { return; }
        let Some(catalog) = state.catalog.clone() else {
            if empty { app.set_favorite_status("Search is unavailable. Try another query or try again later.".into()); }
            return;
        };
        let (weak, tx, owner) = (weak.clone(), tx.clone(), owner.to_owned());
        let batches = crate::remote::profile_music_search(catalog, query.clone(), artists, ui.get_mobile());
        std::thread::spawn(move || {
            for batch in batches {
                if tx.send((id, owner.clone(), artists, query.clone(), batch)).is_err() { break; }
                if weak.upgrade_in_event_loop(|ui| ui.global::<App>().invoke_favorites_ready()).is_err() { break; }
            }
        });
    });
    let weak = ui.as_weak();
    let model = state.clone();
    let results = choices.clone();
    app.on_favorites_ready(move || {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let mut state = model.borrow_mut();
        for (id, owner, artists, query, batch) in rx.try_iter() {
            if generation.get() != id || !app.get_favorite_open() || artists != app.get_favorite_artists()
                || ui.global::<Auth>().get_locked()
                || state.desktop.account_owner() != Some(&owner) { continue; }
            let mut rows: Vec<_> = app.get_favorite_results().iter().collect();
            let before = rows.len();
            let mut values = results.borrow_mut();
            for artist in batch.collections.into_iter().filter_map(|item| match item {
                SearchResult::Artist(a) if artists && !a.id.is_empty() => Some(a), _ => None,
            }) {
                if rows.len() >= 20 { break; }
                if rows.iter().any(|row| row.id.as_str() == artist.id) { continue; }
                let cover = artist.cover.map(|c| c.url).unwrap_or_default();
                values.push((owner.clone(), Choice::Catalog(json!({"artist":{"id":artist.id,"name":artist.name,"coverUrl":cover},"tracks":[]}))));
                rows.push(CollectionRow { id: artist.id.into(), title: artist.name.into(), kind: collections::ARTIST,
                    cover_slot: state.register_cover(&cover), ..Default::default() });
            }
            for t in batch.tracks.into_iter().filter(|t| !artists && selectable_track(t)) {
                if rows.len() - before >= 20 { break; }
                if rows.iter().any(|row| row.id.as_str() == t.id) { continue; }
                values.push((owner.clone(), Choice::Catalog(json!({"artist":null,"tracks":[t]}))));
                rows.push(CollectionRow { id: t.id.into(), title: t.title.into(), subtitle: t.artists.into(),
                    cover_slot: state.register_cover(&t.cover_url), ..Default::default() });
            }
            if rows.len() > before {
                if ui.get_mobile() && batch.complete {
                    cache.borrow_mut()[artists as usize] = Some((owner, query, rows[before..].to_vec(), values[before..].to_vec()));
                }
                app.set_favorite_status("".into());
                app.set_favorite_results(ModelRc::new(VecModel::from(rows)));
            } else if rows.is_empty() && batch.complete {
                app.set_favorite_status(if batch.error.is_some() {
                    "Search is unavailable. Try another query or try again later."
                } else { "No results found" }.into());
            }
        }
    });
    let weak = ui.as_weak();
    let state = state.clone();
    app.on_save_favorite(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let auth = ui.global::<Auth>();
        let state = state.borrow();
        let (Some(owner), Some(commands)) = (state.desktop.account_owner(), &state.account_commands) else { return };
        if auth.get_busy() || auth.get_locked() { return; }
        let patch = if index == -1 { json!({"artist":null,"tracks":[]}) } else {
            let Some((viewer, patch)) = choices.borrow().get(index as usize).cloned() else { return };
            if viewer != owner { return; }
            let card = ui.global::<App>().get_account_profile();
            if card.tracks.row_count() > 0 || !card.artist.id.is_empty() { return; }
            match patch {
                Choice::Catalog(patch) => patch,
                Choice::Liked(index, id) => {
                    let Some(track) = state.track(index).filter(|t| t.id == id && selectable_track(t)) else { return };
                    let mut public = track.clone();
                    public.playlist_item_id = None;
                    public.playlist_added_at = None;
                    public.liked_at = None;
                    public.queued_by_user = None;
                    public.recommended = None;
                    public.play_count = 0.;
                    json!({"artist":null,"tracks":[public]})
                }
            }
        };
        account::begin(&auth, commands, account::Command::SaveMusic(owner.into(), patch), "Saving…");
    });
}

pub(super) fn follow_row(person: &oryva_platform::catalog::PublicProfile) -> crate::FollowRow {
    // The follow endpoint can substitute an internal ID for a missing handle.
    let username = person.social.username.trim();
    let hidden = username.is_empty() || username == person.social.id;
    let title = person.display_name.as_deref().map(str::trim)
        .filter(|name| !name.is_empty() && *name != person.social.id)
        .unwrap_or(if hidden { "—" } else { username });
    let (id, subtitle) = if hidden {
        (String::new(), String::new())
    } else {
        (format!("{}:{username}", person.backend), format!("@{username}"))
    };
    let profile = collections::row(collections::USER, &id, title, &subtitle,
        person.avatar_url.as_deref().unwrap_or_default());
    let initial = title.chars().next().unwrap_or_default().to_uppercase().collect::<String>().into();
    crate::FollowRow { profile, initial }
}

#[derive(Default)]
pub(super) struct FollowerWatch {
    owner: String,
    known: Option<HashSet<String>>,
    pending: Option<mpsc::Receiver<Result<Vec<PublicProfile>, &'static str>>>,
    last: Option<Instant>,
}

impl FollowerWatch {
    fn update(&mut self, people: &[PublicProfile]) -> Vec<String> {
        let mut ids = HashSet::new();
        let mut names = Vec::new();
        for person in people {
            let id = &person.social.id;
            if !id.is_empty() && ids.insert(id.clone())
                && self.known.as_ref().is_some_and(|known| !known.contains(id)) {
                let name = follow_row(person).profile.title;
                names.push(name.chars().filter(|c| !c.is_control()).take(60).collect());
            }
        }
        self.known = Some(ids);
        names
    }

    pub(super) fn poll(&mut self, ui: &MainWindow, owner: Option<&str>, commands: Option<&mpsc::Sender<account::Command>>) {
        let (Some(owner), Some(commands)) = (owner, commands) else { return };
        if ui.global::<Auth>().get_locked() || ui.get_loading() { return; }
        if self.owner != owner {
            *self = Self { owner: owner.to_owned(), ..Default::default() };
        }
        if let Some(rx) = &self.pending {
            let result = rx.try_recv();
            if matches!(result, Err(mpsc::TryRecvError::Empty)) { return; }
            self.pending = None;
            let Ok(Ok(people)) = result else { return };
            let app = ui.global::<App>();
            let mut card = app.get_account_profile();
            if card.owner.as_str() == owner {
                card.followers = count(Some(people.len() as u64));
                app.set_account_profile(card);
            }
            let names = self.update(&people);
            if names.is_empty() { return; }
            let language = ui.global::<crate::Language>().get_selected() as usize;
            let title = crate::locale::lookup(language, if names.len() == 1 { "New follower" } else { "New followers" });
            let mut body = names[..names.len().min(3)].join(", ");
            if names.len() > 3 { body.push_str(&format!(" +{}", names.len() - 3)); }
            #[cfg(target_os = "android")]
            crate::android_media::alert(title, &body, crate::android_media::Alert::Follower);
            #[cfg(target_os = "linux")]
            if !ui.get_window_visible() { desktop_follower_alert(format!("{title}: {body}")); }
            ui.set_announcement_title(title.into());
            ui.set_announcement_text(body.into());
            ui.set_announcement_visible(true);
            return;
        }
        if self.last.is_some_and(|last| last.elapsed() < Duration::from_secs(60)) { return; }
        self.last = Some(Instant::now());
        let (result, rx) = mpsc::sync_channel(1);
        if commands.send(account::Command::FollowList { owner: owner.to_owned(), following: false, result }).is_ok() {
            self.pending = Some(rx);
        }
    }
}

#[cfg(target_os = "linux")]
fn desktop_follower_alert(summary: String) {
    let _ = std::thread::Builder::new().name("oryva-follow".into()).spawn(move || {
        let Ok(bus) = zbus::block_on(zbus::Connection::session()) else { return };
        let service = "org.freedesktop.Notifications";
        let Ok(proxy) = zbus::block_on(zbus::Proxy::new(&bus, service, "/org/freedesktop/Notifications", service)) else { return };
        let hints = std::collections::HashMap::<&str, zbus::Variant<'_>>::new();
        let _ = zbus::block_on(proxy.call_method("Notify",
            &("Oryva", 0u32, "oryva-native", summary, "", Vec::<String>::new(), hints, 8000i32)));
    });
}

fn install_follow_list(ui: &MainWindow, state: &Rc<RefCell<State>>) {
    let dialog = ui.global::<crate::FollowList>();
    let pending = Rc::new(RefCell::new(None));
    dialog.on_show({
        let pending = pending.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        move |following| {
            let Some(ui) = weak.upgrade() else { return };
            let state = state.borrow();
            let Some(owner) = state.desktop.account_owner() else { return };
            if owner != ui.global::<App>().get_account_profile().owner.as_str() { return; }
            let dialog = ui.global::<crate::FollowList>();
            let (result, rx) = mpsc::sync_channel(1);
            let command = account::Command::FollowList { owner: owner.to_owned(), following, result };
            let started = state.account_commands.as_ref().is_some_and(|tx| tx.send(command).is_ok());
            *pending.borrow_mut() = started.then(|| (owner.to_owned(), following, rx));
            dialog.set_rows(Default::default());
            dialog.set_following(following);
            dialog.set_error(if started { "".into() } else { "Account unavailable".into() });
            dialog.set_busy(started);
            dialog.set_open(true);
        }
    });
    dialog.on_close({
        let pending = pending.clone();
        let weak = ui.as_weak();
        move || {
            pending.borrow_mut().take();
            if let Some(ui) = weak.upgrade() {
                let dialog = ui.global::<crate::FollowList>();
                dialog.set_open(false);
                dialog.set_rows(Default::default());
                dialog.set_busy(false);
            }
        }
    });
    let weak = ui.as_weak();
    let state = state.clone();
    dialog.on_receive(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut job = pending.borrow_mut();
        let Some((owner, following, rx)) = job.as_ref() else { return };
        let dialog = ui.global::<crate::FollowList>();
        let app = ui.global::<App>();
        let mut card = app.get_account_profile();
        let mut state = state.borrow_mut();
        if state.desktop.account_owner() != Some(owner) || card.owner.as_str() != owner {
            drop(job);
            dialog.invoke_close();
            return;
        }
        match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => dialog.set_error("Account unavailable".into()),
            Ok(Err(message)) => dialog.set_error(message.into()),
            Ok(Ok(mut people)) => {
                let total = count(Some(people.len() as u64));
                if *following { card.following_count = total; } else { card.followers = total; }
                app.set_account_profile(card);
                let rows = people.iter_mut().map(|person| {
                    person.avatar_url = person.avatar_url.take().and_then(|url| {
                        state.catalog.as_ref().map(|catalog| catalog.profile_media_url(&url))
                    });
                    let mut row = follow_row(person);
                    row.profile.cover_slot = state.register_cover(&row.profile.cover_url);
                    row
                }).collect::<Vec<_>>();
                dialog.set_rows(Rc::new(VecModel::from(rows)).into());
            }
        }
        job.take();
        dialog.set_busy(false);
    });
}

pub fn install(ui: &MainWindow, state: &Rc<RefCell<State>>) {
    install_follow_list(ui, state);
    install_picker(ui, state);
    install_bio(ui, state);
    let app = ui.global::<App>();
    let weak = ui.as_weak();
    let playback = state.clone();
    app.on_play_profile_track(move |own, position| {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let card = if own {
            app.get_account_profile()
        } else {
            app.get_public_profile()
        };
        let indices: Vec<_> = card.tracks.iter().map(|row| row.index as usize).collect();
        if position as usize >= indices.len() {
            return;
        }
        let mut state = playback.borrow_mut();
        state.play_catalog(
            &indices,
            position as usize,
            &format!("profile:{}", card.owner),
        );
        publish_player(&ui, &mut state);
    });
    let weak = ui.as_weak();
    let state = state.clone();
    app.on_profile_action(move |own, share| {
        let Some(ui) = weak.upgrade() else { return };
        let app = ui.global::<App>();
        let auth = ui.global::<Auth>();
        if auth.get_busy() || auth.get_locked() {
            return;
        }
        let card = if own {
            app.get_account_profile()
        } else {
            app.get_public_profile()
        };
        let state = state.borrow();
        let Some(commands) = &state.account_commands else {
            return;
        };
        if share && card.can_share {
            let title = if card.display_name.is_empty() {
                card.username
            } else {
                card.display_name
            };
            account::begin(
                &auth,
                commands,
                account::Command::ShareProfile(own, card.owner.to_string(), title.to_string()),
                "Creating public link…",
            );
        } else if !share && !own && card.can_follow {
            account::begin(
                &auth,
                commands,
                account::Command::Follow(card.owner.to_string(), !card.following),
                "Saving…",
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follower_watch_ignores_initial_list_renames_and_duplicates() {
        let person = |id: &str, name: &str| serde_json::from_value::<PublicProfile>(
            serde_json::json!({"id":id, "username":id, "displayName":name})
        ).unwrap();
        let mut watch = FollowerWatch::default();
        assert!(watch.update(&[person("a", "One")]).is_empty());
        assert!(watch.update(&[person("a", "Renamed")]).is_empty());
        assert_eq!(watch.update(&[person("b", "Two"), person("b", "Two")]), ["Two"]);
        assert!(watch.update(&[person("b", "Two")]).is_empty());
    }

    #[test]
    fn follower_handles_never_expose_the_internal_id() {
        let mut person: oryva_platform::catalog::PublicProfile = serde_json::from_value(
            serde_json::json!({"id":"private-id", "username":"private-id", "displayName":"Скрытый профиль"})
        ).unwrap();
        let hidden = follow_row(&person);
        assert!(hidden.profile.subtitle.is_empty() && hidden.profile.id.is_empty());
        assert_eq!(hidden.initial, "С");
        person.social.username = "example".into();
        person.display_name = None;
        person.backend = "fixture".into();
        let public = follow_row(&person);
        assert_eq!(public.profile.subtitle, "@example");
        assert_eq!(public.profile.id, "fixture:example");
        assert_eq!(public.initial, "E");
    }

    #[test]
    fn inline_and_repeated_oryva_shares_preserve_surrounding_text() {
        let token = "abcdefghijklmnopqrst-_";
        let link = format!("https://oryva.ink/s/{token}");
        assert_eq!(bio_token(&link), Some(token));
        let old = format!("https://lane-app.site/s/{token}");
        assert!(preview_tokens(&old).is_empty());
        assert_eq!(bio_rows(&format!("Мой парень:\n{link}")), vec![vec!["Мой парень:"], vec![link.as_str()]]);
        let bio = format!("Друзья: {link} {link} здесь\n{link}/extra");
        assert_eq!(bio_rows(&format!("{link}\n{link} {link}\n{link} {link} {link}")),
            vec![vec![link.as_str(); 1], vec![link.as_str(); 2], vec![link.as_str(); 3]]);
        assert_eq!(bio_parts(&bio), ["Друзья:", &link, &link, "здесь", &format!("{link}/extra")]);
        let bio = format!("{link}/extra {link}");
        assert_eq!(bio_parts(&bio), [format!("{link}/extra"), link.clone()]);
        assert_eq!(bio_token(&format!("{link}/extra")), None);
        let uppercase_prefix = format!("{}{}", SHARE_PREFIX.to_ascii_uppercase(), token);
        assert_eq!(preview_tokens(&format!("{uppercase_prefix}?x=1 #{token}")), [token]);
        assert_eq!(preview_tokens(&format!("{uppercase_prefix}#ok {link}")), [token]);
        assert!(preview_tokens(&format!("{} {link}", "🙂".repeat(250))).is_empty());
        assert_eq!(bio_token(&uppercase_prefix), Some(token));
        assert_eq!(bio_parts(&format!("{link}?from=profile {link}/")), [link.as_str(), "?from=profile", link.as_str(), "/"]);
        assert_eq!(bio_token(&link.replace("oryva.ink", "example.invalid")), None);
        assert_eq!(bio_token("https://oryva.ink/s/short"), None);
    }

    #[test]
    fn relationships_are_scoped_to_the_viewers_service() {
        assert_eq!(follow_id("liner:one", "liner:two"), Some("two"));
        for target in ["liner:one", "hyprr:two", "two", "liner:"] {
            assert_eq!(follow_id("liner:one", target), None);
        }
    }

    #[test]
    fn private_or_mismatched_social_response_cannot_publish_public_card() {
        let public = Profile {
            id: "two".into(),
            ..Default::default()
        };
        let mut social = public.clone();
        assert!(check_social(&public, &social).is_ok());
        social.privacy = Some(Privacy {
            is_public: Some(false),
            ..Default::default()
        });
        assert!(check_social(&public, &social).is_err());
        assert!(check_social(&public, &Profile::default()).is_err());
    }
}
