//! Answers phones that ask on the local network where this PC is.

use super::hub::RemoteMicHub;
use super::protocol::{
    is_timeout, pc_hostname, DiscoveryOffer, DiscoveryRequest, DISCOVERY_MAGIC, PROTOCOL_VERSION,
};
use log::{debug, info, warn};
use std::net::{IpAddr, UdpSocket};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// How often to check whether a phone has stopped asking.
const TICK: Duration = Duration::from_secs(1);

/// Spawns the UDP LAN discovery responder thread listening on `0.0.0.0:<udp_port>`.
pub fn spawn(hub: Arc<RemoteMicHub>) {
    let udp_port = hub.config.udp_port;
    let result = thread::Builder::new()
        .name("remote-mic-udp".to_string())
        .spawn(move || match UdpSocket::bind(("0.0.0.0", udp_port)) {
            Ok(socket) => {
                info!("remote_mic: UDP discovery listening on 0.0.0.0:{udp_port}");
                serve(&hub, &socket);
            }
            Err(e) => {
                warn!("remote_mic: failed to bind UDP discovery on 0.0.0.0:{udp_port}: {e}");
            }
        });

    if let Err(e) = result {
        warn!("remote_mic: failed to spawn UDP discovery thread: {e}");
    }
}

/// Answers searches that arrive at `socket` forever.
pub fn serve(hub: &RemoteMicHub, socket: &UdpSocket) {
    if let Err(e) = socket.set_read_timeout(Some(TICK)) {
        warn!("remote_mic: UDP discovery can't use a timeout: {e}");
    }
    let mut buf = [0u8; 2048];
    loop {
        let received = socket.recv_from(&mut buf);
        hub.forget_silent_phones(Instant::now());
        let (len, src) = match received {
            Ok(pair) => pair,
            Err(e) if is_timeout(&e) => continue,
            Err(e) => {
                warn!("remote_mic: UDP recv_from error: {e}");
                continue;
            }
        };

        let Ok(req) = serde_json::from_slice::<DiscoveryRequest>(&buf[..len]) else {
            continue;
        };
        if req.magic != DISCOVERY_MAGIC || req.msg_type != "discover" {
            continue;
        }

        let offer = DiscoveryOffer {
            magic: DISCOVERY_MAGIC.to_string(),
            msg_type: "offer".to_string(),
            version: PROTOCOL_VERSION,
            tcp_port: hub.config.tcp_port,
            host_name: pc_hostname(),
        };

        match serde_json::to_vec(&offer) {
            Ok(bytes) => {
                if let Err(e) = socket.send_to(&bytes, src) {
                    debug!("remote_mic: failed to reply UDP offer to {src}: {e}");
                } else {
                    debug!("remote_mic: sent UDP discovery offer to {src}");
                }
            }
            Err(e) => {
                warn!("remote_mic: failed to serialize UDP offer: {e}");
            }
        }

        if hub.phone_searched(src.ip(), Instant::now()) {
            // On its own thread: looking the phone up can take seconds.
            let spawned = thread::Builder::new()
                .name("remote-mic-lookup".to_string())
                .spawn(move || report_unreachable(src.ip()));
            if let Err(e) = spawned {
                warn!("remote_mic: failed to spawn lookup thread: {e}");
            }
        }
    }
}

fn report_unreachable(phone: IpAddr) {
    let lookup = match hardware_address(phone) {
        Some(true) => {
            "this PC can look it up on the network, so the phone or the router loses them"
        }
        Some(false) => "it doesn't answer when this PC looks it up on the network either",
        None => "couldn't check further",
    };
    warn!("remote_mic: {phone} keeps searching, but doesn't hear Handy's answers ({lookup})");
}

/// Whether the network still tells this PC where to send data for `phone`.
#[cfg(target_os = "windows")]
fn hardware_address(phone: IpAddr) -> Option<bool> {
    use windows::Win32::NetworkManagement::IpHelper::SendARP;

    let IpAddr::V4(ip) = phone else { return None };
    let mut address = [0u8; 8];
    let mut len = address.len() as u32;
    // SAFETY: both pointers are valid for the whole call, and `len` is the
    // size of the buffer that `address` points to.
    let error = unsafe {
        SendARP(
            u32::from_ne_bytes(ip.octets()),
            0,
            address.as_mut_ptr().cast(),
            &mut len,
        )
    };
    Some(error == 0)
}

#[cfg(not(target_os = "windows"))]
fn hardware_address(_phone: IpAddr) -> Option<bool> {
    None
}
