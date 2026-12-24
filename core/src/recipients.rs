//! Addresses the user sent to before. They fill the send screen, and they reveal imitations: an attacker makes
//! an address with the same first and last digits as one the user knows.

use alloy_primitives::{Address, hex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Wallet,
    abi::Action,
    history::{Record, State},
    now_ms,
    operation::Operation,
    origin::Invoker,
    state::Main,
};

const MEMORY: &str = "outboundAddressMemory";
const RECENT: &str = "recentRecipientUses";
const REMEMBER: &str = "rememberRecentRecipients";
const MAX_MEMORY: usize = 500;
const MAX_RECENT: usize = 50;
const RETENTION_MS: u64 = 365 * 24 * 60 * 60 * 1000;

/// Only the ends and a hash: the profile must not become a readable list of everyone the user paid.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Known {
    digest: String,
    prefix: String,
    suffix: String,
    last_submitted_at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Use {
    operation_id: String,
    address: Address,
    confirmed_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Familiar {
    /// The user gave it a name, or sent to it before.
    Known,
    New,
    /// New, but with the ends of an address the user sent to before.
    Lookalike,
}

fn fingerprint(profile: &str, address: Address, now: u64) -> Known {
    let text = format!("{address:?}").to_lowercase();
    Known {
        digest: hex::encode(Sha256::digest(format!("saf0o-address-safety-v1:{profile}:{text}"))),
        prefix: text[2..6].into(),
        suffix: text[38..].into(),
        last_submitted_at: now,
    }
}

/// Who gets something or a permission from these calls.
pub(crate) fn receivers(operation: &Operation) -> Vec<Address> {
    let receiver = operation.actions().filter_map(|(call, action)| match action {
        Some(Action::Transfer { to, .. }) => Some(to),
        Some(Action::Approve { spender, .. }) => Some(spender),
        Some(Action::ApproveAll { operator, .. }) => Some(operator),
        Some(Action::RevokeAll { .. }) => None,
        None => call.to,
    });
    let mut all: Vec<Address> = receiver.filter(|to| *to != operation.account && *to != operation.sender).collect();
    all.sort_unstable();
    all.dedup();
    all
}

impl Main {
    fn memory(&self, now: u64) -> Vec<Known> {
        let stored = self.rest.get(MEMORY).and_then(Value::as_object).into_iter().flatten();
        let mut all: Vec<Known> = stored
            .filter_map(|(_, entry)| serde_json::from_value(entry.clone()).ok())
            .filter(|entry: &Known| now.saturating_sub(entry.last_submitted_at) <= RETENTION_MS)
            .collect();
        all.sort_by_key(|entry| std::cmp::Reverse(entry.last_submitted_at));
        all.truncate(MAX_MEMORY);
        all
    }

    fn uses(&self, now: u64) -> Vec<Use> {
        let stored = self.rest.get(RECENT).and_then(Value::as_array).into_iter().flatten();
        let mut all: Vec<Use> = stored
            .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
            .filter(|entry: &Use| now.saturating_sub(entry.confirmed_at) <= RETENTION_MS)
            .collect();
        all.sort_by_key(|entry| std::cmp::Reverse(entry.confirmed_at));
        all.truncate(MAX_RECENT);
        all
    }

    fn remembers_recipients(&self) -> bool {
        self.rest.get(REMEMBER).is_some_and(|on| on == true)
    }

    pub(crate) fn familiar(&self, address: Address, now: u64) -> Familiar {
        let profile = self.rest.get("instanceId").and_then(Value::as_str).unwrap_or_default();
        let this = fingerprint(profile, address, now);
        let memory = self.memory(now);
        if self.name_of(address).is_some() || memory.iter().any(|known| known.digest == this.digest) {
            return Familiar::Known;
        }
        let imitates = |known: &Known| known.prefix == this.prefix && known.suffix == this.suffix;
        if memory.iter().any(imitates) { Familiar::Lookalike } else { Familiar::New }
    }

    /// Takes note of a transaction that reached its end, or forgets one that a block replacement took back.
    pub(crate) fn remember_recipients(&mut self, record: &Record, now: u64) {
        let receivers = receivers(&record.operation);
        let mut uses = self.uses(now);
        uses.retain(|entry| entry.operation_id != record.id);
        if record.state == State::Confirmed {
            let own = record.origin_id == Invoker::Internal.origin_id("saf0o-internal");
            let sends = record.operation.actions().all(|(call, action)| match action {
                Some(Action::Transfer { from, .. }) => from.is_none(),
                Some(_) => false,
                None => call.data.is_empty(),
            });
            if let [address] = receivers[..]
                && own
                && sends
                && self.remembers_recipients()
            {
                uses.insert(0, Use { operation_id: record.id.clone(), address, confirmed_at: now });
                uses.truncate(MAX_RECENT);
            }
            let profile = self.rest.entry("instanceId").or_insert_with(|| json!(uuid::Uuid::new_v4().to_string()));
            let profile = profile.as_str().unwrap_or_default().to_owned();
            let mut memory = self.memory(now);
            for address in receivers {
                let known = fingerprint(&profile, address, now);
                memory.retain(|old| old.digest != known.digest);
                memory.insert(0, known);
            }
            memory.truncate(MAX_MEMORY);
            let memory = memory.into_iter().map(|known| (known.digest.clone(), json!(known))).collect();
            self.rest.insert(MEMORY.into(), Value::Object(memory));
        }
        self.rest.insert(RECENT.into(), json!(uses));
    }

    pub(crate) fn forget_recipients(&mut self) {
        self.rest.insert(MEMORY.into(), json!({}));
        self.rest.insert(RECENT.into(), json!([]));
    }

    /// Newest first, each address once.
    pub fn recent_recipients(&self) -> Vec<Address> {
        let mut all = Vec::new();
        for entry in self.uses(now_ms()).into_iter().filter(|_| self.remembers_recipients()) {
            if !all.contains(&entry.address) {
                all.push(entry.address);
            }
        }
        all
    }
}

impl Wallet {
    /// Turning it off also empties the list.
    pub fn set_remember_recipients(&self, on: bool) {
        self.update(|main| {
            main.rest.insert(REMEMBER.into(), on.into());
            if !on {
                main.rest.insert(RECENT.into(), json!([]));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{assets::transfer, history};
    use alloy_primitives::{U256, address};

    const FRIEND: Address = address!("1234aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa5678");
    const IMITATION: Address = address!("1234bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb5678");

    fn sent(token: Option<Address>, state: State) -> Record {
        let call = transfer(token, FRIEND, U256::from(1));
        let operation = Operation::new(1, Address::repeat_byte(9), vec![call]);
        let origin = Invoker::Internal.origin_id("saf0o-internal");
        history::tests::sent("a", &origin, operation, state)
    }

    #[test]
    fn an_address_that_imitates_an_earlier_recipient_is_found() {
        let mut main = Main::default();
        assert_eq!(main.familiar(FRIEND, 10), Familiar::New);
        main.remember_recipients(&sent(Some(Address::repeat_byte(1)), State::Failed), 10);
        assert_eq!(main.familiar(FRIEND, 10), Familiar::New, "a failed transfer proves nothing");
        main.remember_recipients(&sent(Some(Address::repeat_byte(1)), State::Confirmed), 10);
        assert_eq!(main.familiar(FRIEND, 10), Familiar::Known);
        assert_eq!(main.familiar(IMITATION, 10), Familiar::Lookalike);
        assert!(!main.rest[MEMORY].to_string().contains("aaaaaaaa"), "the address itself is not stored");
        assert_eq!(main.familiar(IMITATION, 11 + RETENTION_MS), Familiar::New);
    }

    #[test]
    fn the_memory_of_the_electron_app_is_understood() {
        let profile = "1c5cf3b5-6b6c-4b1c-9f0f-3f3c1f7a2b11";
        let text = format!("saf0o-address-safety-v1:{profile}:0x1234aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa5678");
        let digest = hex::encode(Sha256::digest(text));
        let mut main = Main::default();
        main.rest.insert("instanceId".into(), profile.into());
        let entry = json!({ "digest": digest, "prefix": "1234", "suffix": "5678", "lastSubmittedAt": 5 });
        main.rest.insert(MEMORY.into(), json!({ digest: entry }));
        assert_eq!((main.familiar(FRIEND, 6), main.familiar(IMITATION, 6)), (Familiar::Known, Familiar::Lookalike));
    }

    #[test]
    fn recipients_are_listed_only_when_the_user_wants_it() {
        let mut main = Main::default();
        main.remember_recipients(&sent(None, State::Confirmed), now_ms());
        main.rest.insert(REMEMBER.into(), true.into());
        assert!(main.recent_recipients().is_empty());
        main.remember_recipients(&sent(None, State::Confirmed), now_ms());
        assert_eq!(main.recent_recipients(), [FRIEND]);
        main.remember_recipients(&sent(None, State::Pending), now_ms());
        assert!(main.recent_recipients().is_empty(), "a block replacement took the payment back");
    }
}
