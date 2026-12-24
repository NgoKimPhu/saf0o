//! Mutual P-256 authentication, protocol v3. The companion holds the other half, so the byte layout here
//! is checked against the fixture both repos share.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{
    Signature, SigningKey, VerifyingKey,
    signature::{Signer, Verifier},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::random;

pub const VERSION: u64 = 3;
pub const PROTOCOL: &str = "saf0o-companion-auth";
const DOMAIN: &str = "saf0o-companion-auth-v3\0";
const BUNDLE_DOMAIN: &str = "saf0o-companion-key-bundle-v3\0";
const MAX_TRANSCRIPT_BYTES: usize = 4 * 1024;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Decodes canonical Base64URL of exactly `N` bytes. The engine rejects padding and stray trailing bits.
pub fn unb64<const N: usize>(text: &str) -> Option<[u8; N]> {
    URL_SAFE_NO_PAD.decode(text).ok()?.try_into().ok()
}

pub fn unb64_text(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

pub fn is_v4_uuid(text: &str) -> bool {
    text.len() == 36
        && uuid::Uuid::parse_str(text)
            .is_ok_and(|id| id.get_version_num() == 4 && id.get_variant() == uuid::Variant::RFC4122)
}

/// Field order is part of the protocol: the companion compares keys by their JSON text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicKey {
    kty: String,
    crv: String,
    pub x: String,
    pub y: String,
    ext: bool,
    key_ops: Vec<String>,
}

impl PublicKey {
    fn from_key(key: &VerifyingKey) -> Self {
        let point = key.to_sec1_point(false);
        let bytes = point.as_bytes();
        Self {
            kty: "EC".into(),
            crv: "P-256".into(),
            x: b64(&bytes[1..33]),
            y: b64(&bytes[33..65]),
            ext: true,
            key_ops: vec!["verify".into()],
        }
    }

    pub fn verifying_key(&self) -> Option<VerifyingKey> {
        if self.kty != "EC" || self.crv != "P-256" || !self.ext || self.key_ops != ["verify"] {
            return None;
        }
        let mut sec1 = [4; 65];
        sec1[1..33].copy_from_slice(&unb64::<32>(&self.x)?);
        sec1[33..].copy_from_slice(&unb64::<32>(&self.y)?);
        VerifyingKey::from_sec1_bytes(&sec1).ok()
    }

    pub fn fingerprint(&self) -> String {
        b64(&Sha256::digest(format!("{}.{}", self.x, self.y)))
    }

    pub fn verify(&self, bytes: &[u8], signature: &str) -> bool {
        let signature = unb64::<64>(signature).and_then(|bytes| Signature::from_slice(&bytes).ok());
        let (Some(key), Some(signature)) = (self.verifying_key(), signature) else { return false };
        key.verify(bytes, &signature).is_ok()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivateKey {
    kty: String,
    crv: String,
    x: String,
    y: String,
    d: String,
    ext: bool,
    key_ops: Vec<String>,
}

impl PrivateKey {
    fn signing_key(&self) -> Option<SigningKey> {
        if self.kty != "EC" || self.crv != "P-256" || !self.ext || self.key_ops != ["sign"] {
            return None;
        }
        let key = SigningKey::from_slice(&unb64::<32>(&self.d)?).ok()?;
        let public = PublicKey::from_key(key.verifying_key());
        (public.x == self.x && public.y == self.y).then_some(key)
    }
}

impl std::fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrivateKey(..)")
    }
}

/// The long-lived identity of this wallet install.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopIdentity {
    protocol_version: u64,
    pub installation_id: String,
    pub public_key: PublicKey,
    private_key: PrivateKey,
    pub fingerprint: String,
    created_at: u64,
}

impl DesktopIdentity {
    pub fn generate(created_at: u64) -> Self {
        let key = loop {
            if let Ok(key) = SigningKey::from_slice(&random::<32>()) {
                break key;
            }
        };
        let public_key = PublicKey::from_key(key.verifying_key());
        Self {
            protocol_version: VERSION,
            installation_id: uuid::Uuid::new_v4().to_string(),
            private_key: PrivateKey {
                kty: "EC".into(),
                crv: "P-256".into(),
                x: public_key.x.clone(),
                y: public_key.y.clone(),
                d: b64(&key.to_bytes()),
                ext: true,
                key_ops: vec!["sign".into()],
            },
            fingerprint: public_key.fingerprint(),
            public_key,
            created_at,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.protocol_version == VERSION
            && is_v4_uuid(&self.installation_id)
            && self.public_key.verifying_key().is_some()
            && self.private_key.signing_key().is_some()
            && self.private_key.x == self.public_key.x
            && self.private_key.y == self.public_key.y
            && self.fingerprint == self.public_key.fingerprint()
    }

    pub fn sign(&self, transcript: &Transcript) -> Option<String> {
        let signature: Signature = self.private_key.signing_key()?.sign(&transcript.bytes()?);
        Some(b64(&signature.to_bytes()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyBundle {
    pub control: PublicKey,
    pub page: PublicKey,
}

impl KeyBundle {
    pub fn is_valid(&self) -> bool {
        self.control.verifying_key().is_some()
            && self.page.verifying_key().is_some()
            && self.control.fingerprint() != self.page.fingerprint()
    }

    pub fn fingerprint(&self) -> String {
        let text = format!("{BUNDLE_DOMAIN}{}.{}", self.control.fingerprint(), self.page.fingerprint());
        b64(&Sha256::digest(text))
    }

    pub fn role_key(&self, role: ChannelRole) -> &PublicKey {
        match role {
            ChannelRole::Control => &self.control,
            ChannelRole::Page | ChannelRole::Rpc => &self.page,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelRole {
    Control,
    Page,
    /// The only channel of a local program.
    Rpc,
}

impl ChannelRole {
    fn peer_kind(self) -> &'static str {
        if self == Self::Rpc { "native" } else { "companion" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MessageRole {
    DesktopChallenge,
    ClientResponse,
    DesktopAck,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopPeer {
    pub installation_id: String,
    pub fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientPeer {
    pub installation_id: String,
    pub fingerprint: String,
    pub role_fingerprint: String,
}

/// The signed statement of one exchange. Serialized field order is the canonical byte order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Transcript {
    protocol: String,
    version: u64,
    peer_kind: String,
    pub role: MessageRole,
    pub channel_role: ChannelRole,
    pub desktop: DesktopPeer,
    pub client: ClientPeer,
    pub challenge_id: String,
    pub desktop_nonce: String,
    pub client_nonce: String,
    pub expires_at: u64,
}

impl Transcript {
    pub fn challenge(
        channel_role: ChannelRole,
        desktop: DesktopPeer,
        client: ClientPeer,
        client_nonce: String,
        expires_at: u64,
    ) -> Self {
        Self {
            protocol: PROTOCOL.into(),
            version: VERSION,
            peer_kind: channel_role.peer_kind().into(),
            role: MessageRole::DesktopChallenge,
            channel_role,
            desktop,
            client,
            challenge_id: uuid::Uuid::new_v4().to_string(),
            desktop_nonce: b64(&random::<32>()),
            client_nonce,
            expires_at,
        }
    }

    pub fn with_role(&self, role: MessageRole) -> Self {
        Self { role, ..self.clone() }
    }

    fn is_valid(&self) -> bool {
        let digest = |text: &str| unb64::<32>(text).is_some();
        self.protocol == PROTOCOL
            && self.version == VERSION
            && self.peer_kind == self.channel_role.peer_kind()
            && is_v4_uuid(&self.desktop.installation_id)
            && is_v4_uuid(&self.client.installation_id)
            && is_v4_uuid(&self.challenge_id)
            && digest(&self.desktop.fingerprint)
            && digest(&self.client.fingerprint)
            && digest(&self.client.role_fingerprint)
            && digest(&self.desktop_nonce)
            && digest(&self.client_nonce)
            && (1..=MAX_SAFE_INTEGER).contains(&self.expires_at)
            && self.desktop.fingerprint != self.client.fingerprint
            && self.desktop_nonce != self.client_nonce
    }

    pub fn bytes(&self) -> Option<Vec<u8>> {
        if !self.is_valid() {
            return None;
        }
        let bytes = [DOMAIN.as_bytes(), &serde_json::to_vec(self).ok()?].concat();
        (bytes.len() <= MAX_TRANSCRIPT_BYTES).then_some(bytes)
    }

    /// Checks a signature over this transcript, made by the peer that owns its role.
    pub fn verify(&self, key: &PublicKey, signature: &str, now: u64) -> bool {
        let signer = match self.role {
            MessageRole::ClientResponse => &self.client.role_fingerprint,
            _ => &self.desktop.fingerprint,
        };
        now < self.expires_at
            && key.fingerprint() == *signer
            && self.bytes().is_some_and(|bytes| key.verify(&bytes, signature))
    }

    /// The six digits both sides show while pairing.
    pub fn code(&self) -> Option<String> {
        let digest = Sha256::digest(self.bytes()?);
        Some(format!("{:06}", u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    // The companion signs and verifies these exact bytes. If they drift, no installed companion can connect.
    #[test]
    fn transcript_bytes_match_the_shared_fixture() {
        let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/v3-transcript.json")).unwrap();
        let transcript: Transcript = serde_json::from_value(fixture["transcript"].clone()).unwrap();
        let bytes = transcript.bytes().unwrap();
        let expected = base64::engine::general_purpose::STANDARD.decode(fixture["payloadBase64"].as_str().unwrap());
        assert_eq!(bytes, expected.unwrap());
        assert_eq!(alloy_primitives::hex::encode(Sha256::digest(&bytes)), fixture["sha256"].as_str().unwrap());
    }

    #[test]
    fn identity_survives_storage_and_rejects_a_swapped_key() {
        let identity = DesktopIdentity::generate(1);
        let stored = serde_json::to_string(&identity).unwrap();
        assert!(serde_json::from_str::<DesktopIdentity>(&stored).unwrap().is_valid());

        let mut swapped = identity;
        swapped.private_key = DesktopIdentity::generate(1).private_key;
        assert!(!swapped.is_valid());
    }

    #[test]
    fn base64url_must_be_canonical() {
        assert!(unb64::<1>("AQ").is_some());
        for bad in ["AR", "AQ==", "A+", " AQ"] {
            assert!(unb64::<1>(bad).is_none(), "{bad}");
        }
    }
}
