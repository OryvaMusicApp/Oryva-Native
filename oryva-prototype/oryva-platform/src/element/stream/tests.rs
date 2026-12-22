use super::*;
use std::sync::atomic::AtomicUsize;

struct Fixture {
    data: Mutex<File>,
    calls: AtomicUsize,
    disconnect: AtomicBool,
}
impl Blocks for Fixture {
    fn fetch(&self, file: u64, offset: u64, _: &AtomicBool) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.disconnect.swap(false, Ordering::Relaxed) {
            return Err("closed".into());
        }
        let mut data = self.data.lock().unwrap();
        data.seek(SeekFrom::Start(offset)).unwrap();
        let mut block = Vec::new();
        Read::by_ref(&mut *data)
            .take(BLOCK)
            .read_to_end(&mut block)
            .unwrap();
        let response = Value::Map(vec![
            ("file_id".into(), file.into()),
            ("offset".into(), offset.into()),
            ("buffer".into(), Value::Binary(block)),
        ]);
        Ok(rmp_serde::from_slice(&rmp_serde::to_vec(&response).unwrap()).unwrap())
    }
}
fn create(mut data: File, corrupt: bool) -> (Audio, Arc<Fixture>) {
    let mut digest = Sha256::new();
    data.rewind().unwrap();
    let size = io::copy(&mut data, &mut digest).unwrap();
    if corrupt {
        digest.update(b"broken")
    }
    let source = Arc::new(Fixture {
        data: Mutex::new(data),
        calls: AtomicUsize::new(0),
        disconnect: AtomicBool::new(false),
    });
    let info = Info {
        size,
        file: 22,
        hash: Some(format!("{:x}", digest.finalize())),
        mime: String::new(),
    };
    let spool = Spool::new(source.clone(), info, tempfile::tempfile().unwrap());
    (
        Audio {
            spool: Arc::new(Mutex::new(spool)),
            size,
            duration: 0.,
        },
        source,
    )
}
fn fixture(corrupt: bool) -> (Audio, Arc<Fixture>) {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&vec![1; BLOCK as usize]).unwrap();
    file.write_all(b"end").unwrap();
    create(file, corrupt)
}

#[test]
fn last_chunk_seek_cancel_resume_and_disk_cache() {
    let (audio, server) = fixture(false);
    let directory = tempfile::tempdir().unwrap();
    let cache = AudioCache::new(directory.path(), "fixture", 4 << 20);
    let q = AudioQuality::Standard;
    audio.attach_cache(cache.clone(), "el:22", q, cache.generation());
    let stop = Arc::new(AtomicBool::new(false));
    let mut reader = audio.reader(stop.clone());
    assert!(reader.seek(SeekFrom::Current(-1)).is_err());
    reader.seek(SeekFrom::End(-3)).unwrap();
    let mut end = [0; 3];
    reader.read_exact(&mut end).unwrap();
    assert_eq!(&end, b"end");
    assert_eq!(reader.read(&mut end).unwrap(), 0);
    reader.rewind().unwrap();
    server.disconnect.store(true, Ordering::Relaxed);
    assert!(reader.read(&mut end).is_err());
    assert!(!cache.contains("el:22", q));
    reader.read_exact(&mut end).unwrap();
    assert_eq!(end, [1; 3]);
    reader.seek(SeekFrom::End(-3)).unwrap();
    reader.read_exact(&mut end).unwrap();
    assert_eq!(server.calls.load(Ordering::Relaxed), 3);
    assert!(cache.contains("el:22", q));
    reader.rewind().unwrap();
    stop.store(true, Ordering::Relaxed);
    assert!(reader.read(&mut end).is_err());
}

#[test]
fn hash_mismatch_and_wrong_offsets_fail_closed() {
    let (audio, _) = fixture(true);
    let mut reader = audio.reader(Default::default());
    assert!(io::copy(&mut reader, &mut io::sink()).is_err());
    let spool = audio.spool.lock().unwrap();
    assert!(!spool.verified);
    let bad = Value::Map(vec![
        ("file_id".into(), 22.into()),
        ("offset".into(), 1.into()),
        ("buffer".into(), Value::Binary(vec![1; 3])),
    ]);
    assert!(spool.info.block(bad, BLOCK).is_err());
}

#[test]
#[ignore = "requires ffmpeg to generate synthetic signals"]
fn synthetic_native_decoders() {
    for (ext, codec) in [
        ("mp3", "libmp3lame"),
        ("ogg", "libopus"),
        ("flac", "flac"),
        ("wav", "pcm_s16le"),
    ] {
        let temp = tempfile::Builder::new()
            .suffix(&format!(".{ext}"))
            .tempfile()
            .unwrap();
        assert!(
            std::process::Command::new("ffmpeg")
                .args([
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    match ext {
                        "ogg" => "anoisesrc=duration=180:sample_rate=48000:seed=42",
                        "flac" => "anoisesrc=duration=600:sample_rate=48000:seed=42",
                        _ => "anoisesrc=duration=60:sample_rate=48000:seed=42",
                    },
                    "-ac",
                    "2",
                    "-c:a",
                    codec,
                    "-b:a",
                    "192k"
                ])
                .arg(temp.path())
                .status()
                .unwrap()
                .success()
        );
        let (audio, server) = create(temp.reopen().unwrap(), false);
        let dir = tempfile::tempdir().unwrap();
        let cache = AudioCache::new(dir.path(), "fixture", 128 << 20);
        let q = AudioQuality::Standard;
        audio.attach_cache(cache.clone(), "el:22", q, cache.generation());
        let start = Instant::now();
        crate::streaming::validate_element_reader(audio.reader(Default::default()), ext, 0)
            .unwrap();
        let pcm = start.elapsed();
        let first = server.calls.load(Ordering::Relaxed);
        assert!(
            (first as u64) < audio.size.div_ceil(BLOCK),
            "{ext} fetched the complete recording before first PCM"
        );
        crate::streaming::validate_element_reader(audio.reader(Default::default()), ext, 23000)
            .unwrap();
        io::copy(&mut audio.reader(Default::default()), &mut io::sink()).unwrap();
        assert_eq!(
            server.calls.load(Ordering::Relaxed) as u64,
            audio.size.div_ceil(BLOCK)
        );
        let start = Instant::now();
        assert!(cache.get_playable("el:22", q).is_some());
        eprintln!(
            "{ext} size={} first PCM={pcm:?} blocks={first}/{} cache PCM={:?}",
            audio.size,
            audio.size.div_ceil(BLOCK),
            start.elapsed()
        );
        #[cfg(target_os = "linux")]
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            eprintln!(
                "{ext} test process {}",
                status
                    .lines()
                    .find(|line| line.starts_with("VmHWM:"))
                    .unwrap_or_default()
            );
        }
    }
}
