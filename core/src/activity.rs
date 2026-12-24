//! What happened to the accounts outside this wallet, read from the user's own nodes, and a log of the user's
//! answers to apps. Transactions the wallet sent itself are in `history`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Weak,
    time::Duration,
};

use alloy_primitives::{Address, B256, Bytes, U256, hex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    Wallet,
    gas::parse_quantity,
    history::State,
    now_ms,
    operation::{Call, Operation, Token},
    requests::{Kind, Pending},
    rpc::{RpcError, RpcResult, quantity},
    simulate::{Change, net_changes},
    state::Main,
    wallet::Event,
};

const VISIBLE: Duration = Duration::from_secs(15);
const HIDDEN: Duration = Duration::from_secs(60);
/// Younger blocks are often replaced.
const CONFIRMATIONS: u64 = 2;
/// How far a replaced block sends the scan back.
const REWIND: u64 = 64;
/// Token moves are looked up this far back after the wallet was off.
const MAX_LOG_BLOCKS: u64 = 5000;
const LOG_STEP: u64 = 1000;
/// Nodes keep old balances for 128 blocks.
const MAX_STATE_BLOCKS: u64 = 120;
const MAX_ACCOUNTS: usize = 100;
const MAX_PER_SCAN: usize = 50;
const MAX_KEPT: usize = 500;
const MAX_AGE_MS: u64 = 90 * 24 * 60 * 60 * 1000;
/// Nobody wants a notification about something older.
const NEWS_MS: u64 = 60 * 60 * 1000;

const TRANSFER: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
const TRANSFER_SINGLE: &str = "0xc3d58168c5ae7397731d063d5bbf3d657854427343f4c083240f7aacaa2d0f62";
const TRANSFER_BATCH: &str = "0x4a39dc06d4c0dbc64b70af90fd698a233a518aa5d07e595d983b8c0526c8f7fb";

/// A transaction that another wallet or another person sent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub account: Address,
    pub chain: u64,
    pub hash: B256,
    pub block: u64,
    pub at: u64,
    pub from: Address,
    pub to: Option<Address>,
    pub failed: bool,
    /// Data was sent along: more than a plain payment.
    pub call: bool,
    pub changes: Vec<Change>,
    pub tokens: BTreeMap<Address, Token>,
}

/// Where the scan of a network stopped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cursor {
    block: u64,
    hash: B256,
    balances: BTreeMap<Address, U256>,
}

/// An answer to an app, in the format of the Electron app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    pub account: String,
    pub origin: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub outcome: String,
    pub created_at: u64,
    pub completed_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub observed: Value,
}

fn invalid(what: &str) -> RpcError {
    RpcError::new(-32603, format!("Invalid {what}"))
}

fn field<T: serde::de::DeserializeOwned>(value: &Value, name: &str) -> RpcResult<T> {
    serde_json::from_value(value[name].clone()).map_err(|_| invalid(name))
}

fn number(value: &Value) -> RpcResult<u64> {
    parse_quantity(value).and_then(|number| number.try_into().ok()).ok_or_else(|| invalid("number"))
}

/// Topic filters that together find every token move from or to one of `accounts`.
fn filters(accounts: &[Address]) -> [Value; 3] {
    let own: Vec<B256> = accounts.iter().map(|account| account.into_word()).collect();
    [
        json!([[TRANSFER], own]),
        json!([[TRANSFER, TRANSFER_SINGLE, TRANSFER_BATCH], null, own]),
        json!([[TRANSFER_SINGLE, TRANSFER_BATCH], null, null, own]),
    ]
}

impl Main {
    fn cleared_at(&self) -> u64 {
        self.rest.get("activityClearedAt").and_then(Value::as_u64).unwrap_or(0)
    }

    fn own_accounts(&self) -> Vec<Address> {
        let mut all: Vec<Address> = self.accounts.keys().filter_map(|id| id.parse().ok()).collect();
        // The selected account must not be the one that is left out.
        let current = self.current_account().and_then(|account| account.parse().ok());
        all.sort_by_key(|account| Some(*account) != current);
        all.truncate(MAX_ACCOUNTS);
        all
    }

    /// The log of answers, also from the old app. Its scan results lack amounts but still say something.
    pub fn answers(&self) -> Vec<Entry> {
        let stored = self.rest.get("activity").and_then(Value::as_array).into_iter().flatten();
        stored.filter_map(|entry| serde_json::from_value(entry.clone()).ok()).collect()
    }
}

/// Runs for the life of the wallet, one network after the other.
pub(crate) async fn follow_activity(wallet: Weak<Wallet>) {
    let mut waited = HIDDEN;
    loop {
        sleep(Duration::from_secs(5)).await;
        waited += Duration::from_secs(5);
        let Some(wallet) = wallet.upgrade() else { return };
        if waited < if wallet.is_visible() { VISIBLE } else { HIDDEN } {
            continue;
        }
        waited = Duration::ZERO;
        let chains: Vec<u64> = wallet.read(|main| main.enabled_chains().iter().map(|chain| chain.id).collect());
        for chain in chains.into_iter().filter(|chain| wallet.chains.is_connected(*chain)) {
            if let Err(error) = wallet.scan_activity(chain).await {
                log::debug!("activity of chain {chain} will be read again: {}", error.code);
            }
        }
    }
}

impl Wallet {
    async fn balances_at(&self, chain: u64, accounts: &[Address], block: u64) -> RpcResult<BTreeMap<Address, U256>> {
        // Multicall3 getEthBalance(address)
        let call = |account: &Address| {
            let data = [&hex!("4d2301cc")[..], account.into_word().as_slice()].concat();
            (crate::assets::MULTICALL, Bytes::from(data))
        };
        let calls: Vec<_> = accounts.iter().map(call).collect();
        let balances = self.numbers(chain, &calls, &quantity(block)).await?;
        let known = accounts.iter().zip(balances).map(|(account, balance)| Some((*account, balance?)));
        known.collect::<Option<_>>().ok_or_else(|| invalid("balances"))
    }

    async fn header(&self, chain: u64, block: u64) -> RpcResult<(B256, u64)> {
        let header = self.chains.request(chain, "eth_getBlockByNumber", json!([quantity(block), false])).await?;
        if number(&header["number"])? != block {
            return Err(invalid("block"));
        }
        Ok((field(&header, "hash")?, number(&header["timestamp"])? * 1000))
    }

    /// The blocks in which a balance changed, found by halving the range. A payment in and the same amount out
    /// within one half stay unseen.
    async fn blocks_with_payments(
        &self,
        chain: u64,
        accounts: &[Address],
        from: (u64, BTreeMap<Address, U256>),
        to: (u64, BTreeMap<Address, U256>),
    ) -> RpcResult<Vec<u64>> {
        let (mut open, mut found) = (vec![(from, to)], vec![]);
        while let Some((from, to)) = open.pop() {
            let same = accounts.iter().all(|account| match (from.1.get(account), to.1.get(account)) {
                (Some(before), Some(after)) => before == after,
                // Watched only since now.
                _ => true,
            });
            if same || found.len() >= MAX_PER_SCAN {
                continue;
            }
            if to.0 - from.0 == 1 {
                found.push(to.0);
                continue;
            }
            let middle = from.0 + (to.0 - from.0) / 2;
            let between = (middle, self.balances_at(chain, accounts, middle).await?);
            open.push((from, between.clone()));
            open.push((between, to));
        }
        Ok(found)
    }

    /// Reads what happened since the last scan.
    pub async fn scan_activity(&self, chain: u64) -> RpcResult<()> {
        let accounts = self.read(Main::own_accounts);
        if accounts.is_empty() {
            return Ok(());
        }
        let head = self.chains.request(chain, "eth_blockNumber", json!([])).await?;
        let safe = number(&head)?.saturating_sub(CONFIRMATIONS);
        let Some(mut cursor) = self.read(|main| main.scans.get(&chain).cloned()) else {
            let (hash, _) = self.header(chain, safe).await?;
            let balances = self.balances_at(chain, &accounts, safe).await?;
            self.update(|main| main.scans.insert(chain, Cursor { block: safe, hash, balances }));
            return Ok(());
        };
        if safe <= cursor.block {
            return Ok(());
        }
        if self.header(chain, cursor.block).await?.0 != cursor.hash {
            // The network replaced blocks. What was in them may never have happened.
            cursor.block = cursor.block.saturating_sub(REWIND);
            cursor.balances = self.balances_at(chain, &accounts, cursor.block).await?;
            self.update(|main| main.seen.retain(|seen| seen.chain != chain || seen.block <= cursor.block));
        }

        let mut hashes: BTreeMap<B256, u64> = BTreeMap::new();
        let mut start = cursor.block.max(safe.saturating_sub(MAX_LOG_BLOCKS)) + 1;
        while start <= safe && hashes.len() < MAX_PER_SCAN {
            let end = safe.min(start + LOG_STEP - 1);
            for topics in filters(&accounts) {
                let filter = json!([{ "fromBlock": quantity(start), "toBlock": quantity(end), "topics": topics }]);
                let logs = self.chains.request(chain, "eth_getLogs", filter).await?;
                for log in logs.as_array().ok_or_else(|| invalid("logs"))? {
                    let block = number(&log["blockNumber"])?;
                    if log["removed"] != true && (start..=end).contains(&block) {
                        hashes.insert(field(log, "transactionHash")?, block);
                    }
                }
            }
            start = end + 1;
        }

        let balances = self.balances_at(chain, &accounts, safe).await?;
        let first = cursor.block.max(safe.saturating_sub(MAX_STATE_BLOCKS));
        // An older state may be gone from this node. Then only its token moves are known.
        let before = match first == cursor.block {
            true => Ok(cursor.balances.clone()),
            false => self.balances_at(chain, &accounts, first).await,
        };
        let mut blocks = vec![];
        if let Ok(before) = before {
            blocks = self
                .blocks_with_payments(chain, &accounts, (first, before), (safe, balances.clone()))
                .await
                .unwrap_or_default();
        }
        let mut transactions: HashMap<B256, Value> = HashMap::new();
        for block in blocks {
            let full = self.chains.request(chain, "eth_getBlockByNumber", json!([quantity(block), true])).await?;
            for transaction in full["transactions"].as_array().ok_or_else(|| invalid("transactions"))? {
                let party = |name: &str| field::<Address>(transaction, name).is_ok_and(|it| accounts.contains(&it));
                if party("from") || party("to") {
                    let hash: B256 = field(transaction, "hash")?;
                    hashes.insert(hash, block);
                    transactions.insert(hash, transaction.clone());
                }
            }
        }

        let mut times: HashMap<u64, u64> = HashMap::new();
        let mut found = Vec::new();
        // The newest matter most when a flood of worthless tokens arrives.
        let mut candidates: Vec<(u64, B256)> = hashes.into_iter().map(|(hash, block)| (block, hash)).collect();
        candidates.sort_unstable_by(|a, b| b.cmp(a));
        for (block, hash) in candidates.into_iter().take(MAX_PER_SCAN) {
            let transaction = match transactions.remove(&hash) {
                Some(transaction) => transaction,
                None => self.chains.request(chain, "eth_getTransactionByHash", json!([hash])).await?,
            };
            let receipt = self.chains.request(chain, "eth_getTransactionReceipt", json!([hash])).await?;
            if number(&receipt["blockNumber"])? != block || field::<B256>(&receipt, "transactionHash")? != hash {
                return Err(invalid("receipt"));
            }
            let at = match times.get(&block) {
                Some(at) => *at,
                None => self.header(chain, block).await?.1,
            };
            times.insert(block, at);
            found.extend(self.judge_seen(chain, &accounts, &transaction, &receipt, block, at).await?);
        }

        let (hash, _) = self.header(chain, safe).await?;
        let now = now_ms();
        let known: HashSet<(Address, B256)> =
            self.read(|main| main.seen.iter().map(|seen| (seen.account, seen.hash)).collect());
        found.retain(|seen| !known.contains(&(seen.account, seen.hash)));
        let news = found.iter().find(|seen| now.saturating_sub(seen.at) < NEWS_MS && self.is_news(seen)).cloned();
        self.update(|main| {
            let cleared = main.cleared_at();
            main.scans.insert(chain, Cursor { block: safe, hash, balances });
            main.seen.extend(found);
            main.seen.retain(|seen| seen.at > cleared && now.saturating_sub(seen.at) < MAX_AGE_MS);
            main.seen.sort_by_key(|seen| std::cmp::Reverse(seen.at));
            main.seen.truncate(MAX_KEPT);
        });
        if let Some(seen) = news {
            self.emit(Event::Seen(Box::new(seen)));
        }
        Ok(())
    }

    /// What a transaction did, once for each own account it concerns.
    async fn judge_seen(
        &self,
        chain: u64,
        accounts: &[Address],
        transaction: &Value,
        receipt: &Value,
        block: u64,
        at: u64,
    ) -> RpcResult<Vec<Seen>> {
        let (hash, from): (B256, Address) = (field(transaction, "hash")?, field(transaction, "from")?);
        let to: Option<Address> = field(transaction, "to")?;
        let (value, input): (U256, Bytes) = (field(transaction, "value")?, field(transaction, "input")?);
        let failed = receipt["status"] != "0x1";
        let logs = receipt["logs"].as_array().ok_or_else(|| invalid("logs"))?;
        let mut found = Vec::new();
        for account in accounts {
            let ours = self.read(|main| {
                let same = |sent: &crate::history::Sent| sent.hash == hash;
                let mine = |record: &&crate::history::Record| record.sent.iter().any(same);
                let record = main.history.values().find(mine);
                record.is_some_and(|record| [record.operation.account, record.operation.sender].contains(account))
            });
            if ours {
                continue;
            }
            let mut changes = if failed { vec![] } else { net_changes(logs, *account) };
            if !failed && !value.is_zero() && (from == *account) != (to == Some(*account)) {
                changes.insert(0, Change { token: None, item: None, gain: from != *account, amount: value });
            }
            // Attackers send worthless "transfers of nothing" from addresses that imitate known ones.
            if changes.is_empty() && from != *account {
                continue;
            }
            if from == *account && !failed && to.is_some() {
                let call = Call { to, value, data: input.clone() };
                self.observe_allowances(&Operation::new(chain, *account, vec![call]), hash);
            }
            let mut tokens = BTreeMap::new();
            for token in changes.iter().filter_map(|change| change.token) {
                if let Some(info) = self.token(chain, token).await {
                    tokens.insert(token, info);
                }
            }
            let call = !input.is_empty();
            found.push(Seen { account: *account, chain, hash, block, at, from, to, failed, call, changes, tokens });
        }
        Ok(found)
    }

    /// Anyone can send a made-up token, so only coins and tokens with a price or a place in the list count.
    fn is_news(&self, seen: &Seen) -> bool {
        let id = format!("{:?}", seen.account).to_lowercase();
        let worth = |token: Address| {
            let mut held = self.holdings(&id).into_iter();
            held.any(|held| held.chain == seen.chain && held.token == Some(token) && held.price.is_some())
        };
        seen.from == seen.account || seen.changes.iter().any(|change| change.token.is_none_or(worth))
    }

    /// Writes down how a request of an app ended. Sent transactions have their own record.
    pub(crate) fn note_answer(&self, request: &Pending, accepted: bool) {
        let kind = match &request.kind {
            Kind::Access(_) => "access",
            Kind::AddChain(_) => "addChain",
            Kind::WatchToken { .. } => "addToken",
            Kind::Message(_) => "sign",
            Kind::TypedData(_) => "signTypedData",
            Kind::Operation(_) if accepted => return,
            Kind::Operation(operation) if operation.batch.is_some() => "walletCalls",
            Kind::Operation(_) => "transaction",
        };
        let now = now_ms();
        let entry = Entry {
            id: uuid::Uuid::new_v4().to_string(),
            account: request.account.to_lowercase(),
            origin: request.origin_id.clone(),
            kind: kind.into(),
            outcome: if accepted { "completed" } else { "declined" }.into(),
            created_at: now,
            completed_at: now,
            chain_id: Some(request.chain),
            observed: Value::Null,
        };
        self.update(|main| {
            let mut all = main.answers();
            all.insert(0, entry);
            all.retain(|entry| now.saturating_sub(entry.completed_at) < MAX_AGE_MS);
            all.truncate(MAX_KEPT);
            main.rest.insert("activity".into(), json!(all));
        });
    }

    /// Empties the list, except for transactions still under way, and forgets which addresses were used.
    pub fn clear_activity(&self) {
        self.update(|main| {
            main.history.retain(|_, record| record.state == State::Pending);
            main.seen.clear();
            main.rest.insert("activity".into(), json!([]));
            main.rest.insert("activityClearedAt".into(), now_ms().into());
            main.forget_recipients();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_keep_the_electron_format() {
        let stored = json!({
            "id": "5ac5eb01-7d32-4f4a-8e7f-3f0f3f3f3f3f", "account": format!("{:?}", Address::ZERO), "origin": "x",
            "type": "sign", "outcome": "completed", "createdAt": 5, "completedAt": 6, "chainId": 1,
        });
        let mut main = Main::default();
        main.rest.insert("activity".into(), json!([stored, "damaged"]));
        assert_eq!(json!(main.answers()), json!([stored]));
    }
}
