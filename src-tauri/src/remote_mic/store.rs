//! Remembers this PC's identity and the one phone it's paired with, in
//! `remote_mic_pairing.json`. On Windows the private key is encrypted for the
//! current user (DPAPI), so a copy of the file is no use elsewhere.

use super::secure::{from_hex, to_hex, Fingerprint, Identity};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partner {
    pub name: String,
    pub fingerprint: Fingerprint,
}

#[derive(Serialize, Deserialize)]
struct StoredPartner {
    name: String,
    fingerprint: String,
}

#[derive(Serialize, Deserialize)]
struct StoredPairing {
    certificate: String,
    private_key: String,
    key_protection: String,
    phone: Option<StoredPartner>,
}

pub struct PairingStore {
    path: PathBuf,
    identity: Identity,
    /// The identity as it goes into the file, so it's encrypted only once.
    stored_key: String,
    partner: Option<Partner>,
}

impl PairingStore {
    /// Loads the pairing, or creates this PC's identity on first use. Fails
    /// rather than replacing an identity that exists but can't be read right
    /// now, because that would silently unpair the phone.
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let content = match fs::read_to_string(&path) {
            Ok(content) => Some(content),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Some(String::new()),
            Err(e) => return Err(e),
        };
        if let Some(content) = content {
            match parse(&content) {
                Some((identity, stored_key, partner)) => {
                    return Ok(Self {
                        path,
                        identity,
                        stored_key,
                        partner,
                    });
                }
                // Damaged, or brought over from another PC or user account.
                None => warn!("remote_mic: the saved pairing is unusable; starting over"),
            }
        }

        let identity = Identity::generate().map_err(io::Error::other)?;
        let stored_key = to_hex(&key_protection::protect(&identity.private_key_der)?);
        let store = Self {
            path,
            identity,
            stored_key,
            partner: None,
        };
        store.write(None)?;
        info!("remote_mic: created this PC's pairing identity");
        Ok(store)
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    pub fn partner(&self) -> Option<&Partner> {
        self.partner.as_ref()
    }

    /// Saves the new partner, replacing any previous one. If the file can't be
    /// written, nothing changes.
    pub fn set_partner(&mut self, partner: Option<Partner>) -> io::Result<()> {
        self.write(partner.as_ref())?;
        self.partner = partner;
        Ok(())
    }

    fn write(&self, partner: Option<&Partner>) -> io::Result<()> {
        let stored = StoredPairing {
            certificate: to_hex(&self.identity.certificate_der),
            private_key: self.stored_key.clone(),
            key_protection: key_protection::NAME.to_string(),
            phone: partner.map(|p| StoredPartner {
                name: p.name.clone(),
                fingerprint: p.fingerprint.to_hex(),
            }),
        };
        write_private_file(&self.path, &serde_json::to_vec_pretty(&stored)?)
    }
}

fn parse(content: &str) -> Option<(Identity, String, Option<Partner>)> {
    let stored: StoredPairing = serde_json::from_str(content).ok()?;
    if stored.key_protection != key_protection::NAME {
        return None;
    }
    let identity = Identity {
        certificate_der: from_hex(&stored.certificate)?,
        private_key_der: key_protection::unprotect(&from_hex(&stored.private_key)?).ok()?,
    };
    // Also checks that the key belongs to the certificate.
    identity.server_config().ok()?;
    let partner = match stored.phone {
        Some(phone) => Some(Partner {
            name: phone.name,
            fingerprint: Fingerprint::from_hex(&phone.fingerprint)?,
        }),
        None => None,
    };
    Some((identity, stored.private_key, partner))
}

/// Replaces the file in one step, so a crash never leaves half of it.
fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("json.tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    io::Write::write_all(&mut file, content)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

#[cfg(target_os = "windows")]
mod key_protection {
    use std::io;
    use windows::core::w;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    pub const NAME: &str = "dpapi";

    fn blob(data: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(data.len()).map_err(io::Error::other)?,
            pbData: data.as_ptr().cast_mut(),
        })
    }

    /// Copies out what DPAPI allocated, then frees it.
    fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI succeeded, so `output` is a LocalAlloc'd buffer of
        // `cbData` bytes that nothing else owns.
        unsafe {
            let data = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(Some(HLOCAL(output.pbData.cast())));
            data
        }
    }

    pub fn protect(data: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(data)?;
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: `input` points to `data`, which outlives the call and is only read.
        unsafe {
            CryptProtectData(
                &input,
                w!("Handy phone pairing"),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
        .map_err(io::Error::other)?;
        Ok(take(output))
    }

    pub fn unprotect(data: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(data)?;
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: `input` points to `data`, which outlives the call and is only read.
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
        .map_err(io::Error::other)?;
        Ok(take(output))
    }
}

/// Elsewhere the key relies on the file being readable only by the user.
#[cfg(not(target_os = "windows"))]
mod key_protection {
    use std::io;

    pub const NAME: &str = "file_permissions";

    pub fn protect(data: &[u8]) -> io::Result<Vec<u8>> {
        Ok(data.to_vec())
    }

    pub fn unprotect(data: &[u8]) -> io::Result<Vec<u8>> {
        Ok(data.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone() -> Partner {
        Partner {
            name: "Galaxy S23".to_string(),
            fingerprint: Fingerprint([0x22; 32]),
        }
    }

    #[test]
    fn identity_and_partner_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote_mic_pairing.json");

        let mut store = PairingStore::open(path.clone()).unwrap();
        assert!(store.partner().is_none());
        let fingerprint = store.identity().fingerprint();
        store.set_partner(Some(phone())).unwrap();

        let mut reopened = PairingStore::open(path.clone()).unwrap();
        assert_eq!(reopened.identity().fingerprint(), fingerprint);
        assert_eq!(reopened.partner(), Some(&phone()));

        reopened.set_partner(None).unwrap();
        let unpaired = PairingStore::open(path).unwrap();
        assert!(unpaired.partner().is_none());
        assert_eq!(unpaired.identity().fingerprint(), fingerprint);
    }

    #[test]
    fn private_key_is_not_readable_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote_mic_pairing.json");
        let store = PairingStore::open(path.clone()).unwrap();
        let content = fs::read_to_string(path).unwrap();
        let plain = to_hex(&store.identity().private_key_der);
        assert_eq!(content.contains(&plain), !cfg!(target_os = "windows"));
    }

    #[test]
    fn a_damaged_file_starts_over_unpaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote_mic_pairing.json");
        let mut store = PairingStore::open(path.clone()).unwrap();
        store.set_partner(Some(phone())).unwrap();

        fs::write(&path, "{ not json").unwrap();
        let store = PairingStore::open(path).unwrap();
        assert!(store.partner().is_none());
    }

    #[test]
    fn an_unreadable_file_is_an_error_instead_of_a_new_identity() {
        let dir = tempfile::tempdir().unwrap();
        // Reading a directory as a file fails with something other than NotFound.
        assert!(PairingStore::open(dir.path().to_path_buf()).is_err());
    }
}
