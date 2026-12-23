use super::RemoteMicHub;
use std::sync::Arc;

#[cfg(target_os = "windows")]
mod imp {
    use super::RemoteMicHub;
    use log::{debug, info, warn};
    use std::collections::HashSet;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;
    use tauri::Manager;

    /// Windows process creation flag preventing a console window from flashing.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const POLL_INTERVAL: Duration = Duration::from_secs(2);
    const MISSING_ADB_BACKOFF: Duration = Duration::from_secs(30);

    fn resolve_adb_binary(hub: &RemoteMicHub) -> Option<PathBuf> {
        // 1. Bundled inside Tauri's resource directory.
        if let Ok(resource_dir) = hub.app_handle.path().resource_dir() {
            for rel in ["resources/adb/adb.exe", "adb/adb.exe"] {
                let candidate = resource_dir.join(rel);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }

        // 2. Next to the current executable (`<exe_dir>/resources/adb/adb.exe`).
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                let candidate = exe_dir.join("resources").join("adb").join("adb.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }

        // 3. Fallback to `adb` on system PATH.
        Some(PathBuf::from("adb"))
    }

    fn run_adb(adb_path: &PathBuf, args: &[&str]) -> std::io::Result<std::process::Output> {
        Command::new(adb_path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    }

    /// Parses `adb devices` stdout and returns serials in the authorized `device` state.
    pub(super) fn parse_authorized_devices(stdout: &str) -> Vec<String> {
        let mut serials = Vec::new();
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("List of devices")
                || trimmed.starts_with('*')
            {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            if let (Some(serial), Some(state)) = (parts.next(), parts.next()) {
                if state == "device" {
                    serials.push(serial.to_string());
                }
            }
        }
        serials
    }

    pub fn spawn(hub: Arc<RemoteMicHub>) {
        let tcp_port = hub.config.tcp_port;
        let result = thread::Builder::new()
            .name("remote-mic-adb".to_string())
            .spawn(move || {
                let mut reversed_serials: HashSet<String> = HashSet::new();
                let mut warned_missing = false;

                loop {
                    let Some(adb_path) = resolve_adb_binary(&hub) else {
                        if !warned_missing {
                            warn!("remote_mic: adb binary not found; USB auto-reverse disabled (Wi-Fi still active)");
                            warned_missing = true;
                        }
                        thread::sleep(MISSING_ADB_BACKOFF);
                        continue;
                    };

                    let output = match run_adb(&adb_path, &["devices"]) {
                        Ok(out) => {
                            warned_missing = false;
                            out
                        }
                        Err(e) => {
                            if !warned_missing {
                                warn!(
                                    "remote_mic: unable to invoke '{}' ({e}); USB mode unavailable until adb is present (Wi-Fi still active)",
                                    adb_path.display()
                                );
                                warned_missing = true;
                            }
                            reversed_serials.clear();
                            thread::sleep(MISSING_ADB_BACKOFF);
                            continue;
                        }
                    };

                    if !output.status.success() {
                        debug!("remote_mic: adb devices exited with {}", output.status);
                        thread::sleep(POLL_INTERVAL);
                        continue;
                    }

                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let connected: Vec<String> = parse_authorized_devices(&stdout);
                    let connected_set: HashSet<&str> =
                        connected.iter().map(String::as_str).collect();

                    // Drop serials that were unplugged so replugging re-runs `adb reverse`.
                    reversed_serials.retain(|s| connected_set.contains(s.as_str()));

                    let port_spec = format!("tcp:{tcp_port}");
                    let wifi_active = hub.is_wifi_session_active();

                    for serial in connected {
                        let needs_reverse = !reversed_serials.contains(&serial) || wifi_active;
                        if !needs_reverse {
                            continue;
                        }

                        match run_adb(
                            &adb_path,
                            &["-s", &serial, "reverse", &port_spec, &port_spec],
                        ) {
                            Ok(rev_out) if rev_out.status.success() => {
                                let newly_reversed = reversed_serials.insert(serial.clone());
                                if newly_reversed {
                                    info!(
                                        "remote_mic: configured USB adb reverse {port_spec} for device '{serial}'"
                                    );
                                }
                                if hub.is_wifi_session_active() {
                                    info!(
                                        "remote_mic: USB device '{serial}' ready; asking Wi-Fi phone to upgrade to USB"
                                    );
                                    hub.send_switch_to_usb();
                                }
                            }
                            Ok(rev_out) => {
                                let stderr = String::from_utf8_lossy(&rev_out.stderr);
                                debug!(
                                    "remote_mic: adb reverse failed for '{serial}': {}",
                                    stderr.trim()
                                );
                            }
                            Err(e) => {
                                debug!("remote_mic: failed to run adb reverse for '{serial}': {e}");
                            }
                        }
                    }

                    thread::sleep(POLL_INTERVAL);
                }
            });

        if let Err(e) = result {
            warn!("remote_mic: failed to spawn ADB watcher thread: {e}");
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::RemoteMicHub;
    use std::sync::Arc;

    pub fn spawn(_hub: Arc<RemoteMicHub>) {
        // Bundled ADB watcher targets Windows; Wi-Fi and manual `adb reverse`
        // continue to work on all platforms.
    }
}

pub fn spawn(hub: Arc<RemoteMicHub>) {
    imp::spawn(hub);
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::imp::parse_authorized_devices;

    #[test]
    fn parses_only_authorized_devices() {
        let sample = "\
List of devices attached
R5CW123456A\tdevice
emulator-5554\tunauthorized
XYZ999\toffline
ABC777\tdevice
";
        assert_eq!(
            parse_authorized_devices(sample),
            vec!["R5CW123456A".to_string(), "ABC777".to_string()]
        );
    }
}
