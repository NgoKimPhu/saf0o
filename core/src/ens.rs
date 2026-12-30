//! ENS names, read from Ethereum through the user's own node.

use std::{collections::HashMap, sync::Weak, time::Duration};

use alloy_primitives::{Address, B256, Bytes, U256, address, hex, keccak256};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

use crate::{
    Wallet, abi,
    names::normalize,
    rpc::{RpcError, RpcResult},
    web::Ask,
};

const REGISTRY: Address = address!("00000000000C2E074eC69A0dFb2997BA6C7d2e1e");
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(20);
/// `OffchainLookup` of EIP-3668: the answer is on another server.
const LOOKUP: [u8; 4] = hex!("556f1830");
/// `resolve(bytes name, bytes data)` of ENSIP-10: one resolver for all names below another one.
const RESOLVE: [u8; 4] = hex!("9061b923");
const MAX_LOOKUPS: usize = 4;
const MAX_GATEWAYS: usize = 4;
/// A review does not wait longer than this for a name.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the name of an own account counts, and the wait after a failed lookup.
const NAME_AGE: Duration = Duration::from_secs(60 * 60);
const NAME_RETRY: Duration = Duration::from_secs(60);

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

fn name_hash(name: &str) -> B256 {
    name.rsplit('.').fold(B256::ZERO, |node, label| keccak256([node, keccak256(label)].concat()))
}

fn to_address(value: U256) -> Option<Address> {
    let word = B256::from(value);
    (!value.is_zero() && word[..12] == [0; 12]).then(|| Address::from_word(word))
}

/// Whether a text is a name to look up, and not an address or the name of a contact.
pub fn is_name(text: &str) -> bool {
    let text = text.trim();
    !text.starts_with("0x") && !text.contains(char::is_whitespace) && text.contains('.')
}

/// A request for other servers, as a contract states it.
#[derive(Debug, PartialEq)]
struct Lookup {
    sender: Address,
    gateways: Vec<String>,
    data: Bytes,
    callback: [u8; 4],
    extra: Bytes,
}

/// The number at a place, if it can be a length or an offset.
fn number(data: &[u8], at: usize) -> Option<usize> {
    let word = U256::from_be_slice(data.get(at..at.checked_add(32)?)?);
    usize::try_from(word).ok().filter(|number| *number <= data.len())
}

fn bytes_at(data: &[u8], at: usize) -> Option<&[u8]> {
    let length = number(data, at)?;
    data.get(at + 32..(at + 32).checked_add(length)?)
}

impl Lookup {
    fn read(error: &[u8]) -> Option<Self> {
        let data = error.strip_prefix(&LOOKUP)?;
        let list = number(data, 32)?;
        let entries = data.get(list + 32..)?;
        let gateway = |index: usize| {
            let text = bytes_at(entries, number(entries, index * 32)?)?;
            String::from_utf8(text.to_vec()).ok()
        };
        Some(Self {
            sender: Address::from_slice(data.get(12..32)?),
            gateways: (0..number(data, list)?.min(MAX_GATEWAYS)).map(gateway).collect::<Option<_>>()?,
            data: bytes_at(data, number(data, 64)?)?.to_vec().into(),
            callback: data.get(96..100)?.try_into().ok()?,
            extra: bytes_at(data, number(data, 128)?)?.to_vec().into(),
        })
    }

    /// The contract checks the answer, so a gateway can refuse a name but not change it.
    async fn ask(&self) -> Option<Bytes> {
        for gateway in &self.gateways {
            let sender = hex::encode_prefixed(self.sender);
            let url = gateway.replace("{sender}", &sender).replace("{data}", &self.data.to_string());
            let Ok(mut ask) = Ask::get(&url) else { continue };
            if !gateway.contains("{data}") {
                let body = json!({ "data": self.data, "sender": sender }).to_string();
                ask = ask.post(&[("content-type", "application/json")], body);
            }
            ask.gateway = true;
            let Ok(mut answer) = ask.json().await else { continue };
            if let Ok(data) = serde_json::from_value(answer["data"].take()) {
                return Some(data);
            }
        }
        None
    }
}

/// A call with two `bytes` arguments.
fn encode_two(selector: [u8; 4], first: &[u8], second: &[u8]) -> Bytes {
    let padded = |bytes: &[u8]| bytes.len().next_multiple_of(32);
    let mut call = selector.to_vec();
    call.extend(abi::word(U256::from(64)));
    call.extend(abi::word(U256::from(96 + padded(first))));
    for bytes in [first, second] {
        call.extend(abi::word(U256::from(bytes.len())));
        call.extend(bytes);
        call.resize(call.len() + padded(bytes) - bytes.len(), 0);
    }
    call.into()
}

/// The wire form of a name that `resolve` takes.
fn dns_name(name: &str) -> Option<Vec<u8>> {
    let mut encoded = vec![];
    for label in name.split('.') {
        encoded.push(u8::try_from(label.len()).ok()?);
        encoded.extend(label.as_bytes());
    }
    encoded.push(0);
    Some(encoded)
}

impl Wallet {
    async fn ens_call(&self, to: Address, data: &Bytes) -> RpcResult<Bytes> {
        let answer = self.chains.request(1, "eth_call", json!([{ "to": to, "data": data }, "latest"])).await?;
        serde_json::from_value(answer).map_err(|_| failed("The node gave no data"))
    }

    /// Like `ens_call`, and asks other servers if the contract says so.
    async fn ens_call_out(&self, to: Address, mut data: Bytes) -> RpcResult<Bytes> {
        for _ in 0..MAX_LOOKUPS {
            let error = match self.ens_call(to, &data).await {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            let lookup = error.data.as_ref().and_then(Value::as_str).and_then(|data| hex::decode(data).ok());
            // Another sender could be a contract that calls a stranger's one and passes its error on.
            let lookup = lookup.and_then(|data| Lookup::read(&data)).filter(|lookup| lookup.sender == to);
            let Some(lookup) = lookup else { return Err(error) };
            let answer = lookup.ask().await.ok_or_else(|| failed("The server of this name did not answer"))?;
            data = encode_two(lookup.callback, &answer, &lookup.extra);
        }
        Err(failed("The name leads to too many servers"))
    }

    async fn ens_address(&self, to: Address, data: Bytes) -> RpcResult<Option<Address>> {
        Ok(U256::try_from_be_slice(&self.ens_call(to, &data).await?).and_then(to_address))
    }

    async fn resolver(&self, node: B256) -> RpcResult<Option<Address>> {
        self.ens_address(REGISTRY, abi::encode(hex!("0178b8bf"), &[node])).await
    }

    /// Asks the resolver of a name. Only with `servers` it may ask servers that the name's owner chose.
    async fn ask_name(&self, name: &str, selector: [u8; 4], servers: bool) -> RpcResult<Option<Bytes>> {
        let question = abi::encode(selector, &[name_hash(name)]);
        let call = async |to, data: Bytes| match servers {
            true => self.ens_call_out(to, data).await,
            false => self.ens_call(to, &data).await,
        };
        // The name itself, or the nearest one above it that answers for all names below.
        let mut above = name;
        let resolver = loop {
            if let Some(resolver) = self.resolver(name_hash(above)).await? {
                break resolver;
            }
            let Some((_, parent)) = above.split_once('.') else { return Ok(None) };
            above = parent;
        };
        let supports = abi::encode(hex!("01ffc9a7"), &[B256::right_padding_from(&RESOLVE)]);
        // Old resolvers do not know this question and fail.
        let supports = self.ens_call(resolver, &supports).await;
        let is_wild = supports.is_ok_and(|answer| answer.len() == 32 && answer[31] == 1);
        if is_wild {
            let encoded = dns_name(name).ok_or_else(|| failed("The name is too long"))?;
            let answer = match call(resolver, encode_two(RESOLVE, &encoded, &question)).await {
                // The resolver of "eth" fails like this for a name that nobody has.
                Err(error) if error.code == 3 || error.message.contains("revert") => return Ok(None),
                answer => answer?,
            };
            let inner = number(&answer, 0).and_then(|at| bytes_at(&answer, at)).unwrap_or_default();
            Ok(Some(inner.to_vec().into()))
        } else if above == name {
            call(resolver, question).await.map(Some)
        } else {
            Ok(None)
        }
    }

    async fn address_of_name(&self, name: &str, servers: bool) -> RpcResult<Option<Address>> {
        let answer = self.ask_name(name, hex!("3b3b57de"), servers).await?.filter(|answer| answer.len() == 32);
        Ok(answer.and_then(|answer| to_address(U256::from_be_slice(&answer))))
    }

    /// The address a name stands for.
    pub async fn resolve_name(&self, name: &str) -> RpcResult<Address> {
        let name = normalize(name)
            .ok_or_else(|| failed("This is not a valid name. Characters that imitate others are refused"))?;
        if !self.chains.is_connected(1) {
            return Err(failed("Names need a connection to Ethereum. Enter the address"));
        }
        let found = timeout(RESOLVE_TIMEOUT, self.address_of_name(&name, true)).await;
        let found =
            found.ok().and_then(Result::ok).ok_or_else(|| failed("The name could not be looked up. Try again"))?;
        found.ok_or_else(|| failed(format!("{name} has no address on Ethereum. Enter the address")))
    }

    /// The name an address chose for itself. Anyone can claim any name, so it counts only when the name points
    /// back to the address.
    async fn chosen_name(&self, address: Address, servers: bool) -> RpcResult<Option<String>> {
        // Without an own record, the resolver of "reverse" gives the name the address chose for all networks.
        let reverse = format!("{}.addr.reverse", hex::encode(address));
        let Some(data) = self.ask_name(&reverse, hex!("691f3431"), servers).await? else { return Ok(None) };
        let Some(claimed) = abi::decode_text(&data) else { return Ok(None) };
        // A name that is not in its normal form is not the name it seems to be.
        let Some(name) = normalize(&claimed).filter(|name| *name == claimed) else { return Ok(None) };
        Ok((self.address_of_name(&name, servers).await? == Some(address)).then_some(name))
    }

    /// Never asks other servers: a stranger could learn who looks at their address.
    pub(crate) async fn name_of_address(&self, address: Address) -> Option<String> {
        if !self.chains.is_connected(1) {
            return None;
        }
        timeout(LOOKUP_TIMEOUT, self.chosen_name(address, false)).await.ok()?.ok()?
    }
}

/// Keeps the ENS name of each account up to date, in the field the Electron app used.
pub(crate) async fn follow_names(wallet: Weak<Wallet>) {
    let mut next: HashMap<Address, Instant> = HashMap::new();
    loop {
        sleep(Duration::from_secs(2)).await;
        let Some(wallet) = wallet.upgrade() else { return };
        if !wallet.chains.is_connected(1) {
            continue;
        }
        let accounts: Vec<String> = wallet.read(|main| main.accounts.keys().cloned().collect());
        for id in accounts {
            let Ok(address) = id.parse::<Address>() else { continue };
            if next.get(&address).is_some_and(|at| *at > Instant::now()) {
                continue;
            }
            // A watched address can be a stranger's.
            let look = wallet.chosen_name(address, wallet.can_sign_for(address));
            let found = timeout(RESOLVE_TIMEOUT, look).await;
            let Ok(Ok(name)) = found else {
                // The name from before stays.
                next.insert(address, Instant::now() + NAME_RETRY);
                continue;
            };
            next.insert(address, Instant::now() + NAME_AGE);
            let name = name.map_or(Value::Null, Value::from);
            if wallet.read(|main| main.accounts.get(&id).is_some_and(|account| account["ensName"] != name)) {
                wallet.update(|main| {
                    if let Some(account) = main.accounts.get_mut(&id).and_then(Value::as_object_mut) {
                        match name {
                            Value::Null => account.remove("ensName"),
                            name => account.insert("ensName".into(), name),
                        };
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::b256;

    #[test]
    fn names_hash_like_the_standard_says() {
        // The examples of EIP-137.
        assert_eq!(name_hash("eth"), b256!("93cdeb708b7545dc668eb9280176169d1c33cfd8ed6f04690a0bcc88a93fc4ae"));
        assert_eq!(name_hash("foo.eth"), b256!("de9b09fd7c5f901e23a3f19fecc54828e9c848539801e86591bd9801b019f84f"));
    }

    #[test]
    fn a_broken_lookup_is_no_lookup() {
        let word = |value: u64| abi::word(U256::from(value)).to_vec();
        let mut error = LOOKUP.to_vec();
        // sender, urls, data, callback, extra
        error.extend([word(7), word(160), word(288), hex!("aabbccdd").to_vec(), vec![0; 28], word(320)].concat());
        error.extend([word(1), word(32), word(3), b"a/b".to_vec(), vec![0; 29]].concat());
        error.extend([word(0), word(1), vec![9]].concat());
        let lookup = Lookup::read(&error).unwrap();
        assert_eq!((lookup.gateways, lookup.extra), (vec!["a/b".into()], Bytes::from([9])));
        assert_eq!(lookup.callback, hex!("aabbccdd"));
        for length in 0..error.len() {
            assert_eq!(Lookup::read(&error[..length]), None, "{length}");
        }
        error[4 + 64..4 + 96].fill(0xff);
        assert_eq!(Lookup::read(&error), None);
    }

    #[test]
    fn a_result_that_is_not_an_address_is_ignored() {
        assert_eq!(to_address(U256::ZERO), None);
        assert_eq!(to_address(U256::MAX), None);
        assert_eq!(to_address(U256::from(1)), Some(Address::with_last_byte(1)));
    }
}
