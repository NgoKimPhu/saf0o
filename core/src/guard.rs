//! Limits the user sets for one app, account and network. Stored in the format of the Electron app. A request
//! outside them is refused, or needs a confirmation.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use alloy_primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Wallet,
    abi::{self, Action},
    accounts::parse_address,
    assets::{format_units, parse_units},
    iso_time,
    message::{TypedRequest, number},
    now_ms,
    operation::Call,
    requests::{Kind, Pending},
    rpc::{RpcError, RpcResult, quantity},
    state::Main,
    wallet::Event,
};

const FIELD: &str = "dappGuardrails";
const MOST: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Block,
    Warn,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ceiling {
    token: Address,
    amount: U256,
}

/// A missing list allows everything, an empty one nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Guard {
    version: u8,
    account: String,
    origin_id: String,
    chain_id: String,
    mode: Mode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    targets: Option<Vec<Address>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spenders: Option<Vec<Address>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_value_ceiling: Option<U256>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_ceilings: Option<Vec<Ceiling>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    created_at: u64,
    updated_at: u64,
    revision: u64,
}

/// What a request does, as far as this app can prove it.
#[derive(Default)]
struct Intent {
    targets: BTreeSet<Address>,
    spenders: BTreeSet<Address>,
    value: U256,
    tokens: BTreeMap<Address, U256>,
    unknown_targets: bool,
    unknown_spenders: bool,
    unknown_tokens: bool,
}

impl Intent {
    fn unknown() -> Self {
        Self { unknown_targets: true, unknown_spenders: true, unknown_tokens: true, ..Self::default() }
    }

    fn spend(&mut self, token: Address, amount: U256) {
        let sum = self.tokens.entry(token).or_default();
        *sum = sum.saturating_add(amount);
    }

    fn of_calls(calls: &[Call], account: Address) -> Self {
        let mut intent = Self::default();
        for call in calls {
            match call.to {
                Some(to) => drop(intent.targets.insert(to)),
                None => intent.unknown_targets = true,
            }
            intent.value = intent.value.saturating_add(call.value);
            match Action::decode(call) {
                Some(Action::Transfer { token, from, amount, .. }) if from.is_none_or(|from| from == account) => {
                    intent.spend(token, amount);
                }
                Some(Action::Approve { token, spender, amount, permit2 }) => {
                    intent.spenders.insert(spender);
                    // The approval of one collectible looks the same, and its number is no amount.
                    if permit2 { intent.spend(token, amount) } else { intent.unknown_tokens = true }
                }
                Some(Action::ApproveAll { operator, .. }) => {
                    intent.spenders.insert(operator);
                    intent.unknown_tokens = true;
                }
                Some(Action::RevokeAll { .. }) => intent.unknown_tokens = true,
                // Without data too: a contract can run code when it receives coins.
                _ => (intent.unknown_tokens, intent.unknown_spenders) = (true, true),
            }
        }
        intent
    }

    /// Only exact standard types count. Similar ones mean whatever their contract decides.
    fn of_typed(request: &TypedRequest) -> Self {
        let mut intent = Self::unknown();
        let (domain, message) = (&request.typed.data["domain"], &request.typed.data["message"]);
        let address = |value: &Value| value.as_str().and_then(|text| text.parse::<Address>().ok());
        let Some(contract) = address(&domain["verifyingContract"]) else { return intent };
        intent.targets.insert(contract);
        intent.unknown_targets = false;
        let details = "PermitDetails(address token,uint160 amount,uint48 expiration,uint48 nonce)";
        let kind = request.typed.type_text();
        let (spender, spends) = match kind.as_str() {
            "Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)" => {
                (Some(&message["spender"]), vec![(Some(contract), number(&message["value"]))])
            }
            "Permit(address holder,address spender,uint256 nonce,uint256 expiry,bool allowed)" => {
                let amount = if message["allowed"] == false { U256::ZERO } else { U256::MAX };
                (Some(&message["spender"]), vec![(Some(contract), Some(amount))])
            }
            "TransferWithAuthorization(address from,address to,uint256 value,uint256 validAfter,uint256 validBefore,bytes32 nonce)"
            | "ReceiveWithAuthorization(address from,address to,uint256 value,uint256 validAfter,uint256 validBefore,bytes32 nonce)" => {
                (None, vec![(Some(contract), number(&message["value"]))])
            }
            _ if contract == abi::PERMIT2
                && (["PermitSingle(PermitDetails details", "PermitBatch(PermitDetails[] details"]
                    .iter()
                    .any(|start| kind == format!("{start},address spender,uint256 sigDeadline){details}"))
                    || [
                        "PermitTransferFrom(TokenPermissions permitted,address spender,uint256 nonce,uint256 deadline)",
                        "PermitBatchTransferFrom(TokenPermissions[] permitted,address spender,uint256 nonce,uint256 deadline)",
                        "PermitWitnessTransferFrom(TokenPermissions permitted,address spender,uint256 nonce,uint256 deadline,",
                        "PermitBatchWitnessTransferFrom(TokenPermissions[] permitted,address spender,uint256 nonce,uint256 deadline,",
                    ]
                    .iter()
                    .any(|start| kind.starts_with(start))
                        && kind.contains(")TokenPermissions(address token,uint256 amount)")) =>
            {
                let list = if message["details"].is_null() { &message["permitted"] } else { &message["details"] };
                let items = list.as_array().map_or_else(|| vec![list], |items| items.iter().collect());
                let spend = |item: &Value| (address(&item["token"]), number(&item["amount"]));
                (Some(&message["spender"]), items.into_iter().map(spend).collect())
            }
            _ => return intent,
        };
        match spender.map(address) {
            None => intent.unknown_spenders = false,
            Some(Some(spender)) => {
                intent.spenders.insert(spender);
                intent.unknown_spenders = false;
            }
            Some(None) => {}
        }
        intent.unknown_tokens = false;
        for spend in spends {
            match spend {
                (Some(token), Some(amount)) => intent.spend(token, amount),
                _ => intent.unknown_tokens = true,
            }
        }
        intent
    }
}

impl Guard {
    fn violations(&self, intent: &Intent, now: u64) -> Vec<&'static str> {
        let mut found = Vec::new();
        if self.expires_at.is_some_and(|end| now >= end) {
            found.push("The time you allowed is over");
        }
        if let Some(allowed) = &self.targets {
            if intent.unknown_targets {
                found.push("It is unclear which contract this is for");
            } else if intent.targets.iter().any(|target| !allowed.contains(target)) {
                found.push("The contract is not on your list");
            }
        }
        if self.native_value_ceiling.is_some_and(|most| intent.value > most) {
            found.push("It sends more coins than you allowed");
        }
        if let Some(ceilings) = &self.token_ceilings {
            let most = |token: &Address| ceilings.iter().find(|ceiling| ceiling.token == *token).map(|c| c.amount);
            if intent.unknown_tokens {
                found.push("It is unclear which tokens this can move");
            }
            if intent.tokens.keys().any(|token| most(token).is_none()) {
                found.push("It moves a token that is not on your list");
            }
            if intent.tokens.iter().any(|(token, amount)| most(token).is_some_and(|most| *amount > most)) {
                found.push("It moves more of a token than you allowed");
            }
        }
        if let Some(allowed) = &self.spenders {
            if intent.unknown_spenders {
                found.push("It is unclear who may take tokens after this");
            }
            if intent.spenders.iter().any(|spender| !allowed.contains(spender)) {
                found.push("It lets an address take tokens that is not on your list");
            }
        }
        found
    }
}

/// What a request does outside the limits of its app. An error when the user chose to refuse those.
pub fn check(main: &Main, request: &Pending) -> RpcResult<Vec<String>> {
    let account = request.account.parse().unwrap_or_default();
    let mut chains = BTreeSet::from([request.chain]);
    let intent = match &request.kind {
        Kind::Operation(operation) => {
            chains.insert(operation.chain);
            Intent::of_calls(&operation.calls, account)
        }
        Kind::Message(_) => Intent::unknown(),
        Kind::TypedData(typed) => {
            // A signature can be for another network than the app uses. The limits of that one count too.
            chains.extend(number(&typed.typed.data["domain"]["chainId"]).and_then(|id| u64::try_from(id).ok()));
            Intent::of_typed(typed)
        }
        _ => return Ok(vec![]),
    };
    let mut found = Vec::new();
    for chain in chains {
        let Some(guard) = stored(main, &request.account, &request.origin_id, chain) else { continue };
        let refuse = |reason: &str| RpcError::new(4100, format!("Refused by your limits for this app: {reason}"));
        let guard = guard.map_err(|_| refuse("the stored limits are damaged"))?;
        let violations = guard.violations(&intent, now_ms());
        if guard.mode == Mode::Block && !violations.is_empty() {
            return Err(refuse(&violations.join(". ")));
        }
        found.extend(violations.into_iter().map(|text| format!("Outside your limits for this app: {text}")));
    }
    found.dedup();
    Ok(found)
}

fn stored(main: &Main, account: &str, origin: &str, chain: u64) -> Option<serde_json::Result<Guard>> {
    let guard = main.rest.get(FIELD)?.get(account.to_lowercase())?.get(origin)?.get(quantity(chain))?;
    Some(serde_json::from_value(guard.clone()).and_then(|guard: Guard| match guard.version {
        1 => Ok(guard),
        _ => Err(serde::de::Error::custom("unknown version")),
    }))
}

/// Limits as the user types them. An empty text sets no limit, and "none" allows nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Form {
    /// Refuse what is outside. Otherwise ask.
    pub block: bool,
    /// Addresses, separated by spaces or lines.
    pub contracts: String,
    pub spenders: String,
    pub coins: String,
    /// A token address and an amount, one pair on each line.
    pub tokens: String,
    /// A day, and optionally a time, in UTC.
    pub until: String,
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

fn addresses(text: &str) -> RpcResult<Option<Vec<Address>>> {
    let list = match text.trim() {
        "" => return Ok(None),
        text if text.eq_ignore_ascii_case("none") => return Ok(Some(vec![])),
        text => text.split([' ', '\n', '\r', ',']).filter(|part| !part.is_empty()),
    };
    // Sorted and unique, because the Electron app refuses anything else.
    let list = list.map(parse_address).collect::<RpcResult<BTreeSet<_>>>()?;
    if list.len() > MOST { Err(failed("At most 64 addresses")) } else { Ok(Some(list.into_iter().collect())) }
}

/// The opposite of `iso_time`, for "2026-12-31" and "2026-12-31 18:00".
fn parse_time(text: &str) -> Option<u64> {
    let (date, time) = text.split_once([' ', 'T']).unwrap_or((text, "00:00"));
    let date: Vec<u64> = date.split('-').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    let time: Vec<u64> = time.split(':').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    let ([year @ 1970..=9999, month @ 1..=12, day @ 1..=31], [hour @ 0..=23, minute @ 0..=59]) = (&*date, &*time)
    else {
        return None;
    };
    // Count from March, so a leap day comes last.
    let (year, month) = if *month > 2 { (*year, month - 3) } else { (year - 1, month + 9) };
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day - 1 - 719_468;
    let ms = ((days * 24 + hour) * 60 + minute) * 60_000;
    // The 31st of a shorter month would become another day.
    iso_time(ms).get(8..10)?.parse().is_ok_and(|same: u64| same == *day).then_some(ms)
}

impl Wallet {
    fn coin_decimals(&self, chain: u64) -> u8 {
        let decimals = |main: &Main| {
            main.networks_meta.ethereum.get(&chain.to_string())?["nativeCurrency"]["decimals"].as_u64()?.try_into().ok()
        };
        self.read(decimals).unwrap_or(18)
    }

    /// The limits of an app, `None` when there are none.
    pub async fn limits(&self, account: &str, origin: &str, chain: u64) -> RpcResult<Option<Form>> {
        let Some(guard) = self.read(|main| stored(main, account, origin, chain)) else { return Ok(None) };
        let guard = guard.map_err(|_| failed("The stored limits are damaged. All requests are refused"))?;
        let list = |list: Option<Vec<String>>| match list {
            None => String::new(),
            Some(list) if list.is_empty() => "none".into(),
            Some(list) => list.join("\n"),
        };
        let addresses = |found: Option<Vec<Address>>| list(found.map(|l| l.iter().map(Address::to_string).collect()));
        let tokens = match guard.token_ceilings {
            None => None,
            Some(ceilings) => {
                let mut lines = Vec::new();
                for Ceiling { token, amount } in ceilings {
                    let info = self.token(chain, token).await.ok_or_else(|| failed("Could not read a token"))?;
                    lines.push(format!("{token} {}", format_units(amount, info.decimals)));
                }
                Some(lines)
            }
        };
        Ok(Some(Form {
            block: guard.mode == Mode::Block,
            contracts: addresses(guard.targets),
            spenders: addresses(guard.spenders),
            coins: guard
                .native_value_ceiling
                .map(|most| format_units(most, self.coin_decimals(chain)))
                .unwrap_or_default(),
            tokens: list(tokens),
            until: guard.expires_at.map(|end| iso_time(end)[..16].replace('T', " ")).unwrap_or_default(),
        }))
    }

    /// Sets the limits of an app. Requests that are open already have to meet them too.
    pub async fn set_limits(self: &Arc<Self>, account: &str, origin: &str, chain: u64, form: &Form) -> RpcResult<()> {
        let token_ceilings = match form.tokens.trim() {
            "" => None,
            text if text.eq_ignore_ascii_case("none") => Some(vec![]),
            text => {
                let mut ceilings = BTreeMap::new();
                for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                    let pair = line.split_once(char::is_whitespace);
                    let (token, amount) = pair.ok_or_else(|| failed("Write a token address and an amount"))?;
                    let token = parse_address(token)?;
                    let info = self.token(chain, token).await;
                    let info = info.ok_or_else(|| failed(format!("{token} is not a token on this network")))?;
                    let amount = parse_units(amount, info.decimals).ok_or_else(|| failed("Enter a valid amount"))?;
                    if ceilings.insert(token, amount).is_some() {
                        return Err(failed("A token is there twice"));
                    }
                }
                if ceilings.len() > MOST {
                    return Err(failed("At most 64 tokens"));
                }
                Some(ceilings.into_iter().map(|(token, amount)| Ceiling { token, amount }).collect())
            }
        };
        let coins = Some(form.coins.trim()).filter(|text| !text.is_empty());
        let coins = coins.map(|text| parse_units(text, self.coin_decimals(chain)));
        let until = Some(form.until.trim()).filter(|text| !text.is_empty()).map(parse_time);
        let now = now_ms();
        let before = self.read(|main| stored(main, account, origin, chain)).and_then(Result::ok);
        let guard = Guard {
            version: 1,
            account: account.to_lowercase(),
            origin_id: origin.into(),
            chain_id: quantity(chain),
            mode: if form.block { Mode::Block } else { Mode::Warn },
            targets: addresses(&form.contracts)?,
            spenders: addresses(&form.spenders)?,
            native_value_ceiling: coins.map(|most| most.ok_or_else(|| failed("Enter a valid amount"))).transpose()?,
            token_ceilings,
            expires_at: until.map(|end| end.ok_or_else(|| failed("Write the day as 2026-12-31"))).transpose()?,
            created_at: before.as_ref().map_or(now, |guard| guard.created_at),
            updated_at: now,
            revision: before.map_or(1, |guard| guard.revision + 1),
        };
        if guard.targets.is_none()
            && guard.spenders.is_none()
            && guard.native_value_ceiling.is_none()
            && guard.token_ceilings.is_none()
            && guard.expires_at.is_none()
        {
            return Err(failed("Set at least one limit"));
        }
        self.update(|main| {
            let all = main.rest.entry(FIELD).or_insert_with(|| json!({}));
            all[&guard.account][origin][&guard.chain_id] = json!(guard);
        });
        self.emit(Event::Changed);
        Ok(())
    }

    pub fn remove_limits(&self, account: &str, origin: &str, chain: u64) {
        self.update(|main| {
            let app = main.rest.get_mut(FIELD).and_then(|all| all.get_mut(account.to_lowercase())?.get_mut(origin));
            app.and_then(Value::as_object_mut).map(|chains| chains.remove(&quantity(chain)))
        });
        self.emit(Event::Changed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{assets::transfer, operation::Operation, typed_data::TypedData};

    const APP: &str = "app";
    const ME: Address = Address::repeat_byte(1);
    const TOKEN: Address = Address::repeat_byte(2);
    const OTHER: Address = Address::repeat_byte(3);

    fn main_with(limits: Value) -> Main {
        let mut guard = json!({ "version": 1, "account": ME, "originId": APP, "chainId": "0x1", "mode": "block",
            "createdAt": 1, "updatedAt": 1, "revision": 1 });
        guard.as_object_mut().unwrap().extend(limits.as_object().unwrap().clone());
        let mut main = Main::default();
        main.rest.insert(FIELD.into(), json!({ format!("{ME:?}").to_lowercase(): { APP: { "0x1": guard } } }));
        main
    }

    fn request(chain: u64, kind: Kind) -> Pending {
        let account = format!("{ME:?}").to_lowercase();
        Pending { id: String::new(), account, origin_id: APP.into(), origin: String::new(), chain, kind }
    }

    fn calls(calls: Vec<Call>) -> Pending {
        request(1, Kind::Operation(Box::new(Operation::new(1, ME, calls))))
    }

    #[test]
    fn a_batch_cannot_pass_a_limit_in_small_parts() {
        let main = main_with(json!({ "tokenCeilings": [{ "token": TOKEN, "amount": "0xa" }] }));
        let send = |amount| transfer(Some(TOKEN), OTHER, U256::from(amount));
        assert_eq!(check(&main, &calls(vec![send(10)])), Ok(vec![]));
        assert!(check(&main, &calls(vec![send(6), send(5)])).is_err());
        assert!(check(&main, &calls(vec![transfer(Some(OTHER), ME, U256::ONE)])).is_err(), "not on the list");
        assert!(check(&main, &calls(vec![transfer(None, OTHER, U256::ONE)])).is_err(), "OTHER may be a contract");
    }

    #[test]
    fn a_limit_warns_or_refuses_and_damage_refuses() {
        let send = calls(vec![transfer(None, OTHER, U256::from(6))]);
        assert_eq!(check(&main_with(json!({ "nativeValueCeiling": "0x6" })), &send), Ok(vec![]));
        assert!(check(&main_with(json!({ "nativeValueCeiling": "0x5" })), &send).is_err());
        assert_eq!(check(&main_with(json!({ "nativeValueCeiling": "0x5", "mode": "warn" })), &send).unwrap().len(), 1);
        assert!(check(&main_with(json!({ "targets": [] })), &send).is_err());
        assert!(check(&main_with(json!({ "expiresAt": 5 })), &send).is_err());
        assert!(check(&main_with(json!({ "nativeValueCeiling": "0x6", "later": 1 })), &send).is_err());
    }

    fn permit(chain: u64, extra: Value) -> Pending {
        let field = |name: &str, kind: &str| json!({ "name": name, "type": kind });
        let mut message = json!({ "holder": ME, "spender": OTHER, "nonce": 0, "expiry": 0, "allowed": true });
        message.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let data = json!({
            "types": {
                "EIP712Domain": [field("chainId", "uint256"), field("verifyingContract", "address")],
                "Permit": [field("holder", "address"), field("spender", "address"), field("nonce", "uint256"),
                    field("expiry", "uint256"), field("allowed", "bool")],
            },
            "primaryType": "Permit",
            "domain": { "chainId": 1, "verifyingContract": TOKEN },
            "message": message,
        });
        request(chain, Kind::TypedData(TypedRequest::for_test(TypedData::parse(data, None).unwrap())))
    }

    #[test]
    fn a_permission_counts_as_spending_on_the_network_it_is_for() {
        let main = main_with(json!({ "tokenCeilings": [{ "token": TOKEN, "amount": "0xa" }] }));
        assert!(check(&main, &permit(1, json!({}))).is_err(), "DAI permits are unlimited");
        assert!(check(&main, &permit(1, json!({ "value": 1 }))).is_err(), "nobody signs this value");
        assert!(check(&main, &permit(10, json!({}))).is_err(), "the app only pretends to be on another network");
        assert_eq!(check(&main, &permit(1, json!({ "allowed": false }))), Ok(vec![]));
        assert_eq!(check(&main_with(json!({ "spenders": [OTHER] })), &permit(1, json!({}))), Ok(vec![]));
        assert!(check(&main_with(json!({ "spenders": [] })), &permit(1, json!({}))).is_err());
    }

    #[test]
    fn times_are_read_back_as_written() {
        for ms in [0, 951_782_400_000, 1_798_761_540_000] {
            assert_eq!(parse_time(&iso_time(ms)[..16]), Some(ms));
        }
        assert_eq!(parse_time("2026-02-30"), None);
        assert_eq!(parse_time("tomorrow"), None);
    }
}
