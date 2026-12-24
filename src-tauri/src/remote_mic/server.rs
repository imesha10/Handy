use super::protocol::{
    pc_hostname, read_frame, write_frame, ControlPayload, HelloAckPayload, HelloPayload,
    EXPECTED_CHANNELS, EXPECTED_FORMAT, EXPECTED_SAMPLE_RATE, FRAME_AUDIO_PCM, FRAME_CONTROL,
    FRAME_HELLO, FRAME_HELLO_ACK, FRAME_PING, FRAME_PONG, PROTOCOL_VERSION,
};
use super::{RemoteMicHub, Transport};
use crate::settings::ShortcutActivation;
use crate::TranscriptionCoordinator;
use log::{debug, info, warn};
use std::io::ErrorKind;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::Manager;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const READ_POLL_TIMEOUT: Duration = Duration::from_millis(250);
const PING_INTERVAL: Duration = Duration::from_millis(1_000);
const DEAD_PEER_TIMEOUT: Duration = Duration::from_millis(3_500);

/// Spawns the TCP listener accepting phone audio and control streams on
/// `0.0.0.0:<tcp_port>`.
pub fn spawn(hub: Arc<RemoteMicHub>) {
    let tcp_port = hub.config.tcp_port;
    let result = thread::Builder::new()
        .name("remote-mic-tcp".to_string())
        .spawn(move || {
            let listener = match TcpListener::bind(("0.0.0.0", tcp_port)) {
                Ok(l) => l,
                Err(e) => {
                    warn!("remote_mic: failed to bind TCP listener on 0.0.0.0:{tcp_port}: {e}");
                    return;
                }
            };
            info!("remote_mic: TCP audio server listening on 0.0.0.0:{tcp_port}");

            for incoming in listener.incoming() {
                match incoming {
                    Ok(stream) => {
                        let hub_clone = Arc::clone(&hub);
                        let spawn_res = thread::Builder::new()
                            .name("remote-mic-client".to_string())
                            .spawn(move || handle_client(hub_clone, stream));
                        if let Err(e) = spawn_res {
                            warn!("remote_mic: failed to spawn client thread: {e}");
                        }
                    }
                    Err(e) => {
                        warn!("remote_mic: TCP accept error: {e}");
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });

    if let Err(e) = result {
        warn!("remote_mic: failed to spawn TCP listener thread: {e}");
    }
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn send_hello_ack(stream: &mut TcpStream, ok: bool, error: Option<&str>) {
    let ack = HelloAckPayload {
        ok,
        host_name: pc_hostname(),
        error: error.map(ToString::to_string),
    };
    if let Ok(bytes) = serde_json::to_vec(&ack) {
        let _ = write_frame(stream, FRAME_HELLO_ACK, &bytes);
    }
}

fn handle_client(hub: Arc<RemoteMicHub>, mut stream: TcpStream) {
    let peer_addr = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    if let Err(e) = stream.set_nodelay(true) {
        debug!("remote_mic: failed to enable TCP_NODELAY for {peer_addr}: {e}");
    }
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    // 1. Handshake: expect HELLO frame first.
    let hello_frame = match read_frame(&mut stream) {
        Ok(f) => f,
        Err(e) => {
            debug!("remote_mic: handshake read failed from {peer_addr}: {e}");
            return;
        }
    };
    if hello_frame.frame_type != FRAME_HELLO {
        debug!(
            "remote_mic: expected HELLO (0x01) from {peer_addr}, got 0x{:02x}",
            hello_frame.frame_type
        );
        return;
    }

    let hello = match serde_json::from_slice::<HelloPayload>(&hello_frame.payload) {
        Ok(h) => h,
        Err(e) => {
            debug!("remote_mic: malformed HELLO JSON from {peer_addr}: {e}");
            send_hello_ack(&mut stream, false, Some("invalid_hello"));
            return;
        }
    };

    if hello.version != PROTOCOL_VERSION
        || hello.sample_rate != EXPECTED_SAMPLE_RATE
        || hello.channels != EXPECTED_CHANNELS
        || hello.format != EXPECTED_FORMAT
    {
        warn!(
            "remote_mic: unsupported audio/protocol parameters from {peer_addr}: {:?}",
            hello
        );
        send_hello_ack(&mut stream, false, Some("unsupported_format"));
        return;
    }

    if !hub.config.pin.is_empty() && hello.pin != hub.config.pin {
        warn!("remote_mic: rejecting {peer_addr} due to invalid PIN");
        send_hello_ack(&mut stream, false, Some("invalid_pin"));
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    let transport = Transport::parse(&hello.transport);
    let device_name = if hello.device_name.trim().is_empty() {
        "Android Phone".to_string()
    } else {
        hello.device_name.trim().to_string()
    };

    send_hello_ack(&mut stream, true, None);

    let write_stream = match stream.try_clone() {
        Ok(cloned) => Arc::new(Mutex::new(cloned)),
        Err(e) => {
            warn!("remote_mic: failed to clone TCP stream for {peer_addr}: {e}");
            return;
        }
    };

    let session_id = hub.promote_session(device_name.clone(), transport, Arc::clone(&write_stream));
    info!(
        "remote_mic: connected session #{session_id} '{}' via {} ({peer_addr})",
        device_name,
        transport.as_str()
    );

    let _ = stream.set_read_timeout(Some(READ_POLL_TIMEOUT));

    let mut last_rx = Instant::now();
    let mut last_ping = Instant::now();

    loop {
        if !hub.is_session_active(session_id) {
            debug!("remote_mic: session #{session_id} superseded by newer connection");
            break;
        }

        if last_ping.elapsed() >= PING_INTERVAL {
            let ts = current_epoch_ms().to_be_bytes();
            let send_err = {
                let mut writer = write_stream
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                write_frame(&mut *writer, FRAME_PING, &ts).err()
            };
            if let Some(e) = send_err {
                debug!("remote_mic: session #{session_id} ping write failed: {e}");
                break;
            }
            last_ping = Instant::now();
        }

        if last_rx.elapsed() >= DEAD_PEER_TIMEOUT {
            warn!(
                "remote_mic: session #{session_id} '{}' timed out after {:?}",
                device_name,
                last_rx.elapsed()
            );
            break;
        }

        match read_frame(&mut stream) {
            Ok(frame) => {
                last_rx = Instant::now();
                match frame.frame_type {
                    FRAME_AUDIO_PCM => {
                        if hub.should_accept_audio(session_id) {
                            hub.audio_buffer.push_pcm_i16le(&frame.payload);
                        }
                    }
                    FRAME_PING => {
                        let send_err = {
                            let mut writer = write_stream
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            write_frame(&mut *writer, FRAME_PONG, &frame.payload).err()
                        };
                        if let Some(e) = send_err {
                            debug!("remote_mic: session #{session_id} pong write failed: {e}");
                            break;
                        }
                    }
                    FRAME_PONG => {
                        // `last_rx` already refreshed above.
                    }
                    FRAME_CONTROL => {
                        handle_control(&hub, session_id, &frame.payload);
                    }
                    other => {
                        debug!(
                            "remote_mic: session #{session_id} ignoring unexpected frame 0x{other:02x}"
                        );
                    }
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => {
                debug!(
                    "remote_mic: session #{session_id} '{}' closed ({e})",
                    device_name
                );
                break;
            }
        }
    }

    let _ = stream.shutdown(Shutdown::Both);
    let was_current = hub.clear_session_if_current(session_id);
    if was_current {
        info!(
            "remote_mic: disconnected session #{session_id} '{}' ({})",
            device_name,
            transport.as_str()
        );
    }
}

fn handle_control(hub: &RemoteMicHub, session_id: u64, payload: &[u8]) {
    let Ok(ctrl) = serde_json::from_slice::<ControlPayload>(payload) else {
        debug!("remote_mic: ignoring malformed CONTROL JSON");
        return;
    };

    match ctrl.cmd.as_str() {
        "mute" => {
            debug!("remote_mic: session #{session_id} muted");
            hub.set_muted(session_id, true);
        }
        "unmute" => {
            debug!("remote_mic: session #{session_id} unmuted");
            hub.set_muted(session_id, false);
        }
        "trigger_toggle" => {
            debug!("remote_mic: session #{session_id} requested trigger_toggle");
            if !hub.audio_buffer.is_burst_mode() {
                hub.audio_buffer.arm_recording_burst();
            }
            crate::signal_handle::send_transcription_input(
                &hub.app_handle,
                "transcribe",
                "RemotePhoneMic",
            );
        }
        "trigger_start" => {
            debug!("remote_mic: session #{session_id} requested trigger_start");
            hub.audio_buffer.arm_recording_burst();
            if let Some(coordinator) = hub.app_handle.try_state::<TranscriptionCoordinator>() {
                coordinator.send_input(
                    "transcribe",
                    "RemotePhoneMic",
                    true,
                    ShortcutActivation::PushToTalk,
                    Duration::ZERO,
                );
            } else {
                warn!("remote_mic: TranscriptionCoordinator not initialized for trigger_start");
            }
        }
        "trigger_stop" => {
            debug!("remote_mic: session #{session_id} requested trigger_stop");
            if let Some(coordinator) = hub.app_handle.try_state::<TranscriptionCoordinator>() {
                coordinator.send_input(
                    "transcribe",
                    "RemotePhoneMic",
                    false,
                    ShortcutActivation::PushToTalk,
                    Duration::ZERO,
                );
            } else {
                warn!("remote_mic: TranscriptionCoordinator not initialized for trigger_stop");
            }
        }
        other => {
            debug!("remote_mic: ignoring unknown control command '{other}'");
        }
    }
}
