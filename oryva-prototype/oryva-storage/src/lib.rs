//! SQLite adapter. File locations, imports and execution on a worker belong to the caller.

use std::{borrow::Cow, path::Path, time::Duration};

use oryva_core::{
    library::LikedSnapshot,
    player_state::SavedPlayer,
    storage::{SaveResult, Snapshot, SnapshotKey, SnapshotStorage},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use thiserror::Error;

// SQLite reserves four bytes for the application ID.
const APPLICATION_ID: i32 = i32::from_be_bytes(*b"ORYV");
const LEGACY_APPLICATION_ID: i32 = 0x4c41_4e45;
const SCHEMA_VERSION: i32 = 1;

pub fn is_snapshot_application(id: i32) -> bool {
    matches!(id, APPLICATION_ID | LEGACY_APPLICATION_ID)
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("file is not an Oryva snapshot database")]
    ForeignDatabase,
    #[error("unsupported Oryva snapshot schema version {0}")]
    UnsupportedSchema(i32),
    #[error("unsupported legacy player snapshot version {0}")]
    UnsupportedPlayerVersion(u32),
    #[error("snapshot version exhausted")]
    VersionExhausted,
}

pub struct SqliteStorage {
    db: Connection,
}

impl SqliteStorage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        let migration = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let application: i32 =
            migration.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let version: i32 = migration.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match (application, version) {
            (0, 0) => {
                let populated: bool = migration.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name NOT GLOB 'sqlite_*')",
                    [],
                    |row| row.get(0),
                )?;
                if populated {
                    return Err(Error::ForeignDatabase);
                }
                migration.execute_batch(
                    "
                    CREATE TABLE snapshots (
                        kind INTEGER NOT NULL,
                        owner TEXT NOT NULL,
                        version INTEGER NOT NULL CHECK (version > 0),
                        bytes BLOB NOT NULL,
                        PRIMARY KEY (kind, owner)
                    ) WITHOUT ROWID;
                ",
                )?;
                migration.pragma_update(None, "application_id", APPLICATION_ID)?;
                migration.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            (APPLICATION_ID, SCHEMA_VERSION) => {}
            (LEGACY_APPLICATION_ID, SCHEMA_VERSION) => {
                migration.pragma_update(None, "application_id", APPLICATION_ID)?;
            }
            (id, other) if is_snapshot_application(id) => return Err(Error::UnsupportedSchema(other)),
            _ => return Err(Error::ForeignDatabase),
        }
        migration.commit()?;
        Ok(Self { db })
    }

    /// Import an explicit export of `liner_player_session_v2`; neither reads
    /// browser storage nor overwrites a newer native snapshot.
    pub fn import_player_session(&mut self, bytes: &[u8]) -> Result<SaveResult, Error> {
        decode_legacy_player(bytes)?;
        self.import(SnapshotKey::Player, bytes)
    }

    /// Called only after the backend has confirmed the legacy session's owner.
    pub fn import_account_player(&mut self, owner: &str, bytes: &[u8]) -> Result<(), Error> {
        let key = SnapshotKey::AccountPlayer { owner };
        if self.load(key)?.is_some() { return Ok(()); }
        let Ok(state) = portable_player_state(bytes) else { return Ok(()) };
        let native = serde_json::to_vec(&state)?;
        if state.as_object().is_some_and(|s| !s.is_empty())
            && serde_json::from_slice::<SavedPlayer>(&native).is_ok() {
            // A concurrent native save wins. Never replace a newer snapshot.
            self.save(key, None, &native)?;
        }
        Ok(())
    }

    /// Import a single IndexedDB `likedSnapshots` value for the given owner.
    pub fn import_liked_snapshot(
        &mut self,
        owner: &str,
        bytes: &[u8],
    ) -> Result<SaveResult, Error> {
        serde_json::from_slice::<LikedSnapshot>(bytes)?;
        self.import(SnapshotKey::LikedSongs { owner }, bytes)
    }

    fn import(&mut self, key: SnapshotKey<'_>, bytes: &[u8]) -> Result<SaveResult, Error> {
        match self.save(key, None, bytes)? {
            SaveResult::Conflict => {
                if let Some(snapshot) = self.load(key)?.filter(|snapshot| snapshot.bytes == bytes) {
                    Ok(SaveResult::Saved(snapshot.version))
                } else {
                    Ok(SaveResult::Conflict)
                }
            }
            result => Ok(result),
        }
    }
}

/// Read a Zustand persist envelope while leaving unknown JSON fields in the
/// original bytes so an import does not silently drop settings.
pub fn decode_legacy_player(bytes: &[u8]) -> Result<SavedPlayer, Error> {
    Ok(serde_json::from_value(legacy_player_state(bytes)?)?)
}

/// Only properties written by 1.8.21 playerStore.partialize may enter a native account.
pub fn portable_player_state(bytes: &[u8]) -> Result<serde_json::Value, Error> {
    let mut json = legacy_player_state(bytes)?;
    let state = json.as_object_mut().expect("legacy player state is an object");
    let resume = state.get("defaultPlaybackContext").and_then(|v| v.as_str()) == Some("resume");
    state.retain(|key, _| match key.as_str() {
        "queue" | "currentIndex" | "currentTrack" | "playbackContext" | "playbackContextCover"
        | "playbackMode" | "positionMs" | "durationMs" => resume,
        "repeat" | "shuffle" | "volume" | "audioQuality" | "miniPlayerStyle" | "accentVariant"
        | "pauseOnDeviceChange" | "autoplaySimilar" | "trackDoubleClickBehavior"
        | "defaultPlaybackContext" | "playbackRate" | "pitchSemitones" | "isPitchLinked"
        | "keepSpeedAcrossTracks" | "isReverbEnabled" | "reverbLevel" | "isEqEnabled"
        | "eqGains" | "eqCustomPresets" => true,
        _ => false,
    });
    Ok(json)
}

pub fn legacy_player_state(bytes: &[u8]) -> Result<serde_json::Value, Error> {
    use oryva_core::client_track::Track;
    use serde_json::Value;

    fn portable(value: &Value) -> bool {
        Track::deserialize(value).is_ok_and(|t| {
            !t.id.trim().is_empty() && !t.id.trim_start().starts_with("local:")
                && t.only_on_device.is_none() && t.duration_ms >= 0.0
        })
    }

    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(default)]
        version: u32,
        #[serde(borrow)]
        state: &'a serde_json::value::RawValue,
    }
    let envelope: Envelope = serde_json::from_slice(bytes)?;
    if envelope.version != 0 {
        return Err(Error::UnsupportedPlayerVersion(envelope.version));
    }
    let mut state: serde_json::Map<String, Value> = serde_json::from_str(envelope.state.get())?;
    let cursor = state.get("currentIndex").and_then(Value::as_u64);
    let mut mapped = -1;
    if let Some(queue) = state.remove("queue") {
        let mut kept = Vec::new();
        if let Value::Array(entries) = queue {
            for (i, entry) in entries.into_iter().enumerate() {
                if portable(&entry) {
                    if cursor == Some(i as u64) {
                        mapped = kept.len() as i32;
                    }
                    kept.push(entry);
                }
            }
        }
        state.insert("queue".into(), Value::Array(kept));
    }
    if state.get("currentTrack").is_some_and(|track| !portable(track)) {
        state.remove("currentTrack");
        state.remove("positionMs");
        state.remove("durationMs");
        mapped = -1;
    }
    if state.contains_key("currentIndex") {
        state.insert("currentIndex".into(), mapped.into());
    }
    // A malformed preference must not discard other valid preferences.
    state.retain(|key, value| match key.as_str() {
        "queue" | "currentTrack" => true,
        "volume" => value.as_f64().is_some_and(|v| (0.0..=1.0).contains(&v)),
        "positionMs" | "durationMs" => value.as_f64().is_some_and(|v| v >= 0.0),
        _ => serde_json::from_value::<SavedPlayer>(serde_json::json!({(key): value})).is_ok(),
    });
    Ok(Value::Object(state))
}

impl SnapshotStorage for SqliteStorage {
    type Error = Error;

    fn load(&self, key: SnapshotKey<'_>) -> Result<Option<Snapshot>, Error> {
        let (kind, owner) = columns(key);
        Ok(self
            .db
            .query_row(
                "SELECT version, bytes FROM snapshots WHERE kind = ?1 AND owner = ?2",
                params![kind, owner.as_ref()],
                |row| {
                    Ok(Snapshot {
                        version: row.get(0)?,
                        bytes: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    fn save(
        &mut self,
        key: SnapshotKey<'_>,
        expected_version: Option<i64>,
        bytes: &[u8],
    ) -> Result<SaveResult, Error> {
        let (kind, owner) = columns(key);
        let (changed, version) = if let Some(expected) = expected_version {
            let version = expected.checked_add(1).ok_or(Error::VersionExhausted)?;
            let changed = self.db.execute(
                "UPDATE snapshots SET version = ?1, bytes = ?2 WHERE kind = ?3 AND owner = ?4 AND version = ?5",
                params![version, bytes, kind, owner.as_ref(), expected],
            )?;
            (changed, version)
        } else {
            let changed = self.db.execute(
                "INSERT INTO snapshots (kind, owner, version, bytes) VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(kind, owner) DO NOTHING",
                params![kind, owner.as_ref(), bytes],
            )?;
            (changed, 1)
        };
        Ok(if changed == 1 {
            SaveResult::Saved(version)
        } else {
            SaveResult::Conflict
        })
    }
}

fn columns(key: SnapshotKey<'_>) -> (i32, Cow<'_, str>) {
    match key {
        SnapshotKey::Player => (0, "".into()),
        SnapshotKey::AccountPlayer { owner } => (0, owner.into()),
        SnapshotKey::LikedSongs { owner } => (1, owner.into()),
        SnapshotKey::GuestPins => (2, "".into()),
        // Owners and track IDs can both contain separators. Prefix the owner length.
        SnapshotKey::TrackLyrics { owner, track_id } => (3, format!("{}:{owner}{track_id}", owner.len()).into()),
    }
}
