//! Device identity: every node and client device holds an ed25519 key. The DeviceId
//! is the unpadded base64url encoding of the 32-byte public key. The same key signs
//! config-log changes and the self-signed TLS certificate used for QUIC.

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceId(pub String);

impl DeviceId {
    pub fn from_public(key: &VerifyingKey) -> Self {
        DeviceId(B64.encode(key.as_bytes()))
    }
    pub fn from_public_bytes(bytes: &[u8; 32]) -> Self {
        DeviceId(B64.encode(bytes))
    }
    pub fn verifying_key(&self) -> anyhow::Result<VerifyingKey> {
        let bytes = B64.decode(&self.0)?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("bad device id length"))?;
        Ok(VerifyingKey::from_bytes(&arr)?)
    }
    pub fn verify(&self, msg: &[u8], sig: &[u8]) -> bool {
        let Ok(key) = self.verifying_key() else {
            return false;
        };
        let Ok(sig) = Signature::from_slice(sig) else {
            return false;
        };
        key.verify(msg, &sig).is_ok()
    }
    /// Short form for display (first 8 chars).
    pub fn short(&self) -> &str {
        &self.0[..self.0.len().min(8)]
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone)]
pub struct DeviceKey {
    signing: SigningKey,
}

impl DeviceKey {
    pub fn generate() -> Self {
        DeviceKey {
            signing: SigningKey::generate(&mut rand::rngs::OsRng),
        }
    }
    pub fn from_secret_bytes(bytes: &[u8; 32]) -> Self {
        DeviceKey {
            signing: SigningKey::from_bytes(bytes),
        }
    }
    pub fn secret_bytes(&self) -> [u8; 32] {
        self.signing.to_bytes()
    }
    pub fn id(&self) -> DeviceId {
        DeviceId::from_public(&self.signing.verifying_key())
    }
    pub fn public_bytes(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }
    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.signing.sign(msg).to_bytes().to_vec()
    }
    pub fn signing_key(&self) -> &SigningKey {
        &self.signing
    }

    /// PKCS#8 DER of the private key (for rcgen / rustls).
    pub fn pkcs8_der(&self) -> Vec<u8> {
        use ed25519_dalek::pkcs8::EncodePrivateKey;
        self.signing
            .to_pkcs8_der()
            .expect("ed25519 pkcs8")
            .as_bytes()
            .to_vec()
    }

    /// Load from a file containing base64url secret bytes, creating it (0600) if missing.
    pub fn load_or_create(path: &Path) -> anyhow::Result<Self> {
        if path.exists() {
            let text = std::fs::read_to_string(path)?;
            let bytes = B64.decode(text.trim())?;
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("bad key file {}", path.display()))?;
            return Ok(Self::from_secret_bytes(&arr));
        }
        let key = Self::generate();
        key.save(path)?;
        Ok(key)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, B64.encode(self.secret_bytes()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sign_verify() {
        let k = DeviceKey::generate();
        let sig = k.sign(b"hello");
        assert!(k.id().verify(b"hello", &sig));
        assert!(!k.id().verify(b"hellx", &sig));
        assert_eq!(k.id().0.len(), 43);
    }
}
