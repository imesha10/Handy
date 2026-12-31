//! Runs the real server against a phone made of a plain TLS client.

use super::audio_buffer::SAMPLE_RATE_48K;
use super::discovery;
use super::hub::{
    Host, OutdatedApp, PairingFailure, PairingStatus, RemoteMicConfig, RemoteMicHub, Transport,
    Trigger, PAIRING_WINDOW,
};
use super::pairing;
use super::protocol::*;
use super::secure::{from_hex, random_bytes, to_hex, Fingerprint, Identity};
use super::server;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct TestHost(Arc<Mutex<Vec<Trigger>>>);

impl Host for TestHost {
    fn trigger(&self, trigger: Trigger) {
        self.0.lock().unwrap().push(trigger);
    }
    fn status_changed(&self, hub: &RemoteMicHub) {
        // Would deadlock if the hub called this with its lock held.
        hub.status();
    }
}

struct Pc {
    hub: Arc<RemoteMicHub>,
    host: TestHost,
    address: SocketAddr,
    _dir: tempfile::TempDir,
}

impl Pc {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let host = TestHost::default();
        let hub = RemoteMicHub::new(
            RemoteMicConfig::default(),
            dir.path().join("pairing.json"),
            Box::new(host.clone()),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let serving = Arc::clone(&hub);
        thread::spawn(move || server::serve(&serving, &listener));
        Self {
            hub,
            host,
            address,
            _dir: dir,
        }
    }

    fn fingerprint(&self) -> Fingerprint {
        self.hub.tls_config().unwrap().0
    }

    fn pairing(&self) -> PairingStatus {
        self.hub.status().pairing
    }

    fn triggers(&self) -> Vec<Trigger> {
        self.host.0.lock().unwrap().clone()
    }

    /// Pairs `phone` and returns once Handy has saved it.
    fn pair(&self, phone: &Identity) {
        self.hub.start_pairing(PAIRING_WINDOW).unwrap();
        let (mut connection, _) = Connection::exchange_codes(self, phone);
        connection.send(FRAME_PAIR, &json!({"step": "confirm"}));
        self.hub.confirm_pairing();
        assert_eq!(connection.receive(FRAME_PAIR), json!({"step": "confirm"}));
        connection.wait_until_closed();
        assert!(self.hub.status().phone_name.is_some());
    }
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Accepts every certificate; the tests look at it themselves.
#[derive(Debug)]
struct AnyServer;

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        unreachable!("TLS 1.3 only")
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}

fn client_config(phone: Option<&Identity>) -> Arc<ClientConfig> {
    let builder =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyServer));
    Arc::new(match phone {
        Some(phone) => builder
            .with_client_auth_cert(
                vec![CertificateDer::from(phone.certificate_der.clone())],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(phone.private_key_der.clone())),
            )
            .unwrap(),
        None => builder.with_no_client_auth(),
    })
}

/// Sends the unencrypted version check and returns the answer.
fn check_version(stream: &mut TcpStream, hello: &Value) -> Value {
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    write_frame(stream, FRAME_HELLO, hello.to_string().as_bytes()).unwrap();
    let ack = FrameReader::default().read_frame(stream).unwrap();
    assert_eq!(ack.frame_type, FRAME_HELLO_ACK);
    serde_json::from_slice(&ack.payload).unwrap()
}

/// The phone's end of an encrypted connection.
struct Connection {
    socket: TcpStream,
    tls: ClientConnection,
    frames: FrameReader,
}

impl Connection {
    fn open(pc: &Pc, phone: Option<&Identity>) -> Self {
        let mut socket = TcpStream::connect(pc.address).unwrap();
        let ack = check_version(&mut socket, &json!({"version": 2}));
        assert_eq!(ack, json!({"ok": true, "version": 2, "error": null}));
        let name = ServerName::try_from("handy-phone-mic").unwrap();
        Self {
            socket,
            tls: ClientConnection::new(client_config(phone), name).unwrap(),
            frames: FrameReader::default(),
        }
    }

    /// Opens a connection and says `HELLO`. Returns the answer.
    fn hello(pc: &Pc, phone: &Identity, mode: &str) -> (Self, Value) {
        let mut connection = Self::open(pc, Some(phone));
        connection.send(
            FRAME_HELLO,
            &json!({
                "mode": mode,
                "device_name": "Galaxy S23",
                "transport": "wifi",
                "sample_rate": 48000,
                "channels": 1,
                "format": "i16le"
            }),
        );
        let ack = connection.receive(FRAME_HELLO_ACK);
        (connection, ack)
    }

    fn connect(pc: &Pc, phone: &Identity) -> Self {
        let (connection, ack) = Self::hello(pc, phone, "connect");
        assert_eq!(ack["ok"], true, "{ack}");
        connection
    }

    /// Does the phone's part up to the point where both show a code, and
    /// checks that it's the same one.
    fn exchange_codes(pc: &Pc, phone: &Identity) -> (Self, String) {
        let deadline = Instant::now() + PATIENCE;
        let mut connection = loop {
            let (connection, ack) = Self::hello(pc, phone, "pair");
            if ack["ok"] == true {
                break connection;
            }
            assert!(Instant::now() < deadline, "{ack}");
        };
        let commitment = connection.receive(FRAME_PAIR)["value"].clone();
        let phone_nonce = random_bytes().unwrap();
        connection.send(
            FRAME_PAIR,
            &json!({"step": "nonce", "value": to_hex(&phone_nonce)}),
        );
        let reveal = connection.receive(FRAME_PAIR);
        let pc_nonce: [u8; 32] = from_hex(reveal["value"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();

        let certificate = connection.tls.peer_certificates().unwrap()[0].clone();
        let pc_seen = Fingerprint::of(&certificate);
        assert_eq!(pc_seen, pc.fingerprint());
        let expected = pairing::commitment(&pc_nonce, pc_seen, phone.fingerprint());
        assert_eq!(commitment, to_hex(&expected));

        let code = pairing::code(pc_seen, phone.fingerprint(), &pc_nonce, &phone_nonce);
        wait_for("the code", || {
            pc.pairing()
                == PairingStatus::Comparing {
                    phone_name: "Galaxy S23".to_string(),
                    code: code.clone(),
                    confirmed: false,
                }
        });
        (connection, code)
    }

    fn send_bytes(&mut self, frame_type: u8, payload: &[u8]) {
        let mut stream = rustls::Stream::new(&mut self.tls, &mut self.socket);
        stream
            .write_all(&encode_frame(frame_type, payload).unwrap())
            .unwrap();
        stream.flush().unwrap();
    }

    fn send(&mut self, frame_type: u8, payload: &Value) {
        self.send_bytes(frame_type, payload.to_string().as_bytes());
    }

    fn next_frame(&mut self) -> std::io::Result<Frame> {
        let mut stream = rustls::Stream::new(&mut self.tls, &mut self.socket);
        self.frames.read_frame(&mut stream)
    }

    /// Returns the next message of this type, skipping pings.
    fn receive(&mut self, frame_type: u8) -> Value {
        loop {
            let frame = self.next_frame().unwrap();
            if frame.frame_type == FRAME_PING {
                continue;
            }
            assert_eq!(frame.frame_type, frame_type);
            return serde_json::from_slice(&frame.payload).unwrap();
        }
    }

    fn wait_until_closed(&mut self) {
        while let Ok(frame) = self.next_frame() {
            assert_eq!(frame.frame_type, FRAME_PING, "expected the PC to hang up");
        }
    }
}

fn phone() -> Identity {
    Identity::generate().unwrap()
}

#[test]
fn pairs_once_and_then_connects() {
    let pc = Pc::new();
    let phone = phone();
    pc.pair(&phone);
    assert_eq!(pc.pairing(), PairingStatus::Idle);
    assert_eq!(pc.hub.status().connected_via, None);

    let mut connection = Connection::connect(&pc, &phone);
    let status = pc.hub.status();
    assert_eq!(status.phone_name.as_deref(), Some("Galaxy S23"));
    assert_eq!(status.connected_via, Some(Transport::Wifi));

    connection.send(FRAME_CONTROL, &json!({"cmd": "trigger_start"}));
    wait_for("the trigger", || pc.triggers() == [Trigger::Start]);
}

#[test]
fn an_unpaired_phone_is_refused() {
    let pc = Pc::new();
    let (mut connection, ack) = Connection::hello(&pc, &phone(), "connect");
    assert_eq!(
        (&ack["ok"], &ack["error"]),
        (&json!(false), &json!("not_paired"))
    );
    connection.wait_until_closed();
    assert_eq!(pc.hub.status().phone_name, None);

    // Being paired with one phone doesn't let another in.
    pc.pair(&phone());
    let (_, ack) = Connection::hello(&pc, &phone(), "connect");
    assert_eq!(ack["error"], "not_paired");
    assert_eq!(pc.hub.status().connected_via, None);
}

#[test]
fn a_connection_without_a_certificate_is_refused() {
    let pc = Pc::new();
    pc.pair(&phone());
    let mut connection = Connection::open(&pc, None);
    let mut stream = rustls::Stream::new(&mut connection.tls, &mut connection.socket);
    let _ = stream.write_all(&encode_frame(FRAME_HELLO, b"{}").unwrap());
    assert!(stream.read(&mut [0u8; 1]).is_err());
}

#[test]
fn a_phone_that_stays_unencrypted_is_ignored() {
    let pc = Pc::new();
    pc.hub.recording_started(Instant::now());
    let mut stream = TcpStream::connect(pc.address).unwrap();
    assert_eq!(
        check_version(&mut stream, &json!({"version": 2}))["ok"],
        true
    );
    let _ = write_frame(&mut stream, FRAME_AUDIO_PCM, &[1u8; 1920]);
    let _ = write_frame(&mut stream, FRAME_CONTROL, br#"{"cmd":"trigger_start"}"#);
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest);
    assert_eq!(pc.hub.audio_buffer.buffered(), 0);
    assert!(pc.triggers().is_empty());
}

#[test]
fn says_which_app_needs_updating() {
    let pc = Pc::new();
    let old = json!({
        "version": 1, "device_name": "Galaxy S23", "transport": "usb",
        "sample_rate": 48000, "channels": 1, "format": "i16le", "pin": ""
    });
    let ack = check_version(&mut TcpStream::connect(pc.address).unwrap(), &old);
    assert_eq!(
        ack,
        json!({"ok": false, "version": 2, "error": "update_phone"})
    );
    assert_eq!(pc.hub.status().outdated_app, Some(OutdatedApp::Phone));

    let newer = json!({"version": 3});
    let ack = check_version(&mut TcpStream::connect(pc.address).unwrap(), &newer);
    assert_eq!(
        ack,
        json!({"ok": false, "version": 2, "error": "update_handy"})
    );
    assert_eq!(pc.hub.status().outdated_app, Some(OutdatedApp::Handy));

    // Gone once the updated phone is there.
    pc.pair(&phone());
    assert_eq!(pc.hub.status().outdated_app, None);
}

#[test]
fn pairing_only_works_after_clicking_pair() {
    let pc = Pc::new();
    let phone = phone();
    let (_, ack) = Connection::hello(&pc, &phone, "pair");
    assert_eq!(ack["error"], "not_pairing");

    pc.hub.start_pairing(PAIRING_WINDOW).unwrap();
    assert_eq!(pc.pairing(), PairingStatus::Waiting);
    pc.hub.cancel_pairing();
    let (_, ack) = Connection::hello(&pc, &phone, "pair");
    assert_eq!(ack["error"], "not_pairing");

    pc.hub.start_pairing(Duration::ZERO).unwrap();
    wait_for("the window to close", || {
        pc.pairing()
            == PairingStatus::Failed {
                reason: PairingFailure::TimedOut,
            }
    });
    let (_, ack) = Connection::hello(&pc, &phone, "pair");
    assert_eq!(ack["error"], "not_pairing");
}

#[test]
fn says_when_a_phone_waits_for_a_click_on_pair() {
    let pc = Pc::new();
    let phone = phone();
    assert_eq!(pc.hub.status().pair_request, None);
    let (_, ack) = Connection::hello(&pc, &phone, "pair");
    assert_eq!(ack["error"], "not_pairing");
    assert_eq!(pc.hub.status().pair_request.as_deref(), Some("Galaxy S23"));

    // The click that was missing. The phone comes back by itself.
    pc.pair(&phone);
    assert_eq!(pc.hub.status().pair_request, None);

    // While the paired phone is connected, it's someone else who asks.
    let connection = Connection::connect(&pc, &phone);
    Connection::hello(&pc, &self::phone(), "pair");
    assert_eq!(pc.hub.status().pair_request, None);
    drop(connection);
    wait_for("the disconnect", || pc.hub.status().connected_via.is_none());
    assert!(pc.hub.status().pair_request.is_some());
    pc.hub
        .forget_silent_phones(Instant::now() + Duration::from_secs(60));
    assert_eq!(pc.hub.status().pair_request, None);
}

#[test]
fn says_when_a_phone_does_not_hear_the_answers() {
    let pc = Pc::new();
    let phone = phone();
    let start = Instant::now();
    let address = pc.address.ip();
    assert!(!pc.hub.phone_searched(address, start));
    assert!(!pc.hub.status().phone_unreachable);
    assert!(pc
        .hub
        .phone_searched(address, start + Duration::from_secs(8)));
    assert!(pc.hub.status().phone_unreachable);

    // Any connection shows that it hears them after all.
    let (_, ack) = Connection::hello(&pc, &phone, "connect");
    assert_eq!(ack["error"], "not_paired");
    assert!(!pc.hub.status().phone_unreachable);
}

#[test]
fn answers_a_phone_that_searches_for_the_pc() {
    let pc = Pc::new();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let hub = Arc::clone(&pc.hub);
    thread::spawn(move || discovery::serve(&hub, &socket));

    let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
    phone.set_read_timeout(Some(PATIENCE)).unwrap();
    phone.send_to(b"something else", address).unwrap();
    let question = json!({"magic": DISCOVERY_MAGIC, "type": "discover"}).to_string();
    phone.send_to(question.as_bytes(), address).unwrap();
    let mut answer = [0; 2048];
    let len = phone.recv(&mut answer).unwrap();
    let offer: Value = serde_json::from_slice(&answer[..len]).unwrap();
    assert_eq!(offer["type"], "offer");
    assert_eq!(offer["version"], 2);
    assert_eq!(offer["tcp_port"], DEFAULT_TCP_PORT);
}

#[test]
fn neither_side_alone_can_complete_the_pairing() {
    let pc = Pc::new();
    let phone = phone();

    pc.hub.start_pairing(PAIRING_WINDOW).unwrap();
    let (mut connection, _) = Connection::exchange_codes(&pc, &phone);
    connection.send(FRAME_PAIR, &json!({"step": "confirm"}));
    connection.send(FRAME_PAIR, &json!({"step": "confirm"}));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(pc.hub.status().phone_name, None);
    pc.hub.cancel_pairing();
    assert_eq!(connection.receive(FRAME_PAIR), json!({"step": "cancel"}));

    pc.hub.start_pairing(PAIRING_WINDOW).unwrap();
    let (connection, _) = Connection::exchange_codes(&pc, &phone);
    pc.hub.confirm_pairing();
    drop(connection);
    wait_for("the failure", || {
        pc.pairing()
            == PairingStatus::Failed {
                reason: PairingFailure::ConnectionLost,
            }
    });
    assert_eq!(pc.hub.status().phone_name, None);
}

#[test]
fn the_phone_always_hears_about_a_cancel() {
    let pc = Pc::new();
    let phone = phone();
    for _ in 0..50 {
        pc.hub.start_pairing(PAIRING_WINDOW).unwrap();
        let (mut connection, _) = Connection::exchange_codes(&pc, &phone);
        wait_for("the code", || {
            matches!(pc.pairing(), PairingStatus::Comparing { .. })
        });
        // Wakes the connection's thread, which closes it if the attempt is over.
        connection.send(FRAME_PAIR, &json!({"step": "confirm"}));
        pc.hub.cancel_pairing();
        assert_eq!(connection.receive(FRAME_PAIR), json!({"step": "cancel"}));
        connection.wait_until_closed();
        assert_eq!(pc.pairing(), PairingStatus::Idle);
    }
    assert_eq!(pc.hub.status().phone_name, None);
}

#[test]
fn a_failed_attempt_needs_a_new_click() {
    let pc = Pc::new();
    let phone = phone();
    pc.hub.start_pairing(PAIRING_WINDOW).unwrap();

    // Going away before the numbers are out costs nothing.
    let (connection, ack) = Connection::hello(&pc, &phone, "pair");
    assert_eq!(ack["ok"], true);
    let (_, ack) = Connection::hello(&pc, &phone, "pair");
    assert_eq!(ack["error"], "not_pairing", "only one phone at a time");
    drop(connection);

    // Seeing them and backing out does.
    let mut connection = Connection::exchange_codes(&pc, &phone).0;
    connection.send(FRAME_PAIR, &json!({"step": "cancel"}));
    wait_for("the failure", || {
        pc.pairing()
            == PairingStatus::Failed {
                reason: PairingFailure::CancelledOnPhone,
            }
    });
    let (_, ack) = Connection::hello(&pc, &phone, "pair");
    assert_eq!(ack["error"], "not_pairing");
}

#[test]
fn a_new_phone_replaces_the_old_one() {
    let pc = Pc::new();
    let (old, new) = (phone(), phone());
    pc.pair(&old);
    let mut connection = Connection::connect(&pc, &old);
    pc.pair(&new);
    connection.wait_until_closed();
    let (_, ack) = Connection::hello(&pc, &old, "connect");
    assert_eq!(ack["error"], "not_paired");
    Connection::connect(&pc, &new);
}

#[test]
fn unpairing_disconnects_the_phone_for_good() {
    let pc = Pc::new();
    let phone = phone();
    pc.pair(&phone);
    let mut connection = Connection::connect(&pc, &phone);
    pc.hub.unpair().unwrap();
    connection.wait_until_closed();
    let (_, ack) = Connection::hello(&pc, &phone, "connect");
    assert_eq!(ack["error"], "not_paired");
    assert_eq!(pc.hub.status().phone_name, None);
}

#[test]
fn tells_the_phone_when_a_dictation_starts_and_stops() {
    let pc = Pc::new();
    let phone = phone();
    pc.pair(&phone);
    let mut connection = Connection::connect(&pc, &phone);

    let pressed_at = Instant::now() - Duration::from_millis(300);
    pc.hub.recording_started(pressed_at);
    let start = connection.receive(FRAME_CONTROL);
    assert_eq!(start["cmd"], "dictation_start");
    let age = start["age_ms"].as_u64().unwrap();
    assert!((300..2_000).contains(&age), "{start}");
    pc.hub.recording_stopped();
    assert_eq!(
        connection.receive(FRAME_CONTROL),
        json!({"cmd": "dictation_stop", "id": start["id"]})
    );

    // Every dictation has its own id, also after a reconnect.
    pc.hub.recording_started(Instant::now());
    let second = connection.receive(FRAME_CONTROL);
    assert!(second["id"].as_u64() > start["id"].as_u64());
    drop(connection);
    let (mut connection, ack) = Connection::hello(&pc, &phone, "connect");
    assert_eq!(ack["dictation"]["id"], second["id"]);

    // The phone's button can end it, but only this one and only once.
    for id in [&start["id"], &second["id"], &second["id"]] {
        connection.send(FRAME_CONTROL, &json!({"cmd": "dictation_finish", "id": id}));
    }
    connection.send(FRAME_CONTROL, &json!({"cmd": "trigger_stop"}));
    wait_for("the triggers", || pc.triggers().contains(&Trigger::Stop));
    assert_eq!(pc.triggers(), [Trigger::Finish, Trigger::Stop]);
    pc.hub.recording_stopped();
    assert_eq!(connection.receive(FRAME_CONTROL)["cmd"], "dictation_stop");

    let (_, ack) = Connection::hello(&pc, &phone, "connect");
    assert_eq!(ack["dictation"], Value::Null);
}

#[test]
fn only_takes_audio_during_a_dictation() {
    let pc = Pc::new();
    let phone = phone();
    pc.pair(&phone);
    let mut connection = Connection::connect(&pc, &phone);
    let marker = |connection: &mut Connection, count: usize| {
        connection.send(FRAME_CONTROL, &json!({"cmd": "trigger_stop"}));
        wait_for("the marker", || pc.triggers().len() == count);
    };

    connection.send_bytes(FRAME_AUDIO_PCM, &[1u8; 1920]);
    marker(&mut connection, 1);
    assert_eq!(pc.hub.audio_buffer.buffered(), 0);

    pc.hub.recording_started(Instant::now());
    connection.send_bytes(FRAME_AUDIO_PCM, &[1u8; 1920]);
    marker(&mut connection, 2);
    assert_eq!(pc.hub.audio_buffer.buffered(), SAMPLE_RATE_48K / 50);

    connection.send(FRAME_CONTROL, &json!({"cmd": "mute"}));
    connection.send_bytes(FRAME_AUDIO_PCM, &[1u8; 1920]);
    marker(&mut connection, 3);
    assert_eq!(pc.hub.audio_buffer.buffered(), 0);
}

#[test]
fn a_message_that_stalls_partway_does_not_end_the_connection() {
    let pc = Pc::new();
    let phone = phone();
    pc.pair(&phone);
    let mut connection = Connection::connect(&pc, &phone);

    let frame = encode_frame(FRAME_CONTROL, br#"{"cmd":"trigger_start"}"#).unwrap();
    // Once between two encrypted records, and once inside each of them.
    let mut wire = Vec::new();
    let mut cuts = Vec::new();
    for part in [&frame[..3], &frame[3..]] {
        let before = wire.len();
        connection.tls.writer().write_all(part).unwrap();
        while connection.tls.wants_write() {
            connection.tls.write_tls(&mut wire).unwrap();
        }
        cuts.extend([before, before + (wire.len() - before) / 2]);
    }
    cuts.push(wire.len());
    for piece in cuts.windows(2) {
        connection
            .socket
            .write_all(&wire[piece[0]..piece[1]])
            .unwrap();
        thread::sleep(Duration::from_millis(400));
    }
    wait_for("the trigger", || pc.triggers() == [Trigger::Start]);

    // Still in step afterwards.
    connection.send_bytes(FRAME_PING, &[7u8; 8]);
    let pong = loop {
        let frame = connection.next_frame().unwrap();
        if frame.frame_type != FRAME_PING {
            break frame;
        }
    };
    assert_eq!((pong.frame_type, pong.payload), (FRAME_PONG, vec![7u8; 8]));
}
