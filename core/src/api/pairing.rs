//! Which companion installs the user trusts. A new one needs a yes in the wallet, once, on its control channel.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::peer_auth::KeyBundle;
use crate::{
    now_ms,
    wallet::{Event, Wallet},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Credential {
    pub protocol_version: u64,
    pub installation_id: String,
    pub public_keys: KeyBundle,
    pub fingerprint: String,
    pub paired_at: u64,
}

impl Credential {
    fn same_keys(&self, other: &Self) -> bool {
        self.installation_id == other.installation_id
            && self.fingerprint == other.fingerprint
            && self.public_keys == other.public_keys
    }
}

/// Shown in the pairing dialog. The user compares the code with the one the other side shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub installation_id: String,
    pub code: String,
    pub name: &'static str,
}

struct Active {
    candidate: Candidate,
    answer: Arc<watch::Sender<Option<bool>>>,
}

#[derive(Default)]
struct State {
    active: Option<Active>,
    rejected: HashSet<String>,
}

#[derive(Default)]
pub struct Pairing(Mutex<State>);

impl Wallet {
    pub fn pairing_candidate(&self) -> Option<Candidate> {
        let state = self.pairing.0.lock().unwrap();
        state.active.as_ref().map(|active| active.candidate.clone())
    }

    /// Whether this companion may finish authentication. Dropping the future withdraws the question.
    pub(super) async fn authorize_companion(
        &self,
        candidate: Candidate,
        credential: &Credential,
        may_pair: bool,
    ) -> bool {
        let known = self.read(|main| {
            main.extension_credentials.get(&credential.fingerprint).is_some_and(|stored| stored.same_keys(credential))
        });
        known || may_pair && self.ask_pairing(candidate).await
    }

    /// Asks the user about someone new. Dropping the future withdraws the question.
    pub(super) async fn ask_pairing(&self, candidate: Candidate) -> bool {
        let (answer, mut receiver) = {
            let mut state = self.pairing.0.lock().unwrap();
            // One question at a time, and a rejected install stays rejected until the wallet restarts.
            if state.active.is_some() || state.rejected.contains(&candidate.installation_id) {
                return false;
            }
            let (sender, receiver) = watch::channel(None);
            let sender = Arc::new(sender);
            state.active = Some(Active { candidate, answer: sender.clone() });
            (sender, receiver)
        };
        let _withdraw = Withdraw { wallet: self, answer };
        self.emit(Event::Changed);
        receiver.wait_for(Option::is_some).await.is_ok_and(|answer| *answer == Some(true))
    }

    /// The user's answer. The code ties it to the dialog they saw, not to a newer question.
    pub fn answer_pairing(&self, code: &str, approved: bool) -> bool {
        let mut state = self.pairing.0.lock().unwrap();
        let Some(active) = state.active.take_if(|active| active.candidate.code == code) else { return false };
        if !approved {
            state.rejected.insert(active.candidate.installation_id);
        }
        active.answer.send_replace(Some(approved));
        true
    }

    /// Stores a companion after mutual authentication succeeded. An older key of the same install is only
    /// revoked once the new key has authenticated a second time, so a lost reply cannot lock the user out.
    pub(super) fn commit_companion(&self, credential: &Credential) {
        let replaced = self.update(|main| {
            let stored = &mut main.extension_credentials;
            if stored.get(&credential.fingerprint).is_some_and(|known| known.same_keys(credential)) {
                let old = |(key, value): (&String, &Credential)| {
                    (value.installation_id == credential.installation_id && *key != credential.fingerprint)
                        .then(|| key.clone())
                };
                return stored.iter().filter_map(old).collect::<Vec<_>>();
            }
            let paired = Credential { paired_at: now_ms(), ..credential.clone() };
            stored.insert(credential.fingerprint.clone(), paired);
            vec![]
        });
        for fingerprint in replaced {
            self.revoke_companion(&fingerprint);
        }
    }

    /// Forgets a companion: its connections, its origins' permissions and their open requests.
    pub fn revoke_companion(&self, fingerprint: &str) {
        let origins = self.update(|main| {
            main.extension_credentials.remove(fingerprint);
            let origins: HashSet<String> = main
                .origins
                .iter()
                .filter(|(_, origin)| {
                    origin.provenance == "companion" && origin.source_id.as_deref() == Some(fingerprint)
                })
                .map(|(id, _)| id.clone())
                .collect();
            origins
        });
        self.revoke_origins(fingerprint, &origins);
    }

    /// Ends the connections of a peer and takes the permissions of its apps.
    pub(super) fn revoke_origins(&self, fingerprint: &str, origins: &HashSet<String>) {
        self.update(|main| {
            for granted in main.permissions.values_mut() {
                granted.retain(|origin, _| !origins.contains(origin));
            }
        });
        self.emit(Event::PeerRevoked(fingerprint.into()));
        self.requests.reject_unapproved(&crate::rpc::RpcError::new(4100, "Origin access was revoked"), |request| {
            origins.contains(&request.origin_id)
        });
        self.emit(Event::Accounts(Some(origins.clone())));
    }
}

struct Withdraw<'a> {
    wallet: &'a Wallet,
    answer: Arc<watch::Sender<Option<bool>>>,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        let mut state = self.wallet.pairing.0.lock().unwrap();
        state.active.take_if(|active| Arc::ptr_eq(&active.answer, &self.answer));
        drop(state);
        self.wallet.emit(Event::Changed);
    }
}
