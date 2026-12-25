//! Runs an operation on the node without sending it, to show what it would change.

use std::collections::BTreeMap;

use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Wallet,
    gas::parse_quantity,
    operation::{Mode, Operation, plain, upgraded_code},
    web::Ask,
};

/// Nodes report moves of the network's own coin as transfers of this token.
const NATIVE: Address = address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
const TRANSFER: B256 = b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");
/// `Upgraded(address)`, which a standard proxy (ERC-1967) logs.
const UPGRADED: B256 = b256!("bc7cd75a20ee27fd9adebab32041f755214dbc6bffa90cc0225b39da2e5c2d3b");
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
    /// Proxies that would get other code, and that code.
    pub upgrades: Vec<(Address, Address)>,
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
        let result = self.chains.request(operation.chain, "eth_simulateV1", params.clone()).await.ok();
        match result.and_then(|result| parse(&result, operation.account, calls.len())) {
            None => parse(&self.simulate_at_drpc(operation.chain, params).await?, operation.account, calls.len()),
            found => found,
        }
    }

    /// Asks dRPC when the user's node cannot simulate. Only with a key of the user: dRPC refuses others, and a
    /// request tells it the account.
    async fn simulate_at_drpc(&self, chain: u64, params: Value) -> Option<Value> {
        let network = match chain {
            1 => "ethereum",
            56 => "bsc",
            143 => "monad-mainnet",
            4663 => "robinhood",
            8453 => "base",
            42161 => "arbitrum",
            _ => return None,
        };
        let body = json!({ "id": 1, "jsonrpc": "2.0", "method": "eth_simulateV1", "params": params }).to_string();
        // ponytail: a used up key costs one request each time; remember it if that becomes slow.
        for key in self.secrets.get(crate::secrets::DRPC)?.split(',') {
            let ask = Ask::get(&format!("https://lb.drpc.org/ogrpc?network={network}&dkey={key}")).ok()?;
            let mut ask = ask.limit(16 * 1024 * 1024).post(&[("content-type", "application/json")], body.clone());
            ask.timeout = std::time::Duration::from_secs(8);
            if let Ok(mut answer) = ask.json().await
                && !answer["result"].is_null()
            {
                return Some(answer["result"].take());
            }
        }
        None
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
    simulation.upgrades = logs.iter().filter_map(|log| upgrade(log)).collect();
    simulation.changes = net_changes(logs, account);
    Some(simulation)
}

fn upgrade(log: &Value) -> Option<(Address, Address)> {
    let topics: Vec<B256> = serde_json::from_value(log["topics"].clone()).ok()?;
    let [UPGRADED, code] = topics[..] else { return None };
    Some((serde_json::from_value(log["address"].clone()).ok()?, Address::from_word(code)))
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
    fn only_the_standard_event_counts_as_an_upgrade() {
        // A typo here would silently turn the warning off.
        assert_eq!(UPGRADED, alloy_primitives::keccak256("Upgraded(address)"));
        let [proxy, code] = [1, 2].map(Address::repeat_byte);
        assert_eq!(upgrade(&json!({ "address": proxy, "topics": [UPGRADED, code.into_word()] })), Some((proxy, code)));
        assert_eq!(upgrade(&json!({ "address": proxy, "topics": [TRANSFER, code.into_word()] })), None);
    }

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
