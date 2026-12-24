//! The companion handshake: hello, challenge, response, acknowledgement.

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    pairing::{Candidate, Credential},
    peer_auth::{ChannelRole, ClientPeer, DesktopPeer, KeyBundle, MessageRole, Transcript, VERSION, is_v4_uuid, unb64},
};
use crate::{Wallet, now_ms};

pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
pub const CHALLENGE_TTL_MS: u64 = 60 * 1000;

/// Chromium ids allowed to connect. Firefox ids differ per install, so there pairing is the trust step.
const CHROMIUM_IDS: [&str; 1] = ["dkbkgeampccigheoijopoaeneajeenhm"];

/// What the browser itself says about the connecting extension, from the handshake's Origin header.
#[derive(Clone, Debug, PartialEq)]
pub struct Extension {
    pub browser: &'static str,
    pub id: String,
    pub role: ChannelRole,
}

impl Extension {
    pub fn parse(origin: &str, role: ChannelRole) -> Option<Self> {
        let (scheme, id) = origin.split_once("://")?;
        let id = id.to_ascii_lowercase();
        let browser = match scheme.to_ascii_lowercase().as_str() {
            "chrome-extension" if CHROMIUM_IDS.contains(&id.as_str()) => "chrome",
            "moz-extension" if id.len() == 36 && uuid::Uuid::parse_str(&id).is_ok() => "firefox",
            _ => return None,
        };
        Some(Self { browser, id, role })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Hello {
    #[serde(rename = "type")]
    _type: String,
    #[serde(rename = "version")]
    _version: u64,
    #[serde(rename = "step")]
    _step: String,
    peer_kind: String,
    channel_role: ChannelRole,
    client_nonce: String,
    browser: Option<String>,
    extension_id: Option<String>,
    client: Client,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Client {
    installation_id: String,
    fingerprint: String,
    role_fingerprint: String,
    public_keys: KeyBundle,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Response {
    #[serde(rename = "type")]
    _type: String,
    #[serde(rename = "version")]
    _version: u64,
    #[serde(rename = "step")]
    _step: String,
    peer_kind: String,
    channel_role: ChannelRole,
    challenge_id: String,
    signature: String,
}

pub struct AuthError {
    pub code: &'static str,
    message: &'static str,
    version: u64,
}

impl AuthError {
    fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message, version: VERSION }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "type": "frame-auth", "version": self.version, "step": "error", "code": self.code, "message": self.message
        })
    }
}

fn invalid_message() -> AuthError {
    AuthError::new("invalid-message", "Invalid Companion authentication message")
}

/// The part both messages share: a small JSON object of our type and version.
fn parse(text: &str, step: &str) -> Result<Value, AuthError> {
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(invalid_message());
    }
    let value: Value = serde_json::from_str(text).map_err(|_| invalid_message())?;
    if value["type"] == "frame-auth" && value["version"] != VERSION {
        let mut error = AuthError::new(
            "unsupported-version",
            "Update Saf0o Companion — This version can’t verify Saf0o’s identity. Update the companion, then reconnect.",
        );
        // A v2 companion only understands a v2 error.
        if value["version"] == 2 {
            error.version = 2;
        }
        return Err(error);
    }
    if value["type"] != "frame-auth" {
        return Err(invalid_message());
    }
    if value["step"] != step {
        return Err(AuthError::new("invalid-state", "Authentication challenge does not match"));
    }
    Ok(value)
}

/// An issued challenge, waiting for the companion's signature. It is consumed by the first answer.
pub struct Challenge {
    transcript: Transcript,
    candidate: Candidate,
    pub message: Value,
}

impl Challenge {
    pub fn issue(wallet: &Wallet, extension: &Extension, text: &str) -> Result<Self, AuthError> {
        let mismatch = || AuthError::new("invalid-state", "Companion identity does not match this connection");
        let hello: Hello = serde_json::from_value(parse(text, "hello")?).map_err(|_| invalid_message())?;
        let client = hello.client;
        if hello.peer_kind != "companion"
            || hello.browser.is_some() != hello.extension_id.is_some()
            || unb64::<32>(&hello.client_nonce).is_none()
            || !is_v4_uuid(&client.installation_id)
            || !client.public_keys.is_valid()
            || client.public_keys.fingerprint() != client.fingerprint
            || client.public_keys.role_key(hello.channel_role).fingerprint() != client.role_fingerprint
        {
            return Err(invalid_message());
        }
        if hello.channel_role != extension.role
            || hello.browser.is_some_and(|browser| browser != extension.browser)
            || hello.extension_id.is_some_and(|id| id != extension.id)
        {
            return Err(mismatch());
        }

        let identity = wallet.read(|main| main.desktop_auth_identity.clone());
        let now = now_ms();
        let transcript = Transcript::challenge(
            hello.channel_role,
            DesktopPeer {
                installation_id: identity.installation_id.clone(),
                fingerprint: identity.fingerprint.clone(),
            },
            ClientPeer {
                installation_id: client.installation_id.clone(),
                fingerprint: client.fingerprint.clone(),
                role_fingerprint: client.role_fingerprint,
            },
            hello.client_nonce,
            now + CHALLENGE_TTL_MS,
        );
        let unavailable = || AuthError::new("invalid-state", "Desktop authentication identity is unavailable");
        let bytes = transcript.bytes().ok_or_else(unavailable)?;
        let signature = identity.sign(&transcript).ok_or_else(unavailable)?;
        let digest = Sha256::digest(&bytes);
        let code = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;

        let mut message = envelope(&transcript, "challenge", signature);
        message["desktop"]["publicKey"] = json!(identity.public_key);
        Ok(Self {
            transcript,
            message,
            candidate: Candidate {
                credential: Credential {
                    protocol_version: VERSION,
                    installation_id: client.installation_id,
                    public_keys: client.public_keys,
                    fingerprint: client.fingerprint,
                    paired_at: now,
                },
                code: format!("{code:06}"),
                browser: extension.browser,
                extension_id: extension.id.clone(),
            },
        })
    }

    /// Checks the companion's signature, asks the user if the companion is new, and returns the signed
    /// acknowledgement with the authenticated fingerprint.
    pub async fn finish(self, wallet: &Wallet, text: &str) -> Result<(Value, String), AuthError> {
        let answer: Response = serde_json::from_value(parse(text, "response")?).map_err(|_| invalid_message())?;
        let role = self.transcript.channel_role;
        if answer.peer_kind != "companion"
            || answer.channel_role != role
            || answer.challenge_id != self.transcript.challenge_id
        {
            return Err(AuthError::new("invalid-state", "Authentication challenge does not match"));
        }
        let now = now_ms();
        if now >= self.transcript.expires_at {
            return Err(AuthError::new("expired", "Companion authentication challenge expired"));
        }
        let credential = self.candidate.credential.clone();
        let response = self.transcript.with_role(MessageRole::ClientResponse);
        if !response.verify(credential.public_keys.role_key(role), &answer.signature, now) {
            return Err(AuthError::new("invalid-proof", "Companion authentication proof is invalid"));
        }
        if !wallet.authorize_companion(self.candidate, role == ChannelRole::Control).await {
            return Err(AuthError::new("denied", "Saf0o Companion pairing was denied"));
        }
        let acknowledgement = self.transcript.with_role(MessageRole::DesktopAck);
        let signature = wallet
            .read(|main| main.desktop_auth_identity.sign(&acknowledgement))
            .ok_or_else(|| AuthError::new("denied", "Saf0o Companion pairing was denied"))?;
        wallet.commit_companion(&credential);
        Ok((envelope(&acknowledgement, "authenticated", signature), credential.fingerprint))
    }
}

fn envelope(transcript: &Transcript, step: &str, signature: String) -> Value {
    json!({
        "type": "frame-auth",
        "version": VERSION,
        "step": step,
        "peerKind": "companion",
        "channelRole": transcript.channel_role,
        "challengeId": transcript.challenge_id,
        "desktopNonce": transcript.desktop_nonce,
        "clientNonce": transcript.client_nonce,
        "expiresAt": transcript.expires_at,
        "desktop": transcript.desktop,
        "client": transcript.client,
        "signature": signature,
    })
}
