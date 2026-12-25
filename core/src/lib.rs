//! Wallet core: state, permissions, chains and the local companion API. No UI code.

pub mod abi;
pub mod accounts;
pub mod activity;
pub mod allowances;
pub mod ambire;
pub mod api;
pub mod assets;
pub mod backup;
pub mod chains;
pub mod codec;
pub mod contacts;
pub mod ens;
pub mod favicon;
pub mod gas;
pub mod guard;
pub mod hardware;
pub mod history;
pub mod import;
pub mod insight;
pub mod keys;
pub mod lock;
pub mod logos;
pub mod message;
mod names;
pub mod networks;
pub mod operation;
pub mod origin;
pub mod permission;
pub mod provider;
pub mod publish;
pub mod recipients;
pub mod requests;
pub mod rpc;
pub mod secrets;
pub mod signers;
pub mod simulate;
pub mod state;
pub mod tools;
pub mod tx;
pub mod typed_data;
pub mod update;
pub mod wallet;
pub mod web;

pub use wallet::Wallet;

/// Milliseconds since the epoch, the time unit of every stored timestamp.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The time as ISO 8601 text in UTC.
pub fn iso_time(ms: u64) -> String {
    let (days, rest) = (ms / 86_400_000, ms % 86_400_000);
    // Howard Hinnant's civil_from_days, for days since 1970. Years begin in March, so a leap day comes last.
    let days = days + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let date = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = era * 400 + year + u64::from(month <= 2);
    let (hours, minutes, seconds) = (rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60);
    format!("{year:04}-{month:02}-{date:02}T{hours:02}:{minutes:02}:{seconds:02}.{:03}Z", rest % 1000)
}

pub(crate) fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the OS random source failed");
    bytes
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    alloy_primitives::hex::encode_prefixed(bytes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn times_are_written_like_javascript_does() {
        for (ms, text) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (951_782_400_123, "2000-02-29T00:00:00.123Z"),
            (1_798_761_599_999, "2026-12-31T23:59:59.999Z"),
        ] {
            assert_eq!(super::iso_time(ms), text);
        }
    }
}
