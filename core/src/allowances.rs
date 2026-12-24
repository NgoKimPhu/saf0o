//! Token allowances the user gave through this wallet: what is still allowed, and taking it back.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use alloy_primitives::{Address, B256, Bytes, U256, hex};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    Wallet,
    abi::{self, Action},
    now_ms,
    operation::{Call, Operation, Token},
    rpc::{RpcError, RpcResult},
    state::Main,
};

const FIELD: &str = "observedTokenApprovals";
const MAX_OBSERVED: usize = 500;
const RETENTION_MS: u64 = 365 * 24 * 60 * 60 * 1000;
/// An older reading is not shown: a spender may have used the allowance since.
const CHECK_LIFETIME_MS: u64 = 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Observed {
    pub id: String,
    pub account: Address,
    pub chain_id: u64,
    pub token: Address,
    pub spender: Address,
    transaction_hash: B256,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submitted_transaction_hash: Option<B256>,
    pub observed_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Current(U256),
    Unchecked,
    Unavailable,
    NetworkOff,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Allowance {
    pub observed: Observed,
    pub status: Status,
    pub token: Option<Token>,
}

/// Readings of the current allowances. `epoch` grows when something may have changed them, so that a reading
/// that started earlier is thrown away.
#[derive(Default)]
pub(crate) struct Checks {
    epoch: u64,
    found: HashMap<String, (Option<U256>, u64)>,
}

fn failed(message: &str) -> RpcError {
    RpcError::new(-32000, message)
}

fn identifier(account: Address, chain: u64, token: Address, spender: Address) -> String {
    hex::encode(Sha256::digest(format!("{account:?}:{chain}:{token:?}:{spender:?}").to_lowercase()))
}

/// Newest first, without damaged, foreign, old or double entries.
fn observed(main: &Main, now: u64) -> Vec<Observed> {
    let stored = main.rest.get(FIELD).and_then(|all| all.as_array()).into_iter().flatten();
    let mut all: Vec<Observed> = stored
        .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
        .filter(|entry: &Observed| {
            entry.id == identifier(entry.account, entry.chain_id, entry.token, entry.spender)
                && entry.observed_at <= now
                && now - entry.observed_at < RETENTION_MS
        })
        .collect();
    all.sort_by_key(|entry| std::cmp::Reverse(entry.observed_at));
    let mut seen = std::collections::HashSet::new();
    all.retain(|entry| seen.insert(entry.id.clone()));
    all.truncate(MAX_OBSERVED);
    all
}

fn allowance_call(entry: &Observed) -> (Address, Bytes) {
    (entry.token, abi::encode(hex!("dd62ed3e"), &[entry.account.into_word(), entry.spender.into_word()]))
}

impl Wallet {
    /// Remembers the approvals in a transaction that was sent. Inside a batch each call counts.
    pub(crate) fn observe_allowances(&self, operation: &Operation, hash: B256) {
        let given = operation.actions().filter_map(|(_, action)| match action {
            Some(Action::Approve { token, spender, permit2: false, .. }) => Some((token, spender)),
            _ => None,
        });
        let now = now_ms();
        let entries: Vec<Observed> = given
            .map(|(token, spender)| Observed {
                id: identifier(operation.account, operation.chain, token, spender),
                account: operation.account,
                chain_id: operation.chain,
                token,
                spender,
                transaction_hash: hash,
                submitted_transaction_hash: Some(hash),
                observed_at: now,
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        self.update(|main| {
            let mut all = observed(main, now);
            all.retain(|old| entries.iter().all(|new| new.id != old.id));
            all.splice(0..0, entries);
            all.truncate(MAX_OBSERVED);
            main.rest.insert(FIELD.into(), json!(all));
        });
        self.forget_allowance_checks();
    }

    pub(crate) fn forget_allowance_checks(&self) {
        let mut checks = self.allowance_checks.lock().unwrap();
        checks.epoch += 1;
        checks.found.clear();
    }

    pub fn allowances(&self, account: Address) -> Vec<Allowance> {
        let now = now_ms();
        let (mut all, on) = self.read(|main| {
            let on: Vec<u64> = main.enabled_chains().iter().map(|chain| chain.id).collect();
            (observed(main, now), on)
        });
        all.retain(|entry| entry.account == account);
        let checks = self.allowance_checks.lock().unwrap();
        let tokens = self.tokens.lock().unwrap();
        let view = |entry: Observed| {
            let status = match checks.found.get(&entry.id) {
                _ if !on.contains(&entry.chain_id) => Status::NetworkOff,
                Some((amount, at)) if now.saturating_sub(*at) <= CHECK_LIFETIME_MS => {
                    amount.map_or(Status::Unavailable, Status::Current)
                }
                _ => Status::Unchecked,
            };
            let token = tokens.get(&(entry.chain_id, entry.token)).cloned();
            Allowance { observed: entry, status, token }
        };
        all.into_iter().map(view).collect()
    }

    /// Reads the current allowances from the enabled networks.
    pub async fn refresh_allowances(&self, account: Address) {
        let epoch = self.allowance_checks.lock().unwrap().epoch;
        let mut chains: BTreeMap<u64, Vec<Observed>> = BTreeMap::new();
        for allowance in self.allowances(account) {
            if allowance.status != Status::NetworkOff {
                chains.entry(allowance.observed.chain_id).or_default().push(allowance.observed);
            }
        }
        let read = async |(chain, entries): (u64, Vec<Observed>)| {
            let calls: Vec<_> = entries.iter().map(allowance_call).collect();
            let names = futures_util::future::join_all(entries.iter().map(|entry| self.token(chain, entry.token)));
            let (amounts, _) = tokio::join!(self.numbers(chain, &calls, "latest"), names);
            let amounts = amounts.unwrap_or_else(|_| vec![None; entries.len()]);
            let now = now_ms();
            let mut checks = self.allowance_checks.lock().unwrap();
            if checks.epoch == epoch {
                checks.found.extend(entries.into_iter().zip(amounts).map(|(entry, amount)| (entry.id, (amount, now))));
            }
        };
        futures_util::future::join_all(chains.into_iter().map(read)).await;
        self.emit(crate::wallet::Event::Changed);
    }

    /// Prepares setting an allowance to zero, after a new look at what it is now.
    pub async fn propose_revocation(self: &Arc<Self>, account: Address, id: &str) -> RpcResult<String> {
        let entry = self.allowances(account).into_iter().find(|allowance| allowance.observed.id == id);
        let entry = entry.ok_or_else(|| failed("This approval is no longer in the list"))?.observed;
        let (to, data) = allowance_call(&entry);
        let call = json!([{ "to": to, "data": data }, "latest"]);
        let now = self.chains.quantity(entry.chain_id, "eth_call", call).await;
        if now.map_err(|_| failed("The network could not read the allowance. Try again"))?.is_zero() {
            return Err(failed("There is no allowance to revoke"));
        }
        let data = abi::encode(hex!("095ea7b3"), &[entry.spender.into_word(), B256::ZERO]);
        let call = Call { to: Some(entry.token), value: U256::ZERO, data };
        self.propose(Operation::new(entry.chain_id, account, vec![call])).await
    }

    /// Empties the list of an account. This changes nothing on chain.
    pub fn clear_allowances(&self, account: Address) {
        self.update(|main| {
            let mut all = observed(main, now_ms());
            all.retain(|entry| entry.account != account);
            main.rest.insert(FIELD.into(), json!(all));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_approvals_keep_the_electron_format_and_bad_ones_are_left_out() {
        let [account, token, spender] = [0xaa, 2, 3].map(Address::repeat_byte);
        // sha256("0xaa…:1:0x02…:0x03…"), as the Electron app computes it.
        let plain = format!("0x{}:1:0x{}:0x{}", "aa".repeat(20), "02".repeat(20), "03".repeat(20));
        let id = hex::encode(Sha256::digest(plain));
        let entry = json!({ "id": id, "account": account, "chainId": 1, "token": token, "spender": spender,
                            "transactionHash": B256::ZERO, "observedAt": 1000 });
        let mut foreign = entry.clone();
        foreign["account"] = json!(token);
        let mut future = entry.clone();
        future["observedAt"] = json!(3000);
        let mut main = Main::default();
        main.rest.insert(FIELD.into(), json!([foreign, "x", future, entry, entry]));
        assert_eq!(json!(observed(&main, 2000)), json!([entry]));
        assert!(observed(&main, 1000 + RETENTION_MS).iter().all(|entry| entry.observed_at == 3000));
    }
}
