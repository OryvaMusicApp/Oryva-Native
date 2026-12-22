//! History projections. Retain the original playback events for day totals,
//! deduplicate only the tracks displayed inside a source folder.
use super::{App, HistoryDayRow, HistoryGroupRow, MainWindow, State};
use chrono::{DateTime, Days, Local, NaiveDate};
use oryva_core::account::{HistoryContext, HistoryItem, Page};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{collections::{HashMap, HashSet}, time::Instant};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Source {
    Track, Liked, Vibe, Playlist(String), Album(String), Mix(String), Country(String), Radio(String),
}

impl Source {
    fn from_context(context: Option<&HistoryContext>, known_mix: impl Fn(&str) -> bool) -> Self {
        let Some(c) = context else { return Self::Track };
        let id = c.id.as_deref().unwrap_or_default();
        match c.kind.as_str() {
            "playlist" | "library" if id == "likes" || id == "liked" => Self::Liked,
            "playlist" if country_code(id).is_some() => Self::Country(id.into()),
            "playlist" if id.starts_with("oryva-mix-") || id.starts_with("daily-mix") || id.starts_with("mix-") || known_mix(id) => Self::Mix(id.into()),
            "playlist" if !id.is_empty() => Self::Playlist(id.into()),
            "album" if !id.is_empty() => Self::Album(id.into()),
            "radio" if id.starts_with("vibe") || id == "my-vibe" => Self::Vibe,
            "radio" => Self::Radio(id.into()),
            _ => Self::Track,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Track => "Individual tracks", Self::Liked => "Liked Songs", Self::Vibe => "My Vibe",
            Self::Playlist(_) => "Playlist", Self::Album(_) => "Album", Self::Mix(_) => "Daily Mix",
            Self::Country(_) => "Country Mix", Self::Radio(_) => "Radio",
        }
    }

    fn context(&self) -> String {
        match self {
            Self::Liked => "likes".into(),
            Self::Vibe => "my-vibe".into(),
            Self::Playlist(id) | Self::Mix(id) | Self::Country(id) => format!("playlist:{id}"),
            Self::Album(id) => format!("album:{id}"),
            Self::Radio(id) => format!("radio:{id}"),
            Self::Track => "recent".into(),
        }
    }

    fn title(&self, state: &State, track: usize) -> Option<String> {
        match self {
            Self::Playlist(id) => state.playlists.iter().find(|p| &p.id == id).map(|p| p.title.to_string()).or_else(|| state.saved_playlists.iter().find(|p| p.id.as_str() == id.as_str()).map(|p| p.title.to_string())),
            Self::Mix(id) => state.history_mix_identities.get(id).map(|(title, _)| title.clone()),
            Self::Album(_) => state.track(track).map(|t| t.album.as_ref().map_or_else(|| t.title.clone(), |a| a.title.clone()).to_string()),
            Self::Country(id) => country_code(id).and_then(super::home::country_name).map(str::to_owned),
            _ => None,
        }.filter(|title| !title.is_empty())
    }

    fn mix_index(&self, state: &State) -> Option<i32> {
        let Self::Mix(id) = self else { return None };
        let suffix = ["oryva-mix", "daily-mix", "mix"].iter().find_map(|prefix| id.strip_prefix(prefix));
        let number = suffix.and_then(|suffix| {
            let digits = suffix.strip_prefix(['-', ':']).unwrap_or(suffix);
            (digits.len() <= 2 && digits.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| digits.parse::<i32>().ok()).flatten().filter(|n| *n > 0)
        });
        number.or_else(|| state.history_mix_identities.get(id).map(|(_, index)| *index))
    }

    fn cover_slot(&self, state: &State, first: usize) -> i32 {
        if let Self::Playlist(id) = self {
            let owned_cover = state.playlists.iter().find(|playlist| &playlist.id == id)
                .and_then(|playlist| oryva_platform::account::playlist_cover(playlist.description.as_deref().unwrap_or_default()))
                .and_then(|url| state.cover_id(url));
            if let Some(cover) = owned_cover { return cover as i32 + 1; }
            if let Some(saved) = state.saved_playlists.iter().find(|playlist| playlist.id.as_str() == id && playlist.cover_slot > 0) {
                return saved.cover_slot;
            }
        }
        state.track_cover_slots.row_data(first).unwrap_or_default()
    }
}

pub(super) fn country_code(id: &str) -> Option<&str> {
    id.strip_prefix("country-mix-").or_else(|| id.strip_prefix("oryva-country-"))
        .filter(|code| super::home::country_name(code).is_some())
}

#[derive(Clone)]
pub(super) struct Play {
    event_id: String,
    index: usize,
    at: DateTime<Local>,
    source: Source,
    played_ms: f64,
}

impl Play {
    pub(super) fn track_index(&self) -> usize { self.index }
}

struct Group {
    source: Source,
    tracks: Vec<usize>,
    at: DateTime<Local>,
    from: DateTime<Local>,
}
impl Group {
    fn absorb(&mut self, other: Self) {
        for track in other.tracks {
            if !self.tracks.contains(&track) { self.tracks.push(track); }
        }
        self.from = self.from.min(other.from);
        self.at = self.at.max(other.at);
    }
    fn same_source(&self, other: &Self) -> bool {
        self.source != Source::Track && self.source == other.source
    }
}
struct Day {
    date: NaiveDate,
    groups: Vec<Group>,
    plays: usize,
    played_ms: f64,
}

fn merge_sessions(groups: &mut Vec<Group>) {
    let mut counts = HashMap::new();
    for g in groups.iter() { *counts.entry(g.source.clone()).or_insert(0usize) += 1; }
    loop {
        let mut merge = None;
        for i in 0..groups.len() {
            let a = &groups[i];
            if a.source == Source::Track { continue; }
            let mut j = i + 1;
            while j < groups.len() && !a.same_source(&groups[j])
                && (groups[j].source == Source::Track || (groups[j].tracks.len() == 1 && counts[&groups[j].source] <= 1)) {
                j += 1;
            }
            if j < groups.len() && a.same_source(&groups[j])
                && (i..j).all(|k| (groups[k].from - groups[k + 1].at).num_milliseconds() <= 30 * 60 * 1000) {
                merge = Some((i, j));
                break;
            }
        }
        let Some((i, j)) = merge else { break };
        let detours: Vec<_> = groups.drain(i + 1..=j).collect();
        for other in detours { groups[i].absorb(other); }
    }
}

fn group_history(mut plays: Vec<Play>) -> Vec<Day> {
    plays.sort_by(|a, b| b.at.cmp(&a.at));
    let mut days: Vec<Day> = Vec::new();
    for p in plays {
        let date = p.at.date_naive();
        if days.last().is_none_or(|d| d.date != date) {
            days.push(Day { date, groups: Vec::new(), plays: 0, played_ms: 0.0 });
        }
        let day = days.last_mut().unwrap();
        day.plays += 1;
        if p.played_ms.is_finite() { day.played_ms += p.played_ms.max(0.0); }
        let group = Group { source: p.source, tracks: vec![p.index], at: p.at, from: p.at };
        if let Some(last) = day.groups.last_mut().filter(|last| last.same_source(&group)) {
            last.absorb(group);
        } else {
            day.groups.push(group);
        }
    }
    for day in &mut days {
        merge_sessions(&mut day.groups);
        let mut consolidated: Vec<Group> = Vec::new();
        for group in day.groups.drain(..) {
            if let Some(prev) = consolidated.iter_mut().find(|prev| prev.source == group.source) {
                prev.absorb(group);
            } else {
                consolidated.push(group);
            }
        }
        day.groups = consolidated;
    }
    days
}

fn publish(ui: &MainWindow, state: &State, plays: Vec<Play>) {
    let app = ui.global::<App>();
    let open: HashSet<_> = app.get_history_days().iter().flat_map(|day|
        day.groups.iter().filter(|group| group.expanded).map(|group| group.key).collect::<Vec<_>>()
    ).collect();
    let today = Local::now().date_naive();
    let grouped = group_history(plays);
    let last = grouped.len().saturating_sub(1);
    let days: Vec<_> = grouped.into_iter().enumerate().map(|(index, day)| {
        let date = if day.date == today { "Today".into() }
            else if today.checked_sub_days(Days::new(1)) == Some(day.date) { "Yesterday".into() }
            else { day.date.to_string() };
        let minutes = (day.played_ms / 60_000.0).round() as i32;
        let plays = if state.history_cursor.is_some() && index == last { 0 } else { day.plays as i32 };
        let groups: Vec<_> = day.groups.into_iter().map(|group| {
            let first = group.tracks[0];
            let single = group.source == Source::Track && group.tracks.len() == 1;
            let playlist = match &group.source {
                Source::Playlist(id) => state.playlists.iter().enumerate().find(|(_, p)| &p.id == id)
                    .map(|(i, p)| super::collections::owned_playlist(state, p, i)),
                _ => None,
            };
            let title = if single { Some(state.track_row(first).title.to_string()) }
                else if let Some(tile) = &playlist {
                    crate::locale::imported_title(ui.global::<crate::Language>().get_selected() as usize,
                        &tile.provider, &tile.title).map(str::to_owned).or_else(|| Some(tile.title.to_string()))
                } else { group.source.title(state, first) };
            let source_kind = match &group.source { Source::Liked => 1, Source::Vibe => 2, Source::Track if !single => 3, _ => 0 };
            let context = group.source.context();
            let key = format!("{}:{context}", day.date).into();
            let mix_index = group.source.mix_index(state).unwrap_or_default();
            let country = match &group.source { Source::Country(id) => country_code(id).unwrap_or_default(), _ => "" };
            let cover_slot = group.source.cover_slot(state, first);
            let rows: Vec<_> = group.tracks.into_iter().map(|i| state.track_row(i)).collect();
            let subtitle = if single { rows[0].artists.to_string() } else if matches!(&group.source, Source::Playlist(_) | Source::Album(_)) {
                group.source.label().into()
            } else { String::new() };
            HistoryGroupRow {
                playlist: playlist.unwrap_or_default(),
                single,
                radio: matches!(group.source, Source::Radio(_)),
                generic: title.is_none(),
                expanded: open.contains(&key),
                key,
                source_kind,
                mix_index,
                country: country.into(),
                cover_slot,
                title: title.unwrap_or_else(|| group.source.label().into()).into(),
                subtitle: subtitle.into(),
                context: context.into(),
                tracks: ModelRc::new(VecModel::from(rows)),
            }
        }).collect();
        HistoryDayRow { date: date.into(), minutes, plays, groups: ModelRc::new(VecModel::from(groups)) }
    }).collect();
    app.set_history_days(ModelRc::new(VecModel::from(days)));
}

pub(super) fn toggle_group(ui: &MainWindow, day: i32, group: i32) {
    let (Ok(day), Ok(group)) = (usize::try_from(day), usize::try_from(group)) else { return };
    let Some(day) = ui.global::<App>().get_history_days().row_data(day) else { return };
    let Some(mut row) = day.groups.row_data(group).filter(|row| row.tracks.row_count() > 1) else { return };
    row.expanded = !row.expanded;
    day.groups.set_row_data(group, row);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PageMode { Initial, Older, Refresh }

/// Replace overlapping event records on refresh, including updated durations.
/// Keep loaded older pages only when the new leading page joins the old history.
fn merge_page(previous: &mut Vec<Play>, previous_cursor: &mut Option<String>, mut incoming: Vec<Play>, next_cursor: Option<String>, mode: PageMode) {
    let incoming_ids: HashSet<_> = incoming.iter().map(|p| p.event_id.as_str()).collect();
    let overlaps = previous.iter().any(|p| incoming_ids.contains(p.event_id.as_str()));
    match mode {
        PageMode::Initial => { previous.clear(); *previous_cursor = next_cursor; }
        PageMode::Older => { *previous_cursor = next_cursor; }
        PageMode::Refresh if !overlaps || next_cursor.is_none() => {
            previous.clear();
            *previous_cursor = next_cursor;
        }
        PageMode::Refresh => {
            // Records missing from the new top page may have been deleted, but
            // keep older records outside its time range and the older cursor.
            if let Some(oldest) = incoming.iter().map(|p| p.at).min() {
                previous.retain(|p| p.at <= oldest || incoming_ids.contains(p.event_id.as_str()));
            }
        }
    }
    previous.retain(|p| !incoming_ids.contains(p.event_id.as_str()));
    drop(incoming_ids);
    incoming.sort_by(|a, b| b.at.cmp(&a.at));
    let mut seen = HashSet::new();
    incoming.retain(|p| seen.insert(p.event_id.clone()));
    previous.extend(incoming);
    previous.sort_by(|a, b| b.at.cmp(&a.at));
}

fn recent_indices(plays: &[Play]) -> Vec<i32> {
    let mut tracks = HashSet::new();
    let mut albums = HashSet::new();
    let mut rows = Vec::new();
    let mut items = 0;
    for play in plays {
        // Electron counts albums toward its 20 distinct recent items, but
        // excludes album entries from the History shortcut. My Vibe reads
        // the full sequence of plays separately.
        match &play.source {
            Source::Album(id) => {
                if albums.insert(id.as_str()) {
                    tracks.insert(play.index);
                    items += 1;
                }
            }
            _ if tracks.insert(play.index) => {
                rows.push(play.index as i32);
                items += 1;
            }
            _ => {}
        }
        if items == 20 { break; }
    }
    rows
}

pub(super) fn recent_from_flat(model: &VecModel<super::TrackRow>) -> Vec<i32> {
    let mut seen = HashSet::new();
    model.iter().filter_map(|row| seen.insert(row.index).then_some(row.index)).take(20).collect()
}

pub(super) fn publish_account(ui: &MainWindow, state: &mut State, page: Page<HistoryItem>, mode: PageMode, filling: bool) {
    let mut records = Vec::new();
    let mut tracks = Vec::new();
    for item in page.items {
        let Ok(at) = DateTime::parse_from_rfc3339(&item.listened_at) else { continue };
        let track: oryva_core::client_track::Track = item.track.into();
        if track.id.is_empty() { continue; }
        let source = Source::from_context(item.context.as_ref(), |id| state.history_mix_identities.contains_key(id) || state.mixes.iter().any(|m| m.id == id));
        let source = if source == Source::Track && item.context.as_ref().is_some_and(|c| c.kind == "album") {
            track.album.as_ref().filter(|album| !album.id.is_empty()).map_or(source, |album| Source::Album(album.id.clone()))
        } else { source };
        records.push((item.id, at.with_timezone(&Local), source, item.played_duration_ms));
        tracks.push(track);
    }
    let indices = state.register_tracks(tracks);
    let incoming = indices.into_iter().zip(records).map(|(index, (event_id, at, source, played_ms))| Play { event_id, index, at, source, played_ms }).collect();
    merge_page(&mut state.history_plays, &mut state.history_cursor, incoming, page.next_cursor, mode);
    state.history_model.set_vec(state.history_plays.iter().map(|p| state.track_row(p.index)).collect::<Vec<_>>());
    state.history_recent = recent_indices(&state.history_plays);
    state.shown_history_signature = None;
    if mode != PageMode::Older { state.history_last_fetch = Some(Instant::now()); }
    let app = ui.global::<App>();
    app.set_history_more(state.history_cursor.is_some());
    app.set_history_loading(filling);
    app.set_history_error("".into());
    publish(ui, state, state.history_plays.clone());
}

/// Update cached history row models directly. A Slint binding must not try to
/// borrow State while account events already hold its mutable borrow.
pub(super) fn refresh_likes(ui: &MainWindow, state: &State) {
    let app = ui.global::<App>();
    let history = app.get_history_days();
    let groups = history.iter().flat_map(|day| day.groups.iter().map(|group| group.tracks).collect::<Vec<_>>());
    for tracks in groups.chain([app.get_mix_tracks(), app.get_detail_tracks()]) {
        for (position, mut row) in tracks.iter().enumerate() {
            let liked = usize::try_from(row.index).ok()
                .and_then(|index| state.track(index))
                .is_some_and(|track| state.liked_ids.contains(&track.id));
            if row.liked != liked {
                row.liked = liked;
                tracks.set_row_data(position, row);
            }
        }
    }
}

pub(super) fn refresh_titles(ui: &MainWindow, state: &mut State) {
    for play in &mut state.history_plays {
        if let Source::Playlist(id) = &play.source
            && (state.history_mix_identities.contains_key(id) || state.mixes.iter().any(|m| &m.id == id)) {
            play.source = Source::Mix(id.clone());
        }
    }
    if !state.history_plays.is_empty() { publish(ui, state, state.history_plays.clone()); }
}

// Deliberately only for the explicit offline screenshot/smoke fixture.
pub(super) fn publish_fixture(ui: &MainWindow, state: &State) {
    let now = Local::now();
    let plays = state.history_model.iter().enumerate().map(|(i, row)| Play {
        event_id: format!("fixture-{i}"),
        index: row.index as usize,
        at: now - chrono::Duration::minutes(i as i64 * 4),
        source: if i < 3 { Source::Vibe } else { Source::Liked },
        played_ms: 120_000.0,
    }).collect();
    publish(ui, state, plays);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn play(index: usize, minute: i64, source: Source) -> Play {
        Play { event_id: format!("{index}-{minute}"), index, at: chrono::TimeZone::with_ymd_and_hms(&Local, 2026, 12, 10, 12, 0, 0).single().unwrap() - chrono::Duration::minutes(minute), source, played_ms: 60_000.0 }
    }
    #[test]
    fn native_and_electron_sources_are_compatible() {
        let classify = |kind: &str, id: &str| Source::from_context(Some(&HistoryContext { kind: kind.into(), id: Some(id.into()) }), |id| id == "server-mix");
        assert_eq!(classify("playlist", "likes"), Source::Liked);
        assert_eq!(classify("library", "likes"), Source::Liked);
        assert_eq!(classify("radio", "vibe-123"), Source::Vibe);
        assert_eq!(classify("radio", "my-vibe"), Source::Vibe);
        assert_eq!(classify("playlist", "server-mix"), Source::Mix("server-mix".into()));
        assert_eq!(classify("playlist", "country-mix-RU"), Source::Country("country-mix-RU".into()));
        assert_eq!(classify("album", "album-1"), Source::Album("album-1".into()));
    }
    #[test]
    fn refresh_updates_duration_without_losing_older_pages() {
        let mut previous = vec![play(1, 1, Source::Liked), play(2, 2, Source::Track), play(3, 3, Source::Track)];
        let mut cursor = Some("older".into());
        let mut updated = play(1, 1, Source::Liked);
        updated.played_ms = 180_000.0;
        merge_page(&mut previous, &mut cursor, vec![play(4, 0, Source::Vibe), updated], Some("new-page".into()), PageMode::Refresh);
        assert_eq!(previous.iter().map(|p| p.index).collect::<Vec<_>>(), vec![4,1,2,3]);
        assert_eq!(previous[1].played_ms, 180_000.0);
        assert_eq!(cursor.as_deref(), Some("older"));
        merge_page(&mut previous, &mut cursor, vec![play(9, -100, Source::Track)], Some("reset".into()), PageMode::Refresh);
        assert_eq!(previous.len(), 1);
        assert_eq!(cursor.as_deref(), Some("reset"));
    }
    #[test]
    fn recent_shortcut_deduplicates_album_contexts() {
        let rows = recent_indices(&[play(1, 0, Source::Album("a".into())), play(2, 1, Source::Album("a".into())), play(1, 2, Source::Track), play(3, 3, Source::Track)]);
        assert_eq!(rows, vec![3]);
    }
    #[test]
    fn repeats_count_but_group_tracks_are_unique() {
        let days = group_history(vec![play(1, 0, Source::Liked), play(2, 1, Source::Liked), play(1, 2, Source::Liked)]);
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].plays, 3);
        assert_eq!(days[0].played_ms, 180_000.0);
        assert_eq!(days[0].groups[0].tracks, vec![1, 2]);
    }
    #[test]
    fn absorbs_short_detour_but_not_long_detour() {
        let days = group_history(vec![play(1, 0, Source::Vibe), play(2, 2, Source::Track), play(3, 4, Source::Vibe)]);
        assert_eq!(days[0].groups.len(), 1);
        assert_eq!(days[0].groups[0].tracks, vec![1, 2, 3]);
        let days = group_history(vec![play(1, 0, Source::Vibe), play(2, 40, Source::Track), play(3, 45, Source::Vibe)]);
        assert_eq!(days[0].groups.len(), 2);
    }
    #[test]
    fn days_and_source_folders_are_separate() {
        let days = group_history(vec![play(1, 1440, Source::Track), play(2, 0, Source::Track), play(3, 1, Source::Liked), play(4, 2, Source::Track)]);
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].groups[0].tracks, vec![2, 4]);
        assert_eq!(days[0].groups[1].source, Source::Liked);
    }
}
