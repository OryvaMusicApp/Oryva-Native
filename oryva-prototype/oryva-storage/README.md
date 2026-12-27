# Oryva SQLite storage

`oryva-storage` implements `oryva_core::storage::SnapshotStorage`. It links the
system SQLite library (tested on Linux); SQLite is not a dependency of Core or
the current UI. Supply the database path from a platform adapter and perform
blocking calls on a worker.

Schema 1 stores one player snapshot and one liked-song snapshot per owner.
The database has a legacy application identifier and versioned, transactional
schema initialization. Newer schemas and unrelated databases are rejected.
Writes use the version returned by `load`; a stale writer receives `Conflict`
and must decide whether to reload or discard its update.

The legacy import entry points accept explicit exports of
`liner_player_session_v2` (Zustand version 0 envelope) and values from
`likedSnapshots` (legacy array or `{tracks, revision?}`). They validate the
known fields and retain the original bytes. Importing the same bytes again
is idempotent; different existing data is not overwritten. Use
`decode_legacy_player` to read the imported player state.

## Explicit player profile

With Oryva closed, use a private parent directory and keep the original export
outside it. For an export such as
`{"owner":"liner:fixture","liner_player_session_v2":{"version":0,"state":{"volume":0.5}}}`:

```text
oryva-import-player EXPORT.json ABSOLUTE_DATA_DIR
oryva-import-player --verify EXPORT.json ABSOLUTE_DATA_DIR
oryva-import-player --rollback EXPORT.json ABSOLUTE_DATA_DIR
```

The CLI stages a filtered native account snapshot in a new directory.
During resume, it skips malformed, local and device-only queue entries and
remaps the cursor by original position. A skipped current track cannot pass
its playback position to another song. Keep the export and local audio:
this operation does not copy media or transfer sign-in credentials.
Verification never creates a profile. Retries require the identical export,
receipt, owner, initial snapshot and a healthy, isolated database with the
original schema and no trailing data. Use the directory itself, not a symlink.
Rollback renames it to `ABSOLUTE_DATA_DIR.oryva-rollback` without replacing
anything. Repeating rollback with the original directory absent verifies the
archive. To re-stage, repeat the import; retain the archive separately before
another rollback. Changed or active profiles require separate handling.
This only reverses profile staging, not installation or account migration.

If interrupted, repeat the **same command** with the same export and destination.
Before publication, an abandoned `.oryva-import-*` directory may remain; a retry
stages afresh and leaves that directory alone. After either rename, a retry
checks the published profile or rollback archive before reporting success.
If rollback was interrupted, retry `--rollback` before importing again: a new
import would recreate the destination and block rollback to the occupied archive.

This schema is for user snapshots. It does not duplicate the artwork,
downloads or audio caches. Full IndexedDB migration and a native writer
for edited player preferences are separate work.
