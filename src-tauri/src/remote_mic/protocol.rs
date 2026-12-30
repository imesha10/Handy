//! Message formats of the phone mic protocol. `PROTOCOL.md` is the reference.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const DISCOVERY_MAGIC: &str = "HANDY_PHONE_MIC_V1";
pub const DEFAULT_TCP_PORT: u16 = 55123;
pub const DEFAULT_UDP_PORT: u16 = 55124;

pub const PROTOCOL_VERSION: u32 = 2;
pub const EXPECTED_SAMPLE_RATE: u32 = 48_000;
pub const EXPECTED_CHANNELS: u16 = 1;
pub const EXPECTED_FORMAT: &str = "i16le";

/// Maximum accepted TCP frame payload size (bytes). Frames larger than this are
/// rejected as malformed and the peer is disconnected.
pub const MAX_PAYLOAD_LEN: usize = 65_536;
const HEADER_LEN: usize = 5;

pub const FRAME_HELLO: u8 = 0x01;
pub const FRAME_HELLO_ACK: u8 = 0x02;
pub const FRAME_AUDIO_PCM: u8 = 0x03;
pub const FRAME_PING: u8 = 0x04;
pub const FRAME_PONG: u8 = 0x05;
pub const FRAME_CONTROL: u8 = 0x06;
pub const FRAME_PAIR: u8 = 0x07;

pub const ERROR_UPDATE_PHONE: &str = "update_phone";
pub const ERROR_UPDATE_HANDY: &str = "update_handy";
pub const ERROR_NOT_PAIRED: &str = "not_paired";
pub const ERROR_NOT_PAIRING: &str = "not_pairing";
pub const ERROR_UNSUPPORTED_FORMAT: &str = "unsupported_format";
pub const ERROR_INVALID_HELLO: &str = "invalid_hello";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryRequest {
    pub magic: String,
    #[serde(rename = "type")]
    pub msg_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryOffer {
    pub magic: String,
    #[serde(rename = "type")]
    pub msg_type: String,
    pub version: u32,
    pub tcp_port: u16,
    pub host_name: String,
}

/// The unencrypted first message. Version 1 phones put their whole `HELLO`
/// here, which is where `device_name` comes from.
#[derive(Debug, Clone, Deserialize)]
pub struct VersionHello {
    pub version: u32,
    #[serde(default)]
    pub device_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionAck {
    pub ok: bool,
    pub version: u32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HelloMode {
    Connect,
    Pair,
}

/// The encrypted `HELLO`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloPayload {
    pub mode: HelloMode,
    pub device_name: String,
    pub transport: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub format: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationInfo {
    pub id: u64,
    pub age_ms: u64,
}

/// The encrypted `HELLO_ACK`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAckPayload {
    pub ok: bool,
    pub host_name: String,
    pub error: Option<String>,
    pub dictation: Option<DictationInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlPayload {
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "lowercase")]
pub enum PairMessage {
    Commit { value: String },
    Nonce { value: String },
    Confirm,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub frame_type: u8,
    pub payload: Vec<u8>,
}

/// Reads `[u8 frame_type][u32 BE payload_len][payload]` frames.
///
/// Keeps whatever part of a frame has arrived when a read times out, so the
/// next call carries on from there. It never reads past the end of a frame,
/// which lets TLS take over the same socket after the version check.
#[derive(Default)]
pub struct FrameReader {
    partial: Vec<u8>,
}

impl FrameReader {
    /// Returns the next frame. On `WouldBlock` or `TimedOut` nothing is lost:
    /// call again to continue.
    pub fn read_frame<R: Read>(&mut self, reader: &mut R) -> io::Result<Frame> {
        self.fill_to(reader, HEADER_LEN)?;
        let header = &self.partial[..HEADER_LEN];
        let payload_len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("remote_mic frame payload_len {payload_len} exceeds max {MAX_PAYLOAD_LEN}"),
            ));
        }

        self.fill_to(reader, HEADER_LEN + payload_len)?;
        let frame = Frame {
            frame_type: self.partial[0],
            payload: self.partial[HEADER_LEN..].to_vec(),
        };
        self.partial.clear();
        Ok(frame)
    }

    fn fill_to<R: Read>(&mut self, reader: &mut R, target: usize) -> io::Result<()> {
        let mut chunk = [0u8; 4096];
        while self.partial.len() < target {
            let want = (target - self.partial.len()).min(chunk.len());
            match reader.read(&mut chunk[..want]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.partial.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Whether a read merely ran into its timeout, as opposed to failing.
pub fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Encodes a single `[u8 frame_type][u32 BE payload_len][payload]` frame.
pub fn encode_frame(frame_type: u8, payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "remote_mic outgoing payload_len {} exceeds max {MAX_PAYLOAD_LEN}",
                payload.len()
            ),
        ));
    }
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.push(frame_type);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

pub fn write_frame<W: Write>(writer: &mut W, frame_type: u8, payload: &[u8]) -> io::Result<()> {
    writer.write_all(&encode_frame(frame_type, payload)?)?;
    writer.flush()
}

/// Returns the best available friendly PC hostname without panicking.
pub fn pc_hostname() -> String {
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "Handy-PC".to_string()
}

/// Makes a name sent by a phone fit to show and store.
pub fn clean_device_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        "Android Phone".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Cursor;

    /// Hands out its chunks one read at a time; `None` is a read timeout.
    struct StallingReader(VecDeque<Option<Vec<u8>>>);

    impl Read for StallingReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            match self.0.pop_front() {
                None => Ok(0),
                Some(None) => Err(io::ErrorKind::TimedOut.into()),
                Some(Some(mut chunk)) => {
                    let n = chunk.len().min(out.len());
                    out[..n].copy_from_slice(&chunk[..n]);
                    if n < chunk.len() {
                        self.0.push_front(Some(chunk.split_off(n)));
                    }
                    Ok(n)
                }
            }
        }
    }

    #[test]
    fn roundtrip_frame_preserves_type_and_payload() {
        let mut buf = Vec::new();
        let payload = br#"{"cmd":"switch_to_usb"}"#;
        write_frame(&mut buf, FRAME_CONTROL, payload).expect("write should succeed");

        assert_eq!(buf[0], FRAME_CONTROL);
        let encoded_len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
        assert_eq!(encoded_len, payload.len());

        let decoded = FrameReader::default()
            .read_frame(&mut Cursor::new(buf))
            .expect("read should succeed");
        assert_eq!(decoded.frame_type, FRAME_CONTROL);
        assert_eq!(decoded.payload, payload);
    }

    #[test]
    fn keeps_its_place_when_a_frame_stalls_at_any_byte() {
        let mut bytes = encode_frame(FRAME_AUDIO_PCM, &[7u8; 40]).unwrap();
        bytes.extend(encode_frame(FRAME_PONG, &[9u8; 8]).unwrap());

        for split in 0..=bytes.len() {
            let mut reader = StallingReader(
                [
                    Some(bytes[..split].to_vec()),
                    None,
                    None,
                    Some(bytes[split..].to_vec()),
                ]
                .into_iter()
                .filter(|chunk| chunk.as_ref().is_none_or(|c| !c.is_empty()))
                .collect(),
            );
            let mut frames = FrameReader::default();
            let mut decoded = Vec::new();
            let mut timeouts = 0;
            while decoded.len() < 2 {
                match frames.read_frame(&mut reader) {
                    Ok(frame) => decoded.push(frame),
                    Err(e) if is_timeout(&e) => timeouts += 1,
                    Err(e) => panic!("lost its place after a stall at byte {split}: {e}"),
                }
            }
            assert!(timeouts <= 2);
            assert_eq!(decoded[0].frame_type, FRAME_AUDIO_PCM);
            assert_eq!(decoded[0].payload, [7u8; 40]);
            assert_eq!(decoded[1].frame_type, FRAME_PONG);
            assert_eq!(decoded[1].payload, [9u8; 8]);
        }
    }

    #[test]
    fn never_reads_past_the_end_of_a_frame() {
        let mut bytes = encode_frame(FRAME_HELLO, b"{}").unwrap();
        bytes.extend_from_slice(b"TLS");
        let mut cursor = Cursor::new(bytes);
        FrameReader::default().read_frame(&mut cursor).unwrap();
        let mut rest = Vec::new();
        cursor.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"TLS");
    }

    #[test]
    fn rejects_oversized_frame_header() {
        let mut bytes = vec![FRAME_AUDIO_PCM];
        bytes.extend_from_slice(&(MAX_PAYLOAD_LEN as u32 + 1).to_be_bytes());
        let err = FrameReader::default()
            .read_frame(&mut Cursor::new(bytes))
            .expect_err("oversized payload should fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn json_messages_match_the_spec() {
        let v1 = br#"{"version":1,"device_name":"Galaxy S23","transport":"usb","sample_rate":48000,"channels":1,"format":"i16le","pin":""}"#;
        let hello: VersionHello = serde_json::from_slice(v1).unwrap();
        assert_eq!(
            (hello.version, hello.device_name.as_str()),
            (1, "Galaxy S23")
        );
        let hello: VersionHello = serde_json::from_str(r#"{"version":2}"#).unwrap();
        assert_eq!(hello.version, 2);

        let json = |value: &ControlPayload| serde_json::to_string(value).unwrap();
        assert_eq!(
            json(&ControlPayload {
                cmd: "dictation_start".into(),
                id: Some(7),
                age_ms: Some(35),
            }),
            r#"{"cmd":"dictation_start","id":7,"age_ms":35}"#
        );
        assert_eq!(
            json(&ControlPayload {
                cmd: "switch_to_usb".into(),
                ..Default::default()
            }),
            r#"{"cmd":"switch_to_usb"}"#
        );
        assert_eq!(
            serde_json::to_string(&PairMessage::Nonce { value: "ab".into() }).unwrap(),
            r#"{"step":"nonce","value":"ab"}"#
        );
        assert_eq!(
            serde_json::to_string(&PairMessage::Confirm).unwrap(),
            r#"{"step":"confirm"}"#
        );
    }

    #[test]
    fn device_names_are_cleaned() {
        assert_eq!(clean_device_name("  Galaxy\u{7} S23\n"), "Galaxy S23");
        assert_eq!(clean_device_name(" \n"), "Android Phone");
        assert_eq!(clean_device_name(&"x".repeat(500)).len(), 60);
    }
}
