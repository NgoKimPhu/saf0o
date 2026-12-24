//! Wallet core: state, permissions, chains and the local companion API. No UI code.

pub mod abi;
pub mod accounts;
pub mod activity;
pub mod allowances;
pub mod ambire;
pub mod api;
pub mod assets;
pub mod chains;
pub mod codec;
pub mod contacts;
pub mod ens;
pub mod gas;
pub mod history;
pub mod import;
pub mod insight;
pub mod keys;
pub mod lock;
pub mod message;
pub mod operation;
pub mod origin;
pub mod permission;
pub mod provider;
pub mod recipients;
pub mod requests;
pub mod rpc;
pub mod secrets;
pub mod signers;
pub mod simulate;
pub mod state;
pub mod tx;
pub mod typed_data;
pub mod wallet;
pub mod web;

pub use wallet::Wallet;

/// Milliseconds since the epoch, the time unit of every stored timestamp.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the OS random source failed");
    bytes
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    alloy_primitives::hex::encode_prefixed(bytes)
}
