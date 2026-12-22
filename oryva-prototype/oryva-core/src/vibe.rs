//! Eligibility for automatic My Vibe picks only. Library, search and explicit
//! queue additions must still let the listener choose any playable recording.
use crate::client_track::Track;
use regex::Regex;
use std::sync::LazyLock;

const MAX_TRACK_MS: f64 = 15.0 * 60_000.0;

// Match labels on the recording, not its parent release. A regular song can
// appear on "Greatest Hits", be a live version, or have an "Original Mix".
static NON_SONG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?ix)
    \b(?:
        найкращі\s+(?:пісні|хіти) | лучшие\s+(?:песни|хиты|треки)
        | (?:хіти|хиты|hits)\s+(?:19|20)\d{2}
        | (?:best|greatest|top)\s+(?:songs|hits|tracks)
        | (?:top|топ)\s*[-–:]?\s*\d+\s+(?:песен|хитов|треков|songs|hits|tracks)
        | (?:сборник|збірка|подборка|добірка|плейлист|playlist|compilation|попурри|medley)
        | (?:non[\s-]?stop|continuous|dj|party|hour|hours|dance)\s*mix
        | (?:dj|диджей)[\s-]*(?:set|сет) | mega[\s-]*mix | мегамикс
        | (?:full|entire)\s+(?:album|concert|playlist|mix)
        | (?:полный\s+(?:альбом|концерт)|альбом\s+целиком)
        | (?:подкаст|подкасты|аудиокнига|аудіокнига|интервью|радиошоу|аудиоспектакль)
        | (?:podcast|audiobook|interview|radio\s+show|spoken\s+word|voice\s+memo)
        | (?:ringtone|рингтон|karaoke|караоке|trailer|трейлер|тизер)
        | \d+\s*(?:hours?|hrs?|часа?|часов|минут|minutes?)\s*(?:loop|mix|version|музыки|подряд)
    )\b
    | (?:^|[^\d])30\s*\+
").expect("My Vibe title labels"));

// Explicit provenance only. In particular, "AI" can be an artist's name,
// "Ai" a word in a song title and "Suno" a Hindi verb.
static GENERATED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?ix)
    \b(?:
        (?:a\.?i\.?|ии|ші)[\s:/-]*(?:generated|cover|covers|remix|version|voice|vocals?|music|songs?|кавер|верс(?:ия|ія)|музыка|песня|ремикс|голос)
        | (?:generated|made|created|produced|written|cover|vocals?)\s+(?:(?:by|with|using)\s+)?(?:ai|suno|udio)
        | (?:кавер|создан[ао]?|сгенерирован[ао]?|написан[ао]?)\s+(?:(?:с\s+помощью|в)\s+)?(?:ии|нейросет[ьиью]+|suno|udio)
        | нейро[\s-]?(?:кавер|песня|музыка|клип|голос|сеть|сети|сетью)
        | (?:suno|udio)[\s.-]*ai | ai[\s.-]*(?:suno|udio)
    )\b
    | [\[(]\s*(?:ai|ии|ші|suno|udio)\s*[\])]
").expect("My Vibe generation labels"));

pub fn official_audio(kind: Option<&str>) -> bool {
    matches!(kind, Some("MUSIC_VIDEO_TYPE_ATV" | "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC"))
}

/// Older library records may have lost their type. They can identify a
/// recording to look up, but cannot go into the queue without a catalog match.
pub fn usable_metadata(track: &Track) -> bool {
    let artist = track.artists.trim();
    let title = track.title.trim();
    if track.id.trim().is_empty() || track.id.starts_with("local:")
        || track.only_on_device.is_some() || track.catalog_unavailable == Some(true)
        || !(track.duration_ms > 0.0 && track.duration_ms <= MAX_TRACK_MS)
        || title.is_empty() || artist.is_empty()
        || matches!(artist.to_lowercase().as_str(),
            "unknown" | "unknown artist" | "неизвестный исполнитель" | "невідомий виконавець"
            | "various artists" | "разные исполнители")
    {
        return false;
    }
    let title = title.replace(['_', '‑', '–', '—'], " ");
    !NON_SONG.is_match(&title) && !GENERATED.is_match(&title)
        && !GENERATED.is_match(artist)
        && !track.album.as_ref().is_some_and(|album| GENERATED.is_match(&album.title))
}

pub fn is_vibe_track(track: &Track) -> bool {
    official_audio(track.music_video_type.as_deref()) && usable_metadata(track)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str) -> Track {
        Track {
            id: "fixture".into(), title: title.into(), artists: "Main Artist".into(),
            music_video_type: Some("MUSIC_VIDEO_TYPE_ATV".into()), duration_ms: 180_000.,
            ..Default::default()
        }
    }

    #[test]
    fn only_playable_official_audio_of_known_length() {
        let mut track = song("Song");
        for duration in [0., -1., f64::NAN, f64::INFINITY, 900_001., 1_800_000., 3_600_000.] {
            track.duration_ms = duration;
            assert!(!is_vibe_track(&track));
        }
        track.duration_ms = 900_000.;
        assert!(is_vibe_track(&track));
        track.music_video_type = Some("MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC".into());
        assert!(is_vibe_track(&track));
        for kind in [None, Some("MUSIC_VIDEO_TYPE_OMV"), Some("MUSIC_VIDEO_TYPE_UGC"), Some("video")] {
            track.music_video_type = kind.map(str::to_owned);
            assert!(!is_vibe_track(&track));
        }
        assert!(!is_vibe_track(&Track { catalog_unavailable: Some(true), ..song("Song") }));
        assert!(!is_vibe_track(&Track { only_on_device: Some("other".into()), ..song("Song") }));
        assert!(!is_vibe_track(&Track { artists: " Unknown Artist ".into(), ..song("Song") }));
        assert!(!is_vibe_track(&song("  ")));
    }

    #[test]
    fn rejects_short_compilations_spoken_content_and_declared_generated_recordings() {
        for title in [
            "Найкращі  Пісні 2026 Українська Музика", "Хиты 2026", "ЛУЧШИЕ\u{a0}ХИТЫ",
            "Сборник танцевальной музыки", "Микс для тех, кому 30+", "Плейлист на вечер",
            "Best Songs 2025", "Non-Stop Mix", "DJ SET", "Album • Full Album", "Megamix",
            "Подкаст: выпуск 12", "My Audiobook: chapter two", "Рингтон из сериала",
            "1 hour loop", "Ночь (ИИ-кавер)", "Song [AI COVER]", "Song | A.I. generated",
            "Generated by Suno", "Song (Suno AI)", "Нейрокавер", "ИИ музыка", "песня (ИИ)",
            "Создано с помощью ИИ", "Old song — AI_voice",
        ] {
            assert!(!is_vibe_track(&song(title)), "{title}");
        }
        assert!(!is_vibe_track(&Track { artists: "Suno AI".into(), ..song("Night") }));
        assert!(!is_vibe_track(&Track { album: Some(crate::catalog::AlbumCredit {
            id: "release".into(), title: "Made with Udio".into()
        }), ..song("Night") }));
    }

    #[test]
    fn retains_individual_songs_remixes_and_ambiguous_names() {
        for title in ["Ночь", "Хиты", "30", "Thirty", "4 Minutes", "Пять минут", "Ai Se Eu Te Pego", "Suno", "Night (Radio Edit)",
            "The DJ", "Night (Original Mix)", "Song (Remix)", "Song (Live)", "Instrumental", "Love Again"] {
            assert!(is_vibe_track(&Track { artists: "AI".into(), album: Some(crate::catalog::AlbumCredit {
                id: "old".into(), title: "Greatest Hits 2020".into(),
            }), ..song(title) }), "{title}");
        }
    }
}
