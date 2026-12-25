//! Logos of the tokens an account holds. Each is downloaded once and then read from the profile's folder `logos`.
//! CoinGecko learns which logos the user's IP address asks for, as DefiLlama does with prices, but never the account.

use std::path::PathBuf;

use alloy_primitives::Address;
use reqwest::StatusCode;

use crate::{
    Wallet,
    assets::{self, Holding},
    favicon,
    state::Main,
    wallet::Event,
    web::{Ask, Problem},
};

const PLACE: &str = "https://assets.coingecko.com/coins/images/";
/// The size `small` has 50 pixels and at most a few KB.
const MAX_BYTES: usize = 64 * 1024;
const MAX_PIXELS: usize = 256;

/// Number and file name of a logo at CoinGecko, from the address a token list gives. No other host is asked.
pub(crate) fn id(address: &str) -> Option<String> {
    let mut parts = address.strip_prefix(PLACE)?.split(['?', '#']).next()?.split('/');
    let (number, _size, name) = (parts.next()?, parts.next()?, parts.next()?);
    (parts.next().is_none() && !name.is_empty() && number.parse::<u32>().is_ok()).then(|| format!("{number}/{name}"))
}

/// Where the logo is. Test networks have none: their tokens copy the names of real ones.
fn find(main: &Main, chain: u64, token: Option<Address>) -> Option<String> {
    if main.chain(chain)?.is_testnet {
        return None;
    }
    let Some(token) = token else {
        return id(main.networks_meta.ethereum.get(&chain.to_string())?["nativeCurrency"]["icon"].as_str()?);
    };
    let added = || {
        let tokens = main.rest.get("tokens")?["custom"].as_array()?;
        let same = |address: &str| address.parse() == Ok(token);
        let found =
            tokens.iter().find(|item| item["chainId"] == chain && item["address"].as_str().is_some_and(same))?;
        id(found["logoURI"].as_str()?)
    };
    assets::listed_logo(chain, token).map(str::to_owned).or_else(added)
}

/// The picture the user chose for a network.
pub(crate) fn own_icon(main: &Main, chain: u64) -> Option<String> {
    id(main.networks_meta.ethereum.get(&chain.to_string())?["icon"].as_str()?)
}

/// A PNG or JPEG with few pixels. A small file can claim a size that fills the memory when it is decoded.
pub(crate) fn is_small_picture(bytes: &[u8]) -> bool {
    let number = |at: usize, length: usize| {
        let part = bytes.get(at..at + length)?;
        Some(part.iter().fold(0, |sum, byte| sum << 8 | usize::from(*byte)))
    };
    let size = || {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some((number(16, 4)?, number(20, 4)?));
        }
        let mut at = bytes.starts_with(&[0xff, 0xd8]).then_some(2)?;
        loop {
            match (number(at, 1)?, number(at + 1, 1)?) {
                (0xff, 0xc4 | 0xc8 | 0xcc) => {}
                (0xff, 0xc0..=0xcf) => return Some((number(at + 5, 2)?, number(at + 7, 2)?)),
                (0xff, _) => {}
                _ => return None,
            }
            at += 2 + number(at + 2, 2)?;
        }
    };
    size().is_some_and(|(a, b)| (1..=MAX_PIXELS).contains(&a) && (1..=MAX_PIXELS).contains(&b))
}

impl Wallet {
    fn logo_file(&self, chain: u64, token: Option<Address>) -> PathBuf {
        let token = token.map(|token| format!("{token:?}").to_lowercase()).unwrap_or_default();
        self.folder().join("logos").join(format!("{chain}-{token}"))
    }

    /// Named by the number of the picture, so a new choice is a new file.
    fn icon_file(&self, icon: &str) -> PathBuf {
        self.folder().join("logos").join(format!("icon-{}", icon.split('/').next().unwrap_or_default()))
    }

    /// Named by the host, so another explorer is another file.
    pub(crate) fn favicon_file(&self, explorer: &url::Url) -> PathBuf {
        self.folder().join("logos").join(format!("site-{}", explorer.host_str().unwrap_or_default()))
    }

    /// The icon of a network, or else that of its explorer, if it is on this computer, with a name for it.
    pub fn network_icon(&self, main: &Main, chain: u64) -> Option<(String, Vec<u8>)> {
        let explorer = || favicon::explorer(main, chain).map(|url| self.favicon_file(&url));
        let file = own_icon(main, chain).map(|icon| self.icon_file(&icon)).or_else(explorer)?;
        let bytes = std::fs::read(&file).ok().filter(|bytes| favicon::can_be_drawn(bytes))?;
        Some((file.file_name()?.to_string_lossy().into_owned(), bytes))
    }

    /// The logo of a holding, if it is on this computer.
    pub fn logo(&self, holding: &Holding) -> Option<Vec<u8>> {
        std::fs::read(self.logo_file(holding.chain, holding.token)).ok().filter(|bytes| is_small_picture(bytes))
    }

    /// Downloads the logos that are missing, of the most valuable holdings first.
    pub async fn load_logos(&self) {
        let missing: Vec<_> = self.read(|main| {
            let account = main.current_account().unwrap_or_default();
            let mut held: Vec<_> = main.holdings.get(&account).into_iter().flatten().collect();
            held.sort_by(|a, b| b.usd().unwrap_or_default().total_cmp(&a.usd().unwrap_or_default()));
            let files = held.into_iter().map(|held| (held.chain, held.token, self.logo_file(held.chain, held.token)));
            let files = files.filter(|(.., file)| !file.exists());
            let logos = files.filter_map(|(chain, token, file)| Some((find(main, chain, token)?, file)));
            let icons = main.networks.ethereum.values().filter_map(|chain| own_icon(main, chain.id));
            let icons = icons.map(|icon| (icon.clone(), self.icon_file(&icon))).filter(|(_, file)| !file.exists());
            icons.chain(logos).collect()
        });
        if missing.is_empty() || std::fs::create_dir_all(self.folder().join("logos")).is_err() {
            return;
        }
        for part in missing.chunks(6) {
            let loads = part.iter().map(async |(id, file)| {
                let bytes = download(id).await?;
                std::fs::write(file, bytes).ok()
            });
            let done = futures_util::future::join_all(loads).await;
            self.emit(Event::Changed);
            // The next refresh of the balances tries again.
            if done.contains(&None) {
                return;
            }
        }
    }
}

/// The picture, or nothing at all for a logo that does not exist, so that nobody asks again. `None` when CoinGecko
/// cannot be reached or refuses for now.
async fn download(id: &str) -> Option<Vec<u8>> {
    let (number, name) = id.split_once('/')?;
    match Ask::get(&format!("{PLACE}{number}/small/{name}")).ok()?.limit(MAX_BYTES).bytes().await {
        Ok((status, bytes)) if status.is_success() && is_small_picture(&bytes) => Some(bytes),
        Ok((status, _)) if status.is_success() || status == StatusCode::NOT_FOUND => Some(Vec::new()),
        Err(Problem::TooLarge) => Some(Vec::new()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logos_come_from_one_host_only() {
        let known = "14391/xRGEXmQN_400x400.png";
        assert_eq!(id(&format!("{PLACE}14391/large/xRGEXmQN_400x400.png?1615868085")).as_deref(), Some(known));
        // A token the user added can carry any address.
        for bad in [
            "https://evil.example/coins/images/1/large/a.png",
            "http://assets.coingecko.com/coins/images/1/large/a.png",
            "https://assets.coingecko.com.evil.example/coins/images/1/large/a.png",
            "https://assets.coingecko.com/coins/images/../large/a.png",
            "https://assets.coingecko.com/coins/images/1/large/../a.png",
            "",
        ] {
            assert_eq!(id(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_picture_that_would_fill_the_memory_is_refused() {
        let png = |width: u32, height: u32| {
            [&b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..], &width.to_be_bytes(), &height.to_be_bytes()].concat()
        };
        assert!(is_small_picture(&png(50, 50)));
        assert!(!is_small_picture(&png(50, 60_000)));
        assert!(!is_small_picture(&png(0, 50)));
        // A segment to skip first, then the one with the size.
        let jpeg = |side: u16| {
            let [a, b] = side.to_be_bytes();
            [&[0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xc2, 0, 11, 8][..], &[a, b, 0, 50, 3]].concat()
        };
        assert!(is_small_picture(&jpeg(50)));
        assert!(!is_small_picture(&jpeg(60_000)));
        for broken in [&b""[..], b"\x89PNG", b"\xff\xd8", b"\xff\xd8\xff\xe0", b"<svg/>", b"GIF89a"] {
            assert!(!is_small_picture(broken));
        }
    }
}
