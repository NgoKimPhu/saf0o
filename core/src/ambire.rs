//! Extra keys of an account that runs Ambire code. Each one controls the whole account.

use std::sync::Arc;

use alloy_primitives::{Address, B256, U256, address, b256};
use serde_json::{Value, json};

use crate::{
    Wallet, abi,
    keys::code_hash,
    operation::{Atomic, Call, Mode, Operation, delegate_of},
    rpc::{RpcError, RpcResult, quantity},
    state::Main,
    tx,
};

/// Full control. The contract accepts any value but zero.
const CONTROL: B256 = b256!("0000000000000000000000000000000000000000000000000000000000000001");
const PRIVILEGE_CHANGED: &str = "LogPrivilegeChanged(address,bytes32)";
/// The contract's code answers for this address itself, so nothing in the account grants it anything.
const ENTRY_POINT: Address = address!("0000000071727de22e5e9d8baf0edac6f37da032");
/// Public nodes limit the range of a log query. This reaches back about four weeks on Ethereum.
const CHUNK: u64 = 2_000;
const CHUNKS: u64 = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountKey {
    pub address: Address,
    /// Signs and pays for what apps ask this account to do.
    pub signing: bool,
    /// Its private key is in this wallet.
    pub here: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountKeys {
    pub active: Vec<AccountKey>,
    /// Whether the node returned the whole history. Otherwise keys can be missing here.
    pub complete: bool,
}

fn failed(message: &str) -> RpcError {
    RpcError::new(-32000, message)
}

fn id(address: Address) -> String {
    format!("{address:?}").to_lowercase()
}

fn stored(main: &Main, field: &str, account: Address, chain: u64) -> Value {
    let entry = main.rest.get(field).and_then(|all| all.get(id(account))?.get(chain.to_string()));
    entry.cloned().unwrap_or_default()
}

fn keys_in(logs: &Value, account: Address) -> Option<Vec<Address>> {
    let parse = |log: &Value| {
        let topics: Vec<B256> = serde_json::from_value(log["topics"].clone()).ok()?;
        let from: Address = serde_json::from_value(log["address"].clone()).ok()?;
        (from == account && topics.first() == Some(&alloy_primitives::keccak256(PRIVILEGE_CHANGED))).then_some(())?;
        Some(Address::from_word(*topics.get(1)?))
    };
    logs.as_array()?.iter().map(parse).collect()
}

impl Wallet {
    pub(crate) fn signing_key(&self, chain: u64, account: Address) -> Option<Address> {
        self.read(|main| stored(main, "ambireSigningKeys", account, chain)).as_str()?.parse().ok()
    }

    async fn key_history(&self, chain: u64, account: Address) -> (Vec<Address>, bool) {
        let logs = async |from: u64, to: u64| {
            let topic = alloy_primitives::keccak256(PRIVILEGE_CHANGED);
            let filter = json!([{ "address": account, "topics": [topic], "fromBlock": quantity(from), "toBlock": quantity(to) }]);
            let logs = self.chains.request(chain, "eth_getLogs", filter).await.ok()?;
            keys_in(&logs, account)
        };
        let Ok(latest) = self.chains.quantity(chain, "eth_blockNumber", json!([])).await else {
            return (vec![], false);
        };
        let latest = latest.saturating_to();
        if let Some(found) = logs(0, latest).await {
            return (found, true);
        }
        let (mut found, mut to) = (vec![], latest);
        for _ in 0..CHUNKS {
            let from = to.saturating_sub(CHUNK - 1);
            let Some(part) = logs(from, to).await else { return (found, false) };
            found.extend(part);
            if from == 0 {
                return (found, true);
            }
            to = from - 1;
        }
        (found, false)
    }

    /// The active keys, from what this wallet added and from the account's history. `None` when the account does
    /// not run the known Ambire code.
    pub async fn account_keys(&self, chain: u64, account: Address) -> RpcResult<Option<AccountKeys>> {
        if self.atomic_status(chain, account).await != Atomic::Supported {
            return Ok(None);
        }
        let known = self.read(|main| stored(main, "ambireKeys", account, chain));
        let known = known.as_array().into_iter().flatten().filter_map(|key| key.as_str()?.parse::<Address>().ok());
        let (mut found, complete) = self.key_history(chain, account).await;
        found.extend(known);
        found.sort_unstable();
        found.dedup();
        found.retain(|key| *key != account && *key != ENTRY_POINT);
        let signing = self.signing_key(chain, account);
        let check = async |key: Address| {
            let call = json!([{ "to": account, "data": abi::privileges(key) }, "latest"]);
            let privilege = self.chains.quantity(chain, "eth_call", call).await?;
            let key = AccountKey { address: key, signing: signing == Some(key), here: self.can_sign_for(key) };
            Ok::<_, RpcError>((!privilege.is_zero()).then_some(key))
        };
        let active = futures_util::future::try_join_all(found.into_iter().map(check)).await?;
        Ok(Some(AccountKeys { active: active.into_iter().flatten().collect(), complete }))
    }

    /// Prepares adding or removing a key for review.
    pub async fn propose_key(
        self: &Arc<Self>,
        chain: u64,
        account: Address,
        key: Address,
        add: bool,
    ) -> RpcResult<String> {
        if key.is_zero() || key == account {
            return Err(failed("This address cannot be a key of the account"));
        }
        if self.atomic_status(chain, account).await != Atomic::Supported {
            return Err(failed("This account does not run Ambire code here"));
        }
        let call = change(account, key, if add { CONTROL } else { B256::ZERO });
        let request = self.propose(Operation::new(chain, account, vec![call])).await?;
        if add {
            self.update(|main| {
                let all = main.rest.entry("ambireKeys").or_insert_with(|| json!({}));
                let keys = &mut all[id(account)][chain.to_string()];
                if !keys.is_array() {
                    *keys = json!([]);
                }
                let key = json!(id(key));
                if let Some(keys) = keys.as_array_mut().filter(|keys| !keys.contains(&key)) {
                    keys.push(key);
                }
            });
        }
        Ok(request)
    }

    /// Chooses the key that signs for the account, or the account's own key again.
    pub async fn use_key(&self, chain: u64, account: Address, key: Option<Address>) -> RpcResult<()> {
        if let Some(key) = key {
            let keys = self.account_keys(chain, account).await?.unwrap_or_default();
            if !keys.active.iter().any(|active| active.address == key && active.here) {
                return Err(failed("This wallet cannot sign with this key"));
            }
        }
        self.update(|main| {
            let all = main.rest.entry("ambireSigningKeys").or_insert_with(|| json!({}));
            all[id(account)][chain.to_string()] = json!(key.map(id));
        });
        Ok(())
    }

    /// The active keys of an account that is about to lose its code. Code that is not Ambire's has none. When the
    /// node cannot confirm the Ambire code, that is an error: "no keys" would be a guess.
    pub(crate) async fn keys_before_downgrade(&self, chain: u64, account: Address) -> RpcResult<AccountKeys> {
        if let Some(keys) = self.account_keys(chain, account).await? {
            return Ok(keys);
        }
        if delegate_of(&self.code(chain, account).await?) == Some(tx::AMBIRE) {
            return Err(failed("The network could not list the keys of this account. Try again"));
        }
        Ok(AccountKeys { active: vec![], complete: true })
    }

    /// Gives a plain account the Ambire code and does nothing else. A Trezor cannot do both at once.
    pub async fn propose_upgrade(self: &Arc<Self>, chain: u64, account: Address) -> RpcResult<String> {
        if !self.can_upgrade(chain, account) || !self.code(chain, account).await?.is_empty() {
            return Err(failed("This account cannot be upgraded on this network"));
        }
        if code_hash(&self.code(chain, tx::AMBIRE).await?) != tx::AMBIRE_CODE_HASH {
            return Err(failed("The Ambire contract does not exist on this network"));
        }
        let mut operation = Operation::new(chain, account, vec![]);
        operation.mode = Mode::Upgrade;
        self.propose(operation).await
    }

    /// Removes the smart account code, so the account is a plain one again. The contract's storage stays, so a
    /// key that is still active would get its power back with the next upgrade. Hence the keys go first.
    pub async fn propose_downgrade(self: &Arc<Self>, chain: u64, account: Address) -> RpcResult<String> {
        let keys = self.keys_before_downgrade(chain, account).await?;
        let mut operation = Operation::new(chain, account, vec![]);
        operation.mode = Mode::Downgrade;
        if !keys.active.is_empty() {
            operation.calls = keys.active.iter().map(|key| change(account, key.address, B256::ZERO)).collect();
            operation.mode = if operation.calls.len() == 1 { Mode::Direct } else { Mode::Delegated };
        }
        operation.keys_unknown = !keys.complete;
        self.propose(operation).await
    }
}

fn change(account: Address, key: Address, privilege: B256) -> Call {
    Call { to: Some(account), value: U256::ZERO, data: abi::set_privilege(key, privilege) }
}

/// The key a call adds (`true`) or removes, when the call does that.
pub fn key_change(account: Address, call: &Call) -> Option<(Address, bool)> {
    let body = call.data.strip_prefix(&abi::set_privilege(account, B256::ZERO)[..4])?;
    let (words, []) = body.as_chunks::<32>() else { return None };
    let [key, privilege] = words else { return None };
    (call.to == Some(account)).then(|| (Address::from_word(B256::from(*key)), *privilege != [0; 32]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_change_is_recognized_only_on_the_account_itself() {
        let [account, key] = [1, 2].map(Address::repeat_byte);
        assert_eq!(key_change(account, &change(account, key, CONTROL)), Some((key, true)));
        assert_eq!(key_change(account, &change(account, key, B256::ZERO)), Some((key, false)));
        assert_eq!(key_change(account, &change(key, key, CONTROL)), None);
    }

    #[test]
    fn a_strange_log_makes_the_history_incomplete() {
        let [account, key] = [1, 2].map(Address::repeat_byte);
        let topic = alloy_primitives::keccak256(PRIVILEGE_CHANGED);
        let log = |from: Address| json!({ "address": from, "topics": [topic, key.into_word()] });
        assert_eq!(keys_in(&json!([log(account)]), account), Some(vec![key]));
        assert_eq!(keys_in(&json!([log(account), log(key)]), account), None);
        assert_eq!(keys_in(&json!({ "error": "range" }), account), None);
    }
}
