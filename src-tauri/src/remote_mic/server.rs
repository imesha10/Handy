//! Accepts the phone's connections: version check, TLS, then either pairing or
//! the audio and control stream. See `PROTOCOL.md`.

use super::hub::{OutdatedApp, PairingFailure, RemoteMicHub, Transport, Trigger};
use super::pairing;
use super::protocol::{
    clean_device_name, is_timeout, pc_hostname, write_frame, ControlPayload, Frame, FrameReader,
    HelloAckPayload, HelloMode, HelloPayload, PairMessage, VersionAck, VersionHello,
    ERROR_INVALID_HELLO, ERROR_NOT_PAIRING, ERROR_UNSUPPORTED_FORMAT, ERROR_UPDATE_HANDY,
    ERROR_UPDATE_PHONE, EXPECTED_CHANNELS, EXPECTED_FORMAT, EXPECTED_SAMPLE_RATE, FRAME_AUDIO_PCM,
    FRAME_CONTROL, FRAME_HELLO, FRAME_HELLO_ACK, FRAME_PAIR, FRAME_PING, FRAME_PONG,
    PROTOCOL_VERSION,
};
use super::secure::{from_hex, random_bytes, to_hex, Fingerprint, SecureChannel, SecureReader};
use super::store::Partner;
use log::{debug, info, warn};
use std::cmp::Ordering;
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const VERSION_TIMEOUT: Duration = Duration::from_secs(3);
/// Covers TLS and the encrypted `HELLO`. The phone's secure hardware can take
/// a moment to sign.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const READ_POLL_TIMEOUT: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const PING_INTERVAL: Duration = Duration::from_millis(1_000);
const DEAD_PEER_TIMEOUT: Duration = Duration::from_millis(3_500);

/// Listens for the phone on `0.0.0.0:<tcp_port>`.
pub fn spawn(hub: Arc<RemoteMicHub>) {
    let tcp_port = hub.config.tcp_port;
    let result = thread::Builder::new()
        .name("remote-mic-tcp".to_string())
        .spawn(move || match TcpListener::bind(("0.0.0.0", tcp_port)) {
            Ok(listener) => {
                info!("remote_mic: listening for the phone on 0.0.0.0:{tcp_port}");
                serve(&hub, &listener);
            }
            Err(e) => {
                warn!("remote_mic: failed to bind TCP listener on 0.0.0.0:{tcp_port}: {e}");
            }
        });

    if let Err(e) = result {
        warn!("remote_mic: failed to spawn TCP listener thread: {e}");
    }
}

/// Handles connections to `listener` forever, each on its own thread.
pub fn serve(hub: &Arc<RemoteMicHub>, listener: &TcpListener) {
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let hub = Arc::clone(hub);
                let spawned = thread::Builder::new()
                    .name("remote-mic-client".to_string())
                    .spawn(move || {
                        let address = stream.peer_addr();
                        if let Ok(address) = &address {
                            hub.phone_reached(address.ip());
                        }
                        let peer =
                            address.map_or_else(|_| "unknown".to_string(), |a| a.to_string());
                        if let Err(e) = handle_client(&hub, stream, &peer) {
                            debug!("remote_mic: connection from {peer} ended: {e}");
                        }
                    });
                if let Err(e) = spawned {
                    warn!("remote_mic: failed to spawn client thread: {e}");
                }
            }
            Err(e) => {
                warn!("remote_mic: TCP accept error: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Reads until a whole frame is in, however slowly it arrives, or `deadline`.
fn read_until(deadline: Instant, mut read: impl FnMut() -> io::Result<Frame>) -> io::Result<Frame> {
    loop {
        match read() {
            Err(e) if is_timeout(&e) && Instant::now() < deadline => {}
            result => return result,
        }
    }
}

fn handle_client(hub: &Arc<RemoteMicHub>, mut stream: TcpStream, peer: &str) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(READ_POLL_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

    if !check_version(hub, &mut stream)? {
        let _ = stream.shutdown(Shutdown::Both);
        return Ok(());
    }

    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let (pc, config) = hub.tls_config()?;
    let (channel, mut reader) = SecureChannel::accept(stream, config, deadline)?;
    let result = greet(hub, pc, &channel, &mut reader, deadline, peer);
    channel.shutdown();
    result
}

/// The only unencrypted exchange. Returns whether both sides speak the same
/// version; if not, both apps tell the user which one to update.
fn check_version(hub: &RemoteMicHub, stream: &mut TcpStream) -> io::Result<bool> {
    let mut frames = FrameReader::default();
    let deadline = Instant::now() + VERSION_TIMEOUT;
    let frame = read_until(deadline, || frames.read_frame(stream))?;
    if frame.frame_type != FRAME_HELLO {
        return Err(invalid(format!(
            "expected HELLO, got frame 0x{:02x}",
            frame.frame_type
        )));
    }

    let error = match serde_json::from_slice::<VersionHello>(&frame.payload) {
        Err(e) => {
            debug!("remote_mic: malformed version HELLO: {e}");
            Some(ERROR_INVALID_HELLO)
        }
        Ok(hello) => match hello.version.cmp(&PROTOCOL_VERSION) {
            Ordering::Equal => None,
            Ordering::Less => {
                debug!("remote_mic: '{}' needs an update", hello.device_name);
                hub.report_outdated(OutdatedApp::Phone);
                Some(ERROR_UPDATE_PHONE)
            }
            Ordering::Greater => {
                hub.report_outdated(OutdatedApp::Handy);
                Some(ERROR_UPDATE_HANDY)
            }
        },
    };
    let ack = VersionAck {
        ok: error.is_none(),
        version: PROTOCOL_VERSION,
        error: error.map(str::to_string),
    };
    write_frame(stream, FRAME_HELLO_ACK, &serde_json::to_vec(&ack)?)?;
    Ok(ack.ok)
}

fn refuse(channel: &SecureChannel, error: &str) -> io::Result<()> {
    channel.send_json(
        FRAME_HELLO_ACK,
        &HelloAckPayload {
            ok: false,
            host_name: pc_hostname(),
            error: Some(error.to_string()),
            dictation: None,
        },
    )
}

/// The encrypted `HELLO`, and whatever it asks for.
fn greet(
    hub: &Arc<RemoteMicHub>,
    pc: Fingerprint,
    channel: &Arc<SecureChannel>,
    reader: &mut SecureReader,
    deadline: Instant,
    peer: &str,
) -> io::Result<()> {
    let frame = read_until(deadline, || reader.next_frame())?;
    let hello = match serde_json::from_slice::<HelloPayload>(&frame.payload) {
        Ok(hello) if frame.frame_type == FRAME_HELLO => hello,
        _ => return refuse(channel, ERROR_INVALID_HELLO),
    };
    let device_name = clean_device_name(&hello.device_name);

    match hello.mode {
        HelloMode::Pair => pair(hub, pc, device_name, channel, reader),
        HelloMode::Connect => {
            if hello.sample_rate != EXPECTED_SAMPLE_RATE
                || hello.channels != EXPECTED_CHANNELS
                || hello.format != EXPECTED_FORMAT
            {
                warn!("remote_mic: unsupported audio format from {peer}");
                return refuse(channel, ERROR_UNSUPPORTED_FORMAT);
            }
            let transport = Transport::parse(&hello.transport);
            match hub.open_session(device_name, transport, channel) {
                Ok(session_id) => {
                    info!(
                        "remote_mic: connected session #{session_id} via {} ({peer})",
                        transport.as_str()
                    );
                    let result = run_session(hub, session_id, reader);
                    if hub.close_session(session_id) {
                        info!("remote_mic: disconnected session #{session_id}");
                    }
                    result
                }
                Err(error) => {
                    debug!("remote_mic: refused {peer}: {error}");
                    refuse(channel, error)
                }
            }
        }
    }
}

fn run_session(hub: &RemoteMicHub, session_id: u64, reader: &mut SecureReader) -> io::Result<()> {
    let mut last_rx = Instant::now();
    let mut last_ping = Instant::now();

    while hub.is_session_active(session_id) {
        if last_ping.elapsed() >= PING_INTERVAL {
            hub.send_ping();
            last_ping = Instant::now();
        }
        if last_rx.elapsed() >= DEAD_PEER_TIMEOUT {
            return Err(io::ErrorKind::TimedOut.into());
        }

        let frame = match reader.next_frame() {
            Ok(frame) => frame,
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(e),
        };
        last_rx = Instant::now();
        match frame.frame_type {
            FRAME_AUDIO_PCM => hub.receive_audio(session_id, &frame.payload),
            FRAME_PING => hub.send_pong(frame.payload),
            FRAME_PONG => {} // `last_rx` is what matters.
            FRAME_CONTROL => handle_control(hub, session_id, &frame.payload),
            other => debug!("remote_mic: ignoring unexpected frame 0x{other:02x}"),
        }
    }
    Ok(())
}

fn handle_control(hub: &RemoteMicHub, session_id: u64, payload: &[u8]) {
    let Ok(control) = serde_json::from_slice::<ControlPayload>(payload) else {
        debug!("remote_mic: ignoring malformed CONTROL JSON");
        return;
    };
    debug!("remote_mic: session #{session_id} sent '{}'", control.cmd);

    match (control.cmd.as_str(), control.id) {
        ("mute", _) => hub.set_muted(session_id, true),
        ("unmute", _) => hub.set_muted(session_id, false),
        ("trigger_toggle", _) => hub.trigger(Trigger::Toggle),
        ("trigger_start", _) => hub.trigger(Trigger::Start),
        ("trigger_stop", _) => hub.trigger(Trigger::Stop),
        ("dictation_finish", Some(id)) => hub.finish_dictation(id),
        _ => {}
    }
}

fn parse_nonce(frame: &Frame) -> Option<[u8; 32]> {
    if frame.frame_type != FRAME_PAIR {
        return None;
    }
    match serde_json::from_slice(&frame.payload).ok()? {
        PairMessage::Nonce { value } => from_hex(&value)?.try_into().ok(),
        _ => None,
    }
}

fn pair(
    hub: &Arc<RemoteMicHub>,
    pc: Fingerprint,
    device_name: String,
    channel: &Arc<SecureChannel>,
    reader: &mut SecureReader,
) -> io::Result<()> {
    let Some(attempt) = hub.claim_pairing(&device_name) else {
        return refuse(channel, ERROR_NOT_PAIRING);
    };

    // Up to here the phone can come back without using up the attempt.
    let exchange = exchange_nonces(pc, channel, reader);
    let (pc_nonce, phone_nonce) = match exchange {
        Ok(nonces) => nonces,
        Err(e) => {
            hub.release_pairing(attempt);
            return Err(e);
        }
    };

    // From here on any failure ends it: a second try would be a second guess.
    let reveal = PairMessage::Nonce {
        value: to_hex(&pc_nonce),
    };
    if let Err(e) = channel.send_json(FRAME_PAIR, &reveal) {
        hub.fail_pairing(attempt, PairingFailure::ConnectionLost);
        return Err(e);
    }
    let phone = Partner {
        name: device_name,
        fingerprint: channel.peer(),
    };
    let code = pairing::code(pc, phone.fingerprint, &pc_nonce, &phone_nonce);
    if !hub.compare_codes(attempt, phone, code, channel) {
        return channel.send_json(FRAME_PAIR, &PairMessage::Cancel);
    }

    while hub.is_pairing(attempt) {
        let frame = match reader.next_frame() {
            Ok(frame) => frame,
            Err(e) if is_timeout(&e) => continue,
            Err(e) => {
                hub.fail_pairing(attempt, PairingFailure::ConnectionLost);
                return Err(e);
            }
        };
        if frame.frame_type != FRAME_PAIR {
            continue;
        }
        match serde_json::from_slice::<PairMessage>(&frame.payload) {
            Ok(PairMessage::Confirm) => hub.phone_confirmed(attempt),
            Ok(PairMessage::Cancel) => hub.fail_pairing(attempt, PairingFailure::CancelledOnPhone),
            _ => debug!("remote_mic: ignoring unexpected PAIR frame"),
        }
    }
    Ok(())
}

/// Returns this PC's and the phone's number. Only the commitment has been sent.
fn exchange_nonces(
    pc: Fingerprint,
    channel: &SecureChannel,
    reader: &mut SecureReader,
) -> io::Result<([u8; 32], [u8; 32])> {
    channel.send_json(
        FRAME_HELLO_ACK,
        &HelloAckPayload {
            ok: true,
            host_name: pc_hostname(),
            error: None,
            dictation: None,
        },
    )?;
    let pc_nonce = random_bytes()?;
    let commitment = pairing::commitment(&pc_nonce, pc, channel.peer());
    channel.send_json(
        FRAME_PAIR,
        &PairMessage::Commit {
            value: to_hex(&commitment),
        },
    )?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let frame = read_until(deadline, || reader.next_frame())?;
    let phone_nonce = parse_nonce(&frame).ok_or_else(|| invalid("expected the phone's nonce"))?;
    Ok((pc_nonce, phone_nonce))
}
