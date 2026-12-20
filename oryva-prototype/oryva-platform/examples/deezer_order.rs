//! Public source stage only. Compare against importDeezer before catalog matching.
use oryva_platform::integrations::playlist;
use sha2::{Digest, Sha256};

fn main() -> Result<(), &'static str> {
    for id in std::env::args().skip(1) {
        let id = id
            .parse::<u64>()
            .map_err(|_| "Expected a numeric playlist ID")?;
        let list = playlist::parse(&format!("https://www.deezer.com/playlist/{id}"))
            .ok_or("Invalid playlist")?;
        let (_, songs) = list.read(|| false)?;
        let mut hash = Sha256::new();
        for pair in &songs {
            hash.update(serde_json::to_vec(pair).unwrap());
            hash.update(b"\n");
        }
        println!("{id} {} {:x}", songs.len(), hash.finalize());
    }
    Ok(())
}
