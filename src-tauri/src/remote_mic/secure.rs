//! The encrypted connection to the phone: TLS 1.3 with a certificate on both
//! sides. See "Step 2: TLS" in `PROTOCOL.md`.

use super::protocol::{encode_frame, is_timeout, Frame, FrameReader};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::{ring, verify_tls13_signature, CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::NoServerSessionStorage;
use rustls::{
    DigitallySignedStruct, DistinguishedName, ServerConfig, ServerConnection, SignatureScheme,
};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// SHA-256 of a device's DER certificate: what each side remembers of its partner.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    pub fn of(certificate_der: &[u8]) -> Self {
        Self(Sha256::digest(certificate_der).into())
    }

    pub fn from_hex(hex: &str) -> Option<Self> {
        from_hex(hex)?.try_into().ok().map(Self)
    }

    pub fn to_hex(self) -> String {
        to_hex(&self.0)
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

pub fn random_bytes() -> io::Result<[u8; 32]> {
    let mut bytes = [0u8; 32];
    ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("the system random number generator failed"))?;
    Ok(bytes)
}

/// This PC's own certificate and private key.
#[derive(Clone)]
pub struct Identity {
    pub certificate_der: Vec<u8>,
    /// PKCS#8. Never log this.
    pub private_key_der: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Result<Self, rcgen::Error> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let certificate = rcgen::CertificateParams::new(vec!["handy-phone-mic".to_string()])?
            .self_signed(&key)?;
        Ok(Self {
            certificate_der: certificate.der().to_vec(),
            private_key_der: key.serialize_der(),
        })
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.certificate_der)
    }

    pub fn server_config(&self) -> Result<Arc<ServerConfig>, rustls::Error> {
        let provider: Arc<CryptoProvider> = Arc::new(ring::default_provider());
        let verifier = Arc::new(ProvesItsKey(provider.signature_verification_algorithms));
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![CertificateDer::from(self.certificate_der.clone())],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(self.private_key_der.clone())),
            )?;
        // No resumption: an unpaired phone must not come back on an old session.
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(NoServerSessionStorage {});
        Ok(Arc::new(config))
    }
}

/// Accepts any client certificate whose owner proves it holds the key. Which
/// phone that is gets decided afterwards from [`SecureChannel::peer`], so an
/// unknown phone can be told that it isn't paired, or can pair.
#[derive(Debug)]
struct ProvesItsKey(WebPkiSupportedAlgorithms);

impl ClientCertVerifier for ProvesItsKey {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is not supported".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

fn invalid_data(e: rustls::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

/// The sending half of an encrypted connection, usable from any thread.
pub struct SecureChannel {
    socket: TcpStream,
    tls: Mutex<ServerConnection>,
    peer: Fingerprint,
}

impl SecureChannel {
    /// Runs the TLS handshake. The socket needs a read timeout, or `deadline`
    /// can't be enforced against a silent peer.
    pub fn accept(
        socket: TcpStream,
        config: Arc<ServerConfig>,
        deadline: Instant,
    ) -> io::Result<(Arc<Self>, SecureReader)> {
        let mut tls = ServerConnection::new(config).map_err(invalid_data)?;
        while tls.is_handshaking() {
            flush_tls(&mut tls, &socket)?;
            match tls.read_tls(&mut &socket) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) => {
                    if let Err(e) = tls.process_new_packets() {
                        // Tell the phone why, if it's still listening.
                        let _ = flush_tls(&mut tls, &socket);
                        return Err(invalid_data(e));
                    }
                }
                Err(e) if is_timeout(&e) || e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        flush_tls(&mut tls, &socket)?;

        let peer = tls
            .peer_certificates()
            .and_then(|certificates| certificates.first())
            .map(|certificate| Fingerprint::of(certificate))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no client certificate"))?;
        let channel = Arc::new(Self {
            socket,
            tls: Mutex::new(tls),
            peer,
        });
        let reader = SecureReader {
            source: DecryptedSource {
                channel: Arc::clone(&channel),
                encrypted: vec![0u8; 16 * 1024],
                start: 0,
                end: 0,
            },
            frames: FrameReader::default(),
        };
        Ok((channel, reader))
    }

    /// Fingerprint of the phone at the other end. It has proved it holds the
    /// matching key, but not that it's the paired phone.
    pub fn peer(&self) -> Fingerprint {
        self.peer
    }

    pub fn send(&self, frame_type: u8, payload: &[u8]) -> io::Result<()> {
        let frame = encode_frame(frame_type, payload)?;
        let mut tls = self.lock_tls();
        tls.writer().write_all(&frame)?;
        flush_tls(&mut tls, &self.socket)
    }

    pub fn send_json<T: serde::Serialize>(&self, frame_type: u8, payload: &T) -> io::Result<()> {
        self.send(frame_type, &serde_json::to_vec(payload)?)
    }

    /// Ends the connection in both directions, waking its reader. Doesn't wait
    /// for a send in progress.
    pub fn shutdown(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    fn lock_tls(&self) -> MutexGuard<'_, ServerConnection> {
        self.tls.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn flush_tls(tls: &mut ServerConnection, socket: &TcpStream) -> io::Result<()> {
    while tls.wants_write() {
        if tls.write_tls(&mut &*socket)? == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
    }
    Ok(())
}

/// The receiving half. Owned by the connection's thread.
pub struct SecureReader {
    source: DecryptedSource,
    frames: FrameReader,
}

impl SecureReader {
    /// Returns the next frame. A timeout (see [`is_timeout`]) loses nothing.
    pub fn next_frame(&mut self) -> io::Result<Frame> {
        self.frames.read_frame(&mut self.source)
    }
}

struct DecryptedSource {
    channel: Arc<SecureChannel>,
    encrypted: Vec<u8>,
    start: usize,
    end: usize,
}

impl Read for DecryptedSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            {
                let mut tls = self.channel.lock_tls();
                match tls.reader().read(out) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    result => return result,
                }
                if self.start < self.end {
                    // One step at a time, so decrypted data is always taken
                    // out before more goes in.
                    let mut pending = &self.encrypted[self.start..self.end];
                    let fed = tls.read_tls(&mut pending)?;
                    self.start += fed;
                    if let Err(e) = tls.process_new_packets() {
                        let _ = flush_tls(&mut tls, &self.channel.socket);
                        return Err(invalid_data(e));
                    }
                    flush_tls(&mut tls, &self.channel.socket)?;
                    continue;
                }
            }
            // Wait for the network without holding the lock, so a message to
            // the phone never waits for one from it.
            let n = (&self.channel.socket).read(&mut self.encrypted)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.start = 0;
            self.end = n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_and_rejects_garbage() {
        assert_eq!(to_hex(&[0x00, 0xab, 0xff]), "00abff");
        assert_eq!(from_hex("00abFF"), Some(vec![0x00, 0xab, 0xff]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex("é"), None);
        assert_eq!(Fingerprint::from_hex("ab"), None);
        let fingerprint = Fingerprint([0x5a; 32]);
        assert_eq!(
            Fingerprint::from_hex(&fingerprint.to_hex()),
            Some(fingerprint)
        );
    }

    #[test]
    fn every_identity_is_different() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        assert_ne!(a.fingerprint(), b.fingerprint());
        assert!(a.server_config().is_ok());
    }
}
