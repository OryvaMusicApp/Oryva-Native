//! Shared stable channel used by the 1.8.21 mobile updater.
use crate::client_policy::stable;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::PathBuf,
    time::Duration,
};

const REPO: &str = "OryvaMusicApp/oryva-app";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize)]
struct Release {
    name: String,
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

pub struct Update {
    pub version: String,
    asset: Asset,
}

fn select(release: Release, installed: &str, filename: &str) -> Result<Option<Update>> {
    if release.draft || release.prerelease || release.tag_name != "releases" {
        return Err("unexpected release channel".into());
    }
    let version = release
        .name
        .strip_prefix("Release Version ")
        .unwrap_or(&release.name);
    let target = stable(version).ok_or("invalid release version")?;
    if target <= stable(installed).ok_or("invalid installed version")? || target[0] < 2 {
        return Ok(None);
    }
    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name == filename)
        .ok_or("missing installer")?;
    let hash = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .unwrap_or("");
    if !(1..=512 * 1024 * 1024).contains(&asset.size)
        || hash.len() != 64
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid installer metadata".into());
    }
    Ok(Some(Update {
        version: version.into(),
        asset,
    }))
}

pub fn connection_failed(error: &(dyn std::error::Error + 'static)) -> bool {
    error.downcast_ref::<reqwest::Error>().is_some_and(|e| e.is_connect() || e.is_timeout())
}

fn get(url: String, seconds: u64) -> Result<reqwest::blocking::Response> {
    Ok(reqwest::blocking::Client::builder()
        .https_only(true)
        .user_agent("Oryva-Native")
        .timeout(Duration::from_secs(seconds))
        .build()?
        .get(url)
        .send()?
        .error_for_status()?)
}

pub fn check(installed: &str) -> Result<Option<Update>> {
    let filename = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("android", "arm" | "aarch64") => "Oryva-latest.apk",
        ("windows", "x86_64") => "Oryva-latest-setup.exe",
        ("macos", "aarch64") => "Oryva-latest-arm64.dmg",
        ("macos", "x86_64") => "Oryva-latest-x64.dmg",
        ("linux", "x86_64") if std::env::var_os("APPIMAGE").is_some() => "Oryva-latest.AppImage",
        ("linux", "x86_64") if std::path::Path::new("/etc/debian_version").exists() => {
            "oryva-latest_amd64.deb"
        }
        ("linux", "x86_64") if std::path::Path::new("/usr/bin/rpm").exists() => {
            "oryva-latest.x86_64.rpm"
        }
        ("linux", "x86_64") => "Oryva-latest.AppImage",
        _ => return Err("unsupported platform".into()),
    };
    let mut bytes = Vec::new();
    get(
        format!("https://api.github.com/repos/{REPO}/releases/tags/releases"),
        15,
    )?
    .take(1024 * 1024 + 1)
    .read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err("oversized release".into());
    }
    select(serde_json::from_slice(&bytes)?, installed, filename)
}

impl Update {
    pub fn size_bytes(&self) -> u64 {
        self.asset.size
    }

    fn cached(&self, path: &std::path::Path) -> bool {
        if !path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() == self.asset.size) {
            return false;
        }
        let Ok(file) = std::fs::File::open(path) else { return false };
        let mut reader = file.take(self.asset.size + 1);
        let mut hash = Sha256::new();
        let mut buf = [0; 65536];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => hash.update(&buf[..n]),
                Err(_) => return false,
            }
        }
        let digest = format!("sha256:{:x}", hash.finalize());
        reader.limit() == 1 && self.asset.digest.as_deref() == Some(&digest)
    }

    pub fn download(&self, dir: PathBuf) -> Result<PathBuf> {
        let path = dir.join(&self.asset.name);
        if self.cached(&path) {
            return Ok(path);
        }
        let response = get(
            format!(
                "https://github.com/{REPO}/releases/download/releases/{}",
                self.asset.name
            ),
            300,
        )?;
        self.save(response, dir)
    }

    fn save(&self, mut reader: impl Read, dir: PathBuf) -> Result<PathBuf> {
        std::fs::create_dir_all(&dir)?;
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        let mut hash = Sha256::new();
        let mut left = self.asset.size;
        let mut buf = [0; 65536];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            left = left.checked_sub(n as u64).ok_or("oversized download")?;
            hash.update(&buf[..n]);
            file.write_all(&buf[..n])?;
        }
        let digest = format!("sha256:{:x}", hash.finalize());
        if left != 0 || self.asset.digest.as_deref() != Some(&digest) {
            return Err("incomplete or corrupt download".into());
        }
        file.as_file().sync_all()?;
        let path = dir.join(&self.asset.name);
        file.persist(&path)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "read-only public GitHub release metadata"]
    fn live_stable_release() {
        if let Some(update) = check(env!("CARGO_PKG_VERSION")).unwrap() {
            assert!(stable(&update.version) > stable(env!("CARGO_PKG_VERSION")));
        }
    }

    #[test]
    fn stable_channel_and_atomic_download() {
        let release = || Release {
            name: "Release Version 2.0.10".into(),
            tag_name: "releases".into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: "test.apk".into(),
                size: 3,
                digest: Some(format!("sha256:{:x}", Sha256::digest(b"abc"))),
            }],
        };
        assert!(select(release(), "2.0.10", "test.apk").unwrap().is_none());
        assert_eq!(select(release(), "2.0.9", "test.apk").unwrap().unwrap().size_bytes(), 3);
        assert!(select(release(), "2.1.0", "test.apk").unwrap().is_none());
        assert!(select(release(), "2.0.9", "other.apk").is_err());
        assert!(
            select(
                Release {
                    prerelease: true,
                    ..release()
                },
                "2.0.9",
                "test.apk"
            )
            .is_err()
        );
        let dir = tempfile::tempdir().unwrap();
        let save = |bytes: &[u8]| {
            select(release(), "2.0.9", "test.apk")
                .unwrap()
                .unwrap()
                .save(bytes, dir.path().into())
        };
        let path = save(b"abc").unwrap();
        let update = select(release(), "2.0.9", "test.apk").unwrap().unwrap();
        assert_eq!(update.download(dir.path().into()).unwrap(), path);
        for bad in [b"ab".as_slice(), b"xyz", b"abcd"] {
            assert!(save(bad).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"abc");
            assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        }
        std::fs::write(&path, b"xyz").unwrap();
        assert!(!update.cached(&path));
    }
}
