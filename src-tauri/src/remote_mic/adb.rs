use super::RemoteMicHub;
use std::sync::Arc;
use tauri::AppHandle;

#[cfg(target_os = "windows")]
mod imp {
    use super::RemoteMicHub;
    use log::{debug, info, warn};
    use std::collections::HashSet;
    use std::fs;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;
    use tauri::{AppHandle, Manager};

    /// Windows process creation flag preventing a console window from flashing.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const POLL_INTERVAL: Duration = Duration::from_secs(2);
    const MISSING_ADB_BACKOFF: Duration = Duration::from_secs(30);
    const ADB_BUNDLE_FILES: [&str; 3] = ["adb.exe", "AdbWinApi.dll", "AdbWinUsbApi.dll"];

    static STOP_WATCHER: AtomicBool = AtomicBool::new(false);

    /// Stops the background ADB watcher loop cleanly during Handy exit.
    pub fn stop() {
        STOP_WATCHER.store(true, Ordering::Release);
    }

    fn sleep_interruptible(total: Duration) -> bool {
        let step = Duration::from_millis(100);
        let mut elapsed = Duration::ZERO;
        while elapsed < total {
            if STOP_WATCHER.load(Ordering::Acquire) {
                return false;
            }
            let remaining = total.saturating_sub(elapsed);
            thread::sleep(remaining.min(step));
            elapsed += step;
        }
        !STOP_WATCHER.load(Ordering::Acquire)
    }

    fn locate_bundled_adb_dir(app: &AppHandle) -> Option<PathBuf> {
        // 1. Bundled inside Tauri's resource directory.
        if let Ok(resource_dir) = app.path().resource_dir() {
            for rel in ["resources/adb", "adb"] {
                let candidate_dir = resource_dir.join(rel);
                if candidate_dir.join("adb.exe").is_file() {
                    return Some(candidate_dir);
                }
            }
        }

        // 2. Next to the current executable (`<exe_dir>/resources/adb`).
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                let candidate_dir = exe_dir.join("resources").join("adb");
                if candidate_dir.join("adb.exe").is_file() {
                    return Some(candidate_dir);
                }
            }
        }

        None
    }

    fn runtime_adb_dir(app: &AppHandle) -> PathBuf {
        // Keep the live ADB runtime directory strictly OUTSIDE the install
        // folder (and outside portable folders) so Windows never locks
        // `$INSTDIR\resources\adb\*` during reinstalls or in-place updates.
        if !crate::portable::is_portable() {
            if let Ok(local_data) = app.path().app_local_data_dir() {
                return local_data.join("adb-runtime");
            }
        }
        std::env::temp_dir().join("handy-adb-runtime")
    }

    pub(super) fn files_equal(src: &Path, dst: &Path) -> bool {
        let (Ok(src_meta), Ok(dst_meta)) = (fs::metadata(src), fs::metadata(dst)) else {
            return false;
        };
        if src_meta.len() != dst_meta.len() {
            return false;
        }
        match (fs::read(src), fs::read(dst)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }

    /// Mirrors bundled `adb.exe` + WinAPI DLLs into `runtime_dir` so the
    /// long-lived ADB server daemon never holds Windows file locks inside
    /// Handy's installation directory.
    pub(super) fn stage_adb_into_runtime_dir(
        source_dir: &Path,
        runtime_dir: &Path,
        kill_server_fn: &dyn Fn(&Path),
    ) -> Result<PathBuf, String> {
        for name in ADB_BUNDLE_FILES {
            if !source_dir.join(name).is_file() {
                return Err(format!(
                    "Bundled ADB file missing from {}: {name}",
                    source_dir.display()
                ));
            }
        }

        let staged_adb = runtime_dir.join("adb.exe");
        let all_up_to_date = ADB_BUNDLE_FILES
            .iter()
            .all(|name| files_equal(&source_dir.join(name), &runtime_dir.join(name)));
        if all_up_to_date {
            return Ok(staged_adb);
        }

        fs::create_dir_all(runtime_dir).map_err(|e| {
            format!(
                "Failed to create ADB runtime dir {}: {e}",
                runtime_dir.display()
            )
        })?;

        // If an older staged ADB daemon is already running from runtime_dir,
        // stop it cleanly first so the executable/DLLs can be replaced.
        if staged_adb.is_file() {
            kill_server_fn(&staged_adb);
            thread::sleep(Duration::from_millis(250));
        }

        for name in ADB_BUNDLE_FILES {
            let src = source_dir.join(name);
            let dst = runtime_dir.join(name);
            if let Err(first_err) = fs::copy(&src, &dst) {
                // Retry once after asking ADB server to stop (e.g. legacy lock).
                if staged_adb.is_file() {
                    kill_server_fn(&staged_adb);
                } else {
                    kill_server_fn(&source_dir.join("adb.exe"));
                }
                thread::sleep(Duration::from_millis(300));
                fs::copy(&src, &dst).map_err(|retry_err| {
                    format!(
                        "Failed to stage {name} into {}: {first_err}; retry: {retry_err}",
                        runtime_dir.display()
                    )
                })?;
            }
        }

        // Ask any legacy ADB server that was previously launched directly from
        // `$INSTDIR\resources\adb\adb.exe` to exit so future commands spawn the
        // shadow-staged daemon from `runtime_dir` instead.
        kill_server_fn(&staged_adb);
        thread::sleep(Duration::from_millis(150));

        Ok(staged_adb)
    }

    fn resolve_adb_binary(app: &AppHandle) -> Option<PathBuf> {
        if let Some(bundled_dir) = locate_bundled_adb_dir(app) {
            let runtime_dir = runtime_adb_dir(app);
            let killer = |bin: &Path| {
                let _ = run_adb(bin, &["kill-server"]);
            };
            match stage_adb_into_runtime_dir(&bundled_dir, &runtime_dir, &killer) {
                Ok(staged) => {
                    info!(
                        "remote_mic: using shadow-staged ADB runtime at '{}'",
                        staged.display()
                    );
                    return Some(staged);
                }
                Err(e) => {
                    warn!(
                        "remote_mic: failed to stage ADB runtime ({e}); falling back to bundled path"
                    );
                    return Some(bundled_dir.join("adb.exe"));
                }
            }
        }

        // Fallback to `adb` on system PATH.
        Some(PathBuf::from("adb"))
    }

    fn run_adb(adb_path: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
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

    pub fn spawn(hub: Arc<RemoteMicHub>, app: AppHandle) {
        STOP_WATCHER.store(false, Ordering::Release);
        let tcp_port = hub.config.tcp_port;
        let result = thread::Builder::new()
            .name("remote-mic-adb".to_string())
            .spawn(move || {
                let mut reversed_serials: HashSet<String> = HashSet::new();
                let mut warned_missing = false;
                let mut cached_adb_path: Option<PathBuf> = None;

                while !STOP_WATCHER.load(Ordering::Acquire) {
                    if cached_adb_path.as_ref().is_none_or(|p| p != Path::new("adb") && !p.is_file()) {
                        cached_adb_path = resolve_adb_binary(&app);
                    }

                    let Some(adb_path) = cached_adb_path.as_ref() else {
                        if !warned_missing {
                            warn!("remote_mic: adb binary not found; USB auto-reverse disabled (Wi-Fi still active)");
                            warned_missing = true;
                        }
                        if !sleep_interruptible(MISSING_ADB_BACKOFF) {
                            break;
                        }
                        continue;
                    };

                    let output = match run_adb(adb_path, &["devices"]) {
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
                            cached_adb_path = None;
                            reversed_serials.clear();
                            if !sleep_interruptible(MISSING_ADB_BACKOFF) {
                                break;
                            }
                            continue;
                        }
                    };

                    if !output.status.success() {
                        debug!("remote_mic: adb devices exited with {}", output.status);
                        if !sleep_interruptible(POLL_INTERVAL) {
                            break;
                        }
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
                        if STOP_WATCHER.load(Ordering::Acquire) {
                            break;
                        }
                        let needs_reverse = !reversed_serials.contains(&serial) || wifi_active;
                        if !needs_reverse {
                            continue;
                        }

                        match run_adb(
                            adb_path,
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

                    if !sleep_interruptible(POLL_INTERVAL) {
                        break;
                    }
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
    use tauri::AppHandle;

    pub fn spawn(_hub: Arc<RemoteMicHub>, _app: AppHandle) {
        // Bundled ADB watcher targets Windows; Wi-Fi and manual `adb reverse`
        // continue to work on all platforms.
    }

    pub fn stop() {}
}

pub fn spawn(hub: Arc<RemoteMicHub>, app: AppHandle) {
    imp::spawn(hub, app);
}

pub fn stop() {
    imp::stop();
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::imp::{parse_authorized_devices, stage_adb_into_runtime_dir};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    #[test]
    fn stages_adb_bundle_and_skips_recopy_when_unchanged() {
        let base =
            std::env::temp_dir().join(format!("handy_adb_stage_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("runtime");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("adb.exe"), b"fake-adb-v1").unwrap();
        fs::write(src.join("AdbWinApi.dll"), b"dll-a-v1").unwrap();
        fs::write(src.join("AdbWinUsbApi.dll"), b"dll-b-v1").unwrap();

        let kills = AtomicUsize::new(0);
        let killer = |_: &std::path::Path| {
            kills.fetch_add(1, Ordering::SeqCst);
        };

        // First stage copies all 3 files and triggers 1 legacy kill-server migration.
        let staged = stage_adb_into_runtime_dir(&src, &dst, &killer).unwrap();
        assert_eq!(staged, dst.join("adb.exe"));
        assert_eq!(fs::read(dst.join("adb.exe")).unwrap(), b"fake-adb-v1");
        assert_eq!(kills.load(Ordering::SeqCst), 1);

        // Second call with identical files is a zero-copy, zero-kill fast path.
        let staged_again = stage_adb_into_runtime_dir(&src, &dst, &killer).unwrap();
        assert_eq!(staged_again, dst.join("adb.exe"));
        assert_eq!(kills.load(Ordering::SeqCst), 1);

        // Updating bundled adb triggers a clean refresh in runtime_dir.
        fs::write(src.join("adb.exe"), b"fake-adb-v2-updated").unwrap();
        let staged_v2 = stage_adb_into_runtime_dir(&src, &dst, &killer).unwrap();
        assert_eq!(staged_v2, dst.join("adb.exe"));
        assert_eq!(
            fs::read(dst.join("adb.exe")).unwrap(),
            b"fake-adb-v2-updated"
        );
        assert!(kills.load(Ordering::SeqCst) >= 2);

        let _ = fs::remove_dir_all(&base);
    }
}
