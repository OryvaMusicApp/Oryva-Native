//! Symphonia 0.5 parses edit lists but does not apply them to AAC timestamps.
use std::io::{Read, Seek, SeekFrom};

// Accept only a single-track, single forward edit. Never scan mdat for box names.
pub(super) fn media_start(reader: &mut (impl Read + Seek), mut end: u64) -> Option<u64> {
    let mut start = 0;
    for wanted in [b"moov", b"trak", b"edts", b"elst"] {
        let mut found = None;
        for _ in 0..128 {
            if start == end { break; }
            if end.checked_sub(start)? < 8 { return None; }
            reader.seek(SeekFrom::Start(start)).ok()?;
            let mut header = [0; 8];
            reader.read_exact(&mut header).ok()?;
            let size = u32::from_be_bytes(header[..4].try_into().ok()?) as u64;
            if size < 8 || size > end - start { return None; }
            if &header[4..] == wanted {
                if found.is_some() { return None; }
                found = Some((start + 8, start + size));
            }
            start += size;
        }
        if start != end { return None; }
        (start, end) = found?;
    }
    let len = usize::try_from(end - start).ok()?;
    if !matches!(len,20 | 28) { return None; }
    reader.seek(SeekFrom::Start(start)).ok()?;
    let mut edit = [0; 28];
    reader.read_exact(&mut edit[..len]).ok()?;
    if edit[4..8] != 1u32.to_be_bytes() || edit[len-4..len] != [0,1,0,0] { return None; }
    match (edit[0],len) {
        (0,20) => u64::try_from(i32::from_be_bytes(edit[12..16].try_into().ok()?)).ok(),
        (1,28) => u64::try_from(i64::from_be_bytes(edit[16..24].try_into().ok()?)).ok(),
        _ => None,
    }
}

#[test]
fn rejects_truncated_and_negative_edits() {
    use std::io::Cursor;
    let mut data = Vec::new();
    for (size, tag) in [(52u32,b"moov"),(44,b"trak"),(36,b"edts"),(28,b"elst")] {
        data.extend(size.to_be_bytes());
        data.extend(tag);
    }
    for n in [0u32,1,48000,1024,65536] { data.extend(n.to_be_bytes()); }
    assert_eq!(media_start(&mut Cursor::new(&data),52),Some(1024));
    assert_eq!(media_start(&mut Cursor::new(&data),51),None);
    data[44] = 255;
    assert_eq!(media_start(&mut Cursor::new(&data),52),None);
}
