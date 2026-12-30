use super::*;
use crate::{audio_cache::AudioCache, catalog::AudioStream};
use oryva_core::player_state::AudioQuality;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};
use symphonia::core::io::MediaSource;

const BLOCK: u64 = 512 * 1024;
type Store = (AudioCache, String, AudioQuality, u64);

struct Info {
    file: u64,
    size: u64,
    hash: Option<String>,
    mime: String,
}
impl Info {
    fn get(client: &Client, file: u64, cancel: &AtomicBool) -> Result<Self, String> {
        let response=client.request(json!({"type":"storage","action":"get_file_data","payload":{"file_id":file,"variant":"original"}}),||cancel.load(Ordering::Relaxed))?;
        let row = &response["file_data"];
        if id(&row["id"]) != Some(file) {
            return Err(INVALID.into());
        }
        let size = id(&row["size"]).filter(|n| *n <= 8 << 30).ok_or(INVALID)?;
        let hash = text(&row["hash_sha256"]).filter(|s| !s.is_empty());
        if hash
            .as_ref()
            .is_some_and(|s| s.len() != 64 || !s.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(INVALID.into());
        }
        Ok(Self {
            file,
            size,
            hash,
            mime: text(&row["mime"]).unwrap_or_default(),
        })
    }
    fn block(&self, response: Value, offset: u64) -> Result<Vec<u8>, String> {
        if id(&response["file_id"]) != Some(self.file)
            || number(&response["offset"]) != Some(offset)
            || response["variant"]
                .as_str()
                .is_some_and(|s| s != "original")
        {
            return Err(INVALID.into());
        }
        let Value::Binary(data) = &response["buffer"] else {
            return Err(INVALID.into());
        };
        if offset >= self.size || data.len() as u64 != (self.size - offset).min(BLOCK) {
            return Err(INVALID.into());
        }
        Ok(data.clone())
    }
}

trait Blocks: Send + Sync {
    fn fetch(&self, file: u64, offset: u64, cancel: &AtomicBool) -> Result<Value, String>;
    fn ahead(&self, _: u64, _: u64) -> Option<wire::Pending> {
        None
    }
}
fn download(file: u64, offset: u64) -> serde_json::Value {
    json!({"type":"storage","action":"download","payload":{"file_id":file,"offset":offset,"variant":"original"}})
}
impl Blocks for Client {
    fn fetch(&self, file: u64, offset: u64, cancel: &AtomicBool) -> Result<Value, String> {
        self.request(download(file, offset), || cancel.load(Ordering::Relaxed))
    }
    fn ahead(&self, file: u64, offset: u64) -> Option<wire::Pending> {
        self.submit(download(file, offset)).ok()
    }
}

struct Spool {
    source: Arc<dyn Blocks>,
    info: Info,
    file: File,
    present: Vec<bool>,
    remaining: usize,
    verified: bool,
    store: Option<Store>,
    ahead: Option<(usize, wire::Pending)>,
}
impl Spool {
    fn new(source: Arc<dyn Blocks>, info: Info, file: File) -> Self {
        let remaining = info.size.div_ceil(BLOCK) as usize;
        Self {
            source,
            info,
            file,
            present: vec![false; remaining],
            remaining,
            verified: false,
            store: None,
            ahead: None,
        }
    }
    fn ensure(&mut self, idx: usize, cancel: &AtomicBool) -> io::Result<()> {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("Cancelled"));
        }
        if self.present[idx] {
            return Ok(());
        }
        let offset = idx as u64 * BLOCK;
        let response = match self.ahead.take() {
            Some((index, pending)) if index == idx => {
                pending.wait(|| cancel.load(Ordering::Relaxed))
            }
            _ => self.source.fetch(self.info.file, offset, cancel),
        }
        .map_err(io::Error::other)?;
        let block = self
            .info
            .block(response, offset)
            .map_err(io::Error::other)?;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(&block)?;
        if self.remaining == 1 {
            if let Some(expected) = &self.info.hash {
                self.file.rewind()?;
                let mut digest = Sha256::new();
                let mut buf = [0; 32768];
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(io::Error::other("Cancelled"));
                    }
                    let n = self.file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    digest.update(&buf[..n]);
                }
                if !expected.eq_ignore_ascii_case(&format!("{:x}", digest.finalize())) {
                    self.present.fill(false);
                    self.remaining = self.present.len();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Element SHA-256 mismatch",
                    ));
                }
            }
            self.verified = true;
            self.publish();
        }
        self.present[idx] = true;
        self.remaining -= 1;
        Ok(())
    }
    fn publish(&mut self) {
        if self.verified
            && let Some((cache, id, quality, generation)) = self.store.take()
            && cache.can_store(self.info.size, generation)
            && let Ok(mut input) = self.file.try_clone()
            && input.rewind().is_ok()
        {
            let _ = cache.put_complete_reader(&id, quality, input, self.info.size, generation);
        }
    }
}
pub(crate) struct Audio {
    spool: Arc<Mutex<Spool>>,
    size: u64,
    pub duration: f64,
}
impl Audio {
    pub(crate) fn attach_cache(
        &self,
        cache: AudioCache,
        id: &str,
        q: AudioQuality,
        generation: u64,
    ) {
        let mut spool = self.spool.lock().unwrap();
        spool.store = Some((cache, id.into(), q, generation));
        spool.publish();
    }
    pub(crate) fn reader(&self, cancel: Arc<AtomicBool>) -> Box<dyn MediaSource> {
        Box::new(Reader {
            spool: self.spool.clone(),
            cancel,
            size: self.size,
            pos: 0,
        })
    }
}
struct Reader {
    spool: Arc<Mutex<Spool>>,
    cancel: Arc<AtomicBool>,
    size: u64,
    pos: u64,
}
impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.size || out.is_empty() {
            return Ok(0);
        }
        let mut spool = self.spool.lock().unwrap();
        spool.ensure((self.pos / BLOCK) as usize, &self.cancel)?;
        let n = out
            .len()
            .min((BLOCK - self.pos % BLOCK).min(self.size - self.pos) as usize);
        spool.file.seek(SeekFrom::Start(self.pos))?;
        spool.file.read_exact(&mut out[..n])?;
        // Keep at most one future block in flight. Initial probes and tail
        // seeks should not start a sequential download of a large file.
        let next = (self.pos / BLOCK + 1) as usize;
        if self.pos % BLOCK >= BLOCK / 4
            && spool.ahead.is_none()
            && spool.present.get(next) == Some(&false)
        {
            spool.ahead = spool
                .source
                .ahead(spool.info.file, next as u64 * BLOCK)
                .map(|p| (next, p));
        }
        self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for Reader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.pos = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            SeekFrom::End(n) => self.size.checked_add_signed(n),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}
impl MediaSource for Reader {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.size)
    }
}
pub(super) fn open(
    client: Arc<Client>,
    song: Song,
    cancel: &AtomicBool,
    progressive: bool,
) -> Result<AudioFile, String> {
    let info = Info::get(&client, song.file_id, cancel)?;
    let suffix = match info.mime.as_str() {
        "audio/mpeg" | "audio/mp3" => ".mp3",
        "audio/flac" | "audio/x-flac" => ".flac",
        "audio/wav" | "audio/x-wav" => ".wav",
        "audio/ogg" | "audio/opus" => ".ogg",
        _ => ".audio",
    };
    let size = info.size;
    let temp = tempfile::Builder::new()
        .suffix(suffix)
        .tempfile()
        .map_err(|e| e.to_string())?;
    let mut spool = Spool::new(client, info, temp.reopen().map_err(|e| e.to_string())?);
    // Prime the first block during fetch, including next-track prefetch.
    for i in 0..if progressive { 1 } else { spool.present.len() } {
        spool.ensure(i, cancel).map_err(|e| e.to_string())?;
    }
    let stream = (!spool.verified).then(|| {
        AudioStream::Element(Audio {
            spool: Arc::new(Mutex::new(spool)),
            size,
            duration: song.track.duration_ms,
        })
    });
    Ok(AudioFile(temp, stream, None))
}
pub(super) fn cover(client: Arc<Client>, file: u64) -> Result<Vec<u8>, String> {
    let cancel = AtomicBool::new(false);
    let info = Info::get(&client, file, &cancel)?;
    if info.size > 4 << 20 || !info.mime.starts_with("image/") {
        return Err(INVALID.into());
    }
    let mut spool = Spool::new(
        client,
        info,
        tempfile::tempfile().map_err(|e| e.to_string())?,
    );
    for i in 0..spool.present.len() {
        spool.ensure(i, &cancel).map_err(|e| e.to_string())?
    }
    let mut data = Vec::new();
    spool
        .file
        .rewind()
        .and_then(|_| spool.file.read_to_end(&mut data))
        .map_err(|e| e.to_string())?;
    Ok(data)
}

#[cfg(test)]
mod tests;
