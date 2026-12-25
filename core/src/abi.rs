//! The few contract calls the wallet makes or explains. Encoding by hand keeps an ABI library out.

use alloy_primitives::{Address, B256, Bytes, U256, address, hex};

use crate::operation::Call;

pub const PERMIT2: Address = address!("000000000022D473030F116dDEE9F6B43aC78BA3");
/// The OP Stack contract that prices posted data.
pub const GAS_ORACLE: Address = address!("420000000000000000000000000000000000000F");

/// Calldata built from a selector, head words and trailing dynamic data.
pub fn encode(selector: [u8; 4], words: &[B256]) -> Bytes {
    let mut data = selector.to_vec();
    words.iter().for_each(|word| data.extend_from_slice(word.as_slice()));
    data.into()
}

pub fn word(value: impl Into<U256>) -> B256 {
    value.into().into()
}

fn tail(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend(word(U256::from(bytes.len())));
    out.extend_from_slice(bytes);
    out.resize(out.len().next_multiple_of(32), 0);
}

/// `getL1Fee(bytes)`.
pub fn l1_fee(transaction: &[u8]) -> Bytes {
    let mut data = hex!("49948e0e").to_vec();
    let mut body = word(U256::from(32)).to_vec();
    tail(transaction, &mut body);
    data.extend(body);
    data.into()
}

/// `executeBySender((address,uint256,bytes)[])` on an Ambire account. Every call needs a destination.
pub fn execute_by_sender(calls: &[Call]) -> Option<Bytes> {
    let mut offsets = Vec::new();
    let mut bodies = Vec::new();
    for call in calls {
        offsets.extend(word(U256::from(calls.len() * 32 + bodies.len())));
        bodies.extend(call.to?.into_word());
        bodies.extend(word(call.value));
        bodies.extend(word(U256::from(96)));
        tail(&call.data, &mut bodies);
    }
    let mut data = hex!("abc5345e").to_vec();
    data.extend(word(U256::from(32)));
    data.extend(word(U256::from(calls.len())));
    data.extend(offsets);
    data.extend(bodies);
    Some(data.into())
}

/// `setAddrPrivilege(address,bytes32)` on an Ambire account: adds, changes or clears a key.
pub fn set_privilege(key: Address, privilege: B256) -> Bytes {
    encode(hex!("0d5828d4"), &[key.into_word(), privilege])
}

/// `privileges(address)` on an Ambire account.
pub fn privileges(key: Address) -> Bytes {
    encode(hex!("c066a5b1"), &[key.into_word()])
}

/// `allowance(address,address)` of a token.
pub fn allowance(owner: Address, spender: Address) -> Bytes {
    encode(hex!("dd62ed3e"), &[owner.into_word(), spender.into_word()])
}

/// What a call does with tokens, as far as its data tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Transfer {
        token: Address,
        from: Option<Address>,
        to: Address,
        amount: U256,
    },
    /// Lets `spender` take up to `amount` at any time later.
    Approve {
        token: Address,
        spender: Address,
        amount: U256,
        permit2: bool,
    },
    /// Lets `operator` take every token of a collection.
    ApproveAll {
        collection: Address,
        operator: Address,
    },
    RevokeAll {
        collection: Address,
        operator: Address,
    },
}

impl Action {
    pub fn decode(call: &Call) -> Option<Self> {
        let token = call.to?;
        let (selector, body) = call.data.split_first_chunk::<4>()?;
        let (words, []) = body.as_chunks::<32>() else { return None };
        let word = |index: usize| words.get(index).map(|word| B256::from(*word));
        let number = |index| word(index).map(|word| U256::from_be_bytes(word.0));
        // Dirty upper bytes would make this text differ from what the contract does, so do not explain those.
        let account = |index| word(index).filter(|w| w[..12] == [0; 12]).map(Address::from_word);
        Some(match (u32::from_be_bytes(*selector), words.len()) {
            (0xa9059cbb, 2) => Self::Transfer { token, from: None, to: account(0)?, amount: number(1)? },
            (0x23b872dd, 3) => Self::Transfer { token, from: Some(account(0)?), to: account(1)?, amount: number(2)? },
            // approve and increaseAllowance
            (0x095ea7b3 | 0x39509351, 2) => {
                Self::Approve { token, spender: account(0)?, amount: number(1)?, permit2: false }
            }
            // Permit2 approve(token, spender, amount, expiration)
            (0x87517c45, 4) if token == PERMIT2 => {
                Self::Approve { token: account(0)?, spender: account(1)?, amount: number(2)?, permit2: true }
            }
            (0xa22cb465, 2) => match number(1)?.is_zero() {
                true => Self::RevokeAll { collection: token, operator: account(0)? },
                false => Self::ApproveAll { collection: token, operator: account(0)? },
            },
            _ => return None,
        })
    }
}

/// The same approval with another amount. `None` when the call is no approval, or the amount does not fit.
pub fn with_amount(call: &Call, amount: U256) -> Option<Bytes> {
    let Some(Action::Approve { permit2, .. }) = Action::decode(call) else { return None };
    // approve(spender, amount), or Permit2's approve(token, spender, uint160 amount, expiration).
    let start = if permit2 { 4 + 64 } else { 4 + 32 };
    if permit2 && amount >> 160 != U256::ZERO {
        return None;
    }
    let mut data = call.data.to_vec();
    data.get_mut(start..start + 32)?.copy_from_slice(&amount.to_be_bytes::<32>());
    Some(data.into())
}

/// Amounts this large are "everything", however the token counts.
pub fn is_unlimited(amount: U256) -> bool {
    amount >= U256::from(1) << 159
}

/// Control and direction characters, and those without a width, can make a text imitate another one on screen.
pub(crate) fn is_visible(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{890}'..='\u{891}' | '\u{8e2}'
            | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}' | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e007f}')
}

/// Reads an ABI string result, or the bytes32 text some old tokens return.
pub fn decode_text(data: &[u8]) -> Option<String> {
    let bytes = if data.len() == 32 {
        data
    } else {
        let length: usize = U256::from_be_slice(data.get(32..64)?).try_into().ok()?;
        data.get(64..64usize.checked_add(length)?)?
    };
    let text = std::str::from_utf8(bytes).ok()?.trim_end_matches('\0').trim();
    (!text.is_empty() && text.chars().count() <= 64 && text.chars().all(is_visible)).then(|| text.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;
    use serde_json::Value;

    #[test]
    fn selectors_match_their_signatures() {
        for (signature, selector) in [
            ("getL1Fee(bytes)", "49948e0e"),
            ("executeBySender((address,uint256,bytes)[])", "abc5345e"),
            ("setAddrPrivilege(address,bytes32)", "0d5828d4"),
            ("privileges(address)", "c066a5b1"),
            ("transfer(address,uint256)", "a9059cbb"),
            ("transferFrom(address,address,uint256)", "23b872dd"),
            ("approve(address,uint256)", "095ea7b3"),
            ("increaseAllowance(address,uint256)", "39509351"),
            ("approve(address,address,uint160,uint48)", "87517c45"),
            ("setApprovalForAll(address,bool)", "a22cb465"),
        ] {
            assert_eq!(hex::encode(&keccak256(signature)[..4]), selector, "{signature}");
        }
    }

    #[test]
    fn batches_encode_like_the_electron_app() {
        let vectors: Value = serde_json::from_str(include_str!("../tests/fixtures/ambire.json")).unwrap();
        for case in vectors["batches"].as_array().unwrap() {
            let calls: Vec<Call> = serde_json::from_value(case["calls"].clone()).unwrap();
            assert_eq!(execute_by_sender(&calls).unwrap().to_string(), case["data"].as_str().unwrap());
        }
        assert_eq!(
            set_privilege(Address::repeat_byte(1), B256::with_last_byte(1)).to_string(),
            vectors["setPrivilege"].as_str().unwrap()
        );
        assert_eq!(l1_fee(&[1, 2, 3]).to_string(), vectors["l1Fee"].as_str().unwrap());
        let creation = Call { to: None, value: U256::ZERO, data: Bytes::new() };
        assert_eq!(execute_by_sender(&[creation]), None);
    }

    #[test]
    fn token_calls_are_explained_only_when_exact() {
        let (token, other) = (Address::repeat_byte(1), Address::repeat_byte(2));
        let call = |data| Call { to: Some(token), value: U256::ZERO, data };
        let transfer = encode(hex!("a9059cbb"), &[other.into_word(), word(U256::from(5))]);
        assert_eq!(
            Action::decode(&call(transfer.clone())),
            Some(Action::Transfer { token, from: None, to: other, amount: U256::from(5) })
        );
        let mut dirty = transfer.to_vec();
        dirty[4] = 1;
        assert_eq!(Action::decode(&call(dirty.into())), None);
        assert_eq!(Action::decode(&call([&transfer[..], &[0]].concat().into())), None);
        // Only the real Permit2 contract gives this call its meaning.
        let permit = encode(hex!("87517c45"), &[token.into_word(), other.into_word(), word(U256::MAX), B256::ZERO]);
        assert_eq!(Action::decode(&call(permit)), None);
    }

    #[test]
    fn a_changed_approval_differs_only_in_its_amount() {
        let [token, spender] = [1, 2].map(Address::repeat_byte);
        let call = |to, data| Call { to: Some(to), value: U256::ZERO, data };
        let plain = call(token, encode(hex!("095ea7b3"), &[spender.into_word(), word(U256::MAX)]));
        let changed = call(token, with_amount(&plain, U256::from(5)).unwrap());
        let expected = Action::Approve { token, spender, amount: U256::from(5), permit2: false };
        assert_eq!(Action::decode(&changed), Some(expected));
        let words = [token.into_word(), spender.into_word(), word(U256::from(9)), word(U256::from(77))];
        let permit = call(PERMIT2, encode(hex!("87517c45"), &words));
        let changed = with_amount(&permit, U256::from(5)).unwrap();
        assert_eq!((&changed[..68], &changed[100..]), (&permit.data[..68], &permit.data[100..]));
        assert_eq!(with_amount(&permit, U256::MAX), None, "the contract would cut it");
        assert_eq!(with_amount(&call(token, encode(hex!("a9059cbb"), &words[..2])), U256::from(5)), None);
    }

    #[test]
    fn token_names_cannot_hide_characters() {
        assert_eq!(
            decode_text(
                &alloy_primitives::b256!("4d4b520000000000000000000000000000000000000000000000000000000000")[..]
            ),
            Some("MKR".into())
        );
        let encoded = |text: &str| {
            let mut data = word(U256::from(32)).to_vec();
            tail(text.as_bytes(), &mut data);
            data
        };
        assert_eq!(decode_text(&encoded("USD Coin")), Some("USD Coin".into()));
        assert_eq!(decode_text(&encoded("USD\u{202e}C")), None);
        assert_eq!(decode_text(&[0xff; 96]), None);
    }
}
