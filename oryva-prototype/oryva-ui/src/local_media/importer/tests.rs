use super::*;
use crate::local_media::View;
use std::{fs, time::Duration};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("oryva-import-{:016x}", fastrand::u64(..)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn wav(&self, name: &str, sample: u16) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = b"RIFF".to_vec();
        bytes.extend(1636u32.to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(8000u32.to_le_bytes());
        bytes.extend(16000u32.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(1600u32.to_le_bytes());
        bytes.resize(1642, 0);
        bytes.extend(sample.to_le_bytes());
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn drop_batches_persist_every_track_and_report_progress() {
    for count in [1, 237, 1000, 2000] {
        let fixture = Fixture::new();
        let root = fixture.0.join("library");
        let mut files = Batch::default();
        let mut expected = HashSet::new();
        for i in 0..count {
            let name = format!("Synthetic - {i}.wav");
            files.push(fixture.wav(&name, i as u16));
            expected.insert(name);
        }
        let mut view = View::default();
        view.start_import(root.clone(), files);
        let result = view
            .pending
            .take()
            .unwrap()
            .recv_timeout(Duration::from_secs(300))
            .unwrap();
        let progress = view.progress.as_mut().unwrap();
        assert_eq!(
            progress.update(),
            Some(format!("Importing audio… {count} of {count}"))
        );
        assert_eq!(progress.update(), None);
        assert_eq!((result.added, result.duplicates), (count, 0));
        assert!(result.message.is_empty());
        assert_eq!(result.records.len(), count);
        let reopened = local_media::records(&root);
        assert!(
            result
                .records
                .iter()
                .map(|r| &r.track.id)
                .eq(reopened.iter().map(|r| &r.track.id))
        );
        assert_eq!(
            reopened
                .into_iter()
                .map(|r| r.file_name)
                .collect::<HashSet<_>>(),
            expected
        );
    }
}

#[test]
fn retry_skips_exact_matches_but_preserves_distinct_names_and_changed_audio() {
    let fixture = Fixture::new();
    let root = fixture.0.join("library");
    let a = fixture.wav("one/Track.wav", 123);
    let b = fixture.wav("two/Track.wav", 124);
    let c = fixture.wav("Another.wav", 123);
    let paths = [a.clone(), a, b, c];
    let run = || paths.iter().cloned().collect::<Batch>().run(&root, None);
    let first = run();
    assert_eq!((first.added, first.duplicates, first.message.as_str()), (3, 1, ""));
    let retry = run();
    assert_eq!((retry.added, retry.duplicates, retry.message.as_str()), (0, 4, ""));
    assert_eq!(retry.records.len(), 3);
    assert!(
        first
            .records
            .iter()
            .zip(retry.records)
            .all(|(a, b)| a.track.id == b.track.id)
    );
}

#[test]
fn failed_files_do_not_abort_or_duplicate_successes_on_retry() {
    let fixture = Fixture::new();
    let root = fixture.0.join("library");
    let bad = fixture.0.join("broken.wav");
    fs::write(&bad, b"not audio").unwrap();
    let paths = [
        fixture.wav("first.wav", 1),
        fixture.0.join("unsupported.txt"),
        bad,
        fixture.0.join("missing.wav"),
        fixture.wav("last.wav", 2),
    ];
    let run = || paths.iter().cloned().collect::<Batch>().run(&root, None);
    let first = run();
    assert_eq!(first.records.len(), 2);
    assert_eq!(first.added, 2);
    assert!(first.message.starts_with("Failed 3: "));
    assert_eq!(fs::read(&paths[2]).unwrap(), b"not audio");
    fixture.wav("broken.wav", 42);
    let second = run();
    assert_eq!(second.records.len(), 3);
    assert_eq!(second.added, 1);
    assert_eq!(second.duplicates, 2);
    assert!(second.message.starts_with("Failed 2: "));
    assert_eq!(fs::read_dir(root).unwrap().count(), 3);
}

#[test]
fn bounded_queue_counts_overflow_separately_from_duplicate_events() {
    let mut files = (0..MAX_FILES + 2)
        .map(|i| PathBuf::from(format!("{i}.wav")))
        .collect::<Batch>();
    files.push("0.wav".into());
    assert_eq!(files.paths.len(), MAX_FILES);
    assert_eq!(files.overflow, 2);
    assert_eq!(files.duplicates, 1);
}

#[test]
fn folder_import_and_cancellation_keep_committed_audio() {
    let fixture = Fixture::new();
    let root = fixture.0.join("library");
    fixture.wav("album/disc/one.WAV", 1);
    fs::write(fixture.0.join("album/readme.txt"), b"not audio").unwrap();
    let folder = || [fixture.0.join("album")].into_iter().collect::<Batch>();
    let first = folder().run(&root, None);
    assert_eq!(first.added, 1);
    assert!(first.message.is_empty());
    fixture.wav("album/disc/two.wav", 2);
    let progress = folder().progress().unwrap();
    progress.cancel();
    let cancelled = folder().run(&root, Some(progress));
    assert!(cancelled.message.contains("cancelled"));
    assert_eq!(cancelled.records.len(), 1);
    let retry = folder().run(&root, None);
    assert_eq!((retry.added, retry.duplicates, retry.message.as_str()), (1, 1, ""));
}
