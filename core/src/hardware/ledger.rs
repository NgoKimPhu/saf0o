//! The Ethereum app of a Ledger. The bytes are the ones the official library sends.

use alloy_primitives::{Address, B256};

use super::{Conversation, Problem, Rs, path_bytes};

const CLASS: u8 = 0xe0;
const CHANNEL: [u8; 2] = [1, 1];
const TAG: u8 = 5;
/// The first app version that knows fees after EIP-1559.
const MIN_VERSION: [u8; 3] = [1, 9, 0];

pub struct Ledger<'a>(pub Conversation<'a>);

/// The packets of one message: a header, a counter, and in the first one the length.
fn packets(message: &[u8]) -> Vec<[u8; 64]> {
    let mut content = u16::try_from(message.len()).expect("a command has at most 260 bytes").to_be_bytes().to_vec();
    content.extend(message);
    let packet = |(index, part): (usize, &[u8])| {
        let mut packet = [0; 64];
        packet[..2].copy_from_slice(&CHANNEL);
        packet[2] = TAG;
        packet[3..5].copy_from_slice(&(index as u16).to_be_bytes());
        packet[5..5 + part.len()].copy_from_slice(part);
        packet
    };
    content.chunks(59).enumerate().map(packet).collect()
}

fn problem(status: u16) -> Problem {
    match status {
        0x6985 | 0x5501 => Problem::Declined,
        0x5515 | 0x6804 | 0x6b0c => Problem::text("Unlock the Ledger and try again"),
        0x6d00 | 0x6d02 | 0x6e00 | 0x6e01 | 0x6511 | 0x650f => {
            Problem::text("Open the Ethereum app on the Ledger and try again")
        }
        0x6a80 => Problem::text(
            "The Ledger refused this data. Turn on blind signing in the settings of its Ethereum app, or update the app",
        ),
        _ => Problem::Text(format!("The Ledger answered with error {status:04x}")),
    }
}

impl Ledger<'_> {
    fn command(&mut self, instruction: u8, first: u8, second: u8, data: &[u8]) -> Result<Vec<u8>, Problem> {
        let mut message = vec![CLASS, instruction, first, second, u8::try_from(data.len()).expect("at most 255 bytes")];
        message.extend(data);
        for packet in packets(&message) {
            self.0.write(&packet)?;
        }
        let (mut answer, mut length, mut index) = (Vec::new(), 0, 0u16);
        loop {
            let packet = self.0.read()?;
            if packet[..2] != CHANNEL || packet[2] != TAG || packet[3..5] != index.to_be_bytes() {
                // What is left of an earlier exchange that was cancelled.
                if index == 0 {
                    continue;
                }
                return Err(Problem::text("The Ledger sent something unexpected. Connect it again"));
            }
            let mut content = &packet[5..];
            if index == 0 {
                length = usize::from(u16::from_be_bytes([content[0], content[1]]));
                content = &content[2..];
            }
            answer.extend_from_slice(content);
            index += 1;
            if answer.len() >= length {
                break;
            }
        }
        answer.truncate(length);
        let Some(status) = answer.split_last_chunk::<2>().map(|(_, status)| u16::from_be_bytes(*status)) else {
            return Err(Problem::text("The Ledger sent something unexpected. Connect it again"));
        };
        answer.truncate(length - 2);
        if status == 0x9000 { Ok(answer) } else { Err(problem(status)) }
    }

    pub fn check_version(&mut self) -> Result<(), Problem> {
        let answer = self.command(0x06, 0, 0, &[])?;
        match answer.get(1..4) {
            Some(version) if version >= &MIN_VERSION[..] => Ok(()),
            _ => Err(Problem::text("Update the Ethereum app on the Ledger with Ledger Live")),
        }
    }

    pub fn address(&mut self, path: &[u32], show: bool) -> Result<Address, Problem> {
        let answer = self.command(0x02, show.into(), 0, &path_bytes(path))?;
        // The public key, then the address as text, each after its length.
        let text = answer.split_first().and_then(|(length, rest)| rest.get(usize::from(*length)..));
        let text = text.and_then(|rest| rest.get(1..1 + usize::from(*rest.first()?)));
        let address = text.and_then(|text| std::str::from_utf8(text).ok()?.parse().ok());
        address.ok_or_else(|| Problem::text("The Ledger gave no address"))
    }

    /// Sends data that is longer than one command. `more` marks the parts after the first.
    fn sign(&mut self, instruction: u8, data: &[u8], sizes: &[usize]) -> Result<Rs, Problem> {
        let (mut rest, mut answer) = (data, vec![]);
        for (index, size) in sizes.iter().enumerate() {
            let (part, after) = rest.split_at(*size);
            answer = self.command(instruction, if index == 0 { 0 } else { 0x80 }, 0, part)?;
            rest = after;
        }
        signature(&answer)
    }

    /// `payload` is what gets hashed and signed. `tail` is the length of the chain id part at the end of the old
    /// format: old apps fail when a command starts inside of it.
    pub fn sign_transaction(&mut self, path: &[u32], payload: &[u8], tail: usize) -> Result<Rs, Problem> {
        let mut data = path_bytes(path);
        data.extend(payload);
        let is_good =
            |size: &usize| data.len() <= *size || data.len().is_multiple_of(*size) || data.len() % size > tail;
        let size = (1..=255).rev().find(is_good).expect("size 1 always fits");
        let sizes: Vec<_> = data.chunks(size).map(<[u8]>::len).collect();
        self.sign(0x04, &data, &sizes)
    }

    pub fn sign_message(&mut self, path: &[u32], message: &[u8]) -> Result<Rs, Problem> {
        let mut data = path_bytes(path);
        data.extend(u32::try_from(message.len()).map_err(|_| Problem::text("The message is too long"))?.to_be_bytes());
        data.extend(message);
        let sizes: Vec<_> = data.chunks(150).map(<[u8]>::len).collect();
        self.sign(0x08, &data, &sizes)
    }

    pub fn sign_typed(&mut self, path: &[u32], domain: B256, message: B256) -> Result<Rs, Problem> {
        let mut data = path_bytes(path);
        data.extend(domain);
        data.extend(message);
        let answer = self.command(0x0c, 0, 0, &data)?;
        signature(&answer)
    }
}

fn signature(answer: &[u8]) -> Result<Rs, Problem> {
    let part = |from: usize| answer.get(from..from + 32)?.try_into().ok();
    part(1).zip(part(33)).ok_or_else(|| Problem::text("The Ledger gave no signature"))
}
