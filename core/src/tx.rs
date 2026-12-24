//! Transactions: RLP encoding, signing and EIP-7702 delegation. Checked byte for byte against the Electron app.

use alloy_primitives::{Address, B256, Bytes, U256, address, keccak256};
use alloy_rlp::{Encodable, Header};
use serde::{Deserialize, Serialize};

use crate::keys::{Key, Signature};

/// The only contract an account may be delegated to, and the chains where saf0o allows it.
pub const AMBIRE: Address = address!("5A7FC11397E9a8AD41BF10bf13F22B0a63f96f6d");
const AMBIRE_CHAINS: [u64; 10] = [1, 10, 56, 100, 137, 143, 4663, 8453, 42161, 84532];
/// Hash of the code at `AMBIRE`. Compare it with the chain before delegating.
pub const AMBIRE_CODE_HASH: B256 =
    alloy_primitives::b256!("386e55cb86f9a31fdb7926ceab54847aa4542b7a0517216144a956982a21ade3");
const DELEGATION_GAS: u64 = 46_000;
const MAX_DELEGATION_DATA: usize = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessListItem {
    pub address: Address,
    pub storage_keys: Vec<B256>,
}

/// What the sender pays, together with the transaction format that carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Legacy { gas_price: U256 },
    Eip2930 { gas_price: U256, access_list: Vec<AccessListItem> },
    Eip1559 { max_fee: U256, priority_fee: U256, access_list: Vec<AccessListItem> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    pub chain: u64,
    pub nonce: u64,
    /// `None` creates a contract.
    pub to: Option<Address>,
    pub value: U256,
    pub data: Bytes,
    pub gas_limit: u64,
    pub kind: Kind,
}

/// Sets or, with `delegate: None`, clears the sender's code in a transaction to itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delegation {
    pub chain: u64,
    pub authority: Address,
    pub nonce: u64,
    pub delegate: Option<Address>,
    /// Called on the new code in the same transaction.
    pub data: Bytes,
    pub gas_limit: u64,
    pub max_fee: U256,
    pub priority_fee: U256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    pub raw: Bytes,
    pub hash: B256,
}

impl Signed {
    fn new(raw: Vec<u8>) -> Self {
        Self { hash: keccak256(&raw), raw: raw.into() }
    }
}

/// Collects the encoded items of one RLP list.
#[derive(Default)]
struct List(Vec<u8>);

impl List {
    fn add(&mut self, item: impl Encodable) -> &mut Self {
        item.encode(&mut self.0);
        self
    }

    fn add_list(&mut self, list: &List) -> &mut Self {
        Header { list: true, payload_length: list.0.len() }.encode(&mut self.0);
        self.0.extend_from_slice(&list.0);
        self
    }

    fn add_signature(&mut self, v: u64, signature: &Signature) -> &mut Self {
        self.add(v).add(U256::from_be_bytes(signature.r)).add(U256::from_be_bytes(signature.s))
    }

    /// The finished list after a transaction type or signing prefix.
    fn finish(&self, prefix: &[u8]) -> Vec<u8> {
        let mut bytes = prefix.to_vec();
        Header { list: true, payload_length: self.0.len() }.encode(&mut bytes);
        bytes.extend_from_slice(&self.0);
        bytes
    }
}

fn access_list(items: &[AccessListItem]) -> List {
    let mut list = List::default();
    for item in items {
        let (mut entry, mut keys) = (List::default(), List::default());
        for key in &item.storage_keys {
            keys.add(key);
        }
        entry.add(item.address).add_list(&keys);
        list.add_list(&entry);
    }
    list
}

impl Transaction {
    /// The most the sender can pay for gas, for chains without extra data fees.
    pub fn max_gas_cost(&self) -> U256 {
        let price = match &self.kind {
            Kind::Legacy { gas_price } | Kind::Eip2930 { gas_price, .. } => gas_price,
            Kind::Eip1559 { max_fee, .. } => max_fee,
        };
        price.saturating_mul(U256::from(self.gas_limit))
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.chain == 0 {
            return Err("could not determine chain id for transaction");
        }
        // Such a transaction can never be mined, and wrapping arithmetic elsewhere could show a small fee for it.
        if self.nonce == u64::MAX || self.max_gas_cost() == U256::MAX {
            return Err("transaction nonce or gas cost is out of range");
        }
        match &self.kind {
            Kind::Eip1559 { max_fee, priority_fee, .. } if priority_fee > max_fee => {
                Err("the priority fee is higher than the maximum fee")
            }
            _ => Ok(()),
        }
    }

    /// The unsigned fields and the transaction type.
    fn fields(&self) -> (List, u8) {
        let mut list = List::default();
        let (kind, access) = match &self.kind {
            Kind::Legacy { gas_price } => {
                list.add(self.nonce).add(gas_price);
                (0, None)
            }
            Kind::Eip2930 { gas_price, access_list } => {
                list.add(self.chain).add(self.nonce).add(gas_price);
                (1, Some(access_list))
            }
            Kind::Eip1559 { max_fee, priority_fee, access_list } => {
                list.add(self.chain).add(self.nonce).add(priority_fee).add(max_fee);
                (2, Some(access_list))
            }
        };
        list.add(self.gas_limit);
        match self.to {
            Some(to) => list.add(to),
            None => list.add(Bytes::new()),
        };
        list.add(self.value).add(&self.data);
        if let Some(items) = access {
            list.add_list(&access_list(items));
        }
        (list, kind)
    }

    /// Bytes without a signature, for fee estimates.
    pub fn unsigned(&self) -> Vec<u8> {
        let (fields, kind) = self.fields();
        fields.finish(if kind == 0 { &[] } else { std::slice::from_ref(&kind) })
    }

    /// What gets hashed and signed, and how many bytes at its end are the chain id of the old format.
    pub fn payload(&self) -> (Vec<u8>, usize) {
        let (mut fields, kind) = self.fields();
        if kind != 0 {
            return (fields.finish(&[kind]), 0);
        }
        // EIP-155: the chain id is signed, then folded into v.
        let before = fields.0.len();
        fields.add(self.chain).add(0u8).add(0u8);
        (fields.finish(&[]), fields.0.len() - before)
    }

    /// Checks the transaction, lets `sign` sign its hash, and puts the signature in.
    pub fn complete(&self, sign: impl FnOnce(B256) -> Result<Signature, &'static str>) -> Result<Signed, &'static str> {
        self.validate()?;
        let (mut fields, kind) = self.fields();
        let v = if kind == 0 {
            self.chain.checked_mul(2).and_then(|twice| twice.checked_add(35)).ok_or("invalid chain id")?
        } else {
            0
        };
        let signature = sign(keccak256(self.payload().0))?;
        fields.add_signature(v + u64::from(signature.odd), &signature);
        Ok(Signed::new(fields.finish(if kind == 0 { &[] } else { std::slice::from_ref(&kind) })))
    }

    pub fn sign(&self, key: &Key) -> Result<Signed, &'static str> {
        self.complete(|digest| Ok(key.sign(digest)))
    }
}

pub fn is_allowed_delegate(chain: u64, address: Address) -> bool {
    address == AMBIRE && AMBIRE_CHAINS.contains(&chain)
}

impl Delegation {
    fn validate(&self) -> Result<(), &'static str> {
        if self.chain == 0 {
            // Chain 0 would make the authorization valid on every chain.
            return Err("a delegation needs a chain id");
        }
        match self.delegate {
            Some(delegate) if !is_allowed_delegate(self.chain, delegate) => {
                return Err("this delegate is not allowed on this chain");
            }
            None if !self.data.is_empty() => return Err("a revocation cannot carry data"),
            _ => {}
        }
        if self.data.len() > MAX_DELEGATION_DATA {
            return Err("the delegation call is too large");
        }
        if self.nonce > (1 << 53) - 3 {
            return Err("the delegation nonce is too large");
        }
        if self.gas_limit < DELEGATION_GAS || self.max_fee.is_zero() || self.priority_fee > self.max_fee {
            return Err("the delegation fees are invalid");
        }
        Ok(())
    }

    /// The checks run here, next to the key, so no caller can skip them.
    pub fn sign(&self, key: &Key) -> Result<Signed, &'static str> {
        self.complete(key.address(), |digest| Ok(key.sign(digest)))
    }

    /// Lets `sign` sign the hash of the authorization, then the one of the transaction around it.
    pub fn complete(
        &self,
        signer: Address,
        mut sign: impl FnMut(B256) -> Result<Signature, &'static str>,
    ) -> Result<Signed, &'static str> {
        self.validate()?;
        if signer != self.authority {
            return Err("this key does not control the account");
        }
        let delegate = self.delegate.unwrap_or_default();
        // The transaction itself uses `nonce`, so the authorization in it needs the next one.
        let mut authorization = List::default();
        authorization.add(self.chain).add(delegate).add(self.nonce + 1);
        let signature = sign(keccak256(authorization.finish(&[5])))?;
        authorization.add_signature(signature.odd.into(), &signature);

        let mut fields = List::default();
        fields.add(self.chain).add(self.nonce).add(self.priority_fee).add(self.max_fee).add(self.gas_limit);
        fields.add(self.authority).add(U256::ZERO).add(&self.data).add_list(&List::default());
        let mut authorizations = List::default();
        fields.add_list(authorizations.add_list(&authorization));
        let signature = sign(keccak256(fields.finish(&[4])))?;
        fields.add_signature(signature.odd.into(), &signature);
        Ok(Signed::new(fields.finish(&[4])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::tests::vectors;
    use serde_json::Value;

    fn number(value: &Value) -> U256 {
        value.as_str().unwrap().parse().unwrap()
    }

    fn transaction(tx: &Value) -> Transaction {
        let access_list = || {
            let items = tx["accessList"].as_array().into_iter().flatten();
            items
                .map(|item| AccessListItem {
                    address: item["address"].as_str().unwrap().parse().unwrap(),
                    storage_keys: serde_json::from_value(item["storageKeys"].clone()).unwrap(),
                })
                .collect()
        };
        Transaction {
            chain: number(&tx["chainId"]).to(),
            nonce: number(&tx["nonce"]).to(),
            to: tx["to"].as_str().map(|to| to.parse().unwrap()),
            value: number(&tx["value"]),
            data: tx["data"].as_str().unwrap().parse().unwrap(),
            gas_limit: number(&tx["gasLimit"]).to(),
            kind: match tx["type"].as_str().unwrap() {
                "0x0" => Kind::Legacy { gas_price: number(&tx["gasPrice"]) },
                "0x1" => Kind::Eip2930 { gas_price: number(&tx["gasPrice"]), access_list: access_list() },
                _ => Kind::Eip1559 {
                    max_fee: number(&tx["maxFeePerGas"]),
                    priority_fee: number(&tx["maxPriorityFeePerGas"]),
                    access_list: access_list(),
                },
            },
        }
    }

    #[test]
    fn signed_transactions_match_the_electron_app() {
        let (vectors, key) = vectors();
        let cases = vectors["transactions"].as_array().unwrap();
        assert!(cases.len() >= 100);
        for case in cases {
            let signed = transaction(&case["tx"]).sign(&key).unwrap();
            assert_eq!(signed.raw.to_string(), case["result"].as_str().unwrap(), "{}", case["tx"]);
        }
    }

    fn delegation(request: &Value) -> Delegation {
        let delegate: Address = request["delegate"].as_str().unwrap().parse().unwrap();
        Delegation {
            chain: number(&request["chainId"]).to(),
            authority: request["authority"].as_str().unwrap().parse().unwrap(),
            nonce: number(&request["nonce"]).to(),
            delegate: (!delegate.is_zero()).then_some(delegate),
            data: request["data"].as_str().unwrap().parse().unwrap(),
            gas_limit: number(&request["gasLimit"]).to(),
            max_fee: number(&request["maxFeePerGas"]),
            priority_fee: number(&request["maxPriorityFeePerGas"]),
        }
    }

    #[test]
    fn signed_delegations_match_the_electron_app() {
        let (vectors, key) = vectors();
        let cases = vectors["delegations"].as_array().unwrap();
        assert!(cases.len() >= 20);
        for case in cases {
            let signed = delegation(&case["request"]).sign(&key).unwrap();
            assert_eq!(signed.raw.to_string(), case["result"].as_str().unwrap(), "{}", case["request"]);
        }
    }

    #[test]
    fn a_delegation_that_could_hand_over_the_account_is_refused() {
        let (vectors, key) = vectors();
        let upgrade = delegation(&vectors["delegations"][1]["request"]);
        assert!(upgrade.sign(&key).is_ok());
        let refused = |change: fn(&mut Delegation)| {
            let mut changed = upgrade.clone();
            change(&mut changed);
            changed.sign(&key).is_err()
        };
        assert!(refused(|d| d.delegate = Some(Address::repeat_byte(1))));
        assert!(refused(|d| d.chain = 0));
        assert!(refused(|d| d.chain = 56_000));
        assert!(refused(|d| d.authority = Address::repeat_byte(1)));
        assert!(refused(|d| (d.delegate, d.data) = (None, Bytes::from_static(&[1]))));
        assert!(refused(|d| d.gas_limit = 45_999));
    }

    #[test]
    fn unsafe_fees_and_chains_are_refused() {
        let (vectors, key) = vectors();
        let kind = |max_fee, priority_fee| Kind::Eip1559 { max_fee, priority_fee, access_list: vec![] };
        let mut tx = transaction(&vectors["transactions"][0]["tx"]);
        tx.kind = kind(U256::from(1), U256::from(2));
        assert!(tx.sign(&key).is_err());
        tx.kind = kind(U256::MAX, U256::from(2));
        assert!(tx.sign(&key).is_err());
        tx.kind = kind(U256::from(2), U256::from(2));
        assert!(tx.sign(&key).is_ok());
        tx.chain = 0;
        assert!(tx.sign(&key).is_err());
    }
}
