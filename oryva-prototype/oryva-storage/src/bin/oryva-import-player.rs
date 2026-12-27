//! Stage an explicit, owner-labelled Electron player export in a NEW profile.
//! Verify exact retries read-only; rollback preserves the whole profile.
use oryva_core::{
    player_state::{PlayerState, SavedPlayer},
    storage::{SaveResult, SnapshotKey, SnapshotStorage},
};
use oryva_storage::{SqliteStorage, portable_player_state};
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs,
    io::{self, Read, Write},
    path::Path,
};

const MAX_EXPORT: u64 = 32 * 1024 * 1024;
const RECEIPT: &str = ".oryva-player-import-v1";
const DATABASE: &str = "snapshots.sqlite3";
// Pin the schema emitted by SqliteStorage for v1. A table with the same name
// and row can still have extra columns, missing constraints or a different key.
const SNAPSHOTS_V1: &str = "CREATE TABLE snapshots (
    kind INTEGER NOT NULL,
    owner TEXT NOT NULL,
    version INTEGER NOT NULL CHECK (version > 0),
    bytes BLOB NOT NULL,
    PRIMARY KEY (kind, owner)
) WITHOUT ROWID";

// Ordinary Unix rename can silently replace an existing empty directory.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?;
    Ok(())
}

#[cfg(windows)]
fn publish(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let from = wide(from);
    let to = wide(to);
    // SAFETY: both paths are NUL-terminated and live for the call. MoveFileW
    // requires an absent destination, unlike a replace-enabled rename.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn publish(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn pending_dir(parent: &Path) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.prefix(".oryva-import-").tempdir_in(parent)
}

fn commit(pending: tempfile::TempDir, destination: &Path) -> io::Result<()> {
    publish(pending.path(), destination)?;
    let _ = pending.keep();
    Ok(())
}

fn verify_retry(
    destination: &Path,
    receipt: &[u8],
    owner: &str,
    native: &[u8],
) -> Result<(), Box<dyn Error>> {
    use rusqlite::{Connection, OpenFlags};
    let marker = destination.join(RECEIPT);
    let profile = destination.join("oryva-slint");
    let path = profile.join(DATABASE);
    if !destination.symlink_metadata()?.is_dir()
        || !marker.symlink_metadata()?.is_file()
        || fs::read_dir(destination)?.count() != 2
        || marker.metadata()?.len() != receipt.len() as u64
        || fs::read(marker)? != receipt
        || !profile.symlink_metadata()?.is_dir()
        || !path.symlink_metadata()?.is_file()
        || fs::read_dir(profile)?.count() != 1
    {
        return Err("destination is not an unchanged player import".into());
    }
    // SqliteStorage::open can initialize a database. Never do that on retry.
    // Even a read-only SQLite connection may create sidecars in WAL mode.
    let mut header = [0; 20];
    fs::File::open(&path)?.read_exact(&mut header)?;
    if header[18..] != [1, 1] {
        return Err("unexpected SQLite journal format".into());
    }
    let mut connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let db = connection.transaction()?;
    let application: i32 = db.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let schema: i32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if !oryva_storage::is_snapshot_application(application) || schema != 1 {
        return Err("unrecognized import database".into());
    }
    let ddl: String = db.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'snapshots'
         AND (SELECT count(*) FROM sqlite_master) = 1",
        [],
        |row| row.get(0),
    )?;
    // integrity_check only covers pages SQLite considers part of the database.
    let pages: u32 = db.pragma_query_value(None, "page_count", |row| row.get(0))?;
    let size: u32 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    if !ddl.split_whitespace().eq(SNAPSHOTS_V1.split_whitespace())
        || u64::from(pages) * u64::from(size) != path.metadata()?.len()
        || db.query_row("PRAGMA integrity_check(1)", [], |row| {
            row.get::<_, String>(0)
        })? != "ok"
    {
        return Err("unexpected or damaged import database".into());
    }
    let exact: bool = db.query_row(
        "SELECT count(*) = 1 AND sum(kind = 0 AND owner COLLATE BINARY = ?1 AND version = 1 AND bytes = ?2) = 1
         FROM snapshots",
        rusqlite::params![owner, native],
        |row| row.get(0),
    )?;
    if !exact {
        return Err("destination snapshot differs from import".into());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export<'a> {
    owner: String,
    #[serde(borrow)]
    liner_player_session_v2: &'a RawValue,
}

enum Action {
    Import,
    Verify,
    Rollback,
}

fn stage(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    run(source, destination, Action::Import)
}

fn run(source: &Path, destination: &Path, action: Action) -> Result<(), Box<dyn Error>> {
    let name = destination.file_name().ok_or("missing profile name")?;
    if !destination.is_absolute()
        || name
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with(".oryva-import-")
    {
        return Err("use a new absolute profile directory".into());
    }
    // A trailing separator or "/." can make symlink_metadata follow a
    // directory link. Inspect and rename the same bare final component.
    let parent = destination.parent().ok_or("missing profile parent")?;
    let normalized = parent.join(name);
    let destination = normalized.as_path();
    let mut bytes = Vec::new();
    fs::File::open(source)?
        .take(MAX_EXPORT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_EXPORT {
        return Err("player export exceeds 32 MiB".into());
    }
    let export: Export = serde_json::from_slice(&bytes)?;
    let Some(("hyprr" | "liner", id)) = export.owner.split_once(':') else {
        return Err("a backend-qualified account owner is required".into());
    };
    if id.trim().is_empty() || id.trim() != id || id.chars().any(char::is_control) {
        return Err("invalid account owner".into());
    }
    let envelope = export.liner_player_session_v2.get().as_bytes();
    let mut json = portable_player_state(envelope)?;
    let state = json
        .as_object_mut()
        .ok_or("missing player state")?;
    let native = serde_json::to_vec(state)?;
    let saved: SavedPlayer = serde_json::from_slice(&native)?;
    if state.is_empty()
        || !(0.0..=1.0).contains(&saved.preferences.volume)
        || saved.position_ms < 0.0
        || saved.duration_ms < 0.0
    {
        return Err("invalid player state".into());
    }
    let expected = PlayerState::restore(saved);
    let key = SnapshotKey::AccountPlayer {
        owner: &export.owner,
    };
    // Distinguish changes even to discarded fields without retaining the export.
    // This is a retry hint only; verify the owner and full stored bytes separately.
    let receipt = format!("{}:{:x}", bytes.len(), Sha256::digest(&bytes));
    let verify = |dir: &Path| verify_retry(dir, receipt.as_bytes(), &export.owner, &native);
    let exists = match destination.symlink_metadata() {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    match action {
        Action::Verify => {
            verify(destination)?;
            println!("PLAYER_VERIFY_OK");
            return Ok(());
        }
        Action::Rollback => {
            let mut name = name.to_owned();
            name.push(".oryva-rollback");
            let archive = parent.join(name);
            if exists {
                verify(destination)?;
                publish(destination, &archive)?;
            }
            // Also covers interruption after rename but before acknowledgement.
            verify(&archive)?;
            #[cfg(unix)]
            fs::File::open(parent)?.sync_all()?;
            println!("PLAYER_ROLLBACK_OK");
            return Ok(());
        }
        Action::Import if exists => {
            verify(destination)?;
            #[cfg(unix)]
            fs::File::open(parent)?.sync_all()?;
            println!("PLAYER_IMPORT_OK unchanged");
            return Ok(());
        }
        Action::Import => {}
    }
    let pending = pending_dir(parent)?;
    let profile = pending.path().join("oryva-slint");
    fs::create_dir(&profile)?;
    let path = profile.join(DATABASE);
    {
        let mut db = SqliteStorage::open(&path)?;
        if db.save(key, None, &native)? != SaveResult::Saved(1) {
            return Err("destination already contains player data".into());
        }
    }
    {
        let db = SqliteStorage::open(&path)?;
        let restored = db.load(key)?.ok_or("missing staged snapshot")?;
        if restored.version != 1
            || restored.bytes != native
            || db.load(SnapshotKey::Player)?.is_some()
        {
            return Err("staged snapshot verification failed".into());
        }
    }
    fs::File::options().write(true).open(&path)?.sync_all()?;
    {
        let mut marker = fs::File::create_new(pending.path().join(RECEIPT))?;
        marker.write_all(receipt.as_bytes())?;
        marker.sync_all()?;
    }
    #[cfg(unix)]
    {
        fs::File::open(&profile)?.sync_all()?;
        fs::File::open(pending.path())?.sync_all()?;
    }
    verify(pending.path())?;
    commit(pending, destination)?;
    // A failure here leaves a verified, retryable import, never a partial one.
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    println!(
        "PLAYER_IMPORT_OK tracks={} status={:?}",
        expected.queue().entries().len(),
        expected.status
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [source, destination] if source != "--verify" && source != "--rollback" => {
            stage(Path::new(source), Path::new(destination))
        }
        [flag, source, destination] if flag == "--verify" => {
            run(Path::new(source), Path::new(destination), Action::Verify)
        }
        [flag, source, destination] if flag == "--rollback" => {
            run(Path::new(source), Path::new(destination), Action::Rollback)
        }
        _ => Err(
            "usage: oryva-import-player [--verify|--rollback] EXPORT.json ABSOLUTE_DATA_DIR".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oryva_core::player_state::Status;
    use std::path::PathBuf;

    #[test]
    fn staged_player_reopens_paused_for_one_owner_without_overwriting() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("export.json");
        let destination = temp.path().join("preview");
        let track = serde_json::json!({"id":"fixture0001","title":"Synthetic","artists":"Fixture",
            "coverUrl":"","durationMs":60000,"playCount":0});
        let data = serde_json::json!({"owner":"hyprr:fixture","liner_player_session_v2":{
            "version":0, "state":{"queue":[null,{"id":"broken"},track,
                {"id":"local:x","title":"x","artists":"","coverUrl":"","durationMs":1,"playCount":0},track],
                "currentTrack":track,"currentIndex":4,"shuffle":"invalid",
            "positionMs":12000,"durationMs":60000,"volume":0.33,"connectAccount":true,
            "defaultPlaybackContext":"resume"}}});
        let bytes = serde_json::to_vec(&data).unwrap();
        fs::write(&source, &bytes).unwrap();
        stage(&source, &destination).unwrap();
        let path = destination.join("oryva-slint/snapshots.sqlite3");
        let original = fs::read(&path).unwrap();
        stage(&source, &destination).unwrap();
        assert_eq!(fs::read(&source).unwrap(), bytes);
        for (field, value) in [
            ("volume", serde_json::json!(0.7)),
            ("connectAccount", serde_json::json!(false)),
        ] {
            let mut changed = data.clone();
            changed["liner_player_session_v2"]["state"][field] = value;
            fs::write(&source, serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(stage(&source, &destination).is_err());
        }
        let mut changed = data;
        changed["owner"] = "liner:fixture".into();
        fs::write(&source, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(stage(&source, &destination).is_err());
        assert_eq!(fs::read(path).unwrap(), original);
        let db = SqliteStorage::open(destination.join("oryva-slint/snapshots.sqlite3")).unwrap();
        let key = SnapshotKey::AccountPlayer {
            owner: "hyprr:fixture",
        };
        let row = db.load(key).unwrap().unwrap();
        assert_eq!(row.version, 1);
        let player = PlayerState::restore(serde_json::from_slice(&row.bytes).unwrap());
        assert_eq!(player.status, Status::Paused);
        assert_eq!(player.queue().entries().len(), 2);
        assert_eq!(player.queue().snapshot().current_index, 1);
        assert_eq!(player.position_ms, 12000.);
        assert_eq!(player.preferences.volume, 0.33);
        assert!(!player.preferences.connect_account);
        assert!(
            db.load(SnapshotKey::AccountPlayer {
                owner: "liner:fixture"
            })
            .unwrap()
            .is_none()
        );
    }

    fn fixture(parent: &Path) -> PathBuf {
        let source = parent.join("export.json");
        fs::write(
            &source,
            r#"{"owner":"liner:fixture","liner_player_session_v2":{
            "state":{"volume":0.5,"defaultPlaybackContext":"empty","queue":[],"positionMs":10}}}"#,
        )
        .unwrap();
        source
    }

    #[test]
    fn verify_never_creates_and_rollback_preserves_a_retryable_archive() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let destination = temp.path().join("preview");
        let archive = temp.path().join("preview.oryva-rollback");
        for action in [Action::Verify, Action::Rollback] {
            assert!(run(&source, &destination, action).is_err());
        }
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        stage(&source, &destination).unwrap();
        let db = "oryva-slint/snapshots.sqlite3";
        let original = fs::read(destination.join(db)).unwrap();
        run(&source, &destination, Action::Verify).unwrap();
        for _ in 0..2 {
            run(&source, &destination, Action::Rollback).unwrap();
            assert!(!destination.exists());
            assert_eq!(fs::read(archive.join(db)).unwrap(), original);
        }
        run(&source, &archive, Action::Verify).unwrap();
        stage(&source, &destination).unwrap();
        assert!(run(&source, &destination, Action::Rollback).is_err());
        run(&source, &destination, Action::Verify).unwrap();
        assert_eq!(fs::read(archive.join(db)).unwrap(), original);
    }

    #[test]
    fn rollback_refuses_foreign_schema_sidecars_and_extra_data() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let destination = temp.path().join("preview");
        stage(&source, &destination).unwrap();
        let path = destination.join("oryva-slint/snapshots.sqlite3");
        let refuse = || {
            let before = fs::read(&path).unwrap();
            for action in [Action::Verify, Action::Rollback, Action::Import] {
                assert!(run(&source, &destination, action).is_err());
            }
            assert_eq!(fs::read(&path).unwrap(), before);
            assert!(!temp.path().join("preview.oryva-rollback").exists());
        };
        let sidecar = path.with_extension("sqlite3-wal");
        fs::write(&sidecar, b"fixture").unwrap();
        refuse();
        assert_eq!(fs::read(&sidecar).unwrap(), b"fixture");
        fs::remove_file(sidecar).unwrap();
        let original = fs::read(&path).unwrap();
        for sql in [
            "PRAGMA application_id = 123",
            "PRAGMA user_version = 2",
            "CREATE TABLE unrelated (id INTEGER)",
            "ALTER TABLE snapshots ADD COLUMN unrelated TEXT DEFAULT 'fixture'",
            "CREATE TABLE replacement AS SELECT * FROM snapshots;
             DROP TABLE snapshots;
             ALTER TABLE replacement RENAME TO snapshots",
            "UPDATE snapshots SET version = 2",
        ] {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch(sql)
                .unwrap();
            refuse();
            fs::write(&path, &original).unwrap();
        }
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"unexpected tail")
            .unwrap();
        refuse();
        fs::write(&path, b"truncated").unwrap();
        refuse();
    }

    #[test]
    #[cfg(unix)]
    fn trailing_separator_does_not_hide_a_profile_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let profile = temp.path().join("real");
        stage(&source, &profile).unwrap();
        let link = temp.path().join("preview");
        std::os::unix::fs::symlink(&profile, &link).unwrap();
        for path in [link.join(""), link.join(".")] {
            for action in [Action::Import, Action::Verify, Action::Rollback] {
                assert!(run(&source, &path, action).is_err());
            }
        }
        assert!(link.is_symlink());
        assert!(!temp.path().join("preview.oryva-rollback").exists());
        run(&source, &profile, Action::Verify).unwrap();
    }

    #[test]
    fn interrupted_renames_require_a_complete_profile_before_acknowledgement() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let destination = temp.path().join("preview");
        let archive = temp.path().join("preview.oryva-rollback");
        // Stop immediately after publication, before the caller acknowledges it.
        let staged = temp.path().join("staged");
        stage(&source, &staged).unwrap();
        let receipt = fs::read(staged.join(RECEIPT)).unwrap();
        let db = "oryva-slint/snapshots.sqlite3";
        let original = fs::read(staged.join(db)).unwrap();
        publish(&staged, &destination).unwrap();
        stage(&source, &destination).unwrap();
        assert_eq!(fs::read(destination.join(db)).unwrap(), original);

        // Stop at the same boundary during rollback. A missing destination
        // alone must never acknowledge a damaged archive or recreate a profile.
        publish(&destination, &archive).unwrap();
        let marker = archive.join(RECEIPT);
        fs::write(&marker, &receipt[..receipt.len() / 2]).unwrap();
        assert!(run(&source, &destination, Action::Rollback).is_err());
        assert!(!destination.exists());
        assert_eq!(fs::read(&marker).unwrap(), &receipt[..receipt.len() / 2]);
        fs::write(marker, receipt).unwrap();
        run(&source, &destination, Action::Rollback).unwrap();
        assert!(!destination.exists());
        assert_eq!(fs::read(archive.join(db)).unwrap(), original);
    }

    #[test]
    fn invalid_owner_fails_but_local_tracks_leave_preferences_intact() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let destination = temp.path().join("preview");
        let mut data: serde_json::Value =
            serde_json::from_slice(&fs::read(&source).unwrap()).unwrap();
        for owner in ["fixture", "hyprr:", "liner: fixture", "hyprr:a\0b"] {
            data["owner"] = owner.into();
            fs::write(&source, serde_json::to_vec(&data).unwrap()).unwrap();
            assert!(stage(&source, &destination).is_err());
        }
        data["owner"] = "liner:fixture".into();
        data["liner_player_session_v2"]["state"]["queue"] = serde_json::json!([{
            "id":"local:fixture","title":"Synthetic","artists":"Fixture","coverUrl":"",
            "durationMs":60000,"playCount":0
        }]);
        fs::write(&source, serde_json::to_vec(&data).unwrap()).unwrap();
        stage(&source, &destination).unwrap();
        stage(&source, &destination).unwrap();
        let db = SqliteStorage::open(destination.join("oryva-slint/snapshots.sqlite3")).unwrap();
        let row = db.load(SnapshotKey::AccountPlayer { owner: "liner:fixture" }).unwrap().unwrap();
        let saved: SavedPlayer = serde_json::from_slice(&row.bytes).unwrap();
        assert_eq!(saved.preferences.volume, 0.5);
        assert!(saved.queue.queue.is_empty());
    }

    #[test]
    fn abandoned_stage_is_ignored_and_advanced_snapshot_is_never_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let destination = temp.path().join("preview");
        let abandoned = pending_dir(temp.path()).unwrap().keep();
        let partial = abandoned.join("partial");
        fs::write(&partial, b"interrupted").unwrap();
        stage(&source, &destination).unwrap();
        assert_eq!(fs::read(partial).unwrap(), b"interrupted");
        let path = destination.join("oryva-slint/snapshots.sqlite3");
        {
            let mut db = SqliteStorage::open(&path).unwrap();
            let key = SnapshotKey::AccountPlayer {
                owner: "liner:fixture",
            };
            let row = db.load(key).unwrap().unwrap();
            let state: serde_json::Value = serde_json::from_slice(&row.bytes).unwrap();
            assert_eq!(
                state,
                serde_json::json!({"volume":0.5,"defaultPlaybackContext":"empty"})
            );
            assert_eq!(
                db.save(key, Some(1), &row.bytes).unwrap(),
                SaveResult::Saved(2)
            );
        }
        let newer = fs::read(&path).unwrap();
        assert!(stage(&source, &destination).is_err());
        assert_eq!(fs::read(path).unwrap(), newer);
    }

    #[test]
    fn competing_empty_directory_blocks_publication_and_rolls_back_only_pending() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let destination = temp.path().join("preview");
        let pending = pending_dir(temp.path()).unwrap();
        let path = pending.path().to_owned();
        fs::write(path.join("partial"), b"incomplete").unwrap();
        fs::create_dir(&destination).unwrap();
        assert!(commit(pending, &destination).is_err());
        assert!(!path.exists());
        assert!(stage(&source, &destination).is_err());
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
        fs::remove_dir(&destination).unwrap();
        stage(&source, &destination).unwrap();
    }

    #[test]
    fn matching_receipt_does_not_authorize_another_owner_or_changed_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let destination = temp.path().join("preview");
        stage(&source, &destination).unwrap();
        let path = destination.join("oryva-slint/snapshots.sqlite3");
        for update in [
            "UPDATE snapshots SET owner = 'hyprr:fixture'",
            "UPDATE snapshots SET owner = 'liner:fixture', bytes = x'7b7d'",
        ] {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(update, [])
                .unwrap();
            let before = fs::read(&path).unwrap();
            assert!(stage(&source, &destination).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn marked_profile_with_missing_database_is_not_reinitialized() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path());
        let destination = temp.path().join("preview");
        stage(&source, &destination).unwrap();
        let path = destination.join("oryva-slint/snapshots.sqlite3");
        fs::remove_file(&path).unwrap();
        assert!(stage(&source, &destination).is_err());
        assert!(!path.exists());
    }
}
