//! What an account owns, and what it is worth.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Weak,
    time::Duration,
};

use alloy_primitives::{Address, B256, Bytes, U256, address, hex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{sync::broadcast::error::RecvError, time::Instant};

use crate::{
    Wallet, now_ms,
    operation::{Operation, Token},
    rpc::RpcResult,
    state::Main,
    wallet::Event,
    web,
};

/// The same address on every supported network.
pub(crate) const MULTICALL: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
/// Fits the response and gas limits of the public nodes.
const CALLS_PER_REQUEST: usize = 400;
const REFRESH: Duration = Duration::from_secs(60);
const PRICE_REFRESH: Duration = Duration::from_secs(5 * 60);
/// How often the whole token list is checked, to find tokens the account received.
const DISCOVERY: Duration = Duration::from_secs(30 * 60);
/// A pool with less than this can be moved to any price.
const MIN_RESERVE_USD: f64 = 10_000.0;
/// What DefiLlama must say about its own price before the wallet warns because of it.
const MIN_CONFIDENCE: f64 = 0.9;
const MAX_QUOTE_AGE_S: u64 = 2 * 60 * 60;
/// A swap that gives back a smaller part than this gets a warning.
const FAIR_SWAP: f64 = 0.95;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Holding {
    pub chain: u64,
    /// `None` is the network's own coin.
    pub token: Option<Address>,
    pub symbol: String,
    pub name: String,
    pub decimals: u8,
    pub balance: U256,
    #[serde(default)]
    pub price: Option<f64>,
}

impl Holding {
    pub fn amount(&self) -> f64 {
        self.balance.to_string().parse::<f64>().unwrap_or_default() / 10f64.powi(self.decimals.into())
    }

    pub fn usd(&self) -> Option<f64> {
        self.price.map(|price| price * self.amount())
    }
}

struct Listed {
    address: Address,
    decimals: u8,
    symbol: &'static str,
    name: &'static str,
    /// Number and file name at CoinGecko, or empty. See `logos`.
    logo: &'static str,
}

/// The bundled token list of one chain. Parsed on demand, because it is large and rarely needed.
fn listed(chain: u64) -> impl Iterator<Item = Listed> {
    include_str!("../assets/tokens.tsv").lines().filter_map(move |line| {
        let mut fields = line.split('\t');
        if fields.next()? != chain.to_string() {
            return None;
        }
        Some(Listed {
            address: fields.next()?.parse().ok()?,
            decimals: fields.next()?.parse().ok()?,
            symbol: fields.next()?,
            name: fields.next()?,
            logo: fields.next()?,
        })
    })
}

pub(crate) fn listed_logo(chain: u64, token: Address) -> Option<&'static str> {
    listed(chain).find(|listed| listed.address == token).map(|listed| listed.logo).filter(|logo| !logo.is_empty())
}

/// Names of a chain in the price services: DefiLlama's chain, its id of the coin, and GeckoTerminal's network.
fn price_names(chain: u64) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match chain {
        1 => ("ethereum", "coingecko:ethereum", "eth"),
        10 => ("optimism", "coingecko:ethereum", "optimism"),
        56 => ("bsc", "coingecko:binancecoin", "bsc"),
        100 => ("xdai", "coingecko:xdai", "xdai"),
        130 => ("unichain", "coingecko:ethereum", "unichain"),
        137 => ("polygon", "coingecko:polygon-ecosystem-token", "polygon_pos"),
        143 => ("monad", "coingecko:monad", "monad"),
        4663 => ("robinhood", "coingecko:ethereum", "robinhood"),
        8453 => ("base", "coingecko:ethereum", "base"),
        42161 => ("arbitrum", "coingecko:ethereum", "arbitrum"),
        43114 => ("avax", "coingecko:avalanche-2", "avax"),
        59144 => ("linea", "coingecko:ethereum", "linea"),
        747474 => ("katana", "coingecko:ethereum", "katana"),
        _ => return None,
    })
}

fn price_id(chain: u64, token: Option<Address>) -> Option<String> {
    let (name, coin, _) = price_names(chain)?;
    Some(token.map_or_else(|| coin.to_owned(), |token| format!("{name}:{token:?}").to_lowercase()))
}

/// `aggregate3((address,bool,bytes)[])` with one failing call allowed to fail alone.
fn encode_calls(calls: &[(Address, Bytes)]) -> Bytes {
    let word = |value: usize| B256::from(U256::from(value));
    let mut offsets = Vec::with_capacity(calls.len() * 32);
    let mut tail = Vec::new();
    for (target, data) in calls {
        offsets.extend(word(calls.len() * 32 + tail.len()));
        tail.extend(target.into_word());
        tail.extend(word(1));
        tail.extend(word(96));
        tail.extend(word(data.len()));
        tail.extend_from_slice(data);
        tail.resize(tail.len().next_multiple_of(32), 0);
    }
    [&hex!("82ad56cb")[..], &word(32)[..], &word(calls.len())[..], &offsets, &tail].concat().into()
}

/// Each result as one number. `None` for a call that failed or returned something else.
fn decode_numbers(data: &[u8], expected: usize) -> Option<Vec<Option<U256>>> {
    let word = |at: usize| Some(U256::from_be_slice(data.get(at..at.checked_add(32)?)?));
    let index = |at: usize| word(at).and_then(|value| usize::try_from(value).ok());
    let list = index(0)?;
    if index(list)? != expected {
        return None;
    }
    let base = list + 32;
    let result = |position: usize| {
        let item = base.checked_add(index(base + position * 32)?)?;
        let bytes = item.checked_add(index(item.checked_add(32)?)?)?;
        (word(item)? == U256::from(1) && index(bytes)? == 32).then(|| word(bytes + 32))?
    };
    Some((0..expected).map(result).collect())
}

pub(crate) fn balance_of(account: Address) -> Bytes {
    [&hex!("70a08231")[..], account.into_word().as_slice()].concat().into()
}

fn currency(main: &Main, chain: u64) -> (String, String, u8) {
    let currency = &main.networks_meta.ethereum.get(&chain.to_string()).map(|meta| &meta["nativeCurrency"]);
    let text = |field: &str| currency.and_then(|currency| currency[field].as_str()).unwrap_or("ETH").to_owned();
    let decimals = currency.and_then(|currency| currency["decimals"].as_u64()).and_then(|value| value.try_into().ok());
    (text("symbol"), text("name"), decimals.unwrap_or(18))
}

/// Tokens the user added, or that an earlier version found in the account.
fn remembered(main: &Main, account: &str, chain: u64) -> Vec<(Address, Token, String)> {
    let tokens = &main.rest.get("tokens");
    let lists = [
        tokens.and_then(|tokens| tokens["custom"].as_array()),
        tokens.and_then(|tokens| tokens["known"][account].as_array()),
    ];
    let parse = |token: &Value| {
        let info =
            Token { symbol: token["symbol"].as_str()?.into(), decimals: token["decimals"].as_u64()?.try_into().ok()? };
        let name = token["name"].as_str().unwrap_or(&info.symbol).into();
        (token["chainId"] == chain).then_some(())?;
        Some((token["address"].as_str()?.parse().ok()?, info, name))
    };
    lists.into_iter().flatten().flatten().filter_map(parse).collect()
}

impl Wallet {
    pub fn holdings(&self, account: &str) -> Vec<Holding> {
        self.read(|main| main.holdings.get(&account.to_lowercase()).cloned().unwrap_or_default())
    }

    pub(crate) async fn numbers(
        &self,
        chain: u64,
        calls: &[(Address, Bytes)],
        block: &str,
    ) -> RpcResult<Vec<Option<U256>>> {
        let mut numbers = Vec::with_capacity(calls.len());
        for part in calls.chunks(CALLS_PER_REQUEST) {
            let params = json!([{ "to": MULTICALL, "data": encode_calls(part) }, block]);
            let result: Bytes = serde_json::from_value(self.chains.request(chain, "eth_call", params).await?)
                .map_err(crate::rpc::RpcError::invalid_params)?;
            let part = decode_numbers(&result, part.len());
            numbers.extend(part.ok_or_else(|| crate::rpc::RpcError::new(-32603, "Invalid multicall result"))?);
        }
        Ok(numbers)
    }

    /// Reads one chain's balances. On any failure the last known ones stay.
    async fn refresh_chain(&self, account: Address, chain: u64, discover: bool) -> RpcResult<()> {
        let id = format!("{account:?}").to_lowercase();
        let (coin, mut tokens) = self.read(|main| {
            let held = main.holdings.get(&id).into_iter().flatten().filter(|holding| holding.chain == chain);
            let mut tokens: BTreeMap<Address, (String, String, u8)> = held
                .filter_map(|held| Some((held.token?, (held.symbol.clone(), held.name.clone(), held.decimals))))
                .collect();
            for (address, token, name) in remembered(main, &id, chain) {
                tokens.insert(address, (token.symbol, name, token.decimals));
            }
            (currency(main, chain), tokens)
        });
        if discover {
            for token in listed(chain) {
                tokens.entry(token.address).or_insert_with(|| (token.symbol.into(), token.name.into(), token.decimals));
            }
        }
        let calls: Vec<_> = tokens.keys().map(|token| (*token, balance_of(account))).collect();
        let native = self.chains.quantity(chain, "eth_getBalance", json!([account, "latest"]));
        let (native, balances) = tokio::try_join!(native, self.numbers(chain, &calls, "latest"))?;
        let mut found = vec![(None, coin, native)];
        for ((token, info), balance) in tokens.into_iter().zip(balances) {
            found.push((Some(token), info, balance.unwrap_or_default()));
        }
        self.update(|main| {
            let holdings = main.holdings.entry(id).or_default();
            let prices: HashMap<_, _> = holdings.iter().map(|old| ((old.chain, old.token), old.price)).collect();
            holdings.retain(|holding| holding.chain != chain);
            holdings.extend(found.into_iter().filter(|(token, _, balance)| token.is_none() || !balance.is_zero()).map(
                |(token, (symbol, name, decimals), balance)| Holding {
                    chain,
                    token,
                    symbol,
                    name,
                    decimals,
                    balance,
                    price: prices.get(&(chain, token)).copied().flatten(),
                },
            ));
        });
        Ok(())
    }

    /// Reads the balances of the selected account.
    pub async fn refresh_balances(&self, discover: bool) {
        let Some(account) = self.read(Main::current_account).and_then(|account| account.parse().ok()) else { return };
        let chains: Vec<u64> = self.read(|main| main.enabled_chains().iter().map(|chain| chain.id).collect());
        let refresh = async |chain| {
            if self.chains.is_connected(chain) && self.refresh_chain(account, chain, discover).await.is_err() {
                log::info!("could not read balances on chain {chain}");
            }
        };
        futures_util::future::join_all(chains.into_iter().map(refresh)).await;
    }

    /// The part of a balance that can be sent: enough stays for the fee, also when the price rises a little.
    pub async fn max_native(&self, chain: u64, balance: U256) -> RpcResult<U256> {
        let price = self.chains.fees(chain).await?.max;
        let mut fee = price.saturating_mul(U256::from(31_500));
        if crate::gas::has_data_fee(chain) {
            fee = fee.saturating_mul(U256::from(3));
        }
        let left = balance.saturating_sub(fee.saturating_mul(U256::from(6)) / U256::from(5));
        if left.is_zero() {
            return Err(crate::rpc::RpcError::new(-32000, "The balance does not cover the network fee"));
        }
        Ok(left)
    }

    pub async fn refresh_prices(&self) {
        let ids = self.read(|main| {
            let account = main.current_account().unwrap_or_default();
            main.holdings.get(&account).into_iter().flatten().map(|holding| (holding.chain, holding.token)).collect()
        });
        self.load_prices(ids).await;
    }

    /// The last known price of an asset, which the account does not need to hold.
    pub fn price(&self, main: &Main, account: &str, chain: u64, token: Option<Address>) -> Option<f64> {
        let kept = price_id(chain, token).and_then(|id| self.prices.lock().unwrap().get(&id).copied());
        // After a start only the stored holdings have prices.
        kept.or_else(|| {
            let mut held = main.holdings.get(&account.to_lowercase())?.iter();
            held.find(|holding| holding.chain == chain && holding.token == token)?.price
        })
    }

    /// How many percent less a swap gives back than it takes. `None` when that is little, or when any side has no
    /// trusted price: a made-up price must neither fake a loss nor hide one.
    pub fn swap_loss(&self, operation: &Operation) -> Option<u32> {
        let trusted = self.trusted_prices.lock().unwrap();
        let (mut sent, mut received) = (0.0, 0.0);
        for change in operation.changes.iter().filter(|change| change.item.is_none()) {
            let decimals = change.token.map_or(Some(18), |token| Some(operation.tokens.get(&token)?.decimals))?;
            let (price, quoted) = trusted.get(&price_id(operation.chain, change.token)?)?;
            if (now_ms() / 1000).abs_diff(*quoted) > MAX_QUOTE_AGE_S {
                return None;
            }
            let side = if change.gain { &mut received } else { &mut sent };
            *side += f64::from(change.amount) / 10f64.powi(decimals.into()) * price;
        }
        loss(sent, received)
    }

    /// Asks DefiLlama, then GeckoTerminal for what is missing. Only token addresses leave the computer, never
    /// the account.
    pub(crate) async fn load_prices(&self, ids: HashSet<(u64, Option<Address>)>) {
        // Quotes for Robinhood tokens were inconsistent at DefiLlama, so those come from pools.
        let first: HashSet<String> = ids
            .iter()
            .filter(|(chain, token)| *chain != 4663 || token.is_none())
            .filter_map(|(chain, token)| price_id(*chain, *token))
            .collect();
        let mut prices = HashMap::new();
        for part in first.into_iter().collect::<Vec<_>>().chunks(75) {
            let url = format!("https://coins.llama.fi/prices/current/{}", part.join(","));
            if let Some(reply) = prices_from(&url).await {
                prices.extend(llama_prices(&reply));
                let mut trusted = self.trusted_prices.lock().unwrap();
                // A price that lost its trust must not stay.
                trusted.retain(|id, _| !part.contains(id));
                trusted.extend(trusted_prices(&reply));
            }
        }
        let mut missing: HashMap<u64, Vec<String>> = HashMap::new();
        for (chain, token) in &ids {
            if let (Some(token), Some(id)) = (token, price_id(*chain, *token))
                && !prices.contains_key(&id)
            {
                missing.entry(*chain).or_default().push(format!("{token:?}").to_lowercase());
            }
        }
        for (chain, tokens) in missing {
            let Some((name, _, network)) = price_names(chain) else { continue };
            for part in tokens.chunks(30) {
                let list = part.join(",");
                let url = format!("https://api.geckoterminal.com/api/v2/networks/{network}/tokens/multi/{list}");
                if let Some(reply) = prices_from(&url).await {
                    prices.extend(gecko_prices(&reply, name));
                }
            }
        }
        if prices.is_empty() {
            return;
        }
        self.prices.lock().unwrap().extend(prices.clone());
        self.update(|main| {
            for holding in main.holdings.values_mut().flatten() {
                // An old price stays until a new one arrives. A wallet that is offline still shows something.
                if let Some(price) = price_id(holding.chain, holding.token).and_then(|id| prices.get(&id)) {
                    holding.price = Some(*price);
                }
            }
        });
    }
}

async fn prices_from(url: &str) -> Option<Value> {
    web::Ask::get(url).ok()?.json().await.ok()
}

fn valid(price: &f64) -> bool {
    price.is_finite() && *price > 0.0
}

fn llama_prices(reply: &Value) -> HashMap<String, f64> {
    let coins = reply["coins"].as_object().into_iter().flatten();
    coins.filter_map(|(id, coin)| Some((id.to_lowercase(), coin["price"].as_f64().filter(valid)?))).collect()
}

fn trusted_prices(reply: &Value) -> HashMap<String, (f64, u64)> {
    let coins = reply["coins"].as_object().into_iter().flatten();
    let trusted = |(id, coin): (&String, &Value)| {
        coin["confidence"].as_f64().filter(|confidence| *confidence >= MIN_CONFIDENCE)?;
        Some((id.to_lowercase(), (coin["price"].as_f64().filter(valid)?, coin["timestamp"].as_u64()?)))
    };
    coins.filter_map(trusted).collect()
}

/// The loss in percent, when something is both sent and received and the loss is worth a warning.
fn loss(sent: f64, received: f64) -> Option<u32> {
    (received > 0.0 && received < sent * FAIR_SWAP).then(|| ((1.0 - received / sent) * 100.0).round() as u32)
}

fn gecko_prices(reply: &Value, chain: &str) -> HashMap<String, f64> {
    let number = |value: &Value| value.as_str().and_then(|text| text.parse().ok()).filter(valid);
    let parse = |token: &Value| {
        let token = &token["attributes"];
        number(&token["total_reserve_in_usd"]).filter(|reserve| *reserve >= MIN_RESERVE_USD)?;
        Some((format!("{chain}:{}", token["address"].as_str()?.to_lowercase()), number(&token["price_usd"])?))
    };
    reply["data"].as_array().into_iter().flatten().filter_map(parse).collect()
}

/// Keeps balances and prices fresh while the wallet is on screen, and after the account's own transactions.
pub(crate) async fn follow_assets(wallet: Weak<Wallet>, mut events: tokio::sync::broadcast::Receiver<Event>) {
    let mut account = None;
    let mut chains = 0;
    let (mut balances, mut prices, mut discovery) = (None::<Instant>, None::<Instant>, None::<Instant>);
    let due = |last: Option<Instant>, every: Duration| last.is_none_or(|last| last.elapsed() >= every);
    loop {
        let event = match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Err(RecvError::Closed)) => return,
            Ok(Ok(event)) => Some(event),
            _ => None,
        };
        let Some(wallet) = wallet.upgrade() else { return };
        match event {
            Some(Event::Finished(_)) => balances = None,
            Some(Event::Accounts(_) | Event::Chains | Event::Visible) | None => {}
            Some(_) => continue,
        }
        if !wallet.is_visible() {
            continue;
        }
        let selected = wallet.read(Main::current_account);
        let connected = wallet
            .read(|main| main.enabled_chains().iter().filter(|chain| wallet.chains.is_connected(chain.id)).count());
        if selected != account || connected > chains {
            (balances, prices, discovery) = (None, None, None);
        }
        (account, chains) = (selected, connected);
        let refresh = due(balances, REFRESH) && connected > 0;
        if refresh {
            // The known tokens first, because the whole list takes a moment.
            wallet.refresh_balances(false).await;
            balances = Some(Instant::now());
            if due(discovery, DISCOVERY) {
                wallet.refresh_balances(true).await;
                discovery = Some(Instant::now());
                prices = None;
            }
        }
        if due(prices, PRICE_REFRESH) && connected > 0 {
            wallet.refresh_prices().await;
            prices = Some(Instant::now());
        }
        if refresh {
            // Apart, because a slow explorer must not hold the balances back.
            let icons = wallet.clone();
            tokio::spawn(async move { icons.load_favicons().await });
            wallet.load_logos().await;
        }
    }
}

/// A call that sends a token, or the network's own coin.
pub fn transfer(token: Option<Address>, to: Address, amount: U256) -> crate::operation::Call {
    match token {
        None => crate::operation::Call { to: Some(to), value: amount, data: Bytes::new() },
        Some(token) => {
            let data = [&hex!("a9059cbb")[..], to.into_word().as_slice(), &amount.to_be_bytes::<32>()].concat();
            crate::operation::Call { to: Some(token), value: U256::ZERO, data: data.into() }
        }
    }
}

/// Exact decimal text of an amount.
pub fn format_units(amount: U256, decimals: u8) -> String {
    let digits = format!("{amount:0>width$}", width = usize::from(decimals) + 1);
    let (whole, part) = digits.split_at(digits.len() - usize::from(decimals));
    match part.trim_end_matches('0') {
        "" => whole.into(),
        part => format!("{whole}.{part}"),
    }
}

/// The opposite. Refuses anything it would have to round.
pub fn parse_units(text: &str, decimals: u8) -> Option<U256> {
    let (whole, part) = text.trim().split_once('.').unwrap_or((text.trim(), ""));
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && part.is_empty()) || !digits(whole) || !digits(part) || part.len() > decimals.into() {
        return None;
    }
    format!("{whole}{part:0<width$}", width = usize::from(decimals)).parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi;

    #[test]
    fn amounts_keep_every_digit() {
        for (text, decimals, units) in
            [("1", 0, "1"), ("0.000001", 6, "1"), ("1.5", 18, "1500000000000000000"), ("0", 18, "0")]
        {
            let units: U256 = units.parse().unwrap();
            assert_eq!(parse_units(text, decimals), Some(units), "{text}");
            assert_eq!(format_units(units, decimals), text);
        }
        for wrong in ["", ".", "1,5", "-1", "+1", "1e3", "0.0000001", "1.2.3", " "] {
            assert_eq!(parse_units(wrong, 6), None, "{wrong}");
        }
        assert_eq!(parse_units(&"9".repeat(90), 6), None);
    }

    #[test]
    fn one_broken_token_does_not_hide_the_others() {
        let word = |value: u64| U256::from(value).to_be_bytes::<32>();
        // aggregate3 returns (bool, bytes)[]: a balance, a failed call and an empty answer.
        let mut data = [word(32), word(3), word(96), word(96 + 128), word(96 + 128 + 96)].concat();
        data.extend([word(1), word(64), word(32), word(42)].concat());
        data.extend([word(0), word(64), word(0)].concat());
        data.extend([word(1), word(64), word(0)].concat());
        assert_eq!(decode_numbers(&data, 3), Some(vec![Some(U256::from(42)), None, None]));
        assert_eq!(decode_numbers(&data, 2), None);
        assert_eq!(decode_numbers(&data[..100], 3), Some(vec![None; 3]));
        assert_eq!(&alloy_primitives::keccak256("aggregate3((address,bool,bytes)[])")[..4], hex!("82ad56cb"));
        assert_eq!(&alloy_primitives::keccak256("balanceOf(address)")[..4], hex!("70a08231"));
    }

    #[test]
    fn the_token_list_is_complete() {
        let lines = include_str!("../assets/tokens.tsv").lines().count();
        let chains = [1, 10, 56, 100, 130, 137, 143, 4663, 8453, 42161, 43114, 59144, 747474];
        assert_eq!(chains.into_iter().map(|chain| listed(chain).count()).sum::<usize>(), lines);
        let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        assert!(listed(1).any(|token| token.address == usdc && token.decimals == 6 && token.symbol == "USDC"));
    }

    #[test]
    fn thin_pools_and_broken_quotes_set_no_price() {
        let token = |reserve: &str, price: &str| json!({ "data": [{ "attributes": { "address": "0xAB", "price_usd": price, "total_reserve_in_usd": reserve } }] });
        assert_eq!(gecko_prices(&token("20000", "2"), "base").get("base:0xab"), Some(&2.0));
        assert!(gecko_prices(&token("9000", "2"), "base").is_empty());
        assert!(gecko_prices(&token("20000", "NaN"), "base").is_empty());
        assert!(llama_prices(&json!({ "coins": { "x": { "price": -1 }, "y": { "price": "1" } } })).is_empty());
    }

    #[test]
    fn only_a_swap_with_a_real_loss_is_pointed_out() {
        assert_eq!((loss(1000.0, 940.0), loss(1000.0, 500.0)), (Some(6), Some(50)));
        assert_eq!((loss(1000.0, 960.0), loss(1000.0, 1100.0)), (None, None));
        // A plain payment is not a bad swap.
        assert_eq!((loss(1000.0, 0.0), loss(0.0, 5.0)), (None, None));
    }

    #[test]
    fn a_transfer_decodes_to_what_was_asked() {
        let [token, to] = [1, 2].map(Address::repeat_byte);
        let action = abi::Action::decode(&transfer(Some(token), to, U256::from(5)));
        assert!(matches!(action, Some(abi::Action::Transfer { token: t, to: r, amount, .. })
            if t == token && r == to && amount == U256::from(5)));
        assert_eq!(transfer(None, to, U256::from(5)).value, U256::from(5));
    }
}
