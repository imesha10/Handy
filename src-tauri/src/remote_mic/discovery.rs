use super::protocol::{pc_hostname, DiscoveryOffer, DiscoveryRequest, DISCOVERY_MAGIC};
use super::RemoteMicHub;
use log::{debug, info, warn};
use std::net::UdpSocket;
use std::sync::Arc;
use std::thread;

/// Spawns the UDP LAN discovery responder thread listening on `0.0.0.0:<udp_port>`.
pub fn spawn(hub: Arc<RemoteMicHub>) {
    let udp_port = hub.config.udp_port;
    let tcp_port = hub.config.tcp_port;
    let auth_required = !hub.config.pin.is_empty();

    let result = thread::Builder::new()
        .name("remote-mic-udp".to_string())
        .spawn(move || {
            let socket = match UdpSocket::bind(("0.0.0.0", udp_port)) {
                Ok(s) => s,
                Err(e) => {
                    warn!("remote_mic: failed to bind UDP discovery on 0.0.0.0:{udp_port}: {e}");
                    return;
                }
            };
            info!("remote_mic: UDP discovery listening on 0.0.0.0:{udp_port}");

            let mut buf = [0u8; 2048];
            loop {
                let (len, src) = match socket.recv_from(&mut buf) {
                    Ok(pair) => pair,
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
                    tcp_port,
                    host_name: pc_hostname(),
                    auth_required,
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
            }
        });

    if let Err(e) = result {
        warn!("remote_mic: failed to spawn UDP discovery thread: {e}");
    }
}
