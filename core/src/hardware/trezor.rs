//! Trezor devices with the first wire format: all but the Safe 7, which needs its own key exchange.
//! Messages are protocol buffers; the numbers come from the official library.

use alloy_primitives::{Address, B256, Bytes, hex};
use icu_normalizer::DecomposingNormalizerBorrowed;

use super::{Conversation, Passphrase, Problem, Prompt, Rs};
use crate::{
    tx::{Delegation, Kind, Transaction},
    typed_data::{TypedData, Version},
};

const MAX_ANSWER: usize = 1024 * 1024;
/// How much call data goes into the first message.
const FIRST_DATA: usize = 1024;

const INITIALIZE: u16 = 0;
const FAILURE: u16 = 3;
const FEATURES: u16 = 17;
const PIN_REQUEST: u16 = 18;
const PIN: u16 = 19;
const CANCEL: u16 = 20;
const BUTTON_REQUEST: u16 = 26;
const BUTTON: u16 = 27;
const PASSPHRASE_REQUEST: u16 = 41;
const PASSPHRASE: u16 = 42;
const GET_ADDRESS: u16 = 56;
const ADDRESS: u16 = 57;
const SIGN_LEGACY: u16 = 58;
const TX_REQUEST: u16 = 59;
const TX_DATA: u16 = 60;
const SIGN_MESSAGE: u16 = 64;
const MESSAGE_SIGNATURE: u16 = 66;
const SIGN_EIP1559: u16 = 452;
const SIGN_TYPED: u16 = 464;
const STRUCT_REQUEST: u16 = 465;
const STRUCT: u16 = 466;
const VALUE_REQUEST: u16 = 467;
const VALUE: u16 = 468;
const TYPED_SIGNATURE: u16 = 469;
const SIGN_TYPED_HASH: u16 = 470;

/// The fields of a message.
#[derive(Default)]
struct Message(Vec<u8>);

impl Message {
    fn varint(&mut self, mut value: u64) {
        while value > 0x7f {
            self.0.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn number(mut self, field: u32, value: u64) -> Self {
        self.varint(u64::from(field) << 3);
        self.varint(value);
        self
    }

    fn bytes(mut self, field: u32, value: impl AsRef<[u8]>) -> Self {
        let value = value.as_ref();
        self.varint(u64::from(field) << 3 | 2);
        self.varint(value.len() as u64);
        self.0.extend(value);
        self
    }

    fn path(self, path: &[u32]) -> Self {
        path.iter().fold(self, |message, step| message.number(1, (*step).into()))
    }
}

/// One field of an answer.
#[derive(Debug, PartialEq)]
enum Part<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

fn read_varint(data: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = data.split_first()?;
        *data = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// All fields, or `None` for a damaged message.
fn read(mut data: &[u8]) -> Option<Vec<(u32, Part<'_>)>> {
    let mut parts = vec![];
    while !data.is_empty() {
        let key = read_varint(&mut data)?;
        let part = match key & 7 {
            0 => Part::Number(read_varint(&mut data)?),
            2 => {
                let length = usize::try_from(read_varint(&mut data)?).ok()?;
                let (value, rest) = data.split_at_checked(length)?;
                data = rest;
                Part::Bytes(value)
            }
            _ => return None,
        };
        parts.push((u32::try_from(key >> 3).ok()?, part));
    }
    Some(parts)
}

struct Answer {
    kind: u16,
    data: Vec<u8>,
}

impl Answer {
    fn parts(&self) -> Result<Vec<(u32, Part<'_>)>, Problem> {
        read(&self.data).ok_or_else(unexpected)
    }

    fn bytes(&self, field: u32) -> Result<Option<Vec<u8>>, Problem> {
        let find = |(number, part)| {
            if let Part::Bytes(value) = part
                && number == field
            {
                Some(value.to_vec())
            } else {
                None
            }
        };
        Ok(self.parts()?.into_iter().find_map(find))
    }

    fn number(&self, field: u32) -> Result<Option<u64>, Problem> {
        let find = |(number, part)| {
            if let Part::Number(value) = part
                && number == field
            {
                Some(value)
            } else {
                None
            }
        };
        Ok(self.parts()?.into_iter().find_map(find))
    }

    fn numbers(&self, field: u32) -> Result<Vec<u64>, Problem> {
        let mut found = vec![];
        for (number, part) in self.parts()? {
            match part {
                _ if number != field => {}
                Part::Number(value) => found.push(value),
                Part::Bytes(mut packed) => {
                    while !packed.is_empty() {
                        found.push(read_varint(&mut packed).ok_or_else(unexpected)?);
                    }
                }
            }
        }
        Ok(found)
    }

    fn text(&self, field: u32) -> Result<String, Problem> {
        Ok(self.bytes(field)?.and_then(|bytes| String::from_utf8(bytes).ok()).unwrap_or_default())
    }
}

fn unexpected() -> Problem {
    Problem::text("The Trezor sent something unexpected. Connect it again")
}

fn failure(answer: &Answer) -> Result<Problem, Problem> {
    let text = answer.text(2)?;
    let lower = text.to_lowercase();
    Ok(match answer.number(1)? {
        Some(4 | 6) => Problem::Declined,
        Some(7) => Problem::text("Wrong PIN"),
        Some(15) => Problem::text("The Trezor is busy. Finish what it shows, then try again"),
        Some(17) => Problem::text("This Trezor needs a newer kind of connection that Saf0o does not have yet"),
        _ if lower.contains("forbidden key path") => Problem::text(
            "The safety checks of the Trezor refuse this account on this network. Use an account made for it",
        ),
        _ if lower.contains("unknown eip-7702 delegate") => {
            Problem::text("The Trezor does not know this contract on this network, so it refused")
        }
        _ if text.is_empty() => Problem::text("The Trezor refused this"),
        _ => Problem::Text(format!("Trezor: {text}")),
    })
}

/// Definitions that Trezor signed, so that the device can show names and amounts of a network or token.
#[derive(Clone, Debug, Default)]
pub struct Definitions {
    pub network: Option<Bytes>,
    pub token: Option<Bytes>,
}

impl Definitions {
    fn message(&self) -> Message {
        let mut message = Message::default();
        for (field, value) in [(1, &self.network), (2, &self.token)] {
            if let Some(value) = value {
                message = message.bytes(field, value);
            }
        }
        message
    }
}

pub struct Trezor<'a> {
    talk: Conversation<'a>,
    features: Option<Answer>,
}

impl<'a> Trezor<'a> {
    pub fn new(talk: Conversation<'a>) -> Self {
        Self { talk, features: None }
    }

    fn send(&mut self, kind: u16, message: &Message) -> Result<(), Problem> {
        let mut data = b"##".to_vec();
        data.extend(kind.to_be_bytes());
        data.extend(u32::try_from(message.0.len()).map_err(|_| Problem::text("Too much data"))?.to_be_bytes());
        data.extend(&message.0);
        for part in data.chunks(63) {
            let mut packet = [0; 64];
            packet[0] = b'?';
            packet[1..=part.len()].copy_from_slice(part);
            self.talk.write(&packet)?;
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<Answer, Problem> {
        let mut packet = match self.talk.read() {
            Err(Problem::Declined) => {
                // The user cancelled on this side. The device must stop asking.
                self.send(CANCEL, &Message::default())?;
                self.talk.drain();
                return Err(Problem::Declined);
            }
            packet => packet?,
        };
        // What is left of an earlier exchange.
        while packet[..3] != *b"?##" {
            packet = self.talk.read()?;
        }
        let kind = u16::from_be_bytes([packet[3], packet[4]]);
        let length = u32::from_be_bytes([packet[5], packet[6], packet[7], packet[8]]) as usize;
        if length > MAX_ANSWER {
            return Err(unexpected());
        }
        let mut data = packet[9..].to_vec();
        while data.len() < length {
            let packet = self.talk.read()?;
            if packet[0] != b'?' {
                return Err(unexpected());
            }
            data.extend_from_slice(&packet[1..]);
        }
        data.truncate(length);
        Ok(Answer { kind, data })
    }

    /// Sends a message and answers what the device asks in between.
    fn call(&mut self, kind: u16, message: &Message, expected: &[u16]) -> Result<Answer, Problem> {
        self.send(kind, message)?;
        loop {
            let answer = self.receive()?;
            let (kind, reply) = match answer.kind {
                FAILURE => return Err(failure(&answer)?),
                BUTTON_REQUEST => {
                    self.talk.show(Prompt::Confirm);
                    (BUTTON, Message::default())
                }
                PIN_REQUEST => match self.talk.ask(Prompt::Pin) {
                    Some(Passphrase::Typed(pin))
                        if !pin.is_empty() && pin.bytes().all(|b| (b'1'..=b'9').contains(&b)) =>
                    {
                        (PIN, Message::default().bytes(1, pin.as_bytes()))
                    }
                    _ => (CANCEL, Message::default()),
                },
                PASSPHRASE_REQUEST => match self.talk.ask(Prompt::Passphrase) {
                    Some(Passphrase::Typed(text)) => {
                        let text = zeroize::Zeroizing::new(
                            DecomposingNormalizerBorrowed::new_nfkd().normalize(&text).into_owned(),
                        );
                        (PASSPHRASE, Message::default().bytes(1, text.as_bytes()))
                    }
                    Some(Passphrase::OnDevice) => (PASSPHRASE, Message::default().number(3, 1)),
                    None => (CANCEL, Message::default()),
                },
                kind if expected.contains(&kind) => return Ok(answer),
                _ => return Err(unexpected()),
            };
            self.send(kind, &reply)?;
        }
    }

    /// Starts to talk. `session` keeps the passphrase of an earlier call, so the user types it once.
    pub fn start(&mut self, session: Option<&[u8]>) -> Result<Option<Vec<u8>>, Problem> {
        let message = session.map_or_else(Message::default, |session| Message::default().bytes(1, session));
        let features = self.call(INITIALIZE, &message, &[FEATURES])?;
        if features.number(5)? == Some(1) {
            return Err(Problem::text("The Trezor is in update mode. Connect it again without touching it"));
        }
        if features.number(12)? == Some(0) {
            return Err(Problem::text("Set the Trezor up in Trezor Suite first"));
        }
        let session = features.bytes(35)?;
        self.features = Some(features);
        Ok(session)
    }

    fn is_one(&self) -> bool {
        self.features.as_ref().is_some_and(|features| features.text(21).is_ok_and(|model| model == "1"))
    }

    pub fn address(&mut self, path: &[u32], show: bool) -> Result<Address, Problem> {
        let message = Message::default().path(path).number(2, show.into());
        self.call(GET_ADDRESS, &message, &[ADDRESS])?.text(2)?.parse().map_err(|_| unexpected())
    }

    pub fn sign_message(&mut self, path: &[u32], message: &[u8]) -> Result<Rs, Problem> {
        let message = Message::default().path(path).bytes(2, message);
        signature(&self.call(SIGN_MESSAGE, &message, &[MESSAGE_SIGNATURE])?.bytes(2)?)
    }

    /// Sends the call data piece by piece, and returns the answer with the signature.
    fn sign_with_data(&mut self, kind: u16, message: &Message, data: &[u8]) -> Result<(Rs, Answer), Problem> {
        let mut rest = data.get(FIRST_DATA..).unwrap_or_default();
        let mut answer = self.call(kind, message, &[TX_REQUEST])?;
        loop {
            let wanted = answer.number(1)?.unwrap_or_default() as usize;
            if wanted == 0 {
                break;
            }
            let (part, after) = rest.split_at_checked(wanted).ok_or_else(unexpected)?;
            rest = after;
            answer = self.call(TX_DATA, &Message::default().bytes(1, part), &[TX_REQUEST])?;
        }
        let word = |bytes: Option<Vec<u8>>| {
            let bytes = bytes.filter(|bytes| !bytes.is_empty() && bytes.len() <= 32).ok_or_else(unexpected)?;
            Ok(B256::left_padding_from(&bytes).0)
        };
        let signature = (word(answer.bytes(3)?)?, word(answer.bytes(4)?)?);
        Ok((signature, answer))
    }

    pub fn sign_transaction(
        &mut self,
        path: &[u32],
        tx: &Transaction,
        definitions: &Definitions,
    ) -> Result<Rs, Problem> {
        let to = tx.to.map(hex::encode_prefixed);
        let first = &tx.data[..tx.data.len().min(FIRST_DATA)];
        let number = |value: u64| alloy_primitives::U256::from(value).to_be_bytes_trimmed_vec();
        let (kind, mut message) = match &tx.kind {
            Kind::Legacy { gas_price } => {
                let message = Message::default().path(path).bytes(2, number(tx.nonce));
                let message = message.bytes(3, gas_price.to_be_bytes_trimmed_vec()).bytes(4, number(tx.gas_limit));
                let message = message.bytes(6, tx.value.to_be_bytes_trimmed_vec());
                let message =
                    if tx.data.is_empty() { message } else { message.bytes(7, first).number(8, tx.data.len() as u64) };
                (SIGN_LEGACY, message.number(9, tx.chain).bytes(12, definitions.message().0))
            }
            Kind::Eip2930 { .. } => {
                return Err(Problem::text(
                    "The Trezor cannot sign this kind of transaction. The app must use another one",
                ));
            }
            Kind::Eip1559 { max_fee, priority_fee, access_list } => {
                let message = Message::default().path(path).bytes(2, number(tx.nonce));
                let message = message.bytes(3, max_fee.to_be_bytes_trimmed_vec());
                let message = message.bytes(4, priority_fee.to_be_bytes_trimmed_vec()).bytes(5, number(tx.gas_limit));
                let message = message.bytes(7, tx.value.to_be_bytes_trimmed_vec()).bytes(8, first);
                let message = message.number(9, tx.data.len() as u64).number(10, tx.chain);
                let message = access_list.iter().fold(message, |message, item| {
                    let entry = Message::default().bytes(1, hex::encode_prefixed(item.address));
                    message.bytes(11, item.storage_keys.iter().fold(entry, |entry, key| entry.bytes(2, key)).0)
                });
                (SIGN_EIP1559, message.bytes(12, definitions.message().0))
            }
        };
        if let Some(to) = to {
            message = message.bytes(if kind == SIGN_LEGACY { 11 } else { 6 }, to);
        }
        Ok(self.sign_with_data(kind, &message, &tx.data)?.0)
    }

    /// Signatures of the authorization and of the transaction around it. The firmware makes both, and only for a
    /// transaction that does nothing else.
    pub fn sign_delegation(
        &mut self,
        path: &[u32],
        delegation: &Delegation,
        definitions: &Definitions,
    ) -> Result<(Rs, Rs), Problem> {
        let old = "This Trezor cannot do that. It needs firmware 2.12.5 or later, and the Trezor One never can";
        let features = self.features.as_ref().ok_or_else(unexpected)?;
        let version = [features.number(2)?, features.number(3)?, features.number(4)?].map(Option::unwrap_or_default);
        if version < [2, 12, 5] {
            return Err(Problem::text(old));
        }
        if features.number(40)? != Some(1) {
            return Err(Problem::text(
                "Turn on experimental features on the Trezor first: Trezor Suite, Settings, Device",
            ));
        }
        if !delegation.data.is_empty() {
            return Err(Problem::text("The Trezor cannot upgrade an account and make calls at once. Upgrade it first"));
        }
        let number = |value: u64| alloy_primitives::U256::from(value).to_be_bytes_trimmed_vec();
        let delegate = hex::encode_prefixed(delegation.delegate.unwrap_or_default());
        let message = Message::default().path(path).bytes(2, number(delegation.nonce));
        let message = message.bytes(3, delegation.max_fee.to_be_bytes_trimmed_vec());
        let message = message.bytes(4, delegation.priority_fee.to_be_bytes_trimmed_vec());
        let message =
            message.bytes(5, number(delegation.gas_limit)).bytes(6, hex::encode_prefixed(delegation.authority));
        let message = message.bytes(7, []).bytes(8, []).number(9, 0).number(10, delegation.chain);
        let message = message.bytes(12, definitions.message().0).bytes(16, Message::default().bytes(1, delegate).0);
        let (outer, answer) = self.sign_with_data(SIGN_EIP1559, &message, &[])?;
        let tuple = answer.bytes(5)?.ok_or_else(|| Problem::text(old))?;
        let items = read(&tuple).ok_or_else(unexpected)?;
        // chain, delegate, nonce, parity, r, s
        let word = |index: usize| match items.get(index) {
            Some((1, Part::Bytes(bytes))) if bytes.len() <= 32 => Ok(B256::left_padding_from(bytes).0),
            _ => Err(unexpected()),
        };
        Ok(((word(4)?, word(5)?), outer))
    }

    pub fn sign_typed(&mut self, path: &[u32], typed: &TypedData) -> Result<Rs, Problem> {
        if typed.version == Version::V1 {
            return Err(Problem::text("A hardware wallet cannot sign this old format"));
        }
        if self.is_one() {
            let (domain, message) = typed.hashes().ok_or_else(unexpected)?;
            let request = Message::default().path(path).bytes(2, domain);
            let request = if let Some(message) = message { request.bytes(3, message) } else { request };
            return signature(&self.call(SIGN_TYPED_HASH, &request, &[TYPED_SIGNATURE])?.bytes(1)?);
        }
        let expected = [STRUCT_REQUEST, VALUE_REQUEST, TYPED_SIGNATURE];
        let primary = typed.data["primaryType"].as_str().ok_or_else(unexpected)?;
        let request = Message::default().path(path).bytes(2, primary).number(3, 1);
        let mut answer = self.call(SIGN_TYPED, &request, &expected)?;
        loop {
            let (kind, message) = match answer.kind {
                STRUCT_REQUEST => {
                    let members = typed
                        .fields(&answer.text(1)?)
                        .into_iter()
                        .map(|(name, kind)| Ok(Message::default().bytes(1, field_type(typed, kind)?.0).bytes(2, name)));
                    let members = members.collect::<Result<Vec<_>, Problem>>()?;
                    let list = members.iter().fold(Message::default(), |list, member| list.bytes(1, &member.0));
                    (STRUCT, list)
                }
                VALUE_REQUEST => {
                    let value = typed.value_at(&answer.numbers(1)?).ok_or_else(|| {
                        Problem::text("The Trezor cannot show this message, because a value in it is missing")
                    })?;
                    (VALUE, Message::default().bytes(1, value))
                }
                _ => return signature(&answer.bytes(1)?),
            };
            answer = self.call(kind, &message, &expected)?;
        }
    }
}

fn field_type(typed: &TypedData, kind: &str) -> Result<Message, Problem> {
    use crate::typed_data::Shape;
    let message = Message::default();
    Ok(match typed.shape(kind).ok_or_else(unexpected)? {
        Shape::Uint(bytes) => message.number(1, 1).number(2, bytes as u64),
        Shape::Int(bytes) => message.number(1, 2).number(2, bytes as u64),
        Shape::Bytes(Some(size)) => message.number(1, 3).number(2, size as u64),
        Shape::Bytes(None) => message.number(1, 3),
        Shape::Text => message.number(1, 4),
        Shape::Bool => message.number(1, 5),
        Shape::Address => message.number(1, 6),
        Shape::Array(element, length) => {
            let message = message.number(1, 7);
            let message = if let Some(length) = length { message.number(2, length as u64) } else { message };
            message.bytes(3, field_type(typed, element)?.0)
        }
        Shape::Struct(members) => message.number(1, 8).number(2, members as u64).bytes(4, kind),
    })
}

fn signature(bytes: &Option<Vec<u8>>) -> Result<Rs, Problem> {
    let part = |from: usize| bytes.as_ref()?.get(from..from + 32)?.try_into().ok();
    part(0).zip(part(32)).ok_or_else(unexpected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_have_the_standard_form() {
        // The examples of the protocol buffers documentation.
        assert_eq!(Message::default().number(1, 150).0, [0x08, 0x96, 0x01]);
        assert_eq!(Message::default().bytes(2, "testing").0, *b"\x12\x07testing");
        assert_eq!(read(b"\x08\x96\x01\x12\x02hi"), Some(vec![(1, Part::Number(150)), (2, Part::Bytes(b"hi"))]));
        for damaged in
            [&b"\x08"[..], b"\x12\x05hi", b"\x08\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01", b"\x0d\0\0\0\0"]
        {
            assert_eq!(read(damaged), None);
        }
    }
}
