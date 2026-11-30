use base64::{Engine, engine::general_purpose::URL_SAFE};
use fernet::Fernet;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

pub(crate) struct SecretCipher {
    fernet: Fernet,
    fingerprint_key: [u8; 32],
    pub key_id: String,
}

impl SecretCipher {
    pub fn new(key: &str) -> Result<Self, &'static str> {
        if key.len() < 32 {
            return Err("invalid platform secret key");
        }
        let mut hasher = Sha256::new();
        hasher.update(b"al1s-notifications-v1\0");
        hasher.update(key.as_bytes());
        let fernet = Fernet::new(&URL_SAFE.encode(hasher.finalize()))
            .ok_or("invalid platform Fernet key")?;
        let key_id = format!("{:x}", Sha256::digest(key.as_bytes()))[..16].to_owned();
        let mut fingerprint = Sha256::new();
        fingerprint.update(b"al1s-secret-fingerprint-v1\0");
        fingerprint.update(key.as_bytes());
        Ok(Self {
            fernet,
            key_id,
            fingerprint_key: fingerprint.finalize().into(),
        })
    }

    pub fn decrypt(&self, ciphertext: &str, key_id: &str) -> Result<String, ()> {
        if self.key_id != key_id {
            return Err(());
        }
        let body = self.fernet.decrypt(ciphertext).map_err(|_| ())?;
        String::from_utf8(body).map_err(|_| ())
    }

    pub fn encrypt(&self, plaintext: &str) -> String {
        self.fernet.encrypt(plaintext.as_bytes())
    }

    pub(crate) fn fingerprint(&self, plaintext: &str) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.fingerprint_key).expect("fixed HMAC key length");
        mac.update(plaintext.as_bytes());
        format!("{:x}", mac.finalize().into_bytes())
    }
}
