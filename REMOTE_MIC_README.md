# Handy — Remote Phone Mic Edition (USB + Wi-Fi)

This fork of [`cjpais/Handy`](https://github.com/cjpais/Handy) integrates a zero-driver, low-latency Android phone microphone directly into Handy (`src-tauri/src/remote_mic/`), paired with the companion Android app [`phone-mic-android`](https://github.com/imesha10/phone-mic-android).

## Highlights

- **Drop-in Handy replacement:** Keeps Handy's `com.pais.handy` identifier so your existing Whisper/Parakeet models, shortcuts, history, and settings carry over automatically.
- **Zero Windows audio drivers:** Appears directly inside Handy's Microphone dropdown as **`Remote Phone Mic`** — works with any Android 12+ phone.
- **Plug-and-play USB + automatic Wi-Fi fallback:**
  - Bundles Google's Windows `adb.exe` (`resources/adb/`) and runs `adb reverse tcp:55123 tcp:55123` silently (no console flash) whenever an authorized Android phone is plugged in.
  - Automatically discovers your PC over home Wi-Fi (UDP `55124`) and streams over TCP `55123`.
  - Live seamless upgrade from Wi-Fi → USB when plugged in, and automatic failover USB → Wi-Fi when unplugged.
- **Remote Dictation Trigger:** Trigger Handy dictation directly from the Android app (Tap-to-Toggle or Hold-to-Talk).
- **Native Tauri Auto-Updates & Daily Upstream Sync:** Checks this fork's GitHub Releases (`latest.json`) for 1-click updates and automatically rebases onto new `cjpais/Handy` releases daily.

## Quick Setup

1. Install the latest Windows release from this repository's **Releases** page.
2. Open Handy **Settings → Microphone** and choose **`Remote Phone Mic`**.
3. Install the signed APK from [`phone-mic-android` Releases](https://github.com/imesha10/phone-mic-android/releases).
4. On Windows, allow Handy through Windows Firewall for **Private networks** when prompted (needed for Wi-Fi mode; USB mode works even without firewall changes).
5. Connect over Wi-Fi automatically or plug in via USB (the Android app includes a built-in USB Debugging helper banner).

## Optional Local Configuration

You may optionally place a `remote_mic.json` file in `%APPDATA%\com.pais.handy\remote_mic.json` (or `Data\remote_mic.json` in portable mode):

```json
{
  "tcp_port": 55123,
  "udp_port": 55124,
  "pin": ""
}
```

If omitted, defaults (`55123`, `55124`, no PIN) are used automatically.

See [PROTOCOL.md](PROTOCOL.md) for the exact wire protocol specification.
