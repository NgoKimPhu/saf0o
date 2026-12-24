//! Runs an operation on the node without sending it, to show what it would change.

use std::collections::BTreeMap;

use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Wallet,
    gas::parse_quantity,
    operation::{Mode, Operation, plain, upgraded_code},
};

/// Nodes report moves of the network's own coin as transfers of this token.
const NATIVE: Address = address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
const TRANSFER: B256 = b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");
const TRANSFER_SINGLE: B256 = b256!("c3d58168c5ae7397731d063d5bbf3d657854427343f4c083240f7aacaa2d0f62");

/// Net change of one asset in the account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// `None` is the network's own coin.
    pub token: Option<Address>,
    /// Set for collectibles.
    pub item: Option<U256>,
    pub gain: bool,
    pub amount: U256,
}

#[derive(Debug, Default, PartialEq)]
pub struct Simulation {
    pub gas_used: Vec<u64>,
    pub failure: Option<String>,
    pub changes: Vec<Change>,
}

impl Wallet {
    /// `None` when the node cannot simulate.
    pub(crate) async fn simulate(&self, operation: &Operation) -> Option<Simulation> {
        // A batch runs as the account, so its calls can be shown one by one.
        let from = if operation.mode == Mode::Direct { operation.sender } else { operation.account };
        let call = |call: &crate::operation::Call| json!({ "from": from, "to": call.to, "value": call.value, "input": call.data });
        let calls: Vec<Value> = operation.calls.iter().map(call).collect();
        let overrides = if operation.mode == Mode::Upgrade { upgraded_code(operation.account) } else { json!({}) };
        let params = json!([{
            "blockStateCalls": [{ "calls": calls, "stateOverrides": overrides }],
            "traceTransfers": true,
        }, "latest"]);
        let result = self.chains.request(operation.chain, "eth_simulateV1", params).await.ok()?;
        parse(&result, operation.account, calls.len())
    }
}

fn parse(result: &Value, account: Address, expected: usize) -> Option<Simulation> {
    let calls = result[0]["calls"].as_array().filter(|calls| calls.len() == expected)?;
    let mut simulation = Simulation::default();
    let mut logs = Vec::new();
    for call in calls {
        simulation.gas_used.push(parse_quantity(&call["gasUsed"])?.try_into().ok()?);
        if call["status"] != "0x1" && simulation.failure.is_none() {
            let reason = call["error"]["message"].as_str().unwrap_or("the call reverts");
            simulation.failure = Some(plain(reason));
        }
        logs.extend(call["logs"].as_array().into_iter().flatten());
    }
    simulation.changes = net_changes(logs, account);
    Some(simulation)
}

/// What an account gained and lost in total, from the logs of token moves.
pub(crate) fn net_changes<'a>(logs: impl IntoIterator<Item = &'a Value>, account: Address) -> Vec<Change> {
    let mut totals: BTreeMap<(Option<Address>, Option<U256>), (U256, U256)> = BTreeMap::new();
    for Moved { token, item, from, to, amount } in logs.into_iter().filter_map(moved) {
        let total = totals.entry((token, item)).or_default();
        if to == account {
            total.0 = total.0.saturating_add(amount);
        }
        if from == account {
            total.1 = total.1.saturating_add(amount);
        }
    }
    let change = |((token, item), (gained, lost)): (_, (U256, U256))| {
        let amount = gained.abs_diff(lost);
        (!amount.is_zero()).then_some(Change { token, item, gain: gained > lost, amount })
    };
    totals.into_iter().filter_map(change).collect()
}

struct Moved {
    token: Option<Address>,
    item: Option<U256>,
    from: Address,
    to: Address,
    amount: U256,
}

fn moved(log: &Value) -> Option<Moved> {
    let contract: Address = serde_json::from_value(log["address"].clone()).ok()?;
    let topics: Vec<B256> = serde_json::from_value(log["topics"].clone()).ok()?;
    let data: Bytes = serde_json::from_value(log["data"].clone()).ok()?;
    let token = (contract != NATIVE).then_some(contract);
    let party = |topic: &B256| Address::from_word(*topic);
    match topics.as_slice() {
        [TRANSFER, from, to] if data.len() == 32 => {
            Some(Moved { token, item: None, from: party(from), to: party(to), amount: U256::from_be_slice(&data) })
        }
        [TRANSFER, from, to, id] => {
            Some(Moved { token, item: Some((*id).into()), from: party(from), to: party(to), amount: U256::from(1) })
        }
        [TRANSFER_SINGLE, _, from, to] if data.len() == 64 => Some(Moved {
            token,
            item: Some(U256::from_be_slice(&data[..32])),
            from: party(from),
            to: party(to),
            amount: U256::from_be_slice(&data[32..]),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_net_and_only_for_the_account() {
        let [account, other, token] = [1, 2, 3].map(Address::repeat_byte);
        let transfer = |contract: Address, from: Address, to: Address, amount: u64| json!({ "address": contract, "topics": [TRANSFER, from.into_word(), to.into_word()], "data": B256::from(U256::from(amount)) });
        let call = |status: &str, logs: Vec<Value>| json!({ "status": status, "gasUsed": "0x5208", "logs": logs });
        let logs = vec![
            transfer(NATIVE, account, other, 10),
            transfer(NATIVE, other, account, 4),
            transfer(token, other, account, 7),
            transfer(token, other, other, 99),
        ];
        let result = json!([{ "calls": [call("0x1", logs), call("0x0", vec![])] }]);
        let simulation = parse(&result, account, 2).unwrap();
        assert_eq!(simulation.gas_used, [21000, 21000]);
        assert_eq!(simulation.failure.as_deref(), Some("the call reverts"));
        let change = |token, gain, amount| Change { token, item: None, gain, amount: U256::from(amount) };
        assert_eq!(simulation.changes, [change(None, false, 6), change(Some(token), true, 7)]);
        assert_eq!(parse(&result, account, 1), None);
    }
}
