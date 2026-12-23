# Handy Remote Phone Mic Wire Protocol (`HANDY_PHONE_MIC_V1`)

This specification defines the exact network protocol shared between the **Handy** desktop receiver (`src-tauri/src/remote_mic/`) and the **phone-mic-android** Android client.

---

## 1. Ports & Transports

| Port | Protocol | Purpose |
| --- | --- | --- |
| `55123` | TCP | Primary audio + control stream (identical over LAN Wi-Fi and over USB `adb reverse tcp:55123 tcp:55123`) |
| `55124` | UDP | Home-LAN auto-discovery |

- **TCP_NODELAY** MUST be enabled immediately on both client and server sockets upon connection.
- **USB Priority:** When connected over USB, the desktop invokes `adb -s <serial> reverse tcp:55123 tcp:55123` and the phone connects to `127.0.0.1:55123` with `"transport": "usb"`.
- **Wi-Fi Fallback:** When USB is unavailable, the phone discovers the PC over UDP `55124` and connects to `<pc_ip>:55123` with `"transport": "wifi"`.

---

## 2. Audio Format

- **Sample rate:** `48000` Hz
- **Channels:** `1` (mono)
- **Encoding:** Signed 16-bit little-endian PCM (`i16le`)
- **Frame size:** `20 ms` = `960` samples = `1,920` bytes per `AUDIO_PCM` frame

---

## 3. UDP LAN Discovery (`55124`)

### Phone → PC (Broadcast to `255.255.255.255:55124` and Wi-Fi subnet broadcast)

UTF-8 JSON:

```json
{"magic":"HANDY_PHONE_MIC_V1","type":"discover"}
```

### PC → Phone (Unicast reply to sender's `(ip, port)`)

UTF-8 JSON:

```json
{"magic":"HANDY_PHONE_MIC_V1","type":"offer","tcp_port":55123,"host_name":"<PC_HOSTNAME>","auth_required":false}
```

---

## 4. TCP Binary Framing (Big-Endian / Network Byte Order)

Every TCP message uses the exact 5-byte header followed by the payload:

```text
+-----------------+----------------------+----------------------+
| frame_type (u8) | payload_len (u32 BE) | payload (N bytes)    |
|     1 byte      |       4 bytes        |  payload_len bytes   |
+-----------------+----------------------+----------------------+
```

- **Maximum `payload_len`:** `65536` bytes. Any frame exceeding `65536` bytes MUST be rejected and the connection closed.

### Frame Types

| Type | Name | Direction | Payload |
| --- | --- | --- | --- |
| `0x01` | `HELLO` | Phone → PC | UTF-8 JSON handshake |
| `0x02` | `HELLO_ACK` | PC → Phone | UTF-8 JSON handshake response |
| `0x03` | `AUDIO_PCM` | Phone → PC | Raw `i16le` mono 48 kHz PCM bytes (typically `1,920` bytes = `20 ms`) |
| `0x04` | `PING` | Bidirectional | 8-byte `u64` BE millisecond timestamp |
| `0x05` | `PONG` | Bidirectional | Echo of the exact 8-byte `u64` BE timestamp |
| `0x06` | `CONTROL` | Bidirectional | UTF-8 JSON control command |

### `0x01` `HELLO` (Phone → PC)

```json
{"version":1,"device_name":"Galaxy S23","transport":"usb","sample_rate":48000,"channels":1,"format":"i16le","pin":""}
```

- `transport`: `"usb"` or `"wifi"`.
- `device_name`: Android `Settings.Global.DEVICE_NAME` falling back to `Build.MANUFACTURER + " " + Build.MODEL`.
- `pin`: Empty string `""` when no PIN is configured.

### `0x02` `HELLO_ACK` (PC → Phone)

Success:

```json
{"ok":true,"host_name":"<PC_HOSTNAME>","error":null}
```

PIN mismatch (socket closed immediately after sending):

```json
{"ok":false,"host_name":"<PC_HOSTNAME>","error":"invalid_pin"}
```

### `0x04` `PING` / `0x05` `PONG` Liveness

- Sent every `1000 ms`.
- If no frame/data is received from the peer for `3500 ms`, the connection is considered dead and MUST be closed/reconnected.

### `0x06` `CONTROL` Commands

- **PC → Phone:**
  - `{"cmd":"switch_to_usb"}` — Sent over an active Wi-Fi connection as soon as `adb reverse` succeeds on a USB-attached Android phone, prompting the phone to open a USB connection and upgrade seamlessly.
- **Phone → PC:**
  - `{"cmd":"mute"}` — Pause audio ingestion and clear buffered audio (silence frames emitted to Handy).
  - `{"cmd":"unmute"}` — Resume audio ingestion.
  - `{"cmd":"trigger_toggle"}` — Toggle Handy dictation on/off.
  - `{"cmd":"trigger_start"}` — Start Handy dictation (Hold-to-Talk press).
  - `{"cmd":"trigger_stop"}` — Stop Handy dictation (Hold-to-Talk release).
