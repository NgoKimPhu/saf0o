//! Everything that puts a transaction on chain: a transaction or a batch an app asked for, a send from the
//! wallet itself, a speed-up or a cancel. They all become an `Operation`, which the user reviews and approves.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, U256};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::{join, time::timeout};

use crate::{
    Wallet,
    abi::{self, Action},
    ambire,
    gas::{self, Fees, parse_quantity, replacement_fee},
    guard,
    history::{Record, Sent, State},
    keys::code_hash,
    now_ms, provider,
    recipients::{self, Familiar},
    requests::{Kind, Pending},
    rpc::{RpcError, RpcResult, parse_chain_id, quantity},
    simulate::{Change, Simulation},
    tx::{self, AccessListItem, Delegation, Kind as TxKind, Signed, Transaction},
    wallet::Event,
};

const MAX_CALLS: usize = 16;
const MAX_BATCH_BYTES: usize = 128 * 1024;
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// Some nodes return the key history only in many small parts.
const KEY_LIST_TIMEOUT: Duration = Duration::from_secs(60);
const AUTHORIZATION_GAS: u64 = 25_000;
/// How long the wallet remembers a nonce it used, in case the node has not seen that transaction yet.
const NONCE_MEMORY_MS: u64 = 10 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    /// `None` creates a contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Address>,
    #[serde(default)]
    pub value: U256,
    #[serde(default)]
    pub data: Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    /// One transaction for each call.
    Direct,
    /// One transaction to the account's own Ambire code, which runs all calls or none.
    Delegated,
    /// Like `Delegated`, and the same transaction gives the account that code.
    Upgrade,
    /// No calls: one transaction that removes the account's code.
    Downgrade,
}

impl Mode {
    /// Signed as a `Delegation`, which uses two nonces.
    pub fn sets_code(self) -> bool {
        matches!(self, Self::Upgrade | Self::Downgrade)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    pub symbol: String,
    pub decimals: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Operation {
    pub chain: u64,
    pub account: Address,
    /// Signs and pays: the account, or a key that may act for it.
    pub sender: Address,
    pub calls: Vec<Call>,
    pub mode: Mode,
    /// The EIP-5792 id when an app sent this as a batch.
    #[serde(default)]
    pub batch: Option<String>,
    /// The record this replaces, with the same nonce.
    #[serde(default)]
    pub replaces: Option<String>,
    /// Set by the app, the user or a replacement. Otherwise chosen when signing.
    #[serde(default)]
    pub nonce: Option<u64>,
    /// The next free nonce of the sender when the review was made.
    #[serde(default)]
    pub next_nonce: Option<u64>,
    #[serde(default)]
    pub access_list: Option<Vec<AccessListItem>>,
    /// One for each transaction. Zero means unknown: the user must enter one.
    pub gas_limits: Vec<u64>,
    pub fees: Fees,
    /// The app or the user picked the fees, so new blocks do not change them.
    #[serde(default)]
    pub fees_fixed: bool,
    /// Extra fee of OP Stack networks.
    #[serde(default)]
    pub data_fee: U256,
    #[serde(default)]
    pub balance: Option<U256>,
    #[serde(default)]
    pub tokens: BTreeMap<Address, Token>,
    /// ENS names of the addresses that receive something.
    #[serde(default)]
    pub names: BTreeMap<Address, String>,
    #[serde(default)]
    pub changes: Vec<Change>,
    /// Things the user must confirm before signing.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Good to know, but no reason to stop.
    #[serde(default)]
    pub notes: Vec<String>,
    /// The app accepts separate transactions, so the user may refuse the account upgrade and still go on.
    #[serde(default)]
    pub can_split: bool,
    /// The node could not list every extra key of the account.
    #[serde(default)]
    pub keys_unknown: bool,
    /// Hash of the code each involved address had when the user reviewed it.
    #[serde(default)]
    codes: BTreeMap<Address, B256>,
}

/// Fields an app may set in a transaction.
#[derive(Default)]
pub(crate) struct Wishes {
    gas_limit: Option<u64>,
    max_fee: Option<U256>,
    priority_fee: Option<U256>,
    gas_price: Option<U256>,
}

fn internal(message: impl Into<String>) -> RpcError {
    RpcError::new(-32603, message)
}

impl Operation {
    pub fn new(chain: u64, account: Address, calls: Vec<Call>) -> Self {
        Self {
            chain,
            account,
            sender: account,
            calls,
            mode: Mode::Direct,
            batch: None,
            replaces: None,
            nonce: None,
            next_nonce: None,
            access_list: None,
            gas_limits: vec![],
            fees: Fees { max: U256::ZERO, priority: None },
            fees_fixed: false,
            data_fee: U256::ZERO,
            balance: None,
            tokens: BTreeMap::new(),
            names: BTreeMap::new(),
            changes: vec![],
            warnings: vec![],
            notes: vec![],
            can_split: false,
            keys_unknown: false,
            codes: BTreeMap::new(),
        }
    }

    /// The calls as they go on chain.
    fn payloads(&self) -> RpcResult<Vec<Call>> {
        if self.mode == Mode::Direct {
            return Ok(self.calls.clone());
        }
        if self.mode == Mode::Downgrade {
            return Ok(vec![Call { to: Some(self.account), value: U256::ZERO, data: Bytes::new() }]);
        }
        if self.calls.is_empty() {
            return Ok(vec![Call { to: Some(self.account), value: U256::ZERO, data: Bytes::new() }]);
        }
        let data = abi::execute_by_sender(&self.calls)
            .ok_or_else(|| RpcError::invalid_params("a batch cannot create contracts"))?;
        Ok(vec![Call { to: Some(self.account), value: U256::ZERO, data }])
    }

    /// The transactions to sign, with consecutive nonces. An upgrade is signed as a `Delegation` instead.
    fn transactions(&self, nonce: u64) -> RpcResult<Vec<Transaction>> {
        let kind = || match (self.fees.priority, &self.access_list) {
            (Some(priority_fee), list) => {
                TxKind::Eip1559 { max_fee: self.fees.max, priority_fee, access_list: list.clone().unwrap_or_default() }
            }
            (None, Some(access_list)) => TxKind::Eip2930 { gas_price: self.fees.max, access_list: access_list.clone() },
            (None, None) => TxKind::Legacy { gas_price: self.fees.max },
        };
        let build = |(index, call): (usize, Call)| Transaction {
            chain: self.chain,
            nonce: nonce + index as u64,
            to: call.to,
            value: call.value,
            data: call.data,
            gas_limit: self.gas_limits.get(index).copied().unwrap_or_default(),
            kind: kind(),
        };
        Ok(self.payloads()?.into_iter().enumerate().map(build).collect())
    }

    fn delegation(&self, nonce: u64) -> RpcResult<Delegation> {
        let call = self.payloads()?.remove(0);
        Ok(Delegation {
            chain: self.chain,
            authority: self.account,
            nonce,
            delegate: (self.mode == Mode::Upgrade).then_some(tx::AMBIRE),
            data: call.data,
            gas_limit: self.gas_limits.first().copied().unwrap_or_default(),
            max_fee: self.fees.max,
            priority_fee: self.fees.priority.ok_or_else(|| internal("This network cannot upgrade accounts"))?,
        })
    }

    /// The user's own fees, gas limits and nonce. Without a nonce the wallet takes the next free one. `false` when they do
    /// not fit, for example because the review changed meanwhile.
    pub fn adjust(&mut self, fees: &Fees, gas_limits: &[u64], nonce: Option<u64>) -> bool {
        if self.fees.priority.is_some() != fees.priority.is_some() || self.gas_limits.len() != gas_limits.len() {
            return false;
        }
        // Whoever only changes the nonce still wants fees that follow the market.
        self.fees_fixed |= self.fees != *fees;
        self.fees = fees.clone();
        self.gas_limits = gas_limits.to_vec();
        // With another nonce it would no longer replace the pending transaction, but come on top of it.
        if self.replaces.is_none() {
            self.nonce = nonce;
        }
        true
    }

    /// The most this can cost in network fees.
    pub fn max_fee(&self) -> U256 {
        let gas = self.gas_limits.iter().fold(U256::ZERO, |sum, gas| sum + U256::from(*gas));
        gas.saturating_mul(self.fees.max).saturating_add(self.data_fee)
    }

    /// Value the sender pays, besides fees. In a batch the account pays the calls itself.
    fn sent_value(&self) -> U256 {
        self.calls.iter().fold(U256::ZERO, |sum, call| sum.saturating_add(call.value))
    }

    /// Why this cannot be signed as it is.
    pub fn problem(&self) -> Option<&'static str> {
        if self.gas_limits.is_empty() || self.gas_limits.contains(&0) {
            return Some("Set a gas limit first");
        }
        let limit = gas::hard_limit(self.chain);
        if self.gas_limits.iter().any(|gas| self.fees.max.saturating_mul(U256::from(*gas)) > limit) {
            return Some("The network fee is above the safety limit");
        }
        if self.fees.priority.is_some_and(|priority| priority > self.fees.max) {
            return Some("The priority fee is higher than the maximum fee");
        }
        if self.fees.max.is_zero() {
            return Some("The network fee is unknown");
        }
        let needed = match self.sender == self.account {
            true => self.max_fee().saturating_add(self.sent_value()),
            false => self.max_fee(),
        };
        match self.balance {
            None => Some("The balance is unknown"),
            Some(balance) if balance < needed => Some("Not enough balance for the amount and the network fee"),
            Some(_) => None,
        }
    }

    pub fn actions(&self) -> impl Iterator<Item = (&Call, Option<Action>)> {
        self.calls.iter().map(|call| (call, Action::decode(call)))
    }
}

/// A hex quantity from an app. Leading zeros are common and harmless.
fn loose_quantity(tx: &Map<String, Value>, field: &str) -> RpcResult<Option<U256>> {
    match tx.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) if value == "0x" => Ok(Some(U256::ZERO)),
        Some(value) => parse_quantity(value)
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("invalid transaction {field}"))),
    }
}

fn small(value: Option<U256>, field: &str) -> RpcResult<Option<u64>> {
    let convert = |value: U256| value.try_into().map_err(|_| RpcError::invalid_params(format!("{field} is too large")));
    value.map(convert).transpose()
}

fn parse_address(tx: &Map<String, Value>, field: &str) -> RpcResult<Option<Address>> {
    let address = match tx.get(field) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) if text.is_empty() || text == "0x" => return Ok(None),
        Some(Value::String(text)) if text.starts_with("0x") => text.parse().ok(),
        Some(_) => None,
    };
    address.map(Some).ok_or_else(|| RpcError::invalid_params(format!("invalid transaction {field}")))
}

fn parse_call(tx: &Map<String, Value>) -> RpcResult<Call> {
    let data = match tx.get("data") {
        None | Some(Value::Null) => Bytes::new(),
        Some(data) => serde_json::from_value(data.clone())
            .ok()
            .filter(|_| data.as_str().is_some_and(|data| data.starts_with("0x")))
            .ok_or_else(|| RpcError::invalid_params("invalid transaction data"))?,
    };
    Ok(Call { to: parse_address(tx, "to")?, value: loose_quantity(tx, "value")?.unwrap_or_default(), data })
}

/// Reads `eth_sendTransaction` parameters. `chain` is the chain the request is for.
pub(crate) fn parse_transaction(value: Option<&Value>, chain: u64, account: Address) -> RpcResult<(Operation, Wishes)> {
    const FIELDS: [&str; 13] = [
        "nonce",
        "gasPrice",
        "gas",
        "maxPriorityFeePerGas",
        "maxFeePerGas",
        "gasLimit",
        "from",
        "to",
        "data",
        "value",
        "chainId",
        "type",
        "accessList",
    ];
    let tx =
        value.and_then(Value::as_object).ok_or_else(|| RpcError::new(-32602, "Transaction params are required"))?;
    let kind = match tx.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::Number(kind)) => kind.as_u64().map(U256::from),
        Some(kind) => parse_quantity(kind),
    };
    if tx.contains_key("authorizationList") || kind == Some(U256::from(4)) {
        return Err(RpcError::new(4200, "EIP-7702 authorization transactions are not supported"));
    }
    if tx.get("type").is_some_and(|kind| !kind.is_null()) && kind.is_none() {
        return Err(RpcError::new(-32602, "Transaction type must be a canonical RPC quantity"));
    }
    if kind.is_some_and(|kind| kind > U256::from(2)) {
        return Err(RpcError::new(4200, format!("Transaction type {} is not supported", tx["type"])));
    }
    if let Some(unknown) = tx.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(RpcError::new(-32602, format!("Transaction parameter '{unknown}' is not supported")));
    }
    if let Some(named) = tx.get("chainId").filter(|named| !named.is_null()) {
        let named = parse_chain_id(named)?;
        if named != chain {
            let message = format!("Chain for transaction ({named}) does not match request target chain ({chain})");
            return Err(RpcError::new(-32602, message));
        }
    }
    if parse_address(tx, "from")?.is_some_and(|from| from != account) {
        return Err(internal("Transaction is not from currently selected account"));
    }
    let nonce = match tx.get("nonce") {
        Some(Value::Number(nonce)) => nonce.as_u64().map(Some).ok_or_else(|| internal("Invalid nonce"))?,
        Some(Value::String(nonce)) if !nonce.starts_with("0x") => {
            nonce.parse().map(Some).map_err(|_| internal("Invalid nonce"))?
        }
        _ => small(loose_quantity(tx, "nonce")?, "nonce")?,
    };
    let mut operation = Operation::new(chain, account, vec![parse_call(tx)?]);
    operation.nonce = nonce;
    operation.access_list = parse_access_list(tx.get("accessList"))?;
    let gas_limit = loose_quantity(tx, "gasLimit")?.or(loose_quantity(tx, "gas")?).filter(|gas| !gas.is_zero());
    let wishes = Wishes {
        gas_limit: small(gas_limit, "gasLimit")?,
        max_fee: loose_quantity(tx, "maxFeePerGas")?,
        priority_fee: loose_quantity(tx, "maxPriorityFeePerGas")?,
        gas_price: loose_quantity(tx, "gasPrice")?,
    };
    Ok((operation, wishes))
}

fn parse_access_list(value: Option<&Value>) -> RpcResult<Option<Vec<AccessListItem>>> {
    let Some(value) = value.filter(|value| !value.is_null()) else { return Ok(None) };
    let list: Vec<AccessListItem> = serde_json::from_value(value.clone())
        .map_err(|error| RpcError::invalid_params(format!("invalid transaction access list: {error}")))?;
    if list.len() > 256 || list.iter().map(|item| item.storage_keys.len()).sum::<usize>() > 2048 {
        return Err(RpcError::invalid_params("transaction access list is too large"));
    }
    Ok(Some(list))
}

struct SendCalls {
    operation: Operation,
    atomic_required: bool,
}

fn parse_send_calls(params: &Value, account: Address) -> RpcResult<SendCalls> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Request {
        version: String,
        id: Option<String>,
        from: Option<Address>,
        chain_id: Value,
        atomic_required: bool,
        calls: Vec<Map<String, Value>>,
        #[serde(default)]
        capabilities: BTreeMap<String, Value>,
    }
    let [request]: [Request; 1] = serde_json::from_value(params.clone()).map_err(RpcError::invalid_params)?;
    if request.version != "2.0.0" {
        return Err(RpcError::invalid_params("version must be 2.0.0"));
    }
    if request.id.as_ref().is_some_and(|id| id.is_empty() || id.len() > 4096) {
        return Err(RpcError::invalid_params("batch id must have 1 to 4096 bytes"));
    }
    if request.from.is_some_and(|from| from != account) {
        return Err(RpcError::new(4100, "Wallet-call sender is not the selected account"));
    }
    if request.calls.is_empty() {
        return Err(RpcError::invalid_params("calls must contain at least one call"));
    }
    if request.calls.len() > MAX_CALLS {
        return Err(RpcError::new(5740, format!("Bundle too large: Saf0o supports at most {MAX_CALLS} calls")));
    }
    let mut capabilities = request.capabilities;
    let mut calls = Vec::with_capacity(request.calls.len());
    for mut item in request.calls {
        if let Some(own) = item.remove("capabilities") {
            capabilities.extend(serde_json::from_value::<BTreeMap<_, _>>(own).map_err(RpcError::invalid_params)?);
        }
        if let Some(unknown) = item.keys().find(|key| !["to", "data", "value"].contains(&key.as_str())) {
            return Err(RpcError::invalid_params(format!("unknown call field '{unknown}'")));
        }
        calls.push(parse_call(&item)?);
    }
    if calls.iter().map(|call| call.data.len()).sum::<usize>() > MAX_BATCH_BYTES {
        let message = format!("Bundle too large: calldata exceeds {MAX_BATCH_BYTES} bytes");
        return Err(RpcError::new(5740, message));
    }
    if let Some((name, _)) = capabilities.iter().find(|(_, capability)| capability["optional"] != true) {
        return Err(RpcError::new(5700, format!("Unsupported non-optional capability: {name}")));
    }
    // Such a call runs as the account itself. On an Ambire account it can hand control to someone else.
    if calls.iter().any(|call| call.to == Some(account)) {
        return Err(RpcError::invalid_params(
            "a call must not target the sending account, because it could change who controls it",
        ));
    }
    let mut operation = Operation::new(parse_chain_id(&request.chain_id)?, account, calls);
    operation.batch = Some(request.id.unwrap_or_else(|| crate::hex(&crate::random::<32>())));
    Ok(SendCalls { operation, atomic_required: request.atomic_required })
}

/// What an account's own code means for batches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Atomic {
    Supported,
    /// The account has no code yet and its key is here, so the wallet can upgrade it.
    Ready,
    Unsupported,
}

impl Wallet {
    pub(crate) async fn code(&self, chain: u64, address: Address) -> RpcResult<Bytes> {
        let code = self.chains.request(chain, "eth_getCode", json!([address, "latest"])).await?;
        serde_json::from_value(code).map_err(|_| internal("Invalid eth_getCode response"))
    }

    pub async fn atomic_status(&self, chain: u64, account: Address) -> Atomic {
        if !tx::is_allowed_delegate(chain, tx::AMBIRE) {
            return Atomic::Unsupported;
        }
        let status = match self.code(chain, account).await {
            Ok(code) if code.is_empty() && self.signers.contains(account) => Atomic::Ready,
            Ok(code) if delegate_of(&code) == Some(tx::AMBIRE) => Atomic::Supported,
            _ => return Atomic::Unsupported,
        };
        // The address alone proves nothing: on this network it could hold other code, or none.
        match self.code(chain, tx::AMBIRE).await {
            Ok(code) if code_hash(&code) == tx::AMBIRE_CODE_HASH => status,
            _ => Atomic::Unsupported,
        }
    }

    /// The key the user chose to sign with for a delegated account, if the account still accepts it.
    async fn acting_key(&self, chain: u64, account: Address) -> Option<Address> {
        let key = self.signing_key(chain, account)?;
        let call = json!([{ "to": account, "data": abi::privileges(key) }, "latest"]);
        let privilege = self.chains.quantity(chain, "eth_call", call).await.ok()?;
        (self.can_sign_for(key) && !privilege.is_zero()).then_some(key)
    }

    pub(crate) async fn send_transaction(self: &Arc<Self>, call: &provider::Call<'_>) -> RpcResult {
        let account = self.signing_account()?;
        let (mut operation, wishes) = parse_transaction(call.request.param(0), call.chain, account)?;
        let [only] = operation.calls.as_slice() else { return Err(internal("Invalid transaction")) };
        if only.to == Some(account) && !only.data.is_empty() {
            return Err(RpcError::invalid_params(
                "a transaction from an app must not call the sending account with data",
            ));
        }
        if operation.access_list.is_none()
            && only.to.is_some_and(|to| to != account)
            && let Some(key) = self.acting_key(operation.chain, account).await
            && self.atomic_status(operation.chain, account).await == Atomic::Supported
        {
            (operation.sender, operation.mode, operation.nonce) = (key, Mode::Delegated, None);
        }
        self.prepare(&mut operation, &wishes).await?;
        self.review(call, operation).await
    }

    pub(crate) async fn send_calls(self: &Arc<Self>, call: &provider::Call<'_>) -> RpcResult {
        let account = self.signing_account()?;
        let SendCalls { mut operation, atomic_required } = parse_send_calls(&call.request.params, account)?;
        if !self.chains.is_connected(operation.chain) {
            return Err(RpcError::new(5710, format!("Unsupported chain id: {}", quantity(operation.chain))));
        }
        let id = operation.batch.clone().unwrap_or_default();
        if self.batch(call.origin_id, account, &id).is_some() {
            return Err(RpcError::new(5720, "Duplicate bundle id"));
        }
        // The contract skips calls to the zero address, so such a call would silently do nothing in a batch.
        let fits = operation.calls.iter().all(|call| call.to.is_some_and(|to| !to.is_zero()));
        operation.mode = match self.atomic_status(operation.chain, account).await {
            Atomic::Supported if fits => Mode::Delegated,
            Atomic::Ready if fits && (atomic_required || operation.calls.len() > 1) => Mode::Upgrade,
            _ if atomic_required => return Err(RpcError::new(5760, "Atomicity not supported")),
            _ => Mode::Direct,
        };
        operation.can_split = operation.mode == Mode::Upgrade && !atomic_required;
        if operation.mode == Mode::Delegated
            && let Some(key) = self.acting_key(operation.chain, account).await
        {
            operation.sender = key;
        }
        self.prepare(&mut operation, &Wishes::default()).await?;
        self.review(call, operation).await
    }

    pub(crate) fn signing_account(&self) -> RpcResult<Address> {
        self.read(|main| main.current_account())
            .and_then(|account| account.parse().ok())
            .ok_or_else(|| RpcError::new(4100, "No Saf0o account selected"))
    }

    /// Waits for the user's answer. The app may have lost its permission while the checks ran.
    async fn review(self: &Arc<Self>, call: &provider::Call<'_>, operation: Operation) -> RpcResult {
        if self.signing_account()? != operation.account
            || !self.allows(call.origin_id, &call.request.method, Some(operation.chain))
        {
            return Err(RpcError::new(4100, "Origin is not authorized"));
        }
        let pending = self.pending(call.origin_id, operation.chain, Kind::Operation(Box::new(operation)));
        self.read(|main| guard::check(main, &pending))?;
        self.look_into(&pending);
        let waiter = self.requests.push(pending);
        self.emit(Event::Request);
        waiter.wait().await
    }

    /// Queues an operation the user started in the wallet. Returns its request id.
    pub async fn propose(self: &Arc<Self>, mut operation: Operation) -> RpcResult<String> {
        self.prepare(&mut operation, &Wishes::default()).await?;
        self.propose_prepared(operation)
    }

    fn propose_prepared(self: &Arc<Self>, operation: Operation) -> RpcResult<String> {
        let origin = crate::origin::Invoker::Internal.origin_id("saf0o-internal");
        let pending = self.pending(&origin, operation.chain, Kind::Operation(Box::new(operation)));
        let id = pending.id.clone();
        self.look_into(&pending);
        let waiter = self.requests.push(pending);
        tokio::spawn(waiter.wait());
        self.emit(Event::Request);
        Ok(id)
    }

    /// Sends the whole balance of several tokens, and at the end what is left of the coin after the fee.
    /// Returns the request id.
    pub async fn sweep(
        self: &Arc<Self>,
        chain: u64,
        to: (Address, Option<String>),
        tokens: &[Address],
        coin: bool,
    ) -> RpcResult<String> {
        let account = self.signing_account()?;
        let (to, name) = to;
        if to.is_zero() || to == account || tokens.contains(&to) {
            return Err(internal("Choose another address to send to"));
        }
        let count = tokens.len() + usize::from(coin);
        if !(1..=16).contains(&count) {
            return Err(internal("Choose between 1 and 16 assets"));
        }
        let calls: Vec<_> = tokens.iter().map(|token| (*token, crate::assets::balance_of(account))).collect();
        let balances = self.numbers(chain, &calls, "latest").await?;
        let mut sends = Vec::with_capacity(count);
        for (token, balance) in tokens.iter().zip(balances) {
            let balance = balance.filter(|balance| !balance.is_zero());
            let balance = balance.ok_or_else(|| internal(format!("Nothing to send of {}", short(*token))))?;
            sends.push(crate::assets::transfer(Some(*token), to, balance));
        }
        if coin {
            sends.push(crate::assets::transfer(None, to, U256::ZERO));
        }
        let mut operation = Operation::new(chain, account, sends);
        operation.names.extend(name.map(|name| (to, name)));
        if count > 1 && self.atomic_status(chain, account).await == Atomic::Supported {
            operation.mode = Mode::Delegated;
        }
        self.prepare(&mut operation, &Wishes::default()).await?;
        if coin {
            // A new price would change what is left for the coin.
            operation.fees_fixed = true;
            let balance = operation.balance.ok_or_else(|| internal("The balance is unknown"))?;
            // The data fee can grow until the user signs.
            let fee = operation.max_fee().saturating_add(operation.data_fee);
            let left = balance.checked_sub(fee).filter(|left| !left.is_zero());
            let left = left.ok_or_else(|| internal("The balance does not cover the network fee"))?;
            operation.calls.last_mut().expect("the coin is last").value = left;
            self.prepare(&mut operation, &Wishes::default()).await?;
        }
        self.propose_prepared(operation)
    }

    /// Prepares a transaction with the nonce of a pending one: the same with a higher fee, or an empty one.
    pub async fn replace(self: &Arc<Self>, record_id: &str, cancel: bool) -> RpcResult<String> {
        let record = self.record(record_id).filter(|record| record.state == State::Pending);
        let record = record.ok_or_else(|| internal("This transaction is no longer pending"))?;
        let [sent] = record.sent.as_slice() else {
            return Err(internal("Only a single transaction can be replaced"));
        };
        if record.operation.mode.sets_code() {
            return Err(internal("An account upgrade cannot be replaced"));
        }
        let old = record.operation.fees.clone();
        let mut operation = record.operation;
        if cancel {
            let call = Call { to: Some(operation.sender), value: U256::ZERO, data: Bytes::new() };
            operation.calls = vec![call];
            (operation.mode, operation.batch, operation.access_list) = (Mode::Direct, None, None);
        }
        operation.replaces = Some(record_id.into());
        operation.nonce = Some(sent.nonce);
        let market = self.chains.fees(operation.chain).await?;
        let priority = old.priority.map(|old| replacement_fee(old).max(market.priority.unwrap_or_default()));
        let max = replacement_fee(old.max).max(market.max).max(priority.unwrap_or_default());
        operation.fees = Fees { max, priority };
        operation.fees_fixed = true;
        if cancel {
            operation.account = operation.sender;
        }
        self.propose(operation).await
    }

    /// Collects everything the review shows and the signature needs.
    pub(crate) async fn prepare(&self, operation: &mut Operation, wishes: &Wishes) -> RpcResult<()> {
        let (chain, chains) = (operation.chain, &self.chains);
        if !chains.is_connected(chain) {
            return Err(internal(format!("Chain {} not connected", quantity(chain))));
        }
        let payloads = operation.payloads()?;
        let addresses = involved(operation);
        let (next_nonce, fees, balance, codes, simulation) = join!(
            chains.quantity(chain, "eth_getTransactionCount", json!([operation.sender, "pending"])),
            chains.fees(chain),
            chains.quantity(chain, "eth_getBalance", json!([operation.sender, "latest"])),
            self.codes(chain, &addresses),
            self.simulate(operation),
        );
        if !operation.fees_fixed {
            let market = fees?;
            let priority = market.priority.map(|market| wishes.priority_fee.unwrap_or(market));
            let base = market.max.saturating_sub(market.priority.unwrap_or_default());
            let max = match priority {
                Some(priority) => wishes.max_fee.unwrap_or(base.saturating_add(priority)),
                None => wishes.gas_price.unwrap_or(market.max),
            };
            operation.fees_fixed =
                if priority.is_some() { wishes.max_fee.is_some() } else { wishes.gas_price.is_some() };
            operation.fees = Fees { max, priority: priority.map(|priority| priority.min(max)) };
        }
        operation.next_nonce = next_nonce.ok().and_then(|nonce| nonce.try_into().ok());
        operation.balance = balance.ok();
        let app_fee = [wishes.max_fee, wishes.priority_fee, wishes.gas_price].iter().any(Option::is_some);
        operation.codes = codes?;
        (operation.warnings, operation.notes) = (vec![], vec![]);

        operation.gas_limits = match wishes.gas_limit {
            Some(gas) => vec![gas],
            None => {
                let mut limits = Vec::with_capacity(payloads.len());
                for (index, payload) in payloads.iter().enumerate() {
                    limits.push(self.gas_limit(operation, index, payload, simulation.as_ref()).await);
                }
                limits
                    .into_iter()
                    .map(|limit| {
                        limit.unwrap_or_else(|warning| {
                            operation.warnings.push(warning);
                            0
                        })
                    })
                    .collect()
            }
        };
        if app_fee && operation.fees_fixed {
            operation.notes.push("The app chose the network fee".into());
        }
        let mut upgrades = vec![];
        match simulation {
            Some(simulation) => {
                if let Some(reason) = simulation.failure
                    && operation.warnings.is_empty()
                {
                    operation.warnings.push(format!("This will probably fail: {reason}"));
                }
                operation.changes = simulation.changes;
                upgrades = simulation.upgrades;
            }
            None if operation.calls.is_empty() => {}
            // Nobody can see from the calls alone what several of them do together.
            None if operation.batch.is_some() => {
                operation.warnings.push("This network could not simulate what these calls do together".into());
            }
            None => operation.notes.push("This network could not simulate the result".into()),
        }
        self.describe(operation).await;
        self.describe_code(operation, upgrades).await;
        operation.data_fee = self.data_fee(operation).await?;
        Ok(())
    }

    async fn codes(&self, chain: u64, addresses: &[Address]) -> RpcResult<BTreeMap<Address, B256>> {
        let hash = async |address: Address| Ok((address, code_hash(&self.code(chain, address).await?)));
        futures_util::future::try_join_all(addresses.iter().map(|address| hash(*address)))
            .await
            .map(BTreeMap::from_iter)
    }

    /// A gas limit with room for changes until the transaction is mined.
    async fn gas_limit(
        &self,
        operation: &Operation,
        index: usize,
        call: &Call,
        simulation: Option<&Simulation>,
    ) -> Result<u64, String> {
        let simulated = simulation.and_then(|simulation| simulation.gas_used.get(index)).copied();
        // Later calls depend on earlier ones, so only the simulation of the whole list can tell their cost.
        // It reports gas used, and a call may need more than that while it runs.
        if index > 0
            && let Some(used) = simulated
        {
            return Ok(used.saturating_mul(2));
        }
        let request = json!({ "from": operation.sender, "to": call.to, "value": call.value, "data": call.data });
        let params = match operation.mode {
            Mode::Upgrade => json!([request, "latest", upgraded_code(operation.account)]),
            _ => json!([request]),
        };
        let extra = if operation.mode.sets_code() { AUTHORIZATION_GAS } else { 0 };
        match self.chains.quantity(operation.chain, "eth_estimateGas", params).await {
            Ok(gas) => {
                let gas = u64::try_from(gas).unwrap_or(u64::MAX / 4).min(u64::MAX / 4) + extra;
                Ok((gas * 3).div_ceil(2))
            }
            Err(error) => Err(format!("This will probably fail: {}", plain(&error.message))),
        }
    }

    /// Fee for posting the data to the parent chain, with some room because its price moves.
    async fn data_fee(&self, operation: &Operation) -> RpcResult<U256> {
        if !gas::has_data_fee(operation.chain) {
            return Ok(U256::ZERO);
        }
        let mut total = U256::ZERO;
        for transaction in operation.transactions(operation.nonce.unwrap_or(u64::from(u32::MAX)))? {
            let mut bytes = transaction.unsigned();
            if operation.mode.sets_code() {
                // The authorization with its signature.
                bytes.extend(crate::random::<100>());
            }
            let call = json!([{ "to": abi::GAS_ORACLE, "data": abi::l1_fee(&bytes) }, "latest"]);
            let fee = self.chains.quantity(operation.chain, "eth_call", call).await;
            total = total.saturating_add(fee.map_err(|_| internal("Network fee unavailable"))?);
        }
        Ok(total.saturating_mul(U256::from(5)) / U256::from(4))
    }

    /// Adds token names and the warnings that follow from them.
    async fn describe(&self, operation: &mut Operation) {
        let actions: Vec<_> = operation.actions().map(|(call, action)| (call.clone(), action)).collect();
        let mut tokens: Vec<Address> = operation.changes.iter().filter_map(|change| change.token).collect();
        for (_, action) in &actions {
            if let Some(Action::Transfer { token, .. } | Action::Approve { token, .. }) = action {
                tokens.push(*token);
            }
        }
        tokens.sort_unstable();
        tokens.dedup();
        let known =
            futures_util::future::join_all(tokens.iter().map(|token| self.token(operation.chain, *token))).await;
        operation.tokens = tokens.into_iter().zip(known).filter_map(|(token, info)| Some((token, info?))).collect();

        let mut warnings = Vec::new();
        for (key, added) in operation.calls.iter().filter_map(|call| ambire::key_change(operation.account, call)) {
            if added {
                warnings.push(format!("{key} gets full control: it can take everything and add or remove keys"));
            }
        }
        if operation.keys_unknown {
            let text = "The network could not list every extra key of this account. A key that is missing here gets \
                        its control back if you upgrade the account again";
            warnings.push(text.into());
        }
        let name =
            |token: &Address| operation.tokens.get(token).map_or_else(|| short(*token), |token| token.symbol.clone());
        let has_no_code = |address: &Address| operation.codes.get(address) == Some(&KECCAK256_EMPTY);
        for (call, action) in &actions {
            match action {
                Some(Action::Approve { token, spender, amount, .. }) if abi::is_unlimited(*amount) => {
                    warnings.push(format!("{} may take all your {}, now and later", short(*spender), name(token)))
                }
                // Taking a permission back is always fine.
                Some(Action::Approve { amount, .. }) if amount.is_zero() => {}
                Some(Action::Approve { spender, .. } | Action::ApproveAll { operator: spender, .. })
                    if has_no_code(spender) =>
                {
                    warnings.push(format!("You give a permission to {}, which is not a contract", short(*spender)));
                }
                Some(Action::Transfer { token, to, .. }) if token == to => {
                    warnings.push(format!("You send {} to its own contract. It will be lost", name(token)));
                }
                _ => {}
            }
            if let Some(Action::ApproveAll { collection, operator }) = action {
                warnings.push(format!("{} may take every item you own in {}", short(*operator), short(*collection)));
            }
            if let Some(to) = call.to.filter(|to| !call.data.is_empty() && has_no_code(to)) {
                warnings.push(format!("{} is not a contract, so the data has no effect", short(to)));
            }
        }
        if operation.mode == Mode::Direct && operation.calls.iter().any(|call| call.to.is_none()) {
            let params = json!([operation.sender, "pending"]);
            let next = self.chains.quantity(operation.chain, "eth_getTransactionCount", params).await.ok();
            let next = next.and_then(|nonce| u64::try_from(nonce).ok());
            // The same choice as for the signature. An app's nonce is what it is.
            let next = next.map(|next| {
                next.max(self.read(|main| next_local_nonce(main, operation.chain, operation.sender, next)))
            });
            if let Some(nonce) = operation.nonce.or(next) {
                let address = operation.sender.create(nonce);
                operation
                    .notes
                    .push(format!("The contract gets the address {address}, if you send nothing else first"));
            }
        }
        let receivers = recipients::receivers(operation);
        let unnamed = receivers.iter().filter(|address| !operation.names.contains_key(*address));
        let names = futures_util::future::join_all(
            unnamed.map(async |address| Some((*address, self.name_of_address(*address).await?))),
        );
        let names: Vec<_> = names.await.into_iter().flatten().collect();
        operation.names.extend(names);
        for address in receivers {
            match self.read(|main| main.familiar(address, now_ms())) {
                Familiar::Known => {}
                Familiar::New => operation.notes.push(format!("You did not use {} before", short(address))),
                Familiar::Lookalike => warnings.push(format!(
                    "{address} looks like an address you used before, but it is another one. Compare every digit"
                )),
            }
        }
        if operation.mode == Mode::Direct
            && operation.calls.iter().any(|call| call.to != Some(operation.sender))
            && !has_no_code(&operation.sender)
            && !matches!(self.atomic_status(operation.chain, operation.sender).await, Atomic::Supported)
        {
            warnings.push("Your account runs code that Saf0o does not know".into());
        }
        if operation.mode == Mode::Upgrade {
            let text = "This also upgrades your account to an Ambire smart account on this network, so it can run \
                        several calls at once. You can undo it later";
            warnings.push(text.into());
        }
        operation.warnings.extend(warnings);
    }

    /// Whose code runs or changes, and what a spender may take already. A check that fails says nothing.
    async fn describe_code(&self, operation: &mut Operation, mut upgrades: Vec<(Address, Address)>) {
        let chain = operation.chain;
        upgrades.sort_unstable();
        upgrades.dedup();
        // ponytail: a contract can change its code without the standard log. Only a storage trace would show that,
        // and public nodes refuse to run one.
        let replaced = upgrades.into_iter().map(async |(proxy, code)| {
            // A new contract logs this too, but it has no users yet.
            let is_old = !self.code(chain, proxy).await.ok()?.is_empty();
            is_old.then(|| format!("This replaces the code of the contract {proxy} with {code}"))
        });
        let mut targets: Vec<Address> = operation.calls.iter().filter_map(|call| call.to).collect();
        targets.sort_unstable();
        targets.dedup();
        targets.retain(|to| *to != operation.account && operation.codes.get(to) != Some(&KECCAK256_EMPTY));
        let delegated = targets.into_iter().map(async |to| {
            let code = delegate_of(&self.code(chain, to).await.ok()?)?;
            Some(format!("{} is an account that runs the code of {code}", short(to)))
        });
        let owner = if operation.mode == Mode::Direct { operation.sender } else { operation.account };
        let approvals = operation.actions().filter_map(|(_, action)| match action {
            Some(Action::Approve { token, spender, amount, permit2: false }) if !amount.is_zero() => {
                Some((token, spender))
            }
            _ => None,
        });
        let tokens = &operation.tokens;
        let allowed = approvals.map(async |(token, spender)| {
            // The approval of one collectible looks the same. Its contract does not answer this.
            let known = tokens.get(&token)?;
            let call = json!([{ "to": token, "data": abi::allowance(owner, spender) }, "latest"]);
            let amount = self.chains.quantity(chain, "eth_call", call).await.ok().filter(|amount| !amount.is_zero())?;
            let amount = if abi::is_unlimited(amount) {
                "all".to_owned()
            } else {
                crate::assets::format_units(amount, known.decimals)
            };
            Some(format!(
                "{} may take {amount} of your {} already. This replaces that amount",
                short(spender),
                known.symbol
            ))
        });
        use futures_util::future::join_all;
        let (replaced, delegated, allowed) = join!(join_all(replaced), join_all(delegated), join_all(allowed));
        operation.warnings.extend(replaced.into_iter().flatten());
        operation.notes.extend(delegated.into_iter().chain(allowed).flatten());
    }

    /// Symbol and decimals of a token contract, as the contract states them.
    pub async fn token(&self, chain: u64, token: Address) -> Option<Token> {
        if let Some(known) = self.tokens.lock().unwrap().get(&(chain, token)) {
            return Some(known.clone());
        }
        let call = |data: &'static str| {
            self.chains.request(chain, "eth_call", json!([{ "to": token, "data": data }, "latest"]))
        };
        let (symbol, decimals) = join!(call("0x95d89b41"), call("0x313ce567"));
        let symbol: Bytes = serde_json::from_value(symbol.ok()?).ok()?;
        let info = Token {
            symbol: abi::decode_text(&symbol)?,
            decimals: decimals.ok().and_then(|value| parse_quantity(&value)?.try_into().ok()).unwrap_or(0),
        };
        self.tokens.lock().unwrap().insert((chain, token), info.clone());
        Some(info)
    }

    /// Follows the market while the user reads the review.
    pub async fn refresh_fees(&self, chain: u64) {
        let open = |request: &Pending| matches!(&request.kind, Kind::Operation(operation) if operation.chain == chain && !operation.fees_fixed);
        if !self.requests.list().iter().any(open) {
            return;
        }
        let Ok(fees) = self.chains.fees(chain).await else { return };
        self.requests.modify(|request| {
            if open(request)
                && let Kind::Operation(operation) = &mut request.kind
            {
                operation.fees = fees.clone();
            }
        });
        self.emit(Event::Changed);
    }

    /// Changes an open review.
    pub fn edit_operation(&self, id: &str, edit: impl Fn(&mut Operation)) {
        self.requests.modify(|request| {
            if request.id == id
                && let Kind::Operation(operation) = &mut request.kind
            {
                edit(operation);
            }
        });
        self.emit(Event::Changed);
    }

    /// Changes what an open review does, and checks the result again from the start.
    async fn rework(&self, id: &str, change: impl FnOnce(&mut Operation) -> RpcResult<()>) -> RpcResult<()> {
        let gone = || internal("This request is no longer available");
        let Some(Kind::Operation(before)) = self.requests.get(id).map(|request| request.kind) else {
            return Err(gone());
        };
        let mut after = before.clone();
        change(&mut after)?;
        // The user set these fees or this gas for the old calls.
        self.prepare(&mut after, &Wishes::default()).await?;
        let mut done = false;
        self.requests.modify(|request| {
            // Another change may have come first. Then this result describes calls that are gone.
            if request.id == id
                && let Kind::Operation(now) = &mut request.kind
                && (now.mode, &now.calls) == (before.mode, &before.calls)
            {
                *now = after.clone();
                done = true;
            }
        });
        self.emit(Event::Changed);
        if done { Ok(()) } else { Err(gone()) }
    }

    /// Looks at the balance, the fees and the result again, for example after the user added money.
    pub async fn check_again(&self, id: &str) -> RpcResult<()> {
        self.rework(id, |_| Ok(())).await
    }

    /// Runs a batch as separate transactions, without the account upgrade.
    pub async fn run_separately(&self, id: &str) -> RpcResult<()> {
        let split = |operation: &mut Operation| {
            if !operation.can_split || operation.mode != Mode::Upgrade {
                return Err(internal("This batch cannot run as separate transactions"));
            }
            (operation.mode, operation.can_split) = (Mode::Direct, false);
            Ok(())
        };
        self.rework(id, split).await
    }

    /// Changes how much an approval in an open review allows.
    pub async fn limit_approval(&self, id: &str, call: usize, amount: U256) -> RpcResult<()> {
        let limit = |operation: &mut Operation| {
            let call = operation.calls.get_mut(call).ok_or_else(|| internal("This call does not exist"))?;
            call.data = abi::with_amount(call, amount).ok_or_else(|| internal("This amount cannot be changed"))?;
            Ok(())
        };
        self.rework(id, limit).await
    }

    /// Signs and sends. `confirmed` says that the user saw and accepted the warnings. After an error that the
    /// user can fix, such as a locked signer, the request stays open.
    pub async fn approve_operation(self: &Arc<Self>, id: &str, confirmed: bool) -> RpcResult<()> {
        // One at a time: the next one needs the nonces this one used.
        let _turn = self.sending.lock().await;
        let request = self.requests.approve(id).ok_or_else(|| internal("This request is no longer available"))?;
        let Kind::Operation(operation) = &request.kind else {
            self.requests.reopen(id);
            return Err(internal("This request is not a transaction"));
        };
        let signed = match self.check_and_sign(&request, operation, confirmed).await {
            Ok(signed) => signed,
            Err(error) => {
                self.requests.reopen(id);
                self.emit(Event::Changed);
                return Err(error);
            }
        };
        let result = self.broadcast(&request, operation, signed).await;
        self.requests.finish(id, result.clone());
        self.emit(Event::Changed);
        if result.is_ok() {
            tokio::spawn(crate::history::follow_closely(Arc::downgrade(self), id.to_owned()));
        }
        result.map(|_| ())
    }

    async fn check_and_sign(
        &self,
        request: &Pending,
        operation: &Operation,
        confirmed: bool,
    ) -> RpcResult<Vec<(u64, Signed)>> {
        let limits = self.read(|main| guard::check(main, request))?;
        if !(operation.warnings.is_empty() && limits.is_empty()) && !confirmed {
            return Err(internal("Confirm the warnings first"));
        }
        let method = if operation.batch.is_some() { "wallet_sendCalls" } else { "eth_sendTransaction" };
        if !self.request_allowed(request, method, operation.chain) {
            return Err(RpcError::new(4100, "The app no longer has access to this account"));
        }
        let unavailable = || internal("Network check unavailable. Nothing was signed");
        let (chain, chains) = (operation.chain, &self.chains);
        let addresses = involved(operation);
        let sender = json!([operation.sender, "latest"]);
        let pending = json!([operation.sender, "pending"]);
        let fresh = async {
            join!(
                chains.quantity(chain, "eth_getTransactionCount", sender.clone()),
                chains.quantity(chain, "eth_getTransactionCount", pending),
                chains.quantity(chain, "eth_getBalance", sender.clone()),
                self.codes(chain, &addresses),
                self.data_fee(operation),
            )
        };
        let (mined, pending, balance, codes, data_fee) =
            timeout(CHECK_TIMEOUT, fresh).await.map_err(|_| unavailable())?;
        let count =
            |count: RpcResult<U256>| count.ok().and_then(|count| u64::try_from(count).ok()).ok_or_else(unavailable);
        let (mined, pending) = (count(mined)?, count(pending)?);
        if codes.map_err(|_| unavailable())? != operation.codes {
            return Err(internal("The code of an involved address changed. Nothing was signed. Start again"));
        }
        if operation.mode == Mode::Downgrade {
            // A key may have been added since the review. It would get its power back with the next upgrade.
            let keys = timeout(KEY_LIST_TIMEOUT, self.keys_before_downgrade(chain, operation.account));
            let keys = keys.await.map_err(|_| unavailable())??;
            if !keys.active.is_empty() {
                return Err(internal("The account has active keys. Nothing was signed. Remove the keys first"));
            }
            if !keys.complete && !operation.keys_unknown {
                return Err(unavailable());
            }
        }
        let mut operation = operation.clone();
        operation.balance = Some(balance.map_err(|_| unavailable())?);
        operation.data_fee = data_fee.map_err(|_| unavailable())?;
        if let Some(problem) = operation.problem() {
            return Err(internal(problem));
        }
        let nonce = match operation.nonce {
            Some(nonce) if nonce < mined => return Err(internal("This nonce was already used. Nothing was signed")),
            Some(nonce) => nonce,
            None => pending.max(self.read(|main| next_local_nonce(main, chain, operation.sender, mined))),
        };
        if let Some(holder) = self.holder(operation.sender) {
            if operation.mode.sets_code() {
                return Ok(vec![(nonce, self.delegate_on_device(holder, operation.delegation(nonce)?).await?)]);
            }
            // All of them are signed before the first one goes out, so a refusal in the middle sends nothing.
            let mut signed = vec![];
            for transaction in operation.transactions(nonce)? {
                signed.push((transaction.nonce, self.sign_on_device(holder.clone(), transaction).await?));
            }
            return Ok(signed);
        }
        let signed = self.signers.with_key(operation.sender, |key| {
            if operation.mode.sets_code() {
                let signed = operation.delegation(nonce)?.sign(key).map_err(internal)?;
                return Ok(vec![(nonce, signed)]);
            }
            let sign = |transaction: Transaction| Ok((transaction.nonce, transaction.sign(key).map_err(internal)?));
            operation.transactions(nonce)?.into_iter().map(sign).collect()
        });
        signed?
    }

    /// One nonce up or down from the one the review shows. Zero goes back to the next free one.
    pub fn step_nonce(&self, id: &str, by: i64) {
        let Some(Kind::Operation(shown)) = self.requests.get(id).map(|request| request.kind) else { return };
        let next = self.read(|main| next_nonce(main, &shown));
        self.edit_operation(id, |operation| {
            if operation.replaces.is_none() {
                let from = operation.nonce.or(next).filter(|_| by != 0);
                operation.nonce = from.map(|nonce| nonce.saturating_add_signed(by));
            }
        });
    }

    async fn broadcast(
        self: &Arc<Self>,
        request: &Pending,
        operation: &Operation,
        signed: Vec<(u64, Signed)>,
    ) -> RpcResult {
        let now = now_ms();
        let sent = signed.iter().map(|(nonce, signed)| Sent::new(*nonce, signed)).collect();
        let record = Record {
            id: request.id.clone(),
            origin_id: request.origin_id.clone(),
            origin: request.origin.clone(),
            operation: operation.clone(),
            sent,
            state: State::Pending,
            created_at: now,
            updated_at: now,
        };
        // On disk first: after a crash the wallet must still know what it may have sent.
        self.update(|main| main.history.insert(request.id.clone(), record));
        let wallet = self.clone();
        let saved = tokio::task::spawn_blocking(move || wallet.save()).await;
        if !matches!(saved, Ok(Ok(()))) {
            self.update(|main| main.history.remove(&request.id));
            return Err(internal("The transaction could not be recorded. Nothing was sent"));
        }

        let mut result = Ok(());
        for (index, (_, signed)) in signed.iter().enumerate() {
            let send = self.chains.request(operation.chain, "eth_sendRawTransaction", json!([signed.raw]));
            let answer = match timeout(CHECK_TIMEOUT, send).await {
                Ok(Ok(hash)) if hash == json!(signed.hash) => Ok(()),
                Ok(Ok(_)) => Err("Invalid transaction hash response".to_owned()),
                Ok(Err(error)) => Err(error.message),
                Err(_) => Err("The network did not answer in time".to_owned()),
            };
            if operation.mode != Mode::Direct {
                self.observe_allowances(operation, signed.hash);
            } else if let Some(call) = operation.calls.get(index) {
                self.observe_allowances(
                    &Operation::new(operation.chain, operation.account, vec![call.clone()]),
                    signed.hash,
                );
            }
            match answer {
                Ok(()) => self.update(|main| {
                    if let Some(record) = main.history.get_mut(&request.id) {
                        record.sent[index].accepted = true;
                    }
                }),
                Err(message) => {
                    // This one may still have arrived, so keep watching it. The later ones never left.
                    self.update(|main| {
                        if let Some(record) = main.history.get_mut(&request.id) {
                            record.sent[index].error = Some(message.clone());
                            record.sent.truncate(index + 1);
                        }
                    });
                    let data = json!({ "code": "submission-unconfirmed", "hash": signed.hash });
                    result = Err(RpcError { code: -32603, message, data: Some(data) });
                    break;
                }
            }
        }
        match &operation.batch {
            // The id lets the app follow what did get out.
            Some(id) if result.is_ok() || signed.len() > 1 => Ok(json!({ "id": id })),
            _ => result.map(|()| json!(signed.last().map(|(_, signed)| signed.hash))),
        }
    }
}

/// The nonce that signing takes when the user sets none.
pub fn next_nonce(main: &crate::state::Main, operation: &Operation) -> Option<u64> {
    operation.next_nonce.map(|next| next.max(next_local_nonce(main, operation.chain, operation.sender, next)))
}

/// The nonce after our own newest transaction, if the node may not know that one yet.
fn next_local_nonce(main: &crate::state::Main, chain: u64, sender: Address, mined: u64) -> u64 {
    let cutoff = now_ms().saturating_sub(NONCE_MEMORY_MS);
    let ours = main.history.values().filter(|record| {
        record.operation.chain == chain
            && record.operation.sender == sender
            && record.state == State::Pending
            && record.created_at > cutoff
    });
    let next = |record: &Record| {
        let used = if record.operation.mode.sets_code() { 2 } else { 1 };
        record.sent.iter().filter(|sent| sent.accepted).map(move |sent| sent.nonce + used).max()
    };
    ours.filter_map(next).max().unwrap_or(mined)
}

/// Addresses whose code decides what the operation does.
fn involved(operation: &Operation) -> Vec<Address> {
    let mut addresses = vec![operation.account, operation.sender];
    if matches!(operation.mode, Mode::Delegated | Mode::Upgrade) {
        addresses.push(tx::AMBIRE);
    }
    for (call, action) in operation.actions() {
        addresses.extend(call.to);
        if let Some(Action::Approve { spender, .. } | Action::ApproveAll { operator: spender, .. }) = action {
            addresses.push(spender);
        }
    }
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}

/// The delegate in an EIP-7702 account's code.
pub fn delegate_of(code: &[u8]) -> Option<Address> {
    let address = code.strip_prefix(&[0xef, 0x01, 0x00])?;
    (address.len() == 20).then(|| Address::from_slice(address))
}

/// State override that gives an account the code it will have after the upgrade.
pub(crate) fn upgraded_code(account: Address) -> Value {
    let code = [&[0xef, 0x01, 0x00], tx::AMBIRE.as_slice()].concat();
    json!({ account.to_string(): { "code": crate::hex(&code) } })
}

/// First and last digits of an address, for text.
pub fn short(address: Address) -> String {
    let text = address.to_string();
    format!("{}…{}", &text[..8], &text[36..])
}

/// Node messages are untrusted text: keep them short and on one line.
pub fn plain(message: &str) -> String {
    message.chars().map(|c| if c.is_control() { ' ' } else { c }).take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: Address = Address::repeat_byte(0xaa);

    fn parse(tx: Value) -> Result<(Operation, Wishes), i64> {
        parse_transaction(Some(&tx), 1, ACCOUNT).map_err(|error| error.code)
    }

    #[test]
    fn transactions_with_a_hidden_meaning_are_refused() {
        let to = Address::repeat_byte(1);
        assert!(parse(json!({ "to": to, "value": "0x01", "data": "0x", "chainId": "0x1", "type": 2 })).is_ok());
        for (field, value, code) in [
            ("authorizationList", json!([]), 4200),
            ("type", json!("0x4"), 4200),
            ("type", json!("0x3"), 4200),
            ("type", json!("two"), -32602),
            ("chainId", json!("0xa"), -32602),
            ("from", json!(to), -32603),
            ("input", json!("0x01"), -32602),
            ("value", json!("1000"), -32602),
            ("data", json!("0x123"), -32602),
            ("data", json!("1234"), -32602),
            ("to", json!("vitalik.eth"), -32602),
            ("nonce", json!(-1), -32603),
            ("gas", json!("0x1ffffffffffffffff"), -32602),
            ("accessList", json!([{ "address": to, "storageKeys": [], "x": 1 }]), -32602),
        ] {
            let mut tx = json!({ "to": to });
            tx[field] = value;
            assert_eq!(parse(tx.clone()).err(), Some(code), "{tx}");
        }
    }

    fn batch(change: impl Fn(&mut Value)) -> Result<SendCalls, i64> {
        let mut request = json!({ "version": "2.0.0", "chainId": "0x1", "atomicRequired": true,
                                  "calls": [{ "to": Address::repeat_byte(1), "data": "0x01" }] });
        change(&mut request);
        parse_send_calls(&json!([request]), ACCOUNT).map_err(|error| error.code)
    }

    #[test]
    fn a_batch_cannot_take_over_the_account() {
        assert!(batch(|_| {}).is_ok());
        assert_eq!(batch(|r| r["calls"][0]["to"] = json!(ACCOUNT)).err(), Some(-32602));
        assert_eq!(batch(|r| r["from"] = json!(Address::ZERO)).err(), Some(4100));
        assert_eq!(batch(|r| r["capabilities"] = json!({ "paymaster": {} })).err(), Some(5700));
        assert!(batch(|r| r["capabilities"] = json!({ "paymaster": { "optional": true } })).is_ok());
        assert_eq!(batch(|r| r["calls"] = json!(vec![r["calls"][0].clone(); 17])).err(), Some(5740));
        assert_eq!(batch(|r| r["calls"][0]["capabilities"] = json!({ "x": { "optional": false } })).err(), Some(5700));
        assert_eq!(batch(|r| r["calls"][0]["value"] = json!("100")).err(), Some(-32602));
        assert_eq!(batch(|r| r["extra"] = json!(1)).err(), Some(-32602));
    }

    #[test]
    fn the_user_cannot_approve_what_the_account_cannot_pay() {
        let call = Call { to: Some(ACCOUNT), value: U256::from(100), data: Bytes::new() };
        let mut operation = Operation::new(1, ACCOUNT, vec![call]);
        assert_eq!(operation.problem(), Some("Set a gas limit first"));
        operation.gas_limits = vec![10];
        operation.fees = Fees { max: U256::from(2), priority: Some(U256::from(1)) };
        operation.data_fee = U256::from(5);
        assert_eq!(operation.problem(), Some("The balance is unknown"));
        operation.balance = Some(U256::from(124));
        assert!(operation.problem().is_some());
        operation.balance = Some(U256::from(125));
        assert_eq!(operation.problem(), None);
        // A key that acts for the account pays only the fees.
        (operation.sender, operation.balance) = (Address::ZERO, Some(U256::from(25)));
        assert_eq!(operation.problem(), None);
        operation.balance = Some(U256::MAX);
        operation.fees.max = U256::from(10).pow(U256::from(18));
        assert_eq!(operation.problem(), Some("The network fee is above the safety limit"));
    }

    #[test]
    fn the_user_sets_the_nonce_but_not_of_a_replacement() {
        let fees = |max: u64| Fees { max: U256::from(max), priority: Some(U256::from(1)) };
        let mut operation = Operation::new(1, Address::ZERO, vec![]);
        (operation.fees, operation.gas_limits) = (fees(5), vec![21_000]);
        assert!(operation.adjust(&fees(5), &[21_000], Some(7)));
        assert_eq!((operation.nonce, operation.fees_fixed), (Some(7), false));
        assert!(operation.adjust(&fees(6), &[21_000], None));
        assert_eq!((operation.nonce, operation.fees_fixed), (None, true));
        assert!(!operation.adjust(&fees(6), &[21_000, 21_000], Some(8)), "a batch became one transaction meanwhile");
        // Two payments instead of one would go out.
        (operation.replaces, operation.nonce) = (Some("old".into()), Some(3));
        assert!(operation.adjust(&fees(9), &[21_000], Some(8)));
        assert_eq!(operation.nonce, Some(3));
    }
}
