//! ENS names, read from Ethereum through the user's own node.

use std::time::Duration;

use alloy_primitives::{Address, B256, Bytes, U256, address, hex, keccak256};
use serde_json::json;
use tokio::time::timeout;

use crate::{
    Wallet, abi,
    rpc::{RpcError, RpcResult},
};

const REGISTRY: Address = address!("00000000000C2E074eC69A0dFb2997BA6C7d2e1e");
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(8);
/// A review does not wait longer than this for a name.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

/// The normal form of a name. Only plain letters, digits and hyphens: other scripts have look-alike letters.
// ponytail: refuses names that need the ENSIP-15 tables; add those tables if someone uses such a name.
fn normalize(name: &str) -> Option<String> {
    let name = name.trim().to_ascii_lowercase();
    let label = |label: &str| {
        let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        // An underscore is valid only at the start, and a double hyphen there marks an encoded name.
        let rest = label.trim_start_matches('_');
        !label.is_empty() && rest.bytes().all(plain) && label.get(2..4) != Some("--")
    };
    (name.len() <= 255 && name.contains('.') && name.split('.').all(label)).then_some(name)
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

impl Wallet {
    async fn ens_address(&self, to: Address, data: Bytes) -> RpcResult<Option<Address>> {
        let call = json!([{ "to": to, "data": data }, "latest"]);
        self.chains.quantity(1, "eth_call", call).await.map(to_address)
    }

    async fn resolver(&self, node: B256) -> RpcResult<Option<Address>> {
        self.ens_address(REGISTRY, abi::encode(hex!("0178b8bf"), &[node])).await
    }

    async fn address_of_name(&self, name: &str) -> RpcResult<Option<Address>> {
        let node = name_hash(name);
        let Some(resolver) = self.resolver(node).await? else { return Ok(None) };
        self.ens_address(resolver, abi::encode(hex!("3b3b57de"), &[node])).await
    }

    /// The address a name stands for.
    // ponytail: only names with an own record on Ethereum. Names from other servers (CCIP read) need requests to
    // hosts the name's owner chose; add them together with the outbound allowlist.
    pub async fn resolve_name(&self, name: &str) -> RpcResult<Address> {
        let name =
            normalize(name).ok_or_else(|| failed("This name has characters Saf0o cannot check. Enter the address"))?;
        if !self.chains.is_connected(1) {
            return Err(failed("Names need a connection to Ethereum. Enter the address"));
        }
        let found = timeout(RESOLVE_TIMEOUT, self.address_of_name(&name)).await;
        let found =
            found.ok().and_then(Result::ok).ok_or_else(|| failed("The name could not be looked up. Try again"))?;
        found.ok_or_else(|| failed(format!("{name} has no address on Ethereum. Enter the address")))
    }

    /// The name an address chose for itself. Anyone can claim any name, so it counts only when the name points
    /// back to the address.
    pub(crate) async fn name_of_address(&self, address: Address) -> Option<String> {
        if !self.chains.is_connected(1) {
            return None;
        }
        let look = async {
            let node = name_hash(&format!("{}.addr.reverse", hex::encode(address)));
            let resolver = self.resolver(node).await.ok()??;
            let call = json!([{ "to": resolver, "data": abi::encode(hex!("691f3431"), &[node]) }, "latest"]);
            let data: Bytes = serde_json::from_value(self.chains.request(1, "eth_call", call).await.ok()?).ok()?;
            let claimed = abi::decode_text(&data)?;
            // A name that is not in its normal form is not the name it seems to be.
            let name = normalize(&claimed).filter(|name| *name == claimed)?;
            (self.address_of_name(&name).await.ok()? == Some(address)).then_some(name)
        };
        timeout(LOOKUP_TIMEOUT, look).await.ok()?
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
    fn names_that_can_imitate_others_are_refused() {
        assert_eq!(normalize(" Vitalik.ETH "), Some("vitalik.eth".into()));
        assert_eq!(normalize("_pay.my-shop.eth"), Some("_pay.my-shop.eth".into()));
        for bad in ["vitаlik.eth", "xn--a.eth", "a..eth", ".eth", "eth", "a b.eth", "a_b.eth", "a\u{200d}.eth"] {
            assert_eq!(normalize(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_result_that_is_not_an_address_is_ignored() {
        assert_eq!(to_address(U256::ZERO), None);
        assert_eq!(to_address(U256::MAX), None);
        assert_eq!(to_address(U256::from(1)), Some(Address::with_last_byte(1)));
    }
}
