//! Transactions the wallet sent: what they were, and what became of them.

use std::sync::{Arc, Weak};

use alloy_primitives::{Address, B256, Bytes, U256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast::{Receiver, error::RecvError};

use crate::{
    Wallet,
    abi::Action,
    now_ms,
    operation::{Mode, Operation},
    rpc::{RpcError, RpcResult, quantity},
    tx::Signed,
    wallet::Event,
};

const MAX_RECORDS: usize = 500;
const MAX_AGE_MS: u64 = 90 * 24 * 60 * 60 * 1000;
/// A transaction the network refused, and that never appeared, counts as failed after this long.
const LOST_AFTER_MS: u64 = 10 * 60 * 1000;
/// The user hears about a transaction that takes longer than this.
const SLOW_AFTER_MS: u64 = 5 * 60 * 1000;
/// Results are checked again for this long, because a block can be replaced.
const SETTLED_AFTER_MS: u64 = 10 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Pending,
    Confirmed,
    /// Mined, but it changed nothing except the fee. In a batch: at least one call did.
    Failed,
    /// Another transaction used the nonce.
    Replaced,
    /// The network never took it.
    Lost,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sent {
    pub hash: B256,
    pub nonce: u64,
    raw: Bytes,
    /// A node took it.
    pub accepted: bool,
    /// Why a node refused it.
    pub error: Option<String>,
    pub receipt: Option<Value>,
}

impl Sent {
    pub(crate) fn new(nonce: u64, signed: &Signed) -> Self {
        Self { hash: signed.hash, nonce, raw: signed.raw.clone(), accepted: false, error: None, receipt: None }
    }

    fn succeeded(&self) -> Option<bool> {
        self.receipt.as_ref().map(|receipt| receipt["status"] == "0x1")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub origin_id: String,
    pub origin: String,
    pub operation: Operation,
    pub sent: Vec<Sent>,
    pub state: State,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Keeps the fields EIP-5792 asks for, and only from a receipt that is really for this transaction.
fn parse_receipt(receipt: &Value, hash: B256) -> Option<Value> {
    let found: B256 = serde_json::from_value(receipt["transactionHash"].clone()).ok()?;
    if found != hash || !matches!(receipt["status"].as_str(), Some("0x0" | "0x1")) || !receipt["blockHash"].is_string()
    {
        return None;
    }
    let logs = receipt["logs"].as_array()?.iter();
    let logs: Vec<Value> =
        logs.map(|log| json!({ "address": log["address"], "data": log["data"], "topics": log["topics"] })).collect();
    let mut kept = json!({ "logs": logs });
    for field in
        ["status", "blockHash", "blockNumber", "gasUsed", "transactionHash", "effectiveGasPrice", "contractAddress"]
    {
        if !receipt[field].is_null() {
            kept[field] = receipt[field].clone();
        }
    }
    Some(kept)
}

/// The record's state from what the network said. `next_nonce` is the sender's next unused nonce.
fn judge(record: &Record, next_nonce: u64, now: u64) -> State {
    let results: Vec<_> = record.sent.iter().map(Sent::succeeded).collect();
    if results.iter().all(Option::is_some) {
        let complete = record.operation.mode != Mode::Direct || results.len() == record.operation.calls.len();
        return if complete && results.iter().all(|ok| *ok == Some(true)) { State::Confirmed } else { State::Failed };
    }
    let open = |sent: &&Sent| sent.receipt.is_none();
    if record.sent.iter().filter(open).any(|sent| sent.nonce < next_nonce) {
        return State::Replaced;
    }
    let refused = record.sent.iter().filter(open).all(|sent| !sent.accepted && sent.error.is_some());
    if refused && now.saturating_sub(record.created_at) > LOST_AFTER_MS { State::Lost } else { State::Pending }
}

pub(crate) async fn follow_blocks(wallet: Weak<Wallet>, mut events: Receiver<Event>) {
    loop {
        match events.recv().await {
            Ok(Event::Block { chain }) => {
                let Some(wallet) = wallet.upgrade() else { return };
                wallet.chains.watch_price(chain).await;
                tokio::join!(wallet.refresh_fees(chain), wallet.check_history(chain));
            }
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return,
        }
    }
}

/// Fast networks include a transaction long before the next block check, so look more often at first.
pub(crate) async fn follow_closely(wallet: Weak<Wallet>, id: String) {
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let Some(wallet) = wallet.upgrade() else { return };
        match wallet.record(&id).filter(|record| record.state == State::Pending) {
            Some(record) => wallet.check_history(record.operation.chain).await,
            None => return,
        }
    }
}

impl Wallet {
    pub fn record(&self, id: &str) -> Option<Record> {
        self.read(|main| main.history.get(id).cloned())
    }

    /// Looks for results of open transactions, and for results that a block replacement took back.
    async fn check_history(self: &Arc<Self>, chain: u64) {
        let now = now_ms();
        let unsettled = |record: &&Record| {
            record.operation.chain == chain
                && (record.state == State::Pending
                    || record.state != State::Lost && now.saturating_sub(record.updated_at) < SETTLED_AFTER_MS)
        };
        let records: Vec<Record> = self.read(|main| main.history.values().filter(unsettled).cloned().collect());
        for mut record in records {
            let before = record.state;
            // The nonce first: a transaction mined between the two calls must not look replaced.
            let sender = json!([record.operation.sender, "latest"]);
            let Ok(nonce) = self.chains.quantity(chain, "eth_getTransactionCount", sender).await else { return };
            let mut complete = true;
            for sent in &mut record.sent {
                let receipt = self.chains.request(chain, "eth_getTransactionReceipt", json!([sent.hash])).await;
                match receipt {
                    Ok(receipt) => sent.receipt = parse_receipt(&receipt, sent.hash),
                    Err(_) => complete = false,
                }
                if sent.receipt.is_none() && !sent.accepted {
                    // The first try may have been lost on the way. Sending the same bytes again is harmless.
                    let again = self.chains.request(chain, "eth_sendRawTransaction", json!([sent.raw])).await;
                    sent.accepted = again.is_ok_and(|hash| hash == json!(sent.hash));
                }
            }
            if !complete {
                continue;
            }
            record.state = judge(&record, nonce.saturating_to(), now);
            let changed = record.state != before;
            if changed {
                record.updated_at = now;
            }
            let (id, state, operation) = (record.id.clone(), record.state, record.operation.clone());
            let created = record.created_at;
            if changed {
                self.update(|main| main.remember_recipients(&record, now));
            }
            if self.read(|main| main.history.get(&id) != Some(&record)) {
                self.update(|main| main.history.insert(id.clone(), record));
            }
            if changed {
                self.forget_allowance_checks();
                if operation.actions().any(|(_, action)| matches!(action, Some(Action::Approve { .. }))) {
                    self.refresh_allowances(operation.account).await;
                }
            }
            if state == State::Pending
                && now.saturating_sub(created) >= SLOW_AFTER_MS
                && self.slow.lock().unwrap().insert(id.clone())
            {
                self.emit(Event::Slow(id.clone()));
            }
            if changed && state != State::Pending {
                self.emit(Event::Finished(id));
            }
        }
        self.prune_history(now);
    }

    fn prune_history(&self, now: u64) {
        let old =
            |record: &Record| record.state != State::Pending && now.saturating_sub(record.updated_at) > MAX_AGE_MS;
        if self.read(|main| main.history.len() <= MAX_RECORDS && !main.history.values().any(old)) {
            return;
        }
        self.update(|main| {
            main.history.retain(|_, record| !old(record));
            let mut ages: Vec<_> = main.history.values().map(|record| (record.created_at, record.id.clone())).collect();
            ages.sort_unstable();
            for (_, id) in ages.iter().take(ages.len().saturating_sub(MAX_RECORDS)) {
                main.history.remove(id);
            }
        });
    }

    /// The batch an app sent under this id.
    pub(crate) fn batch(&self, origin_id: &str, account: Address, id: &str) -> Option<Record> {
        self.read(|main| {
            let matches = |record: &&Record| {
                record.origin_id == origin_id
                    && record.operation.account == account
                    && record.operation.batch.as_deref() == Some(id)
            };
            main.history.values().find(matches).cloned()
        })
    }

    pub(crate) fn calls_status(&self, origin_id: &str, params: &Value) -> RpcResult {
        let [id]: [String; 1] = serde_json::from_value(params.clone()).map_err(RpcError::invalid_params)?;
        let account = self.read(|main| main.current_account()).and_then(|account| account.parse().ok());
        let record = account.and_then(|account| self.batch(origin_id, account, &id));
        record.map(|record| batch_status(&record)).ok_or_else(|| RpcError::new(5730, "Unknown bundle id"))
    }
}

fn batch_status(record: &Record) -> Value {
    let receipts: Vec<_> = record.sent.iter().filter_map(|sent| sent.receipt.clone()).collect();
    let ok = receipts.iter().filter(|receipt| receipt["status"] == "0x1").count();
    let status = match record.state {
        State::Pending => 100,
        State::Confirmed => 200,
        State::Replaced | State::Lost if receipts.is_empty() => 400,
        State::Failed if ok == 0 && record.sent.len() == receipts.len() => 500,
        _ => 600,
    };
    let operation = &record.operation;
    let mut result = json!({
        "version": "2.0.0",
        "id": operation.batch,
        "chainId": quantity(operation.chain),
        "status": status,
        "atomic": operation.mode != Mode::Direct,
    });
    if !receipts.is_empty() {
        result["receipts"] = json!(receipts);
    }
    result
}

/// Total fee paid, from the receipts.
pub fn paid_fee(record: &Record) -> Option<U256> {
    record.sent.iter().try_fold(U256::ZERO, |sum, sent| {
        let receipt = sent.receipt.as_ref()?;
        let price = crate::gas::parse_quantity(&receipt["effectiveGasPrice"])?;
        sum.checked_add(crate::gas::parse_quantity(&receipt["gasUsed"])?.checked_mul(price)?)
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::operation::Call;

    pub(crate) fn sent(id: &str, origin: &str, operation: Operation, state: State) -> Record {
        Record { id: id.into(), origin_id: origin.into(), operation, state, ..record(1) }
    }

    fn record(calls: usize) -> Record {
        let call = Call { to: Some(Address::ZERO), value: U256::ZERO, data: Bytes::new() };
        let sent = |nonce| {
            let signed = Signed { raw: Bytes::new(), hash: B256::with_last_byte(nonce as u8) };
            Sent { accepted: true, ..Sent::new(nonce, &signed) }
        };
        Record {
            id: "a".into(),
            origin_id: "o".into(),
            origin: "o".into(),
            operation: Operation::new(1, Address::ZERO, vec![call; calls]),
            sent: (5..5 + calls as u64).map(sent).collect(),
            state: State::Pending,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn a_transaction_ends_only_on_proof() {
        let mut one = record(1);
        assert_eq!(judge(&one, 5, u64::MAX), State::Pending);
        assert_eq!(judge(&one, 6, 0), State::Replaced);
        one.sent[0].receipt = Some(json!({ "status": "0x1" }));
        assert_eq!(judge(&one, 6, 0), State::Confirmed);
        one.sent[0].receipt = Some(json!({ "status": "0x0" }));
        assert_eq!(judge(&one, 6, 0), State::Failed);

        let mut refused = record(1);
        (refused.sent[0].accepted, refused.sent[0].error) = (false, Some("underpriced".into()));
        assert_eq!(judge(&refused, 5, LOST_AFTER_MS), State::Pending);
        assert_eq!(judge(&refused, 5, LOST_AFTER_MS + 1), State::Lost);
    }

    #[test]
    fn a_batch_that_stopped_halfway_is_not_a_success() {
        let mut batch = record(2);
        batch.sent.truncate(1);
        batch.sent[0].receipt = Some(json!({ "status": "0x1" }));
        batch.state = judge(&batch, 6, 0);
        assert_eq!(batch.state, State::Failed);
        assert_eq!(batch_status(&batch)["status"], 600);
    }

    #[test]
    fn a_receipt_for_another_transaction_is_ignored() {
        let hash = B256::repeat_byte(1);
        let mut receipt = json!({ "transactionHash": hash, "status": "0x1", "blockHash": hash, "logs": [], "x": 1 });
        assert!(parse_receipt(&receipt, hash).unwrap()["x"].is_null());
        assert!(parse_receipt(&receipt, B256::ZERO).is_none());
        receipt["status"] = Value::Null;
        assert!(parse_receipt(&receipt, hash).is_none());
    }
}
