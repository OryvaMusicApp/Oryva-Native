use crate::{account, vault_entry};
use std::io::Write;
use std::process::{Command, Stdio};

const MARKER: &str = "electron-1821-consumed";

pub(super) fn enabled(service: &str, user: &str) -> bool {
    #[cfg(windows)]
    if crate::portable_data().is_some() {
        return false;
    }
    option_env!("ORYVA_DESKTOP_STABLE") == Some("true")
        && service == account::VAULT_SERVICE && user == account::VAULT_ENTRY
}

pub(super) fn disable() -> Result<(), String> {
    vault_entry(account::VAULT_SERVICE, MARKER)
        .and_then(|entry| entry.set_password("1"))
        .map_err(|e| e.to_string())
}

pub(super) fn restore() -> Result<Option<String>, String> {
    match vault_entry(account::VAULT_SERVICE, MARKER).and_then(|entry| entry.get_password()) {
        Ok(_) => return Ok(None),
        Err(keyring::Error::NoEntry) => {}
        Err(e) => return Err(e.to_string()),
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let helper = if cfg!(target_os = "macos") {
        "../Helpers/Electron.app/Contents/MacOS/Electron"
    } else if cfg!(windows) {
        "migration/electron.exe"
    } else {
        "migration/electron"
    };
    let path = exe.with_file_name(helper);
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let mut command = Command::new(path);
    let mut output = run(&mut command)?;
    if cfg!(target_os = "linux") && output.status.code() == Some(2) {
        output = run(command.arg("--alternate-namespace"))?;
    }
    if !output.status.success() {
        return Err("Cannot open the previous Oryva profile".into());
    }
    if output.stdout.is_empty() {
        disable()?;
        return Ok(None);
    }
    String::from_utf8(output.stdout).map(Some).map_err(|_| "Invalid previous session".into())
}

fn run(command: &mut Command) -> Result<std::process::Output, String> {
    let mut child = command
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("NODE_OPTIONS")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|e| e.to_string())?;
    let sent = child.stdin.take().unwrap().write_all(b"Oryva 1.8.21\n");
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if sent.is_err() {
        return Err("Cannot open the previous Oryva profile".into());
    }
    Ok(output)
}
