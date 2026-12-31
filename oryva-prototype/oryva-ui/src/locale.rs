//! Device preference, like Electron's localStorage: available before sign-in.
use crate::{Language, MainWindow, desktop::profile_dir};
use icu_locale_core::Locale;
use icu_plurals::{PluralCategory, PluralRules};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::{collections::HashMap, fs, sync::LazyLock};

// Oryva e88f753: options.tsx order, locale names, then English msgid + translations.
const COPY: &str = include_str!("../assets/interface.tsv");
static COUNTRIES: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    include_str!("../assets/country-names.tsv").lines()
        .filter_map(|row| row.split_once('\t')).collect()
});
static ROWS: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    COPY.lines()
        .skip(2)
        .filter_map(|line| Some((line.split_once('\t')?.0, line)))
        .collect()
});

pub(super) fn code(index: usize) -> Option<&'static str> {
    COPY.lines().next()?.split('\t').nth(index)
}

pub(super) fn index(code: &str) -> Option<usize> {
    // A manually selected novelty locale must survive reopening the app.
    let normalized = code.to_ascii_lowercase();
    if let Some(i) = COPY.lines().next()?.split('\t').position(|key| key == normalized.as_str()) {
        return Some(i);
    }
    let code = code.split(['-', '_', '.']).next()?.to_ascii_lowercase();
    let code = if code == "ua" { "uk" } else { &code };
    COPY.lines().next()?.split('\t').position(|key| key == code)
}

pub(super) fn lookup(index: usize, source: &str) -> &str {
    ROWS.get(source)
        .and_then(|line| line.split('\t').nth(index))
        .unwrap_or(source)
}

pub(super) fn stream_rows<'a>(
    language: usize,
    current: &'a oryva_platform::streaming::StreamFormat,
    choices: impl Iterator<Item = &'a oryva_platform::streaming::StreamFormat>,
) -> Vec<crate::StreamRow> {
    let t = |key: &'static str| lookup(language, key);
    let mut formats = vec![(-1, current)];
    formats.extend(choices.map(|f| (f.id as i32, f)));
    formats.sort_by_key(|(_, f)| (f.rank(), f.id));
    let best = formats.last().filter(|(_, f)| f.rank() > current.rank()).map_or(-1, |(i, _)| *i);
    let mut rows = vec![crate::StreamRow {
        title: t("Automatic").into(), detail: t("Best available").into(), index: best,
    }];
    for (index, f) in formats {
        let rate = format!("{} {}", f.kbps, t("kbps"));
        let codec = f.codec.as_str();
        let mut detail;
        let title = if f.lossless_codec() {
            detail = t("codec").to_owned();
            if f.bits.is_some_and(|b| b >= 24) && f.hz.is_some_and(|h| h > 48000) {
                format!("Hi-Res {codec}")
            } else {
                codec.to_owned()
            }
        } else if f.kbps > 0 {
            detail = codec.to_owned();
            rate
        } else {
            detail = t("Bitrate unknown").to_owned();
            codec.to_owned()
        };
        if !f.container.is_empty() && f.container != codec { detail.push_str(&format!(" · {}", f.container)); }
        if let Some(bits) = f.bits.filter(|_| f.lossless_codec()) { detail.push_str(&format!(" · {bits} {}", t("bit"))); }
        if let Some(hz) = f.hz {
            let mut khz = (hz as f64 / 1000.).to_string();
            if language != 0 { khz = khz.replace('.', ","); }
            let separator = if f.bits.is_some() { " / " } else { " · " };
            detail.push_str(&format!("{separator}{khz} {}", t("kHz")));
        }
        if f.lossless_codec() && f.kbps > 0 { detail.push_str(&format!(" · ≈{} {}", f.kbps, t("kbps"))); }
        if let Some(channels) = f.channels { detail.push_str(&format!(" · ×{channels}")); }
        rows.push(crate::StreamRow { title: title.into(), detail: detail.into(), index });
    }
    rows
}

#[test]
fn quality_rows_preserve_source_indices_and_distinguish_hi_res() {
    use oryva_platform::streaming::StreamFormat;
    let mp3 = StreamFormat { codec: "MP3".into(), kbps: 320, ..Default::default() };
    let flac = StreamFormat { id: 8, codec: "FLAC".into(), kbps: 850, bits: Some(16), hz: Some(44100), ..Default::default() };
    let hires = StreamFormat { id: 9, bits: Some(24), hz: Some(192000), ..flac.clone() };
    let rows = stream_rows(2, &mp3, [&hires, &flac].into_iter());
    assert_eq!(rows[0].title, "Автоматическое");
    assert_eq!(rows[0].index, 9);
    assert_eq!(rows[2].index, 8);
    assert_eq!(rows[1].title, "320 кбит/с");
    assert_eq!(rows[1].index, -1);
    assert!(rows[2].detail.contains("16 бит / 44,1 кГц"));
    assert_eq!(rows[3].title, "Hi-Res FLAC");
    assert!(rows.iter().all(|r| !r.title.contains("Lossless")));
    assert_eq!(stream_rows(0, &hires, [&mp3].into_iter())[0].index, -1);
    let opus = StreamFormat { id: 251, codec: "Opus".into(), bits: Some(16), ..Default::default() };
    let rows = stream_rows(0, &opus, [&flac, &hires].into_iter());
    assert_eq!(rows[1].index, -1);
    assert_eq!(rows[1].detail, "Bitrate unknown");
    assert_eq!(rows[2].index, 8);
    assert_eq!(rows[3].index, 9);
}

pub(super) fn imported_title(locale: usize, provider: &str, title: &str) -> Option<&'static str> {
    let key = match provider {
        "spotify" => "Liked Songs from Spotify",
        "yandex" => "Music from Yandex",
        "element" => "Liked Songs from Element",
        _ => return None,
    };
    let normalize = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let title = normalize(title);
    let legacy = provider == "spotify" && {
        let parts = title.split_once(['|', '-', '–', '—', ':', '·']);
        let name = match parts {
            Some((a, b)) if a.trim() == "spotify" => b.trim(),
            Some((a, b)) if b.trim() == "spotify" => a.trim(),
            _ => title.strip_suffix(" from spotify").unwrap_or(&title),
        };
        matches!(name, "liked songs" | "likes songs" | "liked tracks" | "likes tracks" | "liked music" | "likes music")
    };
    (legacy || ROWS.get(key)?.split('\t').any(|s| normalize(s) == title)).then(|| lookup(locale, key))
}

pub(super) fn matches(source: &str, query: &str) -> bool {
    !source.is_empty()
        && ROWS.get(source).is_some_and(|row| {
            row.split('\t')
                .any(|text| text.to_lowercase().contains(query))
        })
}

// common.{songs,tracks}_{one,few,many,other}, including number-last locales.
const COUNTS: &str = include_str!("../assets/song-counts.tsv");
pub(super) fn media_count(language: usize, count: i32, tracks: bool) -> SharedString {
    media_label(COUNTS, language, count, tracks)
}

fn media_label(table: &str, language: usize, count: i32, tracks: bool) -> SharedString {
    let row = table
        .lines()
        .nth(language)
        .unwrap_or_else(|| table.lines().next().unwrap());
    let mut fields = row.split('\t');
    let code = fields.next().unwrap();
    let locale = if code == "ru-x-flip" { "ru" } else { code }.parse::<Locale>().unwrap();
    let category = PluralRules::try_new_cardinal(locale.into())
        .map(|rules| rules.category_for(count))
        .unwrap_or(PluralCategory::Other);
    let column = match category {
        PluralCategory::One => 0,
        PluralCategory::Few => 1,
        PluralCategory::Many => 2,
        _ => 3,
    };
    fields
        .nth(if tracks { column + 4 } else { column })
        .unwrap()
        .replace("{count}", &count.to_string())
        .into()
}

// Locale, date pattern and twelve abbreviated months in interface.tsv order.
// Keep the catalog calendar day even when the device is west of UTC.
fn release_date(language: usize, raw: &str) -> SharedString {
    use chrono::Datelike;
    let Ok(day) = raw.parse::<chrono::NaiveDate>() else { return raw.into() };
    let formats = include_str!("../assets/release-dates.tsv");
    let row = formats.lines().nth(language).unwrap_or_else(|| formats.lines().next().unwrap());
    let mut fields = row.split('\t').skip(1);
    let Some(pattern) = fields.next() else { return raw.into() };
    let Some(month) = fields.nth(day.month0() as usize) else { return raw.into() };
    pattern.replace("{m}", month)
        .replace("{d}", &day.day().to_string())
        .replace("{y}", &day.year().to_string()).into()
}

pub(super) fn player_release(language: usize, raw: &str) -> (SharedString, SharedString) {
    use chrono::Datelike;
    let normalized = raw.trim().split(['T', ' ']).next().unwrap_or_default().replace('/', "-");
    let raw = normalized.as_str();
    let empty = (SharedString::default(), SharedString::default());
    if raw.len() == 4 && raw.parse::<u16>().is_ok_and(|y| y >= 1000) {
        return (raw.into(), SharedString::default());
    }
    if raw.len() == 7 && raw.as_bytes()[4] == b'-'
        && raw.get(5..).and_then(|s| s.parse::<u8>().ok()).is_some_and(|m| (1..=12).contains(&m)) {
        return player_release(language, &raw[..4]);
    }
    let Ok(day) = raw.parse::<chrono::NaiveDate>() else { return empty };
    if day.year() < 1000 { return empty; }
    let year = day.year().to_string();
    let label = if matches!(COPY.lines().next().unwrap().split('\t').nth(language), Some("ru" | "ru-x-flip")) {
        let months = ["января", "февраля", "марта", "апреля", "мая", "июня",
            "июля", "августа", "сентября", "октября", "ноября", "декабря"];
        format!("{} {}", day.day(), months[day.month0() as usize])
    } else {
        release_date(language, raw).split(&year).next().unwrap_or_default()
            .trim_end_matches([' ', ',']).to_owned()
    };
    (year.into(), label.into())
}

#[test]
fn player_release_labels() {
    assert_eq!(player_release(2, "2024-02-29T00:00:00Z"), ("2024".into(), "29 февраля".into()));
    assert_eq!(player_release(0, "1999-12-05"), ("1999".into(), "Dec 5".into()));
    assert_eq!(player_release(2, "2001"), ("2001".into(), "".into()));
    assert_eq!(player_release(2, "2001-09"), ("2001".into(), "".into()));
    assert_eq!(player_release(2, "2001/09/07 00:00:00"), ("2001".into(), "7 сентября".into()));
    assert_eq!(player_release(2, "2025-02-29"), Default::default());
}

fn member_since(language: usize, raw: &str) -> SharedString {
    let date = release_date(language, raw);
    if let Some((head, tail)) = date.split_once(' ') {
        match COPY.lines().next().unwrap().split('\t').nth(language) {
            Some("ru" | "ru-x-flip") => return format!("в Oryva с {tail}").into(),
            Some("uk") => return format!("в Oryva з {tail}").into(),
            Some("en") => if let Some((_, year)) = tail.split_once(", ") {
                return format!("On Oryva since {head} {year}").into();
            },
            _ => {}
        }
    }
    format!("{}: {date}", lookup(language, "Registration date")).into()
}

fn profile_stat(language: usize, raw: &str, duration: bool) -> SharedString {
    format_stat(language, raw, if duration { Stat::Minutes } else { Stat::Number })
}

enum Stat { Number, Minutes, Plays }

pub(super) fn artist_stat(language: usize, stat: Option<oryva_platform::catalog::ArtistStat>) -> SharedString {
    use oryva_platform::catalog::ArtistStat;
    match stat {
        Some(ArtistStat::Plays(n)) => artist_plays(language, n),
        Some(ArtistStat::MonthlyListeners(n)) => {
            if matches!(COPY.lines().next().unwrap().split('\t').nth(language), Some("ru" | "ru-x-flip")) {
                for (unit, suffix) in [(1e9, "млрд"), (1e6, "млн"), (1e3, "тыс.")] {
                    if n >= unit {
                        let value = ((n / unit * 100.).round() / 100.).to_string().replace('.', ",");
                        return format!("{value} {suffix} слушателей в месяц").into();
                    }
                }
                let count = n as u64;
                let noun = match (count % 100, count % 10) {
                    (11..=14, _) => "слушателей",
                    (_, 1) => "слушатель",
                    (_, 2..=4) => "слушателя",
                    _ => "слушателей",
                };
                return format!("{count} {noun} в месяц").into();
            }
            let number = format_stat(language, &(n as u64).to_string(), Stat::Number);
            format!("{}: {number}", lookup(language, "Monthly listeners")).into()
        }
        None => SharedString::default(),
    }
}

#[test]
fn monthly_artist_label() {
    use oryva_platform::catalog::ArtistStat;
    assert_eq!(artist_stat(2, ArtistStat::monthly("1.87M monthly audience")), "1,87 млн слушателей в месяц");
    assert_eq!(artist_stat(2, ArtistStat::monthly("22 monthly listeners")), "22 слушателя в месяц");
}

pub(super) fn artist_plays(language: usize, count: f64) -> SharedString {
    let units = match COPY.lines().next().unwrap().split('\t').nth(language) {
        Some("sr") => [" млрд.", " мил.", " хиљ."],
        Some("ru" | "ru-x-flip") => [" млрд", " млн", " тыс."],
        Some("uk") => [" млрд", " млн", " тис."],
        _ => ["B", "M", "K"],
    };
    for (unit, suffix) in [1e9, 1e6, 1e3].into_iter().zip(units) {
        if count >= unit {
            let value = (count / unit * 10.).round() / 10.;
            let plays = if language == 0 { "plays" } else { lookup(language, "play many") };
            let mut value = value.to_string();
            if suffix.starts_with(' ') { value = value.replace('.', ","); }
            return format!("{value}{suffix} {plays}").into();
        }
    }
    format_stat(language, &(count as u64).to_string(), Stat::Plays)
}

fn format_stat(language: usize, raw: &str, stat: Stat) -> SharedString {
    let Ok(value) = raw.parse::<u64>() else { return "—".into() };
    let code = COPY.lines().next().unwrap().split('\t').nth(language).unwrap_or("en");
    let code = if code == "ru-x-flip" { "ru" } else { code };
    let number = |n: u64| {
        let separator = match code {
            "de" | "es" | "it" | "tr" | "pt" | "nl" | "sr" | "hr" | "ro" => '.',
            "fr" => '\u{202f}',
            "en" => ',',
            _ => '\u{a0}',
        };
        let mut digits = n.to_string();
        if n >= 10_000 || !matches!(code, "es" | "pl" | "et" | "bg") {
            for i in (1..digits.len()).rev().skip(2).step_by(3) {
                digits.insert(i, separator);
            }
        }
        digits
    };
    if matches!(stat, Stat::Number) { return number(value).into(); }
    let rules = PluralRules::try_new_cardinal(code.parse::<Locale>().unwrap().into()).ok();
    let unit = |n: u64, name: &str| {
        let form = match rules.as_ref().map(|r| r.category_for(n)) {
            Some(PluralCategory::One) => "one",
            Some(PluralCategory::Few) => "few",
            Some(PluralCategory::Many) => "many",
            _ => "other",
        };
        let key = format!("{name} {form}");
        let suffix = if language == 0 {
            match name {
                "hour" => "hr",
                "play" if n == 1 => "play",
                "play" => "plays",
                _ => "min",
            }
        } else { lookup(language, &key) };
        format!("{} {suffix}", number(n))
    };
    if matches!(stat, Stat::Plays) { return unit(value, "play").into(); }
    let minutes = unit(value % 60, "minute");
    if value < 60 { minutes.into() } else { format!("{} {minutes}", unit(value / 60, "hour")).into() }
}

pub(super) fn install(ui: &MainWindow) {
    let path = profile_dir().ok().map(|dir| dir.join("locale"));
    let selected = path
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok())
        .or_else(|| {
            let root = path.as_ref()?.parent()?.parent()?;
            fs::read_to_string(root.join("lane-slint/locale")).ok()
        })
        .and_then(|code| index(code.trim()))
        .or_else(|| sys_locale::get_locales().find_map(|code| index(&code)))
        .unwrap_or(0);
    let language = ui.global::<Language>();
    language.set_country_size(oryva_platform::catalog::COUNTRY_TRACKS as i32);
    language.on_country_name(|i, code, fallback| {
        COUNTRIES.get(code.as_str()).and_then(|row| row.split('\t').nth(i as usize))
            .map(SharedString::from).unwrap_or(fallback)
    });
    language.on_profile_stat(|i, raw, duration| profile_stat(i as usize, &raw, duration));
    language.on_play_count(|i, raw| format_stat(i as usize, &raw, Stat::Plays));
    language.on_release_date(|i, raw| release_date(i as usize, &raw));
    language.on_member_since(|i, raw| member_since(i as usize, &raw));
    language.on_history_count(|i, count| media_label(include_str!("../assets/history-counts.tsv"), i as usize, count, false));
    language.on_history_duration(|i, minutes| {
        let template = if minutes >= 60 { "{h} h {m} min" } else { "{m} min" };
        lookup(i as usize, template).replace("{h}", &(minutes / 60).to_string())
            .replace("{m}", &(minutes % 60).to_string()).into()
    });
    language.on_song_count(|i, count| media_count(i as usize, count, false));
    language.on_track_count(|i, count| media_count(i as usize, count, true));
    language.on_match_count(|i, count, total| {
        lookup(i as usize, "{count} of {total}")
            .replace("{count}", &count.to_string())
            .replace("{total}", &total.to_string())
            .into()
    });
    language.on_imported_title(|i, provider, title| {
        imported_title(i as usize, &provider, &title).map(SharedString::from).unwrap_or(title)
    });
    language.on_translate(|i, source, argument| {
        let text = lookup(i as usize, &source);
        if argument.is_empty() {
            return text.into();
        }
        // Never interpret placeholders inside an address or search query.
        let token = ["{step}", "{seconds}", "{email}", "{query}", "{size}", "{count}", "{name}", "{device}"]
            .into_iter()
            .find(|token| source.contains(token));
        match token {
            Some(key) => text.replace("{total}", "2").replace(key, &argument).into(),
            None => text.into(),
        }
    });
    let names = COPY
        .lines()
        .nth(1)
        .unwrap()
        .split('\t')
        .map(SharedString::from)
        .collect::<Vec<_>>();
    language.set_names(ModelRc::new(VecModel::from(names)));
    language.set_selected(selected as i32);
    let weak = ui.as_weak();
    language.on_select(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(code) = code(i as usize) else {
            return;
        };
        ui.global::<Language>().set_selected(i);
        let app = ui.global::<crate::App>();
        if app.get_page() == 3 {
            app.invoke_filter_library();
        }
        if let Some(path) = &path {
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir).and_then(|_| fs::write(path, code));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_picker_uses_native_names_and_keeps_first_translation() {
        let names = COPY.lines().nth(1).unwrap().split('\t').collect::<Vec<_>>();
        assert_eq!(names.len(), COPY.lines().next().unwrap().split('\t').count());
        assert_eq!(&names[..3], &["English", "Español", "Русский"]);
        assert_eq!(lookup(2, "Sign-in is unavailable in this build."), "В этой сборке вход недоступен.");
    }

    #[test]
    fn history_uses_localized_counts_and_time_units() {
        let history = include_str!("../assets/history-counts.tsv");
        for (i, code) in COPY.lines().next().unwrap().split('\t').enumerate() {
            let row = history.lines().nth(i).unwrap();
            assert_eq!(row.split('\t').next(), Some(code));
            assert_eq!(row.matches("{count}").count(), 4);
            assert!(lookup(i, "{h} h {m} min").contains("{m}"));
            assert!(lookup(i, "{h} h {m} min").contains("{h}"));
        }
        let sr = index("sr").unwrap();
        assert_eq!(media_label(history, sr, 2, false), "Преслушане 2 нумере");
        assert_eq!(media_label(history, sr, 11, false), "Преслушано 11 нумера");
        assert_eq!(lookup(sr, "Individual tracks"), "Појединачне нумере");
    }

    #[test]
    fn short_dates_follow_the_selected_language() {
        for (i, code) in COPY.lines().next().unwrap().split('\t').enumerate() {
            let row = include_str!("../assets/release-dates.tsv").lines().nth(i).unwrap();
            assert_eq!(row.split('\t').next(), Some(code));
            let months: Vec<_> = row.split('\t').skip(2).collect();
            assert_eq!(months.len(), 12);
            for (index, month) in months.iter().enumerate() {
                assert_eq!(month.chars().count(), 3, "{code}: {month}");
                assert!(!months[..index].contains(month), "{code}: {month}");
                let raw = format!("2026-{:02}-05", index + 1);
                assert!(release_date(i, &raw).contains(*month));
            }
            assert!(release_date(i, "2024-02-29").contains("2024"));
        }
        assert_eq!(release_date(0, "2026-12-05"), "Dec 5, 2026");
        assert_eq!(member_since(0, "2026-12-05"), "On Oryva since Dec 2026");
        assert_eq!(release_date(2, "2026-12-05"), "5 дек 2026");
        assert_eq!(member_since(2, "2026-12-05"), "в Oryva с дек 2026");
        assert_eq!(release_date(2, "2025-02-29"), "2025-02-29");
    }

    #[test]
    fn imported_defaults_follow_locale_without_renaming_custom_playlists() {
        let sr = index("sr").unwrap();
        assert_eq!(imported_title(sr, "spotify", "Likes Songs | Spotify"), Some("Омиљене песме са Spotify-а"));
        assert_eq!(imported_title(sr, "yandex", "Music from Yandex"), Some("Музика из Yandex-а"));
        assert_eq!(imported_title(sr, "", "Music from Yandex"), None);
        assert_eq!(imported_title(sr, "spotify", "Liked Songs · Morning"), None);
        assert_eq!(imported_title(2, "spotify", "Liked Songs · Spotify"), Some("Избранное из Spotify"));
    }

    #[test]
    fn my_tracks_import_and_removal_follow_locale() {
        let ru = index("ru").unwrap();
        assert_eq!(lookup(ru, "Added {count}").replace("{count}", "1"), "Добавлено: 1");
        assert_eq!(lookup(ru, "Delete"), "Удалить");
    }

    #[test]
    fn interface_has_one_row_for_every_literal_translation() {
        assert_eq!(ROWS.len(), COPY.lines().skip(2).count());
        for source in [include_str!("../ui/app.slint"), include_str!("../ui/settings.slint"),
            include_str!("../ui/chrome.slint"), include_str!("../ui/appearance-picker.slint"),
            include_str!("../ui/login.slint"), include_str!("../ui/menu.slint"),
            include_str!("../ui/overlay.slint"), include_str!("../ui/player.slint"),
            include_str!("../ui/settings-equalizer.slint"), include_str!("../ui/source-badge.slint")] {
            for call in ["Language.t(\"", "Language.format(\""] {
                for tail in source.split(call).skip(1) {
                    let key = tail.split('"').next().unwrap();
                    assert!(ROWS.contains_key(key), "missing translation: {key}");
                }
            }
        }
    }

    #[test]
    fn locale_order_fallback_and_interpolation_are_consistent() {
        assert_eq!(index("pt_BR.UTF-8"), index("pt-BR"));
        assert_eq!(index("ua"), index("uk"));
        assert_eq!(index("unknown"), None);
        assert_eq!(lookup(index("ru").unwrap(), "Language"), "Язык");
        assert_eq!(lookup(index("ru").unwrap(), "Hi-Fi"), "Hi-Fi");
        let flip = index("ru-x-flip").unwrap();
        assert_eq!(lookup(flip, "Hi-Fi"), "Hi-Fi");
        assert_eq!(flip, 17);
        assert_ne!(lookup(flip, "Your music, your way"), lookup(index("ru").unwrap(), "Your music, your way"));
        assert_eq!(lookup(99, "Language"), "Language");
        for row in COPY.lines().skip(1) {
            let source = row.split('\t').next().unwrap();
            assert_eq!(row.split('\t').count(), 18, "{source}");
            for value in row.split('\t') {
                assert!(!value.is_empty());
                for token in ["{email}", "{step}", "{total}", "{seconds}", "{query}", "{size}", "{device}", "{count}"] {
                    assert_eq!(source.contains(token), value.contains(token), "{value}");
                }
            }
        }
    }

    #[test]
    fn account_save_status_strings_are_translated() {
        for source in [
            "Restoring session…",
            "Syncing account…",
            "Signing out…",
            "Saving account settings…",
            "Saving profile…",
            "Saving playlist…",
            "Saving playlist order…",
            "Loading playlist…",
            "Adding track…",
            "Updating liked songs…",
            "Updating Liked Songs…",
            "Removing track…",
            "Removing playlist cover…",
            "Deleting playlist…",
            "Uploading playlist cover…",
            "Creating public link…",
            "Saving…",
            "Unable to reach the Oryva server. Check your connection and try again.",
        ] {
            let row = ROWS.get(source)
                .unwrap_or_else(|| panic!("missing interface.tsv translation for {source}"));
            assert_eq!(row.split('\t').count(), 18, "{source}");
            for value in row.split('\t') {
                assert!(!value.is_empty(), "{source}: empty translation");
            }
        }
    }

    #[test]
    fn home_titles_and_countries_follow_electron() {
        let sr = index("sr").unwrap();
        let heading = crate::home::heading(lookup(sr, "Country Mixes").into());
        assert_eq!(heading.base, "Миксеви");
        assert_eq!(heading.accent, " по земљама");
        assert_eq!(crate::home::heading("Trending".into()).accent, "Trending");
        assert_eq!(COUNTRIES["DE"].split('\t').nth(sr), Some("Немачка"));
        use slint::Model;
        for group in 0..5 {
            for country in crate::home::country_group(group).iter() {
                assert_eq!(COUNTRIES[country.code.as_str()].split('\t').count(), 18);
            }
        }
    }

    #[test]
    fn chart_counts_follow_the_selected_locale() {
        let plays = |code, raw| format_stat(index(code).unwrap(), raw, Stat::Plays);
        assert_eq!(plays("sr", "3"), "3 слушања");
        assert_eq!(plays("sr", "11"), "11 слушања");
        assert_eq!(plays("sr", "21"), "21 слушање");
        assert_eq!(plays("ru", "742"), "742 прослушивания");
        assert_eq!(plays("ru", "12"), "12 прослушиваний");
        assert_eq!(plays("en", "1234"), "1,234 plays");
        assert_eq!(plays("en", "1"), "1 play");
    }

    #[test]
    fn profile_statistics_follow_the_selected_locale() {
        let sr = index("sr").unwrap();
        assert_eq!(profile_stat(sr, "6824", true), "113 сати 44 мин");
        assert_eq!(profile_stat(sr, "1835", false), "1.835");
        assert_eq!(profile_stat(index("ru").unwrap(), "42", true), "42 мин");
        assert_eq!(profile_stat(0, "—", true), "—");
    }

    #[test]
    fn song_counts_use_the_reference_cardinal_forms() {
        assert_eq!(COUNTS.lines().count(), 18);
        for (i, row) in COUNTS.lines().enumerate() {
            assert_eq!(index(row.split('\t').next().unwrap()), Some(i));
            assert_eq!(row.split('\t').count(), 9);
            assert!(media_count(i, 100, false).contains("100"));
            assert!(media_count(i, 100, true).contains("100"));
        }
        let ru = index("ru").unwrap();
        assert_eq!(media_count(ru, 21, false), "21 песня");
        assert_eq!(media_count(ru, 22, false), "22 песни");
        assert_eq!(media_count(ru, 12, false), "12 песен");
        assert_eq!(media_count(ru, 0, true), "0 треков");
        assert_eq!(media_count(0, 0, false), "0 songs");
        let flip = index("ru-x-flip").unwrap();
        assert_eq!(media_count(flip, 21, false), "21 пęсня");
        assert_eq!(media_count(flip, 22, false), "22 пęснn");
        assert_eq!(media_count(flip, 12, false), "12 пęсęн");
    }
}
