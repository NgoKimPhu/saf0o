//! Networks the user adds, changes or removes by hand, and the public list that fills in the form.

use std::{sync::Arc, time::Duration};

use alloy_primitives::hex;
use serde_json::{Value, json};
use url::Url;

use crate::{
    Wallet,
    abi::is_visible,
    chains, logos,
    provider::{Currency, NewChain},
    rpc::{RpcError, RpcResult, quantity},
    web::Ask,
};

const LIST: &str = "https://chainlist.org/rpcs.json";

/// A network as the user types it.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Form {
    pub id: String,
    pub name: String,
    pub symbol: String,
    pub decimals: String,
    pub explorer: String,
    /// Up to 5 node addresses, one on each line. Only for a new network.
    pub nodes: String,
    pub testnet: bool,
    /// One of the 8 colors a network can have, or 0. Only networks without a mark of their own show it.
    #[serde(default)]
    pub color: u8,
    /// Address of a picture at CoinGecko, or empty.
    #[serde(default)]
    pub icon: String,
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

/// An id in decimal or hex.
fn parse_id(text: &str) -> RpcResult<u64> {
    let text = text.trim();
    let id = match text.strip_prefix("0x") {
        Some(digits) => u64::from_str_radix(digits, 16).ok(),
        None => text.parse().ok(),
    };
    // JavaScript apps cannot hold larger numbers.
    id.filter(|id| (1..1 << 53).contains(id)).ok_or_else(|| failed("Enter the network id as a number"))
}

fn text(value: &str, most: usize) -> String {
    value.chars().filter(|c| is_visible(*c)).take(most).collect::<String>().trim().into()
}

/// The entry of one network in the public list.
fn listed(list: &Value, id: u64) -> RpcResult<Form> {
    let chain = list.as_array().into_iter().flatten().find(|chain| chain["chainId"] == id);
    let chain = chain.ok_or_else(|| failed("chainlist.org does not know this network"))?;
    let usable = |url: &&str| {
        // Addresses with "$" need a key of the user.
        !url.contains('$')
            && url.len() <= 2048
            && Url::parse(url)
                .is_ok_and(|url| url.scheme() == "https" && url.username().is_empty() && url.password().is_none())
    };
    let mut nodes: Vec<(u8, &str)> = Vec::new();
    for entry in chain["rpc"].as_array().into_iter().flatten() {
        let rank = match entry["tracking"].as_str() {
            Some("none") => 0,
            Some("limited") => 1,
            _ => 2,
        };
        nodes.extend(entry.as_str().or(entry["url"].as_str()).filter(usable).map(|url| (rank, url)));
    }
    nodes.sort_by_key(|(rank, _)| *rank);
    let mut explorers = chain["explorers"].as_array().into_iter().flatten().filter_map(|entry| entry["url"].as_str());
    let field = |value: &Value, most| text(value.as_str().unwrap_or_default(), most);
    Ok(Form {
        id: id.to_string(),
        name: field(&chain["name"], 128),
        symbol: field(&chain["nativeCurrency"]["symbol"], 32),
        decimals: chain["nativeCurrency"]["decimals"].as_u64().unwrap_or(18).to_string(),
        explorer: explorers.find(usable).unwrap_or_default().into(),
        nodes: nodes.into_iter().take(5).map(|(_, url)| url).collect::<Vec<_>>().join("\n"),
        testnet: chain["isTestnet"] == true,
        ..Form::default()
    })
}

impl Form {
    fn check(&self) -> RpcResult<(String, String, u8, String)> {
        let (name, symbol) = (text(&self.name, 128), text(&self.symbol, 32));
        if name.is_empty() || symbol.is_empty() {
            return Err(failed("Enter a name and a coin"));
        }
        let decimals = self.decimals.trim().parse().map_err(|_| failed("Enter the decimals of the coin, often 18"))?;
        let explorer = self.explorer.trim().trim_end_matches('/');
        if !explorer.is_empty() && !Url::parse(explorer).is_ok_and(|url| url.scheme() == "https") {
            return Err(failed("The explorer needs an https address"));
        }
        if !self.icon.trim().is_empty() && logos::id(self.icon.trim()).is_none() {
            return Err(failed(
                "The icon must be a picture address that starts with https://assets.coingecko.com/coins/images/",
            ));
        }
        Ok((name, symbol, decimals, explorer.into()))
    }
}

/// Color and icon, in the fields of the Electron app.
fn decorate(main: &mut crate::state::Main, id: u64, form: &Form) {
    let meta = main.networks_meta.ethereum.entry(id.to_string()).or_insert_with(|| json!({}));
    if (1..=8).contains(&form.color) {
        meta["primaryColor"] = format!("accent{}", form.color).into();
    }
    meta["icon"] = form.icon.trim().into();
}

/// Networks whose mark is part of the app. They need no icon.
pub fn has_mark(id: u64) -> bool {
    matches!(id, 1 | 10 | 100 | 137 | 8453 | 42161 | 84532 | 747474 | 11155111 | 11155420)
}

/// The color the user chose, from 1 to 8.
pub fn color(main: &crate::state::Main, id: u64) -> Option<u8> {
    let color = main.networks_meta.ethereum.get(&id.to_string())?["primaryColor"].as_str()?;
    color.strip_prefix("accent")?.parse().ok().filter(|color| (1..=8).contains(color))
}

impl Wallet {
    /// Looks a network up on chainlist.org.
    pub async fn look_up_network(&self, id: &str) -> RpcResult<Form> {
        let id = parse_id(id)?;
        let mut ask = Ask::get(LIST).map_err(|_| failed("Could not read the list"))?.limit(16 * 1024 * 1024);
        ask.timeout = Duration::from_secs(15);
        listed(&ask.json().await.map_err(|_| failed("Could not reach chainlist.org"))?, id)
    }

    /// The stored details of a network.
    pub fn network(&self, id: u64) -> Option<Form> {
        self.read(|main| {
            let (chain, meta) = (main.chain(id)?, main.networks_meta.ethereum.get(&id.to_string()));
            let currency = meta.map_or(&Value::Null, |meta| &meta["nativeCurrency"]);
            Some(Form {
                id: id.to_string(),
                name: chain.name.clone(),
                symbol: currency["symbol"].as_str().unwrap_or_default().into(),
                decimals: currency["decimals"].as_u64().unwrap_or(18).to_string(),
                explorer: chain.explorer.clone(),
                nodes: String::new(),
                testnet: chain.is_testnet,
                color: color(main, id).unwrap_or_default(),
                // Another address would never be used, and would stop the user from saving.
                icon: meta
                    .and_then(|meta| meta["icon"].as_str())
                    .filter(|icon| logos::id(icon).is_some())
                    .unwrap_or_default()
                    .into(),
            })
        })
    }

    /// Adds a network after one of its nodes confirmed the id.
    pub async fn create_network(self: &Arc<Self>, form: &Form) -> RpcResult<()> {
        let id = parse_id(&form.id)?;
        let (name, symbol, decimals, explorer) = form.check()?;
        if self.read(|main| main.chain(id).is_some()) {
            return Err(failed("This network is there already"));
        }
        let nodes: Vec<String> = form.nodes.split_whitespace().map(String::from).collect();
        if !(1..=5).contains(&nodes.len()) || !nodes.iter().all(|url| chains::is_node_address(url)) {
            return Err(failed("Enter 1 to 5 node addresses that start with https:// or wss://"));
        }
        let first = chains::verify_rpc(&nodes, id).await.map_err(failed)?;
        let chain = NewChain {
            id,
            chain_name: name,
            native_currency: Currency { name: symbol.clone(), symbol, decimals },
            rpc_urls: nodes.clone(),
            block_explorer_urls: vec![explorer],
            icon_urls: vec![],
        };
        self.add_network(&chain, &first);
        self.change_chains(|main| {
            let Some(chain) = main.networks.ethereum.get_mut(&id.to_string()) else { return };
            chain.is_testnet = form.testnet;
            // The others take over when the first one fails.
            for (index, url) in nodes.iter().filter(|url| **url != first).enumerate() {
                chain.connection.endpoints.push(crate::state::Endpoint::custom(index + 2, url));
            }
            decorate(main, id, form);
        });
        self.fetch_icons();
        Ok(())
    }

    /// Changes everything but the id: another id is another network.
    pub fn change_network(self: &Arc<Self>, form: &Form) -> RpcResult<()> {
        let id = parse_id(&form.id)?;
        let (name, symbol, decimals, explorer) = form.check()?;
        self.change_chains(|main| {
            let key = id.to_string();
            let Some(chain) = main.networks.ethereum.get_mut(&key) else { return };
            (chain.name, chain.explorer, chain.is_testnet) = (name, explorer, form.testnet);
            let currency = &mut main.networks_meta.ethereum.entry(key).or_insert_with(|| json!({}))["nativeCurrency"];
            // The scale of stored balances must follow the coin.
            for holding in main.holdings.values_mut().flatten().filter(|held| held.chain == id && held.token.is_none())
            {
                (holding.symbol, holding.decimals) = (symbol.clone(), decimals);
            }
            (currency["symbol"], currency["decimals"]) = (symbol.into(), decimals.into());
            decorate(main, id, form);
        });
        self.fetch_icons();
        Ok(())
    }

    fn fetch_icons(self: &Arc<Self>) {
        let wallet = self.clone();
        tokio::spawn(async move { tokio::join!(wallet.load_logos(), wallet.load_favicons()) });
    }

    /// Removes a network and what is stored for it. Its apps go to Ethereum. Transactions stay in the history.
    pub fn remove_network(self: &Arc<Self>, id: u64) -> RpcResult<()> {
        if id == 1 {
            return Err(failed("Ethereum cannot be removed. You can turn it off"));
        }
        let using = |main: &crate::state::Main| {
            let using = main.origins.iter().filter(|(_, origin)| origin.chain.id == id);
            using.map(|(origin, _)| origin.clone()).collect::<Vec<_>>()
        };
        for origin in self.read(using) {
            self.switch_origin_chain(&origin, 1);
        }
        self.change_chains(|main| {
            main.networks.ethereum.remove(&id.to_string());
            main.networks_meta.ethereum.remove(&id.to_string());
            main.holdings.values_mut().for_each(|held| held.retain(|holding| holding.chain != id));
            main.seen.retain(|seen| seen.chain != id);
            main.scans.remove(&id);
            let limits = main.rest.get_mut("dappGuardrails").and_then(Value::as_object_mut);
            let apps = limits.into_iter().flat_map(|all| all.values_mut()).filter_map(Value::as_object_mut);
            for app in apps.flat_map(|apps| apps.values_mut()).filter_map(Value::as_object_mut) {
                app.remove(&quantity(id));
            }
        });
        Ok(())
    }
}

/// A token Alchemy found that the wallet does not show yet.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Found {
    pub chain: u64,
    pub token: alloy_primitives::Address,
    pub symbol: String,
    pub usd: Option<f64>,
}

const ALCHEMY: [(u64, &str); 9] = [
    (1, "eth-mainnet"),
    (10, "opt-mainnet"),
    (56, "bnb-mainnet"),
    (100, "gnosis-mainnet"),
    (137, "matic-mainnet"),
    (8453, "base-mainnet"),
    (42161, "arb-mainnet"),
    (43114, "avax-mainnet"),
    (59144, "linea-mainnet"),
];

fn found(entry: &Value) -> Option<Found> {
    let (chain, _) = *ALCHEMY.iter().find(|(_, name)| entry["network"] == *name)?;
    let balance = crate::gas::parse_quantity(&entry["tokenBalance"]).filter(|balance| !balance.is_zero())?;
    let meta = &entry["tokenMetadata"];
    let decimals: u8 = meta["decimals"].as_u64().filter(|decimals| *decimals <= 36)?.try_into().ok()?;
    let symbol = text(meta["symbol"].as_str()?, 24);
    let price = entry["tokenPrices"].as_array().into_iter().flatten().find(|price| price["currency"] == "usd");
    let price: Option<f64> = price.and_then(|price| price["value"].as_str()?.parse().ok());
    let amount: f64 = crate::assets::format_units(balance, decimals).parse().ok()?;
    let usd = price.map(|price| price * amount).filter(|usd| usd.is_finite());
    let address = entry["tokenAddress"].as_str()?;
    hex::decode(address).ok()?;
    (!symbol.is_empty()).then_some(Found { chain, token: address.parse().ok()?, symbol, usd })
}

impl Wallet {
    /// Asks Alchemy which tokens the account holds. Alchemy learns the address, so this runs only on request.
    /// Returns the new tokens, the most valuable first, and the networks without an answer.
    pub async fn find_tokens(&self) -> RpcResult<(Vec<Found>, Vec<u64>)> {
        let account = self.signing_account()?;
        let key = self.secrets.get(crate::secrets::ALCHEMY).ok_or_else(|| failed("Save an Alchemy API key first"))?;
        let on: Vec<u64> = self.read(|main| main.enabled_chains().iter().map(|chain| chain.id).collect());
        let (mut tokens, mut silent) = (Vec::new(), Vec::new());
        silent.extend(on.iter().filter(|id| !ALCHEMY.iter().any(|(known, _)| known == *id)));
        let asked: Vec<_> = ALCHEMY.iter().filter(|(id, _)| on.contains(id)).collect();
        // Alchemy takes at most 5 networks in one request.
        for part in asked.chunks(5) {
            let mut page = Value::Null;
            for _ in 0..10 {
                let mut body = json!({
                    "addresses": [{ "address": account, "networks": part.iter().map(|(_, name)| name).collect::<Vec<_>>() }],
                    "withMetadata": true, "withPrices": true, "includeNativeTokens": false, "includeErc20Tokens": true,
                });
                if page.is_string() {
                    body["pageKey"] = page.take();
                }
                let url = format!("https://api.g.alchemy.com/data/v1/{key}/assets/tokens/by-address");
                let ask = Ask::get(&url).map_err(|_| failed("Could not reach Alchemy"))?.limit(8 * 1024 * 1024);
                let mut ask = ask.post(&[("content-type", "application/json")], body.to_string());
                ask.timeout = Duration::from_secs(20);
                let Ok(mut answer) = ask.json().await else {
                    silent.extend(part.iter().map(|(id, _)| id));
                    break;
                };
                for error in answer["error"]["partialErrors"].as_array().into_iter().flatten() {
                    silent.extend(part.iter().filter(|(_, name)| error["network"] == *name).map(|(id, _)| id));
                }
                tokens.extend(answer["data"]["tokens"].as_array().into_iter().flatten().filter_map(found));
                page = answer["data"]["pageKey"].take();
                if !page.is_string() || tokens.len() >= 1000 {
                    break;
                }
            }
        }
        silent.sort_unstable();
        silent.dedup();
        if tokens.is_empty() && !asked.is_empty() && asked.iter().all(|(id, _)| silent.contains(id)) {
            return Err(failed("Alchemy gave no answer. Check the API key"));
        }
        let held = self.holdings(&account.to_string());
        let shown = self.custom_tokens();
        tokens.retain(|token| {
            !held.iter().any(|holding| (holding.chain, holding.token) == (token.chain, Some(token.token)))
                && !shown.iter().any(|(chain, address, _)| (*chain, *address) == (token.chain, token.token))
        });
        tokens.sort_by(|a, b| b.usd.unwrap_or(-1.0).total_cmp(&a.usd.unwrap_or(-1.0)));
        tokens.dedup_by_key(|token| (token.chain, token.token));
        Ok((tokens, silent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_public_list_gives_only_plain_https_nodes() {
        let list = json!([{
            "chainId": 100, "name": "Gno\u{202e}sis", "nativeCurrency": { "symbol": "xDAI", "decimals": 18 },
            "explorers": [{ "url": "http://plain.example" }, { "url": "https://gnosisscan.io" }],
            "rpc": [
                "https://unknown.example", { "url": "https://key.example/${API_KEY}", "tracking": "none" },
                { "url": "wss://socket.example" }, { "url": "https://user:pw@login.example" },
                { "url": "https://private.example", "tracking": "none" },
            ],
        }]);
        let form = listed(&list, 100).unwrap();
        assert_eq!(form.nodes, "https://private.example\nhttps://unknown.example");
        assert_eq!((form.name.as_str(), form.explorer.as_str()), ("Gnosis", "https://gnosisscan.io"));
        assert!(listed(&list, 5).is_err());
    }

    #[test]
    fn worthless_answers_are_no_tokens() {
        let entry = |symbol: &str, balance: &str| {
            json!({ "network": "eth-mainnet", "tokenAddress": format!("0x{}", "11".repeat(20)), "tokenBalance": balance,
                "tokenMetadata": { "symbol": symbol, "decimals": 6 }, "tokenPrices": [{ "currency": "usd", "value": "2" }] })
        };
        assert_eq!(found(&entry("USDX", "0x16e360")).unwrap().usd, Some(3.0));
        assert_eq!(found(&entry("USDX", "0x0")), None);
        assert_eq!(found(&entry("\u{200b}", "0x1")), None);
    }

    #[test]
    fn a_network_keeps_its_look_and_only_known_pictures_are_taken() {
        let mut main = crate::state::Main::default();
        let icon = "https://assets.coingecko.com/coins/images/1/large/a.png";
        let form = |color, icon: &str| Form {
            name: "Test".into(),
            symbol: "T".into(),
            decimals: "18".into(),
            color,
            icon: icon.into(),
            ..Form::default()
        };
        decorate(&mut main, 5, &form(7, icon));
        // The names of the Electron app, so its profile and backups keep their colors.
        assert_eq!(main.networks_meta.ethereum["5"]["primaryColor"], "accent7");
        assert_eq!((color(&main, 5), logos::own_icon(&main, 5).as_deref()), (Some(7), Some("1/a.png")));
        decorate(&mut main, 5, &form(0, ""));
        assert_eq!((color(&main, 5), logos::own_icon(&main, 5)), (Some(7), None));
        assert!(form(1, icon).check().is_ok());
        assert!(form(1, "https://evil.example/a.png").check().is_err(), "that server would learn when the wallet runs");
    }
}
