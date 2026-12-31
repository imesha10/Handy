# Handy Remote Phone Mic Wire Protocol (version 2)

This specification defines the exact network protocol shared between the **Handy** desktop receiver (`src-tauri/src/remote_mic/`) and the **phone-mic-android** Android client. The same file is kept in both repositories.

**Version 2** encrypts everything, pairs one phone with one PC, and only sends audio while a dictation is running. It does not interoperate with version 1, and there is **no unencrypted fallback**: each side tells the user which app to update instead (section 4).

---

## 1. Ports & Transports

| Port    | Protocol | Purpose                                                                                         |
| ------- | -------- | ----------------------------------------------------------------------------------------------- |
| `55123` | TCP      | Pairing, control and audio (identical over LAN Wi-Fi and USB `adb reverse tcp:55123 tcp:55123`) |
| `55124` | UDP      | Home-LAN auto-discovery                                                                         |

- **TCP_NODELAY** MUST be enabled immediately on both client and server sockets upon connection.
- **USB Priority:** When a phone is attached over USB, the desktop invokes `adb -s <serial> reverse tcp:55123 tcp:55123` and the phone connects to `127.0.0.1:55123` with `"transport": "usb"`.
- **Wi-Fi Fallback:** When USB is unavailable, the phone discovers the PC over UDP `55124` and connects to `<pc_ip>:55123` with `"transport": "wifi"`.
- USB gets no extra trust. Any app on the phone can listen on `127.0.0.1:55123`, and any app on the phone can connect through the reverse tunnel, so both sides authenticate each other exactly as they do over Wi-Fi.

---

## 2. Audio Format

- **Sample rate:** `48000` Hz
- **Channels:** `1` (mono)
- **Encoding:** Signed 16-bit little-endian PCM (`i16le`)
- **Frame size:** `20 ms` = `960` samples = `1,920` bytes per `AUDIO_PCM` frame

---

## 3. UDP LAN Discovery (`55124`)

Discovery is **not** encrypted or authenticated. It only suggests an address to try; the pinned certificate (section 5) decides whether the PC there is the right one.

### Phone → PC (Broadcast to `255.255.255.255:55124` and Wi-Fi subnet broadcast)

```json
{ "magic": "HANDY_PHONE_MIC_V1", "type": "discover" }
```

### PC → Phone (Unicast reply to sender's `(ip, port)`)

```json
{
  "magic": "HANDY_PHONE_MIC_V1",
  "type": "offer",
  "version": 2,
  "tcp_port": 55123,
  "host_name": "<PC_HOSTNAME>"
}
```

- `magic` keeps its version 1 value so that old and new apps can still find each other and say which one needs updating. An offer without `version` comes from version 1.
- A phone MUST keep trying further offers when the first one turns out not to be its paired PC, so another device on the network cannot block the connection by answering first.
- A phone MUST also keep trying the address where it last reached a PC, even while nobody answers. Networks can lose broadcasts and the answers to them, and a PC that has lost track of the phone's hardware address learns it again from being contacted directly.
- A phone opens a TCP connection as soon as it has an offer. One that is still searching 6 s later without having connected doesn't hear the answers, and then Handy tells the user. The phone does the same on its side when nothing has answered for about 10 s.

---

## 4. Connection Setup

### Framing (Big-Endian / Network Byte Order)

Every message, before and after encryption starts, uses the same 5-byte header followed by the payload:

```text
+-----------------+----------------------+----------------------+
| frame_type (u8) | payload_len (u32 BE) | payload (N bytes)    |
|     1 byte      |       4 bytes        |  payload_len bytes   |
+-----------------+----------------------+----------------------+
```

- **Maximum `payload_len`:** `65536` bytes. Any frame exceeding `65536` bytes MUST be rejected and the connection closed.
- A frame may arrive in pieces with pauses in between. A read timeout partway through a frame MUST keep the bytes received so far and carry on from there. Only the 3.5 s dead-peer rule (section 7) ends a stalled connection.

### Step 1: version check (plaintext)

The phone sends one `HELLO` frame, and it contains nothing but the version:

```json
{ "version": 2 }
```

The PC answers with one `HELLO_ACK` frame:

```json
{ "ok": true, "version": 2, "error": null }
```

| Situation                                      | `HELLO_ACK`                                              | Who tells the user                                                                    |
| ---------------------------------------------- | -------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| Same version                                   | `ok: true`                                               | —                                                                                     |
| Phone is older (`version` lower than the PC's) | `ok: false`, `error: "update_phone"`                     | Handy: "Update the phone app". Newer phone apps show it too.                          |
| PC is older, but knows this rule               | `ok: false`, `error: "update_handy"`                     | Both                                                                                  |
| PC runs version 1                              | `ok: false` without `version` (`error: "invalid_hello"`) | Phone: "Update Handy on your PC". Any `ok: false` without a `version` means the same. |

These two messages are the only ones ever sent unencrypted, and they can be forged. The worst a forgery achieves is a wrong "update" message: the connection is refused either way.

### Step 2: TLS

Right after `ok: true`, both sides start **TLS 1.3** on the same TCP connection. The phone is the TLS client.

- TLS 1.2 and older MUST NOT be offered. Session tickets, resumption and 0-RTT are disabled, so an unpaired device can never come back on an old session.
- Both sides present a certificate; the client certificate is mandatory. Certificates are self-signed ECDSA P-256, and each app creates its own on first use. Names and dates in them mean nothing.
- A device's **fingerprint** is the SHA-256 of its DER-encoded certificate.
- **Phone:** when connecting to its paired PC, it MUST abort the handshake unless the server's fingerprint equals the stored one. Only when pairing does it accept an unknown certificate, and then it sends nothing private.
- **PC:** it completes the handshake with any phone that proves it holds its certificate's key, then checks the fingerprint before acting on anything.
- The phone's private key is non-exportable in the Android Keystore. The PC's is encrypted with Windows DPAPI for the current Windows user.

### Step 3: encrypted `HELLO` / `HELLO_ACK`

Inside TLS the phone sends `HELLO` again, now with the details:

```json
{
  "mode": "connect",
  "device_name": "Galaxy S23",
  "transport": "usb",
  "sample_rate": 48000,
  "channels": 1,
  "format": "i16le"
}
```

- `mode`: `"connect"` or `"pair"` (section 5).
- `transport`: `"usb"` or `"wifi"`.
- `device_name`: Android `Settings.Global.DEVICE_NAME` falling back to `Build.MANUFACTURER + " " + Build.MODEL`.

The PC answers with `HELLO_ACK`:

```json
{
  "ok": true,
  "host_name": "<PC_HOSTNAME>",
  "error": null,
  "dictation": { "id": 7, "age_ms": 1200 }
}
```

- `dictation` is the dictation running on the PC right now, or `null`. See section 6.
- On `ok: false` the PC closes the connection. `error` is one of:

| `error`              | Meaning                                                                                                                                                                                |
| -------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `not_paired`         | This PC is not paired with this phone. The phone forgets the pairing and asks the user to pair again. It can trust this answer, because the PC's certificate has already been checked. |
| `not_pairing`        | `mode` was `"pair"`, but the user hasn't clicked **Pair a phone** (or another phone got there first). Retry. Both apps tell the user that the click is missing.                            |
| `unsupported_format` | Audio parameters not supported.                                                                                                                                                        |
| `invalid_hello`      | Malformed `HELLO`.                                                                                                                                                                     |

---

## 5. Pairing

One phone pairs with one PC. Pairing again replaces the previous partner. The user starts it on both devices: **Pair a phone** in Handy (open for 2 minutes) and **Pair with Handy** on the phone.

After a `HELLO` with `"mode": "pair"` and a `HELLO_ACK` with `ok: true`, both sides exchange `PAIR` frames:

| #   | Direction  | Payload                                        | Meaning                                              |
| --- | ---------- | ---------------------------------------------- | ---------------------------------------------------- |
| 1   | PC → Phone | `{"step":"commit","value":"<hex commitment>"}` | Locks in the PC's random number without revealing it |
| 2   | Phone → PC | `{"step":"nonce","value":"<hex phone_nonce>"}` | 32 random bytes                                      |
| 3   | PC → Phone | `{"step":"nonce","value":"<hex pc_nonce>"}`    | 32 random bytes; the phone checks them against (1)   |
| 4   | Both       | `{"step":"confirm"}`                           | The user said the codes match on this side           |
| –   | Both       | `{"step":"cancel"}`                            | The user said no, or gave up                         |

```text
commitment = SHA-256("handy-phone-mic/2 commit" || pc_nonce || pc_fingerprint || phone_fingerprint)
digest     = SHA-256("handy-phone-mic/2 code" || pc_fingerprint || phone_fingerprint || pc_nonce || phone_nonce)
code       = (first 8 bytes of digest as u64 BE) mod 1000000, zero-padded to 6 digits, shown as "482 913"
```

The labels are ASCII without a terminator, and `||` joins raw bytes.

Someone relaying between the two devices has to use certificates of their own, which gives the two screens different codes. The commitment stops them from searching for certificates or numbers that make the codes agree: each attempt has a one in a million chance.

- Each side stores the other's fingerprint and name only after its own user confirmed **and** the other side's `confirm` arrived. The PC closes the connection once it has saved the pairing. The phone waits for that, for at most 2 s, before it connects with `"mode": "connect"`; connecting sooner could be answered with `not_paired`.
- **One attempt per tap.** Once the phone has sent its nonce, or the PC has revealed its own, any failure ends the attempt. The user has to start again on that device; it MUST NOT retry by itself, because that would hand an attacker unlimited guesses.

### Test vector

Both test suites check this:

```text
pc_fingerprint    = 32 bytes of 0x11
phone_fingerprint = 32 bytes of 0x22
pc_nonce          = 32 bytes of 0x33
phone_nonce       = 32 bytes of 0x44
commitment        = 933f3d05aa640a2efb73d1381cb3c44abeb343fe24573a46cc6fe20583b587cf
code              = 288833
```

---

## 6. Dictation & Audio

**The phone only sends `AUDIO_PCM` while a dictation is running.** Between dictations it keeps the last 1.5 s of audio in its own memory, overwriting it continuously, so that the first words are not lost. The PC discards audio that arrives outside a dictation.

### Started on the PC

- PC → Phone `{"cmd":"dictation_start","id":7,"age_ms":35}`: Handy started recording from the phone mic. `age_ms` is how long ago the user pressed the key, measured when the message is sent.
- The phone sends the audio it remembers from `age_ms + 500 ms` before the message arrived (as far as its memory reaches), then continues live. The extra 500 ms covers the network delay and people who start talking as they press the key.
- PC → Phone `{"cmd":"dictation_stop","id":7}`: recording ended, for whatever reason. The phone stops sending at once.
- Phone → PC `{"cmd":"dictation_finish","id":7}`: the user tapped the phone's button to end a dictation that was started on the PC. The PC ignores it unless `id` is the running dictation, and ignores repeats.

### Started on the phone

- The phone sends `trigger_start`, the last 200 ms it remembers, then live audio, and finally `trigger_stop`. It does not wait for `dictation_start`.
- The PC still sends `dictation_start`. The phone uses its `id` to recognise a later `dictation_stop`, which ends the take on the phone too, for example when the user cancels it on the PC.

### Rules

- `id` increases with every dictation. A `dictation_stop` with any other `id` than the one the phone is sending for MUST be ignored; it belongs to an earlier dictation.
- The phone MUST NOT send the same audio twice, even when two dictations follow each other closely.
- After `trigger_stop` or `dictation_finish` the phone keeps sending audio until the matching `dictation_stop`, for at most 2 s, because Handy can be set to record a little longer than the user asked.
- While muted, the phone sends no audio, whatever the PC asks for.
- **Reconnecting:** the phone keeps up to 12 s of unsent dictation audio during an outage. For a dictation started on the PC, it sends that audio only if `HELLO_ACK` reports the same `dictation.id`, and discards it otherwise. For one started on the phone, it sends `trigger_start` first. If the user already ended it and `trigger_stop` had been sent, but `HELLO_ACK` still reports it, the phone sends `dictation_finish` instead.

---

## 7. Frame Types & Commands

| Type   | Name        | Direction     | Payload                                                               |
| ------ | ----------- | ------------- | --------------------------------------------------------------------- |
| `0x01` | `HELLO`     | Phone → PC    | UTF-8 JSON, section 4                                                 |
| `0x02` | `HELLO_ACK` | PC → Phone    | UTF-8 JSON, section 4                                                 |
| `0x03` | `AUDIO_PCM` | Phone → PC    | Raw `i16le` mono 48 kHz PCM bytes (typically `1,920` bytes = `20 ms`) |
| `0x04` | `PING`      | Bidirectional | 8-byte `u64` BE millisecond timestamp                                 |
| `0x05` | `PONG`      | Bidirectional | Echo of the exact 8-byte `u64` BE timestamp                           |
| `0x06` | `CONTROL`   | Bidirectional | UTF-8 JSON control command                                            |
| `0x07` | `PAIR`      | Bidirectional | UTF-8 JSON, section 5. Only valid after a `"pair"` `HELLO`.           |

Except for the version check, every frame travels inside TLS.

### `0x04` `PING` / `0x05` `PONG` Liveness

- Sent every `1000 ms` on a `"connect"` connection.
- If no complete frame is received from the peer for `3500 ms`, the connection is considered dead and MUST be closed/reconnected.

### `0x06` `CONTROL` Commands

Unknown commands are ignored.

- **PC → Phone:**
  - `{"cmd":"switch_to_usb"}` — Sent over an active Wi-Fi connection as soon as `adb reverse` succeeds on a USB-attached Android phone, prompting the phone to open a USB connection and upgrade seamlessly.
  - `{"cmd":"dictation_start","id":<n>,"age_ms":<ms>}` — See section 6.
  - `{"cmd":"dictation_stop","id":<n>}` — See section 6.
- **Phone → PC:**
  - `{"cmd":"mute"}` — Pause audio ingestion and clear buffered audio (silence frames emitted to Handy).
  - `{"cmd":"unmute"}` — Resume audio ingestion.
  - `{"cmd":"trigger_toggle"}` — Toggle Handy dictation on/off.
  - `{"cmd":"trigger_start"}` — Start Handy dictation.
  - `{"cmd":"trigger_stop"}` — Stop Handy dictation.
  - `{"cmd":"dictation_finish","id":<n>}` — See section 6.
