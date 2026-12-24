//! Programs on this computer that are not browsers. They pair once, then sign every request with their key.

use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    pairing::Candidate,
    peer_auth::{ChannelRole, ClientPeer, DesktopPeer, MessageRole, PROTOCOL, PublicKey, Transcript, VERSION, unb64},
};
use crate::{Wallet, now_ms, origin::Invoker};

/// The name shown for such a program. What it calls itself proves nothing.
pub const NAME: &str = "Local app";
const DOMAIN: &str = "saf0o-native-request-v3\0";
const CHALLENGE_TTL_MS: u64 = 60 * 1000;
pub const SESSION_TTL: Duration = Duration::from_secs(5 * 60);
const REQUEST_TTL_MS: u64 = 30 * 1000;
const MAX_CHALLENGES: usize = 128;
const MAX_SESSIONS: usize = 128;
const MAX_REPLAYS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeCredential {
    protocol_version: u64,
    kind: String,
    installation_id: String,
    public_key: PublicKey,
    fingerprint: String,
    paired_at: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Hello {
    installation_id: String,
    public_key: PublicKey,
    client_nonce: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    protocol: String,
    version: u64,
    step: String,
    transcript: Transcript,
    signature: String,
}

/// The signature over one request. Field order is the signed byte order.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Proof {
    protocol: String,
    version: u64,
    role: ChannelRole,
    session_id: String,
    request_nonce: String,
    expires_at: u64,
    path: String,
    body_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
}

/// An issued challenge. The first answer consumes it.
pub struct Challenge {
    transcript: Transcript,
    key: PublicKey,
    pub message: Value,
}

struct Session {
    fingerprint: String,
    key: PublicKey,
    expires_at: u64,
    used: HashMap<String, u64>,
}

#[derive(Default)]
struct State {
    /// Challenges sent over HTTP. A WebSocket keeps its own, so none can be answered elsewhere.
    challenges: HashMap<String, Challenge>,
    sessions: HashMap<String, Session>,
}

impl State {
    fn prune(&mut self, now: u64) {
        self.challenges.retain(|_, challenge| challenge.transcript.expires_at > now);
        self.sessions.retain(|_, session| session.expires_at > now);
    }
}

#[derive(Default)]
pub struct NativeAuth(Mutex<State>);

pub struct Authenticated {
    pub session: String,
    pub fingerprint: String,
    pub message: Value,
}

impl Challenge {
    pub fn issue(wallet: &Wallet, hello: Value) -> Option<Self> {
        let hello: Hello = serde_json::from_value(hello).ok()?;
        hello.public_key.verifying_key()?;
        let fingerprint = hello.public_key.fingerprint();
        let identity = wallet.read(|main| main.desktop_auth_identity.clone());
        let transcript = Transcript::challenge(
            ChannelRole::Rpc,
            DesktopPeer {
                installation_id: identity.installation_id.clone(),
                fingerprint: identity.fingerprint.clone(),
            },
            ClientPeer { installation_id: hello.installation_id, role_fingerprint: fingerprint.clone(), fingerprint },
            hello.client_nonce,
            now_ms() + CHALLENGE_TTL_MS,
        );
        let message = json!({
            "step": "challenge",
            "desktop": {
                "installationId": identity.installation_id,
                "publicKey": identity.public_key,
                "fingerprint": identity.fingerprint,
            },
            // `sign` also checks every field that came from the client.
            "signature": identity.sign(&transcript)?,
            "transcript": transcript,
            "pairingCode": transcript.code()?,
        });
        Some(Self { transcript, key: hello.public_key, message })
    }

    /// Checks the answer and asks the user when the program is new. Dropping the future withdraws the question.
    pub async fn finish(self, wallet: &Wallet, answer: Value) -> Option<Authenticated> {
        let answer: Answer = serde_json::from_value(answer).ok()?;
        let expected = self.transcript.with_role(MessageRole::ClientResponse);
        if (answer.protocol.as_str(), answer.version, answer.step.as_str()) != (PROTOCOL, VERSION, "prove")
            || answer.transcript != expected
            || !expected.verify(&self.key, &answer.signature, now_ms())
        {
            return None;
        }
        let ClientPeer { installation_id, fingerprint, .. } = expected.client;
        let stored = wallet.read(|main| main.native_peer_credentials.get(&fingerprint).cloned());
        match stored {
            // The fingerprint is a hash of the key, so only the install can differ.
            Some(stored) if stored.installation_id != installation_id => return None,
            Some(_) => {}
            None => {
                let candidate = Candidate {
                    installation_id: installation_id.clone(),
                    code: self.transcript.code()?,
                    name: "a program on this computer",
                };
                if !wallet.ask_pairing(candidate).await {
                    return None;
                }
                let credential = NativeCredential {
                    protocol_version: VERSION,
                    kind: "native".into(),
                    installation_id,
                    public_key: self.key.clone(),
                    fingerprint: fingerprint.clone(),
                    paired_at: now_ms(),
                };
                wallet.update(|main| main.native_peer_credentials.insert(fingerprint.clone(), credential));
            }
        }

        let acknowledgement = self.transcript.with_role(MessageRole::DesktopAck);
        let signature = wallet.read(|main| main.desktop_auth_identity.sign(&acknowledgement))?;
        let expires_at = now_ms() + SESSION_TTL.as_millis() as u64;
        let session = uuid::Uuid::new_v4().to_string();
        let mut state = wallet.native.0.lock().unwrap();
        state.prune(now_ms());
        if state.sessions.len() >= MAX_SESSIONS {
            return None;
        }
        let used = HashMap::new();
        state
            .sessions
            .insert(session.clone(), Session { fingerprint: fingerprint.clone(), key: self.key, expires_at, used });
        let message = json!({
            "step": "authenticated",
            "sessionId": session,
            "expiresAt": expires_at,
            "fingerprint": fingerprint,
            "transcript": acknowledgement,
            "signature": signature,
        });
        Some(Authenticated { session, fingerprint, message })
    }
}

impl Wallet {
    pub(super) fn issue_native_challenge(&self, hello: Value) -> Option<Value> {
        let challenge = Challenge::issue(self, hello)?;
        let message = challenge.message.clone();
        let mut state = self.native.0.lock().unwrap();
        state.prune(now_ms());
        if state.challenges.len() >= MAX_CHALLENGES {
            return None;
        }
        state.challenges.insert(challenge.transcript.challenge_id.clone(), challenge);
        Some(message)
    }

    pub(super) async fn finish_native_challenge(&self, answer: Value) -> Option<Value> {
        let id = answer["transcript"]["challengeId"].as_str()?;
        let challenge = self.native.0.lock().unwrap().challenges.remove(id)?;
        Some(challenge.finish(self, answer).await?.message)
    }

    /// The session and the program that signed this request, if it did so just now and for the first time.
    pub(super) fn check_native_request(&self, proof: Value, path: &str, body: &[u8]) -> Option<(String, String)> {
        let mut proof: Proof = serde_json::from_value(proof).ok()?;
        let signature = proof.signature.take()?;
        let now = now_ms();
        let mut state = self.native.0.lock().unwrap();
        state.prune(now);
        let session = state.sessions.get_mut(&proof.session_id)?;
        session.used.retain(|_, expires_at| *expires_at > now);
        let valid = proof.protocol == PROTOCOL
            && proof.version == VERSION
            && proof.role == ChannelRole::Rpc
            && unb64::<32>(&proof.request_nonce).is_some()
            && proof.expires_at > now
            && proof.expires_at <= session.expires_at.min(now + REQUEST_TTL_MS)
            && proof.path == path
            && proof.body_sha256 == alloy_primitives::hex::encode(Sha256::digest(body))
            && !session.used.contains_key(&proof.request_nonce);
        let bytes = [DOMAIN.as_bytes(), &serde_json::to_vec(&proof).ok()?].concat();
        if !valid || !session.key.verify(&bytes, &signature) {
            return None;
        }
        if session.used.len() >= MAX_REPLAYS {
            state.sessions.remove(&proof.session_id);
            return None;
        }
        session.used.insert(proof.request_nonce, proof.expires_at);
        Some((proof.session_id, session.fingerprint.clone()))
    }

    /// Forgets a local program, its sessions and what its requests were allowed to do.
    pub fn revoke_native(&self, fingerprint: &str) {
        self.update(|main| main.native_peer_credentials.remove(fingerprint));
        self.native.0.lock().unwrap().sessions.retain(|_, session| session.fingerprint != fingerprint);
        self.revoke_origins(fingerprint, &HashSet::from([invoker(fingerprint).origin_id(NAME)]));
    }
}

pub fn invoker(fingerprint: &str) -> Invoker {
    Invoker::Native { source_id: fingerprint.into() }
}
