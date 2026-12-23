use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const DISCOVERY_MAGIC: &str = "HANDY_PHONE_MIC_V1";
pub const DEFAULT_TCP_PORT: u16 = 55123;
pub const DEFAULT_UDP_PORT: u16 = 55124;

pub const PROTOCOL_VERSION: u32 = 1;
pub const EXPECTED_SAMPLE_RATE: u32 = 48_000;
pub const EXPECTED_CHANNELS: u16 = 1;
pub const EXPECTED_FORMAT: &str = "i16le";

/// Maximum accepted TCP frame payload size (bytes). Frames larger than this are
/// rejected as malformed and the peer is disconnected.
pub const MAX_PAYLOAD_LEN: usize = 65_536;

pub const FRAME_HELLO: u8 = 0x01;
pub const FRAME_HELLO_ACK: u8 = 0x02;
pub const FRAME_AUDIO_PCM: u8 = 0x03;
pub const FRAME_PING: u8 = 0x04;
pub const FRAME_PONG: u8 = 0x05;
pub const FRAME_CONTROL: u8 = 0x06;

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
    pub tcp_port: u16,
    pub host_name: String,
    pub auth_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloPayload {
    pub version: u32,
    pub device_name: String,
    pub transport: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub format: String,
    #[serde(default)]
    pub pin: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAckPayload {
    pub ok: bool,
    pub host_name: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlPayload {
    pub cmd: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub frame_type: u8,
    pub payload: Vec<u8>,
}

/// Reads a single `[u8 frame_type][u32 BE payload_len][payload]` frame.
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Frame> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header)?;

    let frame_type = header[0];
    let payload_len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;

    if payload_len > MAX_PAYLOAD_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("remote_mic frame payload_len {payload_len} exceeds max {MAX_PAYLOAD_LEN}"),
        ));
    }

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
    }

    Ok(Frame {
        frame_type,
        payload,
    })
}

/// Writes a single `[u8 frame_type][u32 BE payload_len][payload]` frame.
pub fn write_frame<W: Write>(writer: &mut W, frame_type: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "remote_mic outgoing payload_len {} exceeds max {MAX_PAYLOAD_LEN}",
                payload.len()
            ),
        ));
    }

    let len_bytes = (payload.len() as u32).to_be_bytes();
    let header = [
        frame_type,
        len_bytes[0],
        len_bytes[1],
        len_bytes[2],
        len_bytes[3],
    ];
    writer.write_all(&header)?;
    if !payload.is_empty() {
        writer.write_all(payload)?;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_frame_preserves_type_and_payload() {
        let mut buf = Vec::new();
        let payload = br#"{"cmd":"switch_to_usb"}"#;
        write_frame(&mut buf, FRAME_CONTROL, payload).expect("write should succeed");

        assert_eq!(buf[0], FRAME_CONTROL);
        let encoded_len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
        assert_eq!(encoded_len, payload.len());

        let mut cursor = Cursor::new(buf);
        let decoded = read_frame(&mut cursor).expect("read should succeed");
        assert_eq!(decoded.frame_type, FRAME_CONTROL);
        assert_eq!(decoded.payload, payload);
    }

    #[test]
    fn rejects_oversized_frame_header() {
        let oversized = (MAX_PAYLOAD_LEN as u32 + 1).to_be_bytes();
        let bytes = [
            FRAME_AUDIO_PCM,
            oversized[0],
            oversized[1],
            oversized[2],
            oversized[3],
        ];
        let mut cursor = Cursor::new(bytes);
        let err = read_frame(&mut cursor).expect_err("oversized payload should fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
