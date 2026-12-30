use super::{LocalRecord, ResultSet, local_media};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

// Bound queued input while a previous import is still running.
const MAX_FILES: usize = 16_384;

#[derive(Default)]
pub(super) struct Batch {
    paths: Vec<PathBuf>,
    seen: HashSet<PathBuf>,
    duplicates: usize,
    overflow: usize,
}

impl FromIterator<PathBuf> for Batch {
    fn from_iter<T: IntoIterator<Item = PathBuf>>(paths: T) -> Self {
        let mut batch = Self::default();
        for path in paths {
            batch.push(path);
        }
        batch
    }
}

// The UI samples one counter per tick, never a backlog of per-file messages.
#[derive(Clone)]
pub(super) struct Progress {
    done: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
    cancelled: Arc<AtomicBool>,
    displayed: Option<usize>,
}

impl Progress {
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub(super) fn update(&mut self) -> Option<String> {
        let done = self.done.load(Ordering::Relaxed);
        if self.displayed == Some(done) {
            return None;
        }
        self.displayed = Some(done);
        Some(format!(
            "Importing audio… {done} of {}",
            self.total.load(Ordering::Relaxed)
        ))
    }
}

impl Batch {
    pub(super) fn push(&mut self, path: PathBuf) {
        if self.seen.contains(&path) {
            self.duplicates += 1;
        } else if self.paths.len() == MAX_FILES {
            self.overflow += 1;
        } else {
            self.seen.insert(path.clone());
            self.paths.push(path);
        }
    }

    pub(super) fn progress(&self) -> Option<Progress> {
        (!self.paths.is_empty()).then(|| Progress {
            done: Arc::default(),
            total: Arc::new(AtomicUsize::new(self.paths.len())),
            cancelled: Arc::default(),
            displayed: None,
        })
    }

    pub(super) fn run(self, root: &Path, progress: Option<Progress>) -> ResultSet {
        let cancelled = || {
            progress
                .as_ref()
                .is_some_and(|p| p.cancelled.load(Ordering::Relaxed))
        };
        let mut files = Batch {
            duplicates: self.duplicates,
            overflow: self.overflow,
            ..Default::default()
        };
        let mut folders = Vec::new();
        for path in self.paths {
            if path.is_dir() {
                folders.push(path);
            } else {
                files.push(path);
            }
        }
        let mut errors = 0;
        let mut visited = HashSet::new();
        let managed = root.canonicalize().ok();
        // Scan only on the worker. Never recurse into links or Oryva's own copies.
        while let Some(folder) = folders.pop() {
            if cancelled() {
                break;
            }
            let Ok(key) = folder.canonicalize() else {
                errors += 1;
                continue;
            };
            if managed.as_ref().is_some_and(|root| key.starts_with(root)) || !visited.insert(key) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(folder) else {
                errors += 1;
                continue;
            };
            for entry in entries {
                if cancelled() {
                    break;
                }
                let Ok(entry) = entry else {
                    errors += 1;
                    continue;
                };
                let Ok(kind) = entry.file_type() else {
                    errors += 1;
                    continue;
                };
                if kind.is_dir() {
                    if visited.len() + folders.len() < MAX_FILES {
                        folders.push(entry.path());
                    } else {
                        errors += 1;
                    }
                } else if kind.is_file()
                    && entry
                        .path()
                        .extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|ext| {
                            local_media::EXTENSIONS
                                .iter()
                                .any(|e| ext.eq_ignore_ascii_case(e))
                        })
                {
                    files.push(entry.path());
                }
            }
        }
        if let Some(p) = &progress {
            p.total.store(files.paths.len(), Ordering::Relaxed);
        }
        drop(files.seen);
        let mut records = local_media::records(root);
        if files.paths.is_empty() {
            return ResultSet {
                records,
                added: 0,
                duplicates: 0,
                message: if cancelled() {
                    "Import cancelled".into()
                } else if errors > 0 {
                    format!("Unreadable entries: {errors}")
                } else if progress.is_some() {
                    "No supported audio files".into()
                } else {
                    String::new()
                },
                removed: None,
            };
        }
        let mut candidates = HashMap::<String, Vec<usize>>::new();
        for (index, record) in records.iter().enumerate() {
            candidates
                .entry(record.file_name.clone())
                .or_default()
                .push(index);
        }
        let mut imported = 0;
        let mut duplicates = files.duplicates;
        let mut failed = 0;
        let mut first_error = None;
        for (i, path) in files.paths.into_iter().enumerate() {
            if cancelled() {
                break;
            }
            let matches = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| candidates.get(name));
            match import_one(
                root,
                &path,
                matches.into_iter().flatten().map(|&i| &records[i]),
            ) {
                Ok(None) => duplicates += 1,
                Ok(Some(record)) => {
                    candidates
                        .entry(record.file_name.clone())
                        .or_default()
                        .push(records.len());
                    records.push(record);
                    imported += 1;
                }
                Err(error) => {
                    failed += 1;
                    first_error.get_or_insert(error);
                }
            }
            if let Some(progress) = &progress {
                progress.done.store(i + 1, Ordering::Relaxed);
            }
        }
        // Keep the platform's newest-first order without rescanning the library.
        records.sort_by(|a, b| {
            b.added_at
                .cmp(&a.added_at)
                .then_with(|| a.track.id.cmp(&b.track.id))
        });
        let mut details = Vec::new();
        if cancelled() {
            details.push("Import cancelled".into());
        }
        if errors > 0 {
            details.push(format!("Unreadable entries: {errors}"));
        }
        if files.overflow > 0 {
            details.push(format!("Over batch limit: {} skipped", files.overflow));
        }
        if let Some(reason) = first_error {
            details.push(format!("Failed {failed}: {reason}"));
        }
        ResultSet {
            records,
            added: imported,
            duplicates,
            message: details.join(" · "),
            removed: None,
        }
    }
}

fn import_one<'a>(
    root: &Path,
    source: &Path,
    candidates: impl Iterator<Item = &'a LocalRecord>,
) -> Result<Option<LocalRecord>, String> {
    for candidate in candidates {
        if same_audio(root, source, candidate).map_err(|error| error.to_string())? {
            return Ok(None);
        }
    }
    let record = local_media::import(root, source)?;
    // Only report tracks that will survive the next library scan.
    local_media::read_record(root, &record.track.id)
        .map(Some)
        .ok_or_else(|| "Cannot reopen saved track".to_owned())
}

// Filename supplies fallback artist/title. Equal bytes under distinct names
// can be intentional; equal names and lengths alone do not prove a duplicate.
fn same_audio(root: &Path, source: &Path, record: &LocalRecord) -> io::Result<bool> {
    let metadata = source.metadata()?;
    if !metadata.is_file() || metadata.len() != record.size {
        return Ok(false);
    }
    let Some(audio) = local_media::audio_path(root, &record.track.id) else {
        return Ok(false);
    };
    let mut saved = File::open(audio)?;
    if saved.metadata()?.len() != record.size {
        return Ok(false);
    }
    let mut original = File::open(source)?;
    let mut left = record.size;
    let (mut a, mut b) = ([0; 16384], [0; 16384]);
    while left > 0 {
        let len = left.min(a.len() as u64) as usize;
        original.read_exact(&mut a[..len])?;
        saved.read_exact(&mut b[..len])?;
        if a[..len] != b[..len] {
            return Ok(false);
        }
        left -= len as u64;
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
