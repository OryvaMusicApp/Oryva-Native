//! A bounded background probe for the current desktop playback route.
use std::{
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct OutputDeviceMonitor {
    last: Option<String>,
    pending: Option<Receiver<Option<String>>>,
    next_check: Option<Instant>,
}

impl OutputDeviceMonitor {
    pub fn changed(&mut self, playing: bool) -> bool {
        if !playing {
            // Do not let a probe started before pause become the baseline
            // of a later playback session.
            self.reset();
            return false;
        }
        let changed = match self.pending.as_ref().map(Receiver::try_recv) {
            Some(Ok(device)) => {
                self.pending = None;
                playing
                    && device.is_some_and(|device| {
                        self.last
                            .replace(device.clone())
                            .is_some_and(|last| last != device)
                    })
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.pending = None;
                false
            }
            _ => false,
        };
        let now = Instant::now();
        if playing && self.pending.is_none() && self.next_check.is_none_or(|next| next <= now) {
            self.next_check = Some(now + Duration::from_secs(2));
            let (send, receive) = mpsc::sync_channel(1);
            if std::thread::Builder::new()
                .name("oryva-output-device".into())
                .spawn(move || {
                    let _ = send.send(default_output());
                })
                .is_ok()
            {
                self.pending = Some(receive);
            }
        }
        changed
    }

    pub fn reset(&mut self) {
        // An in-flight result may belong to the previous account or stream.
        self.pending = None;
        self.last = None;
        self.next_check = None;
    }
}

/// Enumerate on a worker: opening the system audio host can block.
pub fn outputs() -> Vec<(String, String)> {
    let mut rows = vec![(String::new(), "Default".to_owned())];
    #[cfg(target_os = "linux")]
    if std::process::Command::new("pw-cat").arg("--version").output().is_ok()
        && let Ok(dump) = std::process::Command::new("pw-dump").output()
        && let Ok(nodes) = serde_json::from_slice::<Vec<serde_json::Value>>(&dump.stdout)
    {
        for node in nodes {
            let props = &node["info"]["props"];
            if props["media.class"] == "Audio/Sink" && let Some(name) = props["node.name"].as_str() {
                rows.push((format!("pw:{name}"), props["node.description"].as_str().unwrap_or(name).into()));
            }
        }
        if rows.len() > 1 { return rows; }
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android"))]
    {
        use cpal::traits::{DeviceTrait, HostTrait};
        if let Ok(devices) = cpal::default_host().output_devices() {
            for name in devices.filter_map(|device| device.name().ok()) {
                if !name.is_empty() && !rows.iter().any(|(_, label)| label == &name) {
                    rows.push((format!("cpal:{name}"), name));
                }
            }
        }
    }
    rows
}

#[cfg(target_os = "linux")]
fn default_output() -> Option<String> {
    use std::{
        io::Read,
        process::{Command, Stdio},
    };

    let mut child = Command::new("wpctl")
        .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) if status.code() == Some(3) => return Some(String::new()),
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut output = String::new();
    child
        .stdout
        .take()?
        .take(16_384)
        .read_to_string(&mut output)
        .ok()?;
    output.lines().find_map(|line| {
        let (key, serial) = line.trim_start_matches([' ', '*']).split_once(" = ")?;
        (key == "object.serial").then(|| serial.trim_matches('"').to_owned())
    })
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn default_output() -> Option<String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    match cpal::default_host().default_output_device() {
        Some(device) => device.name().ok(),
        None => Some(String::new()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn default_output() -> Option<String> {
    None
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pausing_discards_in_flight_device_probe() {
        let (send, receive) = mpsc::sync_channel(1);
        let mut monitor = OutputDeviceMonitor {
            last: Some("old".into()),
            pending: Some(receive),
            next_check: Some(Instant::now()),
        };
        assert!(!monitor.changed(false));
        assert!(monitor.last.is_none());
        assert!(monitor.pending.is_none());
        assert!(monitor.next_check.is_none());
        assert!(send.send(Some("stale".into())).is_err());
    }
}
