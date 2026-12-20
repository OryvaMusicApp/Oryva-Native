//! Read-only smoke test of public sources. No account data, media or writes.
use oryva_platform::{catalog::Catalog, integrations::playlist};
use sha2::{Digest, Sha256};

fn main() {
    let catalog = Catalog::new().unwrap();
    for link in [
        "https://music.yandex.ru/playlists/ps.4d7be3f1-4621-4a06-8d99-00336ef27d13",
        "https://soundcloud.com/monstercat/sets/monstercat-best-of-2024",
        "https://www.youtube.com/playlist?list=PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI",
        "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
        "https://music.apple.com/us/playlist/pl.f4d106fed2bd41149aaacabb233eb5eb",
    ] {
        let list = playlist::parse(link).unwrap();
        let mut hash = Sha256::new();
        let result = match list.source {
            "yandex" => list.yandex_tracks(|| false).map(|(_, _, songs)| {
                for song in &songs {
                    hash.update(serde_json::to_vec(&song.identity()).unwrap());
                    hash.update(b"\n");
                }
                songs.len()
            }),
            "youtube" | "soundcloud" => {
                list.canonical_tracks(&catalog, || false)
                    .map(|(_, tracks)| {
                        for t in &tracks {
                            hash.update(t.id.as_bytes());
                            hash.update(b"\n");
                        }
                        tracks.len()
                    })
            }
            _ => list.read(|| false).map(|(_, songs)| {
                for song in &songs {
                    hash.update(serde_json::to_vec(song).unwrap());
                    hash.update(b"\n");
                }
                songs.len()
            }),
        };
        match result {
            Ok(n) => println!("{} {n} {:x}", list.source, hash.finalize()),
            Err(error) => println!("{}: {error}", list.source),
        }
    }
}
