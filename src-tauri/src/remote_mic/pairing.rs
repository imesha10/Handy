//! The number both screens show while pairing. See "Pairing" in `PROTOCOL.md`.

use super::secure::Fingerprint;
use sha2::{Digest, Sha256};

/// Locks in `pc_nonce` before the phone sends its own number, so neither side
/// (nor anyone between them) can pick numbers that make the codes agree.
pub fn commitment(pc_nonce: &[u8; 32], pc: Fingerprint, phone: Fingerprint) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"handy-phone-mic/2 commit")
        .chain_update(pc_nonce)
        .chain_update(pc.0)
        .chain_update(phone.0)
        .finalize()
        .into()
}

/// The 6 digits the user compares.
pub fn code(
    pc: Fingerprint,
    phone: Fingerprint,
    pc_nonce: &[u8; 32],
    phone_nonce: &[u8; 32],
) -> String {
    let digest = Sha256::new()
        .chain_update(b"handy-phone-mic/2 code")
        .chain_update(pc.0)
        .chain_update(phone.0)
        .chain_update(pc_nonce)
        .chain_update(phone_nonce)
        .finalize();
    let number = digest[..8]
        .iter()
        .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte));
    format!("{:06}", number % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::super::secure::to_hex;
    use super::*;

    /// The phone's tests check the same numbers.
    #[test]
    fn matches_the_test_vector_in_the_spec() {
        let pc = Fingerprint([0x11; 32]);
        let phone = Fingerprint([0x22; 32]);
        assert_eq!(
            to_hex(&commitment(&[0x33; 32], pc, phone)),
            "933f3d05aa640a2efb73d1381cb3c44abeb343fe24573a46cc6fe20583b587cf"
        );
        assert_eq!(code(pc, phone, &[0x33; 32], &[0x44; 32]), "288833");
    }

    #[test]
    fn a_different_certificate_gives_a_different_code() {
        let pc = Fingerprint([0x11; 32]);
        let phone = Fingerprint([0x22; 32]);
        let relay = Fingerprint([0x99; 32]);
        let seen_by_pc = code(pc, relay, &[0x33; 32], &[0x44; 32]);
        let seen_by_phone = code(relay, phone, &[0x33; 32], &[0x44; 32]);
        assert_ne!(seen_by_pc, seen_by_phone);
    }
}
