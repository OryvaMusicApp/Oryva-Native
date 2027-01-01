//! Conservative cross-provider recording match for Apple chart rows.
//! Unlike exact string equality, ignore presentation-only punctuation and
//! metadata suffixes. Never silently substitute a remix, concert or video.
use oryva_core::client_track::Track;

pub(crate) fn is_playable(track: &Track) -> bool {
    eligible(track, false)
}

fn eligible(track: &Track, numbered_album_track: bool) -> bool {
    !track.id.is_empty() && track.duration_ms.is_finite() && track.duration_ms > 0.0
        && track.catalog_unavailable != Some(true)
        && track.music_video_type.as_deref() != Some("MUSIC_VIDEO_TYPE_UGC")
        && (numbered_album_track || track.music_video_type.as_deref() != Some("MUSIC_VIDEO_TYPE_OMV"))
}

// YouTube Music lists some official videos as numbered album tracks.
// Only use those within a matched release, never in general search.
pub(crate) fn album_match(title: &str, lead: &str, ms: f64, track: &Track) -> bool {
    eligible(track, true) && (track.duration_ms - ms).abs() <= 4000.
        && versions(title) == versions(&track.title) && base_title(title) == base_title(&track.title)
        && !lead.is_empty() && artist_quality(lead, track) > 0
}

pub(crate) fn normalize(value: &str) -> String {
    let chars: String = value.chars().flat_map(char::to_lowercase)
        .map(|c| if c == 'ё' { 'е' } else if c.is_alphanumeric() { c } else { ' ' }).collect();
    chars.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn phrase(text: &str, word: &str) -> bool {
    let text = text.as_bytes();
    let word = word.as_bytes();
    if word.is_empty() || word.len() > text.len() { return false; }
    text.windows(word.len()).enumerate().any(|(i, part)| part == word
        && (i == 0 || text[i - 1] == b' ')
        && (i + word.len() == text.len() || text[i + word.len()] == b' '))
}

fn versions(title: &str) -> u32 {
    const TAGS: &[&[&str]] = &[
        &["remix", "remixed", "ремикс", "rmx"], &["vip", "v i p"], &["flip", "флип"],
        &["bootleg", "бутлег"], &["mashup", "mash up", "мешап", "мэшап"],
        &["edit", "эдит"], &["slowed", "слоу"], &["reverb", "реверб"],
        &["sped up", "speed up", "spedup", "speedup", "спид ап", "спидап"],
        &["nightcore", "найткор"], &["instrumental", "инструментал"],
        &["acoustic", "акустика"], &["live", "лайв", "концерт"],
        &["cover", "кавер"], &["bass boosted", "bass boost", "басс буст"],
        &["karaoke", "караоке"],
    ];
    let title = normalize(title);
    TAGS.iter().enumerate().fold(0, |mask, (i, names)| {
        if names.iter().any(|name| phrase(&title, name)) { mask | (1 << i) } else { mask }
    })
}

fn presentation_suffix(value: &str) -> bool {
    let value = normalize(value);
    let first = value.split_whitespace().next().unwrap_or_default();
    if ["feat", "ft", "featuring"].contains(&first) { return true; }
    matches!(value.as_str(), "official audio" | "official video" | "official music video" | "audio"
        | "lyrics" | "lyric video" | "music video" | "visualizer" | "official visualizer"
        | "album version" | "single version" | "original mix")
        || (versions(&value) == 0 && value.split_whitespace().all(|word| {
            word.chars().all(|c| c.is_ascii_digit()) || matches!(word, "remaster" | "remastered" | "ремастеринг" | "remastering")
        }) && (phrase(&value, "remaster") || phrase(&value, "remastered") || phrase(&value, "ремастеринг") || phrase(&value, "remastering")))
}

pub(crate) fn base_title(value: &str) -> String {
    let mut title = value.trim();
    loop {
        let open = match title.chars().last() {
            Some(')') => Some('('), Some(']') => Some('['), Some('}') => Some('{'), _ => None,
        };
        if let Some(open) = open
            && let Some(i) = title.rfind(open)
            && presentation_suffix(&title[i + open.len_utf8()..title.len() - 1]) {
            title = title[..i].trim_end();
            continue;
        }
        let mut removed = false;
        for separator in [" - ", " – ", " — ", " | "] {
            if let Some((head, tail)) = title.rsplit_once(separator)
                && presentation_suffix(tail) {
                title = head.trim_end();
                removed = true;
                break;
            }
        }
        if !removed { break; }
    }
    normalize(title)
}

fn romanized(value: &str) -> String {
    let mut out = String::new();
    for c in normalize(value).chars() {
        let latin = match c {
            'а'=>"a",'б'=>"b",'в'=>"v",'г'=>"g",'д'=>"d",'е'=>"e",'ж'=>"zh",'з'=>"z",
            'и'=>"i",'й'=>"y",'к'=>"k",'л'=>"l",'м'=>"m",'н'=>"n",'о'=>"o",'п'=>"p",
            'р'=>"r",'с'=>"s",'т'=>"t",'у'=>"u",'ф'=>"f",'х'=>"h",'ц'=>"ts",'ч'=>"ch",
            'ш'=>"sh",'щ'=>"shch",'ъ'|'ь'=>"",'ы'=>"y",'э'=>"e",'ю'=>"yu",'я'=>"ya",
            'є'=>"ye",'і'=>"i",'ї'=>"yi",'ґ'=>"g",
            _ => { out.push(c); continue; }
        };
        out.push_str(latin);
    }
    out
}

pub fn artist_name_matches(left: &str, right: &str) -> bool {
    let a = normalize(left);
    let b = normalize(right);
    if a.is_empty() || b.is_empty() { return false; }
    if a == b || a.replace(' ', "") == b.replace(' ', "") { return true; }
    if artist_aliases(&a).contains(&b.as_str()) { return true; }
    let a = romanized(left);
    let b = romanized(right);
    // Transliteration is used for exact words only, not substring guesses.
    !a.is_empty() && a == b
}

pub(crate) fn artist_aliases(normalized: &str) -> &'static [&'static str] {
    // Same aliases used by the Electron matcher, without partial substring
    // matching which can turn a tribute performer into the original artist.
    const ALIASES: &[&[&str]] = &[
        &["в цой","виктор цой","цой","кино"], &["лсп","lsp"],
        &["пошлая молли","poshlaya molly"], &["xxxmanera","хххманера"],
        &["og buda","ог буда"], &["scally milano","скалли милано"],
        &["uglystephan","аглистефан"], &["три дня дождя","three days of rain"],
        &["скриптонит","scriptonite","gruppa skryptonite"], &["pharaoh","фараон"],
        &["boulevard depo","бульвар депо"], &["saluki","салуки"], &["markul","маркул"],
        &["oxxxymiron","оксимирон"], &["noize mc","нойз мс"], &["serebro","серебро"],
        &["tatu","t a t u","тату"], &["macan","макан"], &["kizaru","кизару"],
        &["big baby tape","биг бейби тейп","bbtape"], &["егор крид","egor kreed"],
        &["morgenshtern","моргенштерн"], &["mc doni","doni","дони"],
        &["billie eilish","билли айлиш","билли эйлиш"],
        &["siouxxie", "siouxxie sixxsta"],
        &["даня милохин","danya milohin"], &["христина соловій","khrystyna soloviy"],
        &["тоня матвієнко","тоня матвиенко","tonya matvienko","tonya matviienko","антонина петровна матвиенко"],
    ];
    ALIASES.iter().copied().find(|names| names.contains(&normalized)).unwrap_or_default()
}

pub fn release_key(title: &str) -> String {
    romanized(&base_title(title))
}

pub fn same_artist_recording(a: &Track, b: &Track) -> bool {
    if !a.id.is_empty() && a.id == b.id { return true; }
    if a.duration_ms > 0. && b.duration_ms > 0. && (a.duration_ms - b.duration_ms).abs() > 4000. { return false; }
    let title = release_key(&a.title);
    !title.is_empty() && title == release_key(&b.title) && versions(&a.title) == versions(&b.title)
        && artist_quality(&a.artists, b) > 0 && artist_quality(&b.artists, a) > 0
}

#[test]
fn artist_duplicates_preserve_versions_and_different_recordings() {
    let a = Track { id:"el:1".into(), title:"Тест".into(), artists:"ЛСП".into(), duration_ms:180000., ..Default::default() };
    let mut b = Track { id:"sc:2".into(), title:"TEST".into(), artists:"LSP".into(), ..a.clone() };
    assert!(same_artist_recording(&a,&b));
    b.title = "Test (Live)".into();
    assert!(!same_artist_recording(&a,&b));
    b.title = "Test".into();
    b.duration_ms += 6000.;
    assert!(!same_artist_recording(&a,&b));
}

fn split_artists(value: &str) -> Vec<String> {
    let value = value.to_lowercase().replace(" featuring ", ",").replace(" feat. ", ",")
        .replace(" feat ", ",").replace(" ft. ", ",").replace(" & ", ",").replace(" x ", ",");
    value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

fn artist_quality(source: &str, candidate: &Track) -> u32 {
    if normalize(source) == normalize(&candidate.artists) { return 4; }
    if artist_name_matches(source, &candidate.artists) { return 3; }
    let mut credits = split_artists(&candidate.artists);
    if let Some(list) = &candidate.artist_list {
        credits.extend(list.iter().map(|credit| credit.name.clone()));
    }
    let source_names = split_artists(source);
    if !source_names.is_empty() && source_names.iter().all(|name| credits.iter().any(|credit| artist_name_matches(name, credit))) {
        return 2;
    }
    0
}

fn import_title(title: &str) -> String {
    let title = title.trim();
    for (open, close) in [(" [", ']'), (" (", ')')] {
        if let Some((head, note)) = title.strip_suffix(close).and_then(|s| s.rsplit_once(open))
            && normalize(note).starts_with("from ")
            && !note.contains(['[', ']', '(', ')']) {
            return base_title(head);
        }
    }
    base_title(title)
}

pub(crate) fn import_score(title: &str, artist: &str, track: &Track, duration_ms: Option<f64>) -> Option<u32> {
    score(title, artist, track).or_else(|| {
        // Some catalogs credit a featured performer only in the track title.
        let delta = (duration_ms? - track.duration_ms).abs();
        if !delta.is_finite() || delta > 2000. || track.duration_ms <= 0. { return None; }
        let normalized = normalize(&track.title);
        let guests = [" feat ", " ft ", " featuring "].iter()
            .find_map(|sep| normalized.rsplit_once(sep).map(|(_, names)| names))?;
        let names = split_artists(artist);
        if names.len() < 2 || !artist_name_matches(&names[0], track.artists.split(", ").next()?) { return None; }
        if !names[1..].iter().all(|name| artist_quality(name, track) > 0 || phrase(guests, &normalize(name))) { return None; }
        score(title, &names[0], track).map(|_| 110)
    })
}

pub(crate) fn import_query(title: &str, artist: &str) -> String {
    let lead = artist.split(", ").next().unwrap_or_default().trim();
    format!("{lead} {}", import_title(title)).trim().to_owned()
}

// Missing credits allow exact title suggestions only, never automatic approval.
pub(crate) fn review_score(title: &str, artist: &str, track: &Track) -> Option<u32> {
    if !is_playable(track) || versions(title) != versions(&track.title) { return None; }
    let a = base_title(title);
    let b = base_title(&track.title);
    if a.is_empty() || b.is_empty() { return None; }
    let same_title = a == b || a == import_title(&track.title) || b == import_title(title);
    if artist.is_empty() { return same_title.then_some(50); }
    let quality = artist_quality(artist, track);
    if quality == 0 {
        let lead = split_artists(artist).into_iter().next()?;
        return (same_title && artist_quality(&lead, track) > 0).then_some(65);
    }
    if same_title { return Some(55 + quality * 8); }
    let left: std::collections::BTreeSet<_> = a.split_whitespace().collect();
    let right: std::collections::BTreeSet<_> = b.split_whitespace().collect();
    let overlap = 100 * left.intersection(&right).count() / left.union(&right).count();
    (overlap >= 67).then_some((overlap / 2) as u32 + quality * 10)
}

pub(crate) fn same_recording_label(title: &str, artist: &str, track: &Track) -> bool {
    related_release(title, artist, track) && base_title(title) == base_title(&track.title)
}

pub(crate) fn related_release(title: &str, artist: &str, track: &Track) -> bool {
    versions(title) == versions(&track.title) && artist_quality(artist, track) > 0
}

pub(crate) fn score(title: &str, artist: &str, track: &Track) -> Option<u32> {
    if !is_playable(track) || versions(title) != versions(&track.title) { return None; }
    let quality = artist_quality(artist, track);
    let title_clean = base_title(title);
    if title_clean.is_empty() || normalize(artist).is_empty() { return None; }
    if quality > 0 && title_clean == base_title(&track.title) {
        return Some(100 + quality * 5 + u32::from(normalize(title) == normalize(&track.title)));
    }
    // SoundCloud often embeds the real credit in "Artist - Track".
    // Only accept an exact title and an explicitly matching prefix.
    for delimiter in [" - ", " – ", " — "] {
        if let Some((prefix, suffix)) = track.title.split_once(delimiter)
            && artist_name_matches(artist, prefix) && title_clean == base_title(suffix) {
            return Some(90 + quality);
        }
    }
    None
}

// Imports need to distinguish editions even when a chart allows a remaster.
pub(crate) fn import_version_matches(left: &str, right: &str) -> bool {
    fn edition(title: &str) -> Vec<String> {
        let text = normalize(title);
        let mut words = Vec::new();
        for word in text.split_whitespace() {
            if matches!(word, "remaster" | "remastered" | "remastering" | "ремастер" | "ремастеринг"
                | "demo" | "демо" | "extended" | "расширенная" | "радиоверсия" | "акустическая"
                | "концертная" | "замедленная" | "ускоренная" | "инструментальная") {
                words.push(word.to_owned());
            }
        }
        if !words.is_empty() || versions(title) != 0 {
            words.extend(text.split_whitespace().filter(|w| w.len() == 4 && w.parse::<u16>().is_ok()).map(str::to_owned));
        }
        words
    }
    versions(left) == versions(right) && edition(left) == edition(right)
}

pub(crate) fn select(title: &str, artist: &str, candidates: impl IntoIterator<Item = Track>) -> Option<Track> {
    let mut best: Option<(u32, Track)> = None;
    for track in candidates {
        let Some(score) = score(title, artist, &track) else { continue };
        if best.as_ref().is_none_or(|(current, _)| score > *current) {
            best = Some((score, track));
        }
    }
    best.map(|(_, track)| track)
}

/// Search using the leading artist and presentation-clean title, like
/// Electron's stand-in search. Ranking still checks the full original credits,
/// recording version and duration before accepting a candidate.
pub(crate) fn playback_search_query(source: &Track) -> String {
    let artists = split_artists(&source.artists);
    let artist = artists.first().map_or(source.artists.trim(), String::as_str);
    format!("{} {}", artist, base_title(playback_title(source))).trim().to_owned()
}

// Some video rows include the artist twice (channel and title). Strip only
// a credit confirmed by the row itself, never a generic hyphenated title.
fn playback_title(source: &Track) -> &str {
    for delimiter in [" - ", " – ", " — "] {
        if let Some((credit, title)) = source.title.split_once(delimiter)
            && artist_name_matches(credit, &source.artists) && !title.trim().is_empty() {
            return title;
        }
    }
    &source.title
}

// Uploader names can differ from the recording credit. Accept an explicit
// artist in the title only with a tight time match and the same version.
fn embedded_playback_credit(title: &str, artist: &str, track: &Track, delta: f64) -> Option<u32> {
    if delta > 1_000. || !is_playable(track) || versions(title) != versions(&track.title) {
        return None;
    }
    let expected = base_title(title);
    if expected.is_empty() { return None; }
    let matches = |name: &str, song: &str| {
        // Soundtrack videos can credit the entire cast before the dash,
        // while the player only lists the lead. Require the same lead and
        // all original credits, even when the channel is a publisher.
        let source = split_artists(artist);
        let credits = split_artists(name);
        if !artist_name_matches(artist, name.trim()) && !(source.first().zip(credits.first())
            .is_some_and(|(a, b)| artist_name_matches(a, b))
            && source.iter().all(|a| credits.iter().any(|b| artist_name_matches(a, b)))) {
            return false;
        }
        let song = song.trim();
        if expected == base_title(song) { return true; }
        let Some((head, suffix)) = song.rsplit_once(" (") else { return false };
        let suffix = suffix.to_lowercase();
        ["from \"", "lyrics from the movie \""]
            .iter().any(|prefix| suffix.strip_prefix(prefix).and_then(|s| s.strip_suffix("\")"))
                .is_some_and(|film| !film.is_empty() && !film.contains('"')))
            && expected == base_title(head)
    };
    for sep in ["- ", "– ", "— ", " -", " –", " —"] {
        if track.title.split_once(sep).is_some_and(|(name, song)| matches(name, song)) {
            return Some(85);
        }
    }
    let lower = track.title.to_lowercase();
    lower.rsplit_once(" by ").filter(|(song, name)| matches(name, song)).map(|_| 85)
}

/// Missing timing requires independently matching album, year and credits.
pub(crate) fn playback_candidates(source: &Track, candidates: impl IntoIterator<Item = Track>) -> Vec<Track> {
    let timed = source.duration_ms.is_finite() && source.duration_ms > 0.;
    let title = playback_title(source);
    let artists = split_artists(&source.artists);
    let mut ranked: Vec<_> = candidates.into_iter().filter_map(|track| {
        if track.id == source.id || source.explicit.zip(track.explicit).is_some_and(|(a,b)| a != b)
            || !import_version_matches(title, &track.title) { return None; }
        let album = source.album.as_ref().zip(track.album.as_ref()).is_some_and(|(a,b)|
            !normalize(&a.title).is_empty() && normalize(&a.title) == normalize(&b.title));
        let year = |s: &Option<String>| s.as_deref()?.get(..4)?.parse::<u16>().ok().filter(|y| *y >= 1800);
        let same_year = year(&source.release_date).zip(year(&track.release_date)).is_some_and(|(a,b)| a == b);
        if !timed && !(album && same_year && !artists.is_empty()
            && normalize(&source.artists) == normalize(&track.artists)
            && base_title(title) == base_title(&track.title)) { return None; }
        let delta = if timed { (source.duration_ms - track.duration_ms).abs() } else { 0. };
        if timed && (delta > 4000. || delta > source.duration_ms * 0.1) { return None; }
        let rank = score(title, &source.artists, &track)
            .or_else(|| embedded_playback_credit(title, &source.artists, &track, delta)).or_else(|| {
            // A featured artist may only appear in the other service's title.
            // Require explicit evidence for every missing credit and a tight
            // duration match, and rank behind a full metadata match.
            if artists.len() < 2 || delta > 2_000.0 { return None; }
            let normalized = normalize(&track.title);
            let guests = [" feat ", " ft ", " featuring "].iter()
                .find_map(|sep| normalized.rsplit_once(sep).map(|(_, names)| names))?;
            if !artists[1..].iter().all(|artist| phrase(guests, &normalize(artist))) { return None; }
            score(title, &artists[0], &track).map(|_| 80)
        })?;
        let rank = rank + u32::from(album) * 5 + u32::from(same_year) * 2 + u32::from(delta <= 1000.) * 6;
        Some((rank, delta, track))
    }).collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut seen = std::collections::HashSet::new();
    if !timed {
        let shortest = ranked.iter().map(|(_, _, t)| t.duration_ms).fold(f64::INFINITY, f64::min);
        if ranked.iter().any(|(_, _, t)| t.duration_ms - shortest > 2000.) { return Vec::new(); }
    }
    ranked.into_iter().map(|(_, _, track)| track).filter(|track| seen.insert(track.id.clone()))
        .take(crate::audio_sources::MAX_CANDIDATES).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track(id: &str, title: &str, artists: &str) -> Track {
        Track { id: id.into(), title: title.into(), artists: artists.into(), duration_ms: 180_000.0, ..Default::default() }
    }

    #[test]
    fn import_review_requires_artist_and_version_evidence() {
        assert_eq!(review_score("Вперёд", "Группа", &track("1", "Вперед", "Другая")), None);
        assert_eq!(review_score("One Two Three", "A", &track("2", "One Two Three (Live)", "A")), None);
        assert_eq!(review_score("Вперёд", "Группа, Гость", &track("3", "Вперед", "Группа")), Some(65));
    }

    #[test]
    fn soundtrack_credits_preserve_lead_version_and_duration() {
        let source = track("1", "Song", "Lead");
        let mut long = track("2", "Lead, Guest - Song (From \"Film\")", "Publisher");
        long.duration_ms += 1_001.;
        let hits = playback_candidates(&source, [
            long, track("3", "Lead, Guest - Song (From \"Film\")", "Publisher"),
            track("4", "Other, Lead - Song (From \"Film\")", "Publisher"),
            track("5", "Lead, Guest - Song (Live)", "Publisher"),
            track("6", "Lead, Guest - Song (Other)", "Publisher"),
        ]);
        assert_eq!(hits.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["3"]);
    }

    #[test]
    fn playback_credits_require_matching_version_artist_and_duration() {
        let source = track("sc:1", "Song", "Artist");
        let mut long = track("sc:2", "Song by Artist", "Uploader");
        long.duration_ms += 1_001.;
        let mut unavailable = track("sc:3", "Artist- Song", "Uploader");
        unavailable.catalog_unavailable = Some(true);
        let matches = playback_candidates(&source, [
            long, unavailable, track("1", "Song BY Artist", "Uploader"),
            track("2", "Artist- Song", "Uploader"), track("3", "Song by Other", "Uploader"),
            track("4", "Song (Remix) by Artist", "Uploader"),
            track("5", "Artist- Song (Acoustic Version)", "Uploader"),
        ]);
        assert_eq!(matches.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["1", "2"]);
        assert!(artist_name_matches("siouxxie", "Siouxxie Sixxsta"));
    }

    #[test]
    fn playback_matches_duplicate_credit_and_guest_in_title() {
        let video = track("yt:1", "Artist — Song (Official Audio)", "Artist");
        assert_eq!(playback_search_query(&video), "artist song");
        assert_eq!(playback_candidates(&video, [track("sc:1", "Song", "Artist")]).len(), 1);
        let duet = track("yt:2", "Song", "Artist, Guest");
        let candidates = playback_candidates(&duet, [
            track("sc:1", "Song (feat. Guest)", "Artist"),
            track("sc:2", "Song (feat. Another)", "Artist"),
            track("sc:3", "Song (Live) (feat. Guest)", "Artist"),
            track("sc:4", "Song (feat. Guest)", "Other"),
        ]);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "sc:1");
    }

    #[test]
    fn playback_search_clean_title_preserves_recording_variant() {
        let source = track("sc:1", "Song (Remix) (feat. Guest)", "Artist, Guest");
        assert_eq!(playback_search_query(&source), "artist song remix");
    }

    #[test]
    fn untimed_playback_requires_album_year_and_no_conflicting_timeline() {
        let mut source = track("source","Song","Artist");
        source.duration_ms = 0.;
        let mut candidate = track("a","Song","Artist");
        assert!(playback_candidates(&source,[candidate.clone()]).is_empty());
        source.album = Some(oryva_core::catalog::AlbumCredit { id: "album".into(), title: "Record".into() });
        candidate.album = source.album.clone();
        assert!(playback_candidates(&source,[candidate.clone()]).is_empty());
        source.release_date = Some("2023".into());
        candidate.release_date = Some("2023-02-01".into());
        assert_eq!(playback_candidates(&source,[candidate.clone()]).len(),1);
        let different = Track { id: "b".into(), duration_ms: candidate.duration_ms+10000., ..candidate.clone() };
        assert!(playback_candidates(&source,[candidate,different]).is_empty());
    }

    #[test]
    fn playback_standins_reject_versions_previews_and_duplicates() {
        let original = track("yt:original", "Song", "Artist");
        let mut preview = track("sc:1", "Song", "Artist");
        preview.duration_ms = 30_000.0;
        let mut longer = track("sc:2", "Song", "Artist");
        longer.duration_ms = 201_000.0;
        let good = track("sc:3", "Artist - Song", "Uploader");
        let exact = track("sc:4", "Song", "Artist");
        let candidates = playback_candidates(&original, vec![preview, longer,
            track("sc:5", "Song (Remix)", "Artist"), track("sc:6", "Song", "Other"),
            good.clone(), exact.clone(), exact.clone()]);
        assert_eq!(candidates.iter().map(|track| track.id.as_str()).collect::<Vec<_>>(), ["sc:4", "sc:3"]);
    }

    #[test]
    fn presentation_suffixes_and_collaborators_match() {
        let candidate = track("good", "Песня! (Official Audio)", "Артист 1, Артист 2");
        assert_eq!(select("Песня", "Артист 1 & Артист 2", [candidate]).unwrap().id, "good");
        let candidate = track("remaster", "Song (2011 Remastered)", "Band");
        assert_eq!(select("Song", "Band", [candidate]).unwrap().id, "remaster");
    }

    #[test]
    fn rejects_different_recordings_and_unrelated_artist() {
        assert!(select("Song", "Band", [
            track("live", "Song (Live)", "Band"),
            track("remix", "Song (Remix)", "Band"),
            track("cover", "Song", "Band Tribute"),
        ]).is_none());
        assert_eq!(select("Song (Sped Up)", "Band", [
            track("plain", "Song", "Band"),
            track("sped", "Song (Sped Up)", "Band"),
        ]).unwrap().id, "sped");
    }

    #[test]
    fn exact_recording_beats_presentation_variant() {
        let mut video = track("video", "Song", "Band");
        video.music_video_type = Some("MUSIC_VIDEO_TYPE_OMV".into());
        assert_eq!(select("Song", "Band", [video, track("variant", "Song (Official Audio)", "Band"), track("exact", "Song", "Band")]).unwrap().id, "exact");
    }

    #[test]
    fn cyrillic_aliases_and_explicit_prefix_match() {
        assert_eq!(select("Песня", "Егор Крид", [track("alias", "Песня", "Egor Kreed")]).unwrap().id, "alias");
        assert_eq!(select("Song", "Band", [track("prefix", "Band - Song", "Band account")]).unwrap().id, "prefix");
        assert!(select("Song", "Band", [track("wrong", "Other - Song", "Other")]).is_none());
    }
}
