//! Quick Share's QR code: the other way to be found by a phone. A phone that
//! scans it starts announcing itself on the network, so it needs no Bluetooth
//! beacon from us, only the same network.
//!
//! The code holds a public key. The phone puts a token made from that key in
//! its announcement, and accepts the transfer by itself when we sign the
//! connection's auth string with the private key. Format as worked out by
//! NearDrop (PROTOCOL.md).

use std::sync::{Arc, RwLock};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes128Gcm, KeyInit};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::rand_core::OsRng;

use crate::utils::hkdf_extract_expand;

const URL: &str = "https://quickshare.google/qrcode#key=";

struct Code {
    key: SigningKey,
    url: String,
    /// What the phone's announcement carries to show it scanned this code
    token: Vec<u8>,
    /// Opens the name of a phone that is hidden from others
    name_key: Vec<u8>,
}

/// The code being shown, if any
static CURRENT: RwLock<Option<Arc<Code>>> = RwLock::new(None);

fn current() -> Option<Arc<Code>> {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

impl Code {
    fn new(key: SigningKey) -> Result<Self, anyhow::Error> {
        // Version 0, then the public key as one sign byte and X
        let mut data = vec![0, 0];
        data.extend_from_slice(key.verifying_key().to_encoded_point(true).as_bytes());
        Ok(Self {
            url: format!("{URL}{}", URL_SAFE_NO_PAD.encode(&data)),
            token: hkdf_extract_expand(&[], &data, b"advertisingContext", 16)?,
            name_key: hkdf_extract_expand(&[], &data, b"encryptionKey", 16)?,
            key,
        })
    }

    fn open(&self, data: &[u8]) -> Option<Scanned> {
        if data == self.token {
            return Some(Scanned { name: None });
        }
        // A hidden phone: 12 byte IV, then its encrypted name and the tag
        if data.len() <= 12 + 16 {
            return None;
        }
        let (iv, sealed) = data.split_at(12);
        let iv: [u8; 12] = iv.try_into().ok()?;
        let name = Aes128Gcm::new_from_slice(&self.name_key)
            .ok()?
            .decrypt(
                &iv.into(),
                Payload {
                    msg: sealed,
                    aad: &self.token,
                },
            )
            .ok()?;
        Some(Scanned {
            name: String::from_utf8(name).ok(),
        })
    }

    fn sign(&self, auth: &[u8]) -> Vec<u8> {
        let signature: Signature = self.key.sign(auth);
        signature.to_bytes().to_vec()
    }
}

/// A device that scanned our code
pub(crate) struct Scanned {
    /// Its name, if it only tells whoever showed it the code
    pub name: Option<String>,
}

/// Make a new code and return the link to draw as a QR code.
pub fn start() -> Result<String, anyhow::Error> {
    let code = Code::new(SigningKey::random(&mut OsRng))?;
    let url = code.url.clone();
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(code));
    Ok(url)
}

/// Forget the code.
pub fn stop() {
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whether an announcement's QR record answers the code we're showing
pub(crate) fn matches(data: &[u8]) -> Option<Scanned> {
    current()?.open(data)
}

/// The proof to send a phone that may have scanned our code
pub(crate) fn sign(auth: &[u8]) -> Option<Vec<u8>> {
    current().map(|code| code.sign(auth))
}

#[cfg(test)]
mod tests {
    use p256::ecdsa::signature::Verifier;
    use p256::ecdsa::VerifyingKey;

    use super::*;

    fn code() -> Code {
        Code::new(SigningKey::random(&mut OsRng)).unwrap()
    }

    #[test]
    fn the_link_holds_a_key_that_checks_our_signature() {
        let code = code();
        let data = URL_SAFE_NO_PAD
            .decode(code.url.strip_prefix(URL).unwrap())
            .unwrap();
        assert_eq!(data.len(), 35);
        assert_eq!(&data[..2], &[0, 0]);
        assert!(data[2] == 2 || data[2] == 3);

        let public = VerifyingKey::from_sec1_bytes(&data[2..]).unwrap();
        let signature = code.sign(b"auth string");
        assert_eq!(signature.len(), 64);
        public
            .verify(b"auth string", &Signature::from_slice(&signature).unwrap())
            .unwrap();
    }

    #[test]
    fn recognises_visible_and_hidden_phones_that_scanned() {
        let mine = code();
        assert!(mine.open(&mine.token).unwrap().name.is_none());

        let iv = [7u8; 12];
        let mut record = iv.to_vec();
        record.extend(
            Aes128Gcm::new_from_slice(&mine.name_key)
                .unwrap()
                .encrypt(
                    &iv.into(),
                    Payload {
                        msg: b"Hidden phone",
                        aad: &mine.token,
                    },
                )
                .unwrap(),
        );
        assert_eq!(
            mine.open(&record).unwrap().name.as_deref(),
            Some("Hidden phone")
        );
        // Another PC's code opens neither
        let other = code();
        assert!(other.open(&record).is_none());
        assert!(other.open(&mine.token).is_none());
    }
}
