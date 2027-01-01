//! # oryva-platform
//!
//! Phase 0 prototype of platform adapters:
//! - audio output (CPAL per OS)
//! - media session / lock screen controls
//! - global shortcuts
//! - keyring (tokens)
//! - file system / downloads / cache
//!
//! Each adapter has a trait + a stub implementation per target OS. The stubs
//! compile on all platforms and return "not implemented" errors, so the core
//! can be built and tested without a real audio backend.

pub mod account;
pub mod client_policy;
pub mod updates;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
pub mod provider_auth;
pub mod audio_cache;
pub mod audio_sources;
pub mod subsonic;
pub mod artwork_cache;
pub mod audio_adapter;
pub mod catalog;
pub mod element;
pub mod connect;
pub mod integrations;
pub mod streaming;
pub mod lyrics;
pub mod track_tags;
pub mod local_media;
pub mod output_device;
mod soundcloud;
mod chart_match;
mod remote_audio;
mod vibe_spectrum;

use serde::{Deserialize, Serialize};
use oryva_audio::AudioBackend;

/// Result of enumerating audio output devices.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Trait for platform-specific audio output backends.
pub trait PlatformAudioBackend: AudioBackend + Send + Sync {
    fn enumerate_output_devices(&self) -> Vec<AudioDeviceInfo>;
    fn set_output_device(&mut self, device_id: &str) -> Result<(), String>;
}

/// Stub backend that compiles everywhere but produces silence.
pub struct StubAudioBackend;

impl AudioBackend for StubAudioBackend {
    fn start(&mut self, _config: &oryva_audio::AudioConfig) -> Result<(), String> {
        Ok(())
    }
    fn stop(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn write_frames(&mut self, _frames: &mut [f32], _channels: u16) -> Result<usize, String> {
        Ok(0)
    }
    fn device_name(&self) -> Option<String> {
        None
    }
}

impl PlatformAudioBackend for StubAudioBackend {
    fn enumerate_output_devices(&self) -> Vec<AudioDeviceInfo> {
        Vec::new()
    }
    fn set_output_device(&mut self, _device_id: &str) -> Result<(), String> {
        Err("Stub backend: no audio devices".into())
    }
}

/// Media session state (play/pause/next/prev from system controls).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaSessionState {
    pub is_playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
}

pub trait MediaSession: Send + Sync {
    fn set_metadata(&self, title: &str, artist: &str, artwork: Option<&str>);
    fn set_playback_state(&self, state: &MediaSessionState);
}

pub struct StubMediaSession;

impl MediaSession for StubMediaSession {
    fn set_metadata(&self, _title: &str, _artist: &str, _artwork: Option<&str>) {}
    fn set_playback_state(&self, _state: &MediaSessionState) {}
}

/// Global shortcut registration.
pub trait GlobalShortcuts: Send + Sync {
    fn register(&self, action: &str, key_combo: &str) -> Result<(), String>;
    fn unregister_all(&self) -> Result<(), String>;
}

pub struct StubGlobalShortcuts;

impl GlobalShortcuts for StubGlobalShortcuts {
    fn register(&self, _action: &str, _key_combo: &str) -> Result<(), String> {
        Ok(())
    }
    fn unregister_all(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Keyring adapter for tokens (Spotify, Yandex Music, Oryva Connect).
pub trait KeyringAdapter: Send + Sync {
    fn set_password(&self, service: &str, user: &str, password: &str) -> Result<(), String>;
    fn get_password(&self, service: &str, user: &str) -> Result<Option<String>, String>;
    fn delete_password(&self, service: &str, user: &str) -> Result<(), String>;
}

pub struct KeyringImpl;

/// Resolve the marker once so removing it mid-session cannot switch profiles.
#[cfg(windows)]
pub fn portable_data() -> Option<&'static std::path::Path> {
    static DATA: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    DATA.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let root = exe.parent()?;
        root.join("portable.txt").is_file().then(|| root.join("data"))
    }).as_deref()
}

#[cfg(not(target_os = "android"))]
fn vault_entry(service: &str, user: &str) -> keyring::Result<keyring::Entry> {
    #[cfg(windows)]
    if let Some(path) = portable_data() {
        use sha2::{Digest, Sha256};
        let id = Sha256::digest(path.as_os_str().as_encoded_bytes());
        return keyring::Entry::new(&format!("{service}.portable.{id:x}"), user);
    }
    keyring::Entry::new(service, user)
}

#[cfg(target_os = "android")]
mod android_vault;
#[cfg(not(target_os = "android"))]
mod desktop_migration;

#[cfg(not(target_os = "android"))]
impl KeyringAdapter for KeyringImpl {
    fn set_password(&self, service: &str, user: &str, password: &str) -> Result<(), String> {
        vault_entry(service, user)
            .and_then(|entry| entry.set_password(password))
            .map_err(|e| e.to_string())
    }
    fn get_password(&self, service: &str, user: &str) -> Result<Option<String>, String> {
        match vault_entry(service, user).and_then(|entry| entry.get_password()) {
            Ok(password) => Ok(Some(password)),
            Err(keyring::Error::NoEntry) if desktop_migration::enabled(service, user) => {
                desktop_migration::restore()
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    fn delete_password(&self, service: &str, user: &str) -> Result<(), String> {
        // A logout or revocation must never resurrect the Electron session.
        if desktop_migration::enabled(service, user) {
            desktop_migration::disable()?;
        }
        match vault_entry(service, user).and_then(|entry| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Filesystem paths for app data, cache, downloads.
pub struct AppPaths {
    pub data_dir: std::path::PathBuf,
    pub cache_dir: std::path::PathBuf,
    pub download_dir: std::path::PathBuf,
}

impl AppPaths {
    pub fn stub() -> Self {
        Self {
            data_dir: std::path::PathBuf::from("./oryva-data"),
            cache_dir: std::path::PathBuf::from("./oryva-cache"),
            download_dir: std::path::PathBuf::from("./oryva-downloads"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_backend_produces_silence() {
        let mut backend = StubAudioBackend;
        let mut buf = [1.0f32; 1024];
        let written = backend.write_frames(&mut buf, 2).unwrap();
        assert_eq!(written, 0);
    }

    #[test]
    fn app_paths_stub_exists() {
        let p = AppPaths::stub();
        assert!(!p.data_dir.as_os_str().is_empty());
    }
}
