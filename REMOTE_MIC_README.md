# Handy — Remote Phone Mic Edition (USB + Wi-Fi)

This fork of [`cjpais/Handy`](https://github.com/cjpais/Handy) integrates a zero-driver, low-latency Android phone microphone directly into Handy (`src-tauri/src/remote_mic/`), paired with the companion Android app [`phone-mic-android`](https://github.com/imesha10/phone-mic-android).

## Highlights

- **Drop-in Handy replacement:** Keeps Handy's `com.pais.handy` identifier so your existing Whisper/Parakeet models, shortcuts, history, and settings carry over automatically.
- **Zero Windows audio drivers:** Appears directly inside Handy's Microphone dropdown as **`Remote Phone Mic`** — works with any Android 12+ phone.
- **Plug-and-play USB + automatic Wi-Fi fallback:**
  - Bundles Google's Windows `adb.exe` (`resources/adb/`) and runs `adb reverse tcp:55123 tcp:55123` silently (no console flash) whenever an authorized Android phone is plugged in.
  - Automatically discovers your PC over home Wi-Fi (UDP `55124`) and streams over TCP `55123`.
  - Live seamless upgrade from Wi-Fi → USB when plugged in, and automatic failover USB → Wi-Fi when unplugged.
- **Paired and encrypted:** Pair your phone with Handy once. After that, all traffic is encrypted (TLS 1.3), over Wi-Fi and USB alike, and each side refuses any device it isn't paired with.
- **Only listens while you dictate:** Handy tells the phone when a dictation starts and stops, and the phone sends audio only in between. It keeps the last 1.5 seconds in its own memory, so your first words aren't cut off.
- **Remote Dictation Trigger:** Trigger Handy dictation directly from the Android app (Tap-to-Toggle or Hold-to-Talk).
- **Native Tauri Auto-Updates & Daily Upstream Sync:** Checks this fork's GitHub Releases (`latest.json`) for 1-click updates. Once a day, the fork looks for a new `cjpais/Handy` release, merges it and publishes it with the phone mic.

## Quick Setup

1. Install the latest Windows release from this repository's **Releases** page.
2. Open Handy **Settings → Microphone** and choose **`Remote Phone Mic`**.
3. Install the signed APK from [`phone-mic-android` Releases](https://github.com/imesha10/phone-mic-android/releases).
4. On Windows, allow Handy through Windows Firewall for **Private networks** when prompted (needed for Wi-Fi mode; USB mode works even without firewall changes).
5. Plug the phone in over USB, or put it on the same Wi-Fi as the PC. The Android app includes a built-in USB Debugging helper banner.
6. In Handy, open **Settings → General → Sound** and click **Pair a phone**. On the phone, tap **Pair with Handy**.
7. Check that both screens show the same 6-digit code, then choose **Codes match** on both. From then on the phone connects by itself.

Handy and the phone app have to be updated together: version 2 of the protocol doesn't connect to version 1. If one of them is too old, you're told which one to update.

## Optional Local Configuration

You may optionally place a `remote_mic.json` file in `%APPDATA%\com.pais.handy\remote_mic.json` (or `Data\remote_mic.json` in portable mode):

```json
{
  "tcp_port": 55123,
  "udp_port": 55124
}
```

If omitted, the defaults (`55123`, `55124`) are used. The `pin` setting of earlier versions no longer does anything; pairing replaces it.

The pairing is stored next to it, in `remote_mic_pairing.json`. The private key inside is encrypted for your Windows account, so don't copy the file to another PC: pair there instead.

See [PROTOCOL.md](PROTOCOL.md) for the exact wire protocol specification.
