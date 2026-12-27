use oryva_core::{
    player_state::{PlayerState, Status},
    storage::{SaveResult, SnapshotKey, SnapshotStorage},
};
use oryva_storage::{Error, SqliteStorage, decode_legacy_player};
use rusqlite::Connection;

#[test]
fn capacitor_import_does_not_replace_native_data_or_enable_native_options() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = SqliteStorage::open(dir.path().join("snapshots.sqlite3")).unwrap();
    let owner = "hyprr:42";
    let key = SnapshotKey::AccountPlayer { owner };
    store.import_account_player(owner, b"{").unwrap();
    assert!(store.load(key).unwrap().is_none());
    store.import_account_player(owner, br#"{"state":{"volume":0.4,"sidebarExpanded":true,"positionMs":123}}"#).unwrap();
    store.import_account_player(owner, br#"{"state":{"volume":0.9}}"#).unwrap();
    let saved = store.load(key).unwrap().unwrap();
    assert_eq!(saved.version, 1);
    assert_eq!(saved.bytes, br#"{"volume":0.4}"#);
    assert!(store.load(SnapshotKey::AccountPlayer { owner: "liner:42" }).unwrap().is_none());
}

#[test]
fn upgrades_old_database_id_without_losing_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshots.sqlite3");
    let mut store = SqliteStorage::open(&path).unwrap();
    store.save(SnapshotKey::Player, None, b"{}").unwrap();
    drop(store);
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "application_id", 0x4c41_4e45).unwrap();
    let reopened = SqliteStorage::open(&path).unwrap();
    let snapshot = reopened.load(SnapshotKey::Player).unwrap().unwrap();
    assert_eq!(snapshot.bytes, b"{}");
    assert_eq!(snapshot.version, 1);
    let id: i32 = db
        .pragma_query_value(None, "application_id", |r| r.get(0))
        .unwrap();
    assert_eq!(id.to_be_bytes(), *b"ORYV");
}

#[test]
fn snapshot_versions_prevent_stale_writes_across_connections_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshots.sqlite3");
    let mut first = SqliteStorage::open(&path).unwrap();
    let mut second = SqliteStorage::open(&path).unwrap();
    let alice = SnapshotKey::LikedSongs {
        owner: "legacy:alice",
    };
    let bob = SnapshotKey::LikedSongs { owner: "hyprr:bob" };
    assert_eq!(
        first.save(alice, None, b"[]").unwrap(),
        SaveResult::Saved(1)
    );
    let stale = second.load(alice).unwrap().unwrap().version;
    assert_eq!(
        first
            .save(alice, Some(1), br#"{"tracks":[],"revision":"2"}"#)
            .unwrap(),
        SaveResult::Saved(2)
    );
    assert_eq!(
        second.save(alice, Some(stale), b"[]").unwrap(),
        SaveResult::Conflict
    );
    assert_eq!(second.save(bob, None, b"[]").unwrap(), SaveResult::Saved(1));
    drop(first);
    drop(second);

    let reopened = SqliteStorage::open(&path).unwrap();
    assert_eq!(
        reopened.load(alice).unwrap().unwrap().bytes,
        br#"{"tracks":[],"revision":"2"}"#
    );
    assert_eq!(reopened.load(bob).unwrap().unwrap().bytes, b"[]");
    assert!(reopened.load(SnapshotKey::Player).unwrap().is_none());
}

#[test]
fn account_playback_snapshots_do_not_replace_fixture_or_other_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshots.sqlite3");
    let mut storage = SqliteStorage::open(&path).unwrap();
    let account = SnapshotKey::AccountPlayer { owner: "hyprr:alice" };
    let legacy_account = SnapshotKey::AccountPlayer { owner: "liner:alice" };
    storage.save(SnapshotKey::Player, None, br#"{"volume":0.4}"#).unwrap();
    storage.save(account, None, br#"{"volume":0.8}"#).unwrap();
    drop(storage);

    let storage = SqliteStorage::open(&path).unwrap();
    assert_eq!(storage.load(SnapshotKey::Player).unwrap().unwrap().bytes, br#"{"volume":0.4}"#);
    assert_eq!(storage.load(account).unwrap().unwrap().bytes, br#"{"volume":0.8}"#);
    assert!(storage.load(legacy_account).unwrap().is_none());
}

#[test]
fn track_lyrics_survive_reopen_without_colliding_across_accounts_or_ids() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("snapshots.sqlite3");
    let track = SnapshotKey::TrackLyrics { owner: "hyprr:alice", track_id: ":synthetic" };
    let collision = SnapshotKey::TrackLyrics { owner: "hyprr:alice:", track_id: "synthetic" };
    let other = SnapshotKey::TrackLyrics { owner: "liner:alice", track_id: ":synthetic" };
    let mut first = SqliteStorage::open(&path).unwrap();
    assert_eq!(first.save(track, None, b"synthetic text").unwrap(), SaveResult::Saved(1));
    assert_eq!(first.save(collision, None, b"another text").unwrap(), SaveResult::Saved(1));
    drop(first);

    let reopened = SqliteStorage::open(&path).unwrap();
    assert_eq!(reopened.load(track).unwrap().unwrap().bytes, b"synthetic text");
    assert_eq!(reopened.load(collision).unwrap().unwrap().bytes, b"another text");
    assert!(reopened.load(other).unwrap().is_none());
    assert!(reopened.load(SnapshotKey::AccountPlayer { owner: "hyprr:alice" }).unwrap().is_none());
}

#[test]
fn unsupported_current_track_does_not_transfer_its_position_to_another_song() {
    let remote = serde_json::json!({"id":"remote","artists":"A","title":"B",
        "coverUrl":"","durationMs":1000,"playCount":0});
    let mut device = remote.clone();
    device["onlyOnDevice"] = "Laptop".into();
    let export = serde_json::json!({"state":{"defaultPlaybackContext":"resume",
        "currentIndex":0,"currentTrack":device,"queue":[device,remote],
        "volume":2,"positionMs":500,"durationMs":1000,"shuffle":true}});
    let saved = decode_legacy_player(&serde_json::to_vec(&export).unwrap()).unwrap();
    assert_eq!(saved.queue.queue.len(), 1);
    assert_eq!(saved.queue.current_index, Some(-1));
    assert!(saved.queue.current_track.is_none());
    assert!(saved.queue.shuffle);
    assert_eq!((saved.position_ms, saved.duration_ms), (0., 0.));
}

#[test]
fn explicit_import_preserves_unknown_settings_and_never_replaces_native_data() {
    let mut storage = SqliteStorage::open(":memory:").unwrap();
    let legacy = br#"{"version":0,"state":{"queue":[],"currentIndex":-1,"volume":0.5,"futureSetting":true}}"#;
    assert_eq!(
        storage.import_player_session(legacy).unwrap(),
        SaveResult::Saved(1)
    );
    assert_eq!(
        storage.import_player_session(legacy).unwrap(),
        SaveResult::Saved(1)
    );
    let loaded = storage.load(SnapshotKey::Player).unwrap().unwrap();
    assert_eq!(loaded.bytes, legacy);
    let player = PlayerState::restore(decode_legacy_player(&loaded.bytes).unwrap());
    assert_eq!(player.status, Status::Idle);
    assert_eq!(player.preferences.volume, 0.5);
    assert_eq!(
        storage
            .import_player_session(br#"{"version":0,"state":{}}"#)
            .unwrap(),
        SaveResult::Conflict
    );
    assert!(matches!(
        storage.import_player_session(br#"{"version":10,"state":{}}"#),
        Err(Error::UnsupportedPlayerVersion(10))
    ));
    assert!(
        storage
            .import_liked_snapshot("owner", br#"{"tracks":null}"#)
            .is_err()
    );
    assert_eq!(
        storage
            .import_liked_snapshot("owner", br#"{"tracks":[]}"#)
            .unwrap(),
        SaveResult::Saved(1)
    );
}

#[test]
fn rejects_unknown_schema_and_unrelated_databases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("future.sqlite3");
    SqliteStorage::open(&path).unwrap();
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    assert!(matches!(
        SqliteStorage::open(&path),
        Err(Error::UnsupportedSchema(99))
    ));
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
            .unwrap(),
        99
    );

    let path = dir.path().join("other.sqlite3");
    let db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE unrelated (id INTEGER)", [])
        .unwrap();
    assert!(matches!(
        SqliteStorage::open(&path),
        Err(Error::ForeignDatabase)
    ));
}
