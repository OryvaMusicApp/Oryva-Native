//! Device-local media. Audio is copied in bounded chunks into an app-owned
//! directory, never uploaded, and identifiable by a traversal-safe local UUID.
use std::{fs::{self, File}, io::{self, Read, Write}, path::{Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};
use oryva_core::{catalog::AlbumCredit, client_track::{ArtistCredit, Track}};
use serde::{Deserialize, Serialize};
use symphonia::core::{codecs::{CODEC_TYPE_NULL, DecoderOptions}, formats::FormatOptions, io::MediaSourceStream,
    meta::{Limit, MetadataOptions, MetadataRevision, StandardTagKey}, probe::Hint};

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_RECORD_BYTES: u64 = 256 * 1024;
const MAX_ART_BYTES: usize = 4 * 1024 * 1024;
pub const EXTENSIONS: &[&str] = &["mp3", "m4a", "m4b", "aac", "mp4", "ogg", "oga", "flac", "wav"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRecord {
    pub track: Track,
    pub file_name: String,
    pub extension: String,
    pub added_at: u64,
    pub size: u64,
    pub cover_extension: Option<String>,
    pub lyrics: Option<String>,
}

fn uuid_part(id: &str) -> Option<&str> {
    let value = id.strip_prefix("local:")?;
    let bytes = value.as_bytes();
    if bytes.len() != 36 { return None; }
    bytes.iter().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) { *byte == b'-' }
        else { byte.is_ascii_hexdigit() }
    }).then_some(value)
}

fn random_id() -> String {
    let mut random = rand::random::<[u8; 16]>();
    random[6] = (random[6] & 15) | 64;
    random[8] = (random[8] & 63) | 128;
    let hex: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("local:{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

pub fn device_identity(root: &Path) -> Result<(String, String), String> {
    fs::create_dir_all(root).map_err(|error| error.to_string())?;
    let path = root.join("device-id");
    let read = || {
        let mut value = String::new();
        File::open(&path).ok()?.take(65).read_to_string(&mut value).ok()?;
        uuid_part(&format!("local:{value}")).is_some().then_some(value)
    };
    let id = if let Some(id) = read() { id } else {
        let id = random_id().trim_start_matches("local:").to_owned();
        let mut file = tempfile::NamedTempFile::new_in(root).map_err(|error| error.to_string())?;
        file.write_all(id.as_bytes()).and_then(|_| file.as_file().sync_all()).map_err(|error| error.to_string())?;
        match file.persist_noclobber(&path) {
            Ok(_) => id,
            Err(_) => read().ok_or("Cannot create device identity")?,
        }
    };
    let name = if cfg!(target_os = "windows") { "PC (Windows)" }
        else if cfg!(target_os = "macos") { "Mac" } else if cfg!(target_os = "linux") { "PC (Linux)" }
        else { "Oryva" };
    Ok((id, name.into()))
}
pub fn entry(root: &Path, id: &str) -> Result<crate::account::LocalEntry, String> {
    let record = read_record(root, id).ok_or("This file is not on this device")?;
    let (device_id, device_name) = device_identity(root)?;
    let added_at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as f64;
    Ok(crate::account::LocalEntry { id: record.track.id, title: record.track.title, artists: record.track.artists,
        duration_ms: record.track.duration_ms, device_id, device_name, added_at })
}

pub fn resolve_entry(root: Option<&Path>, entry: &crate::account::LocalEntry) -> Track {
    let mut track = root.and_then(|root| read_record(root, &entry.id)).map(|record| record.track)
        .unwrap_or_else(|| Track {
            id: entry.id.clone(), title: entry.title.clone(), artists: entry.artists.clone(),
            artist_list: Some(entry.artists.split(',').map(str::trim).filter(|name| !name.is_empty())
                .map(|name| ArtistCredit { id: None, name: name.into() }).collect()),
            duration_ms: entry.duration_ms,
            only_on_device: Some(if entry.device_name.is_empty() { "?".into() } else { entry.device_name.clone() }),
            ..Track::default()
        });
    track.liked_at = Some(oryva_core::client_track::TrackDate::Number(entry.added_at));
    track.playlist_item_id = Some(format!("{}{}", crate::account::LOCAL_ITEM_PREFIX, entry.id));
    track.playlist_added_at = Some(oryva_core::client_track::TrackDate::Number(entry.added_at));
    track
}

fn safe_dir(root: &Path, id: &str) -> Option<PathBuf> {
    let dir = root.join(uuid_part(id)?);
    fs::symlink_metadata(&dir).ok()?.file_type().is_dir().then_some(dir)
}
fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}
pub fn read_record(root: &Path, id: &str) -> Option<LocalRecord> {
    let dir = safe_dir(root, id)?;
    let path = dir.join("record.json");
    if !regular(&path) { return None; }
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_RECORD_BYTES { return None; }
    let record: LocalRecord = serde_json::from_slice(&bytes).ok()?;
    (record.track.id == id && EXTENSIONS.contains(&record.extension.as_str())
        && regular(&dir.join(format!("audio.{}", record.extension)))).then_some(record)
}
pub fn audio_path(root: &Path, id: &str) -> Option<PathBuf> {
    let record = read_record(root, id)?;
    Some(safe_dir(root, id)?.join(format!("audio.{}", record.extension)))
}
pub fn cover_path(root: &Path, id: &str) -> Option<PathBuf> {
    let record = read_record(root, id)?;
    let extension = record.cover_extension.as_deref()?;
    if !matches!(extension, "jpg" | "png" | "webp") { return None; }
    let path = safe_dir(root, id)?.join(format!("cover.{extension}"));
    regular(&path).then_some(path)
}
pub fn records(root: &Path) -> Vec<LocalRecord> {
    let Ok(entries) = fs::read_dir(root) else { return Vec::new(); };
    let mut records: Vec<_> = entries.flatten().filter_map(|entry|
        read_record(root, &format!("local:{}", entry.file_name().to_str()?))).collect();
    records.sort_by(|a, b| b.added_at.cmp(&a.added_at).then_with(|| a.track.id.cmp(&b.track.id)));
    records
}

/// Remove the managed copy. Retiring the manifest first prevents a partial
/// cleanup from leaving a playable or reappearing library entry.
pub fn remove(root: &Path, id: &str) -> Result<bool, String> {
    let record = read_record(root, id).ok_or("This file is not on this device")?;
    let dir = safe_dir(root, id).ok_or("This file is not on this device")?;
    let retired = tempfile::Builder::new().prefix(".remove-").tempdir_in(&dir)
        .map_err(|error| error.to_string())?;
    fs::rename(dir.join("record.json"), retired.path().join("record.json"))
        .map_err(|error| error.to_string())?;

    let mut cleaned = fs::remove_file(dir.join(format!("audio.{}", record.extension))).is_ok();
    if let Some(extension @ ("jpg" | "png" | "webp")) = record.cover_extension.as_deref() {
        let path = dir.join(format!("cover.{extension}"));
        if regular(&path) && fs::remove_file(path).is_err() {
            cleaned = false;
        }
    }
    cleaned &= retired.close().is_ok();
    // Leave any unexpected files in the UUID directory alone.
    let _ = fs::remove_dir(dir);
    Ok(cleaned)
}

#[derive(Default)]
struct Tags {
    release: Option<String>, original: Option<String>, date: Option<String>,
    title: Option<String>, artist: Option<String>, album: Option<String>, lyrics: Option<String>,
    cover: Option<(String, Vec<u8>)>,
}
impl Tags {
    fn absorb(&mut self, metadata: &MetadataRevision) {
        for tag in metadata.tags() {
            let (field, max) = match tag.std_key {
                Some(StandardTagKey::TrackTitle) => (&mut self.title, 500),
                Some(StandardTagKey::Artist) => (&mut self.artist, 500),
                Some(StandardTagKey::Album) => (&mut self.album, 500),
                Some(StandardTagKey::ReleaseDate) => (&mut self.release, 32),
                Some(StandardTagKey::OriginalDate) => (&mut self.original, 32),
                Some(StandardTagKey::Date) => (&mut self.date, 32),
                Some(StandardTagKey::Lyrics) => (&mut self.lyrics, 20_000),
                _ => continue,
            };
            let text = tag.value.to_string();
            if field.is_none() && !text.trim().is_empty() { *field = Some(text.trim().chars().take(max).collect()); }
        }
        if self.cover.is_none() {
            for visual in metadata.visuals() {
                let extension = match visual.media_type.as_str() {
                    "image/jpeg" => "jpg", "image/png" => "png", "image/webp" => "webp", _ => continue,
                };
                if !visual.data.is_empty() && visual.data.len() <= MAX_ART_BYTES {
                    self.cover = Some((extension.into(), visual.data.to_vec()));
                    break;
                }
            }
        }
    }
}
fn probe(path: &Path, extension: &str) -> Result<(Tags, f64), String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let mut hint = Hint::new();
    hint.with_extension(extension);
    let options = MetadataOptions { limit_metadata_bytes: Limit::Maximum(8 * 1024 * 1024),
        limit_visual_bytes: Limit::Maximum(MAX_ART_BYTES) };
    let mut probed = symphonia::default::get_probe().format(&hint,
        MediaSourceStream::new(Box::new(file), Default::default()), &FormatOptions::default(), &options)
        .map_err(|_| "Unsupported or damaged audio file".to_owned())?;
    let track = probed.format.tracks().iter().find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("No audio track in this file")?;
    let params = &track.codec_params;
    // Do not import a container that cannot be played by the native decoder.
    symphonia::default::get_codecs().make(params, &DecoderOptions::default())
        .map_err(|_| "Unsupported audio codec".to_owned())?;
    let duration = params.n_frames.zip(params.sample_rate).filter(|(_, rate)| *rate > 0)
        .map_or(0.0, |(frames, rate)| frames as f64 * 1000.0 / rate as f64);
    let mut tags = Tags::default();
    if let Some(metadata) = probed.metadata.get() {
        if let Some(revision) = metadata.current() { tags.absorb(revision); }
    }
    if let Some(revision) = probed.format.metadata().current() { tags.absorb(revision); }
    Ok((tags, duration))
}
fn filename_tags(name: &str) -> (String, String) {
    let stem = Path::new(name).file_stem().and_then(|name| name.to_str()).unwrap_or(name);
    if let Some((artist, title)) = stem.split_once(" - ") {
        (title.trim().into(), artist.trim().into())
    } else { (stem.into(), String::new()) }
}

pub fn import(root: &Path, source: &Path) -> Result<LocalRecord, String> {
    let extension = source.extension().and_then(|value| value.to_str()).unwrap_or_default().to_ascii_lowercase();
    if !EXTENSIONS.contains(&extension.as_str()) { return Err("Unsupported audio extension".into()); }
    let file_name = source.file_name().and_then(|value| value.to_str()).ok_or("Invalid file name")?.to_owned();
    let metadata = fs::metadata(source).map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES { return Err("Audio must be a regular file, at most 2 GiB".into()); }
    let file = File::open(source).map_err(|error| error.to_string())?;
    fs::create_dir_all(root).map_err(|error| error.to_string())?;
    let folder = tempfile::Builder::new().prefix(".import-").tempdir_in(root).map_err(|error| error.to_string())?;
    let audio = folder.path().join(format!("audio.{extension}"));
    let mut output = File::create(&audio).map_err(|error| error.to_string())?;
    let size = io::copy(&mut file.take(MAX_FILE_BYTES + 1), &mut output).map_err(|error| error.to_string())?;
    if size == 0 || size > MAX_FILE_BYTES { return Err("Audio file is empty or too large".into()); }
    output.sync_all().map_err(|error| error.to_string())?;
    drop(output);
    let (tags, duration_ms) = probe(&audio, &extension)?;
    let id = random_id();
    let (fallback_title, fallback_artist) = filename_tags(&file_name);
    let artists = tags.artist.unwrap_or(fallback_artist);
    let artist_list = artists.split(',').map(str::trim).filter(|name| !name.is_empty())
        .map(|name| ArtistCredit { id: None, name: name.into() }).collect::<Vec<_>>();
    let cover_extension = tags.cover.and_then(|(extension, bytes)| {
        fs::write(folder.path().join(format!("cover.{extension}")), bytes).ok().map(|_| extension)
    });
    let track = Track { id: id.clone(), title: tags.title.unwrap_or(fallback_title), artists,
        release_date: tags.release.or(tags.original).or(tags.date),
        artist_list: Some(artist_list), duration_ms,
        cover_url: if cover_extension.is_some() { format!("local-cover:{id}") } else { String::new() },
        album: tags.album.map(|title| AlbumCredit { id: "local".into(), title }), ..Track::default() };
    let added_at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let record = LocalRecord { track, file_name, extension, size, added_at, cover_extension, lyrics: tags.lyrics };
    let bytes = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_RECORD_BYTES { return Err("Local metadata is too large".into()); }
    let mut manifest = File::create(folder.path().join("record.json")).map_err(|error| error.to_string())?;
    manifest.write_all(&bytes).and_then(|_| manifest.sync_all()).map_err(|error| error.to_string())?;
    drop(manifest);
    // The temp directory is in the destination filesystem. Only complete records
    // are published, and the original selected file is never edited or removed.
    let dest = root.join(uuid_part(&id).ok_or("Invalid generated UUID")?);
    fs::rename(folder.path(), dest).map_err(|error| error.to_string())?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_traversal_and_arbitrary_local_ids() {
        assert!(uuid_part("local:../../outside").is_none());
        assert!(uuid_part("local:ff").is_none());
        assert!(uuid_part(&random_id()).is_some());
    }
    #[test]
    fn imports_wav_atomically_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("Artist - Song.wav");
        let mut wav = Vec::new();
        wav.extend(b"RIFF"); wav.extend(36u32.saturating_add(1600).to_le_bytes()); wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes()); wav.extend(1u16.to_le_bytes()); wav.extend(1u16.to_le_bytes());
        wav.extend(8000u32.to_le_bytes()); wav.extend(16000u32.to_le_bytes()); wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes()); wav.extend(b"data"); wav.extend(1600u32.to_le_bytes()); wav.extend([0u8;1600]);
        fs::write(&source, &wav).unwrap();
        let root = temp.path().join("media");
        let record = import(&root, &source).unwrap();
        assert_eq!(record.track.title, "Song");
        assert_eq!(record.track.artists, "Artist");
        assert_eq!(records(&root).len(), 1);
        assert_eq!(fs::read(audio_path(&root, &record.track.id).unwrap()).unwrap(), wav);
        assert!(source.is_file());

        let entry = entry(&root, &record.track.id).unwrap();
        let managed_audio = audio_path(&root, &record.track.id).unwrap();
        let untouched = managed_audio.with_file_name("other.txt");
        fs::write(&untouched, b"unrelated file").unwrap();
        assert!(remove(&root, &record.track.id).unwrap());
        assert!(records(&root).is_empty());
        assert!(!managed_audio.exists());
        assert_eq!(fs::read(&source).unwrap(), wav);
        assert_eq!(fs::read(untouched).unwrap(), b"unrelated file");
        let missing = resolve_entry(Some(&root), &entry);
        assert_eq!(missing.id, entry.id);
        assert_eq!(missing.title, entry.title);
        assert_eq!(missing.only_on_device.as_deref(), Some(entry.device_name.as_str()));
        assert!(remove(&root, &record.track.id).is_err());
        assert!(remove(&root, "local:../../outside").is_err());
    }
}
