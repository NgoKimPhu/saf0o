//! The wallet's answer to every RPC method an app can call.

use std::sync::Arc;

use alloy_primitives::{Address, B256};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::{
    Wallet,
    assets::{Holding, format_units},
    chains, message, now_ms,
    operation::{Atomic, plain},
    permission::{self, Permission},
    requests::{Kind, Pending, done},
    rpc::{Request, RpcError, RpcResult, parse_chain_id, quantity},
    state::{Chain, Endpoint, Main},
    wallet::Event,
};

/// A request together with the origin the transport authenticated.
pub struct Call<'a> {
    pub request: Request,
    pub origin_id: &'a str,
    /// The chain the call is about: the one it names, else the origin's.
    pub chain: u64,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewChain {
    #[serde(skip)]
    pub id: u64,
    pub chain_name: String,
    pub native_currency: Currency,
    pub rpc_urls: Vec<String>,
    #[serde(default)]
    pub block_explorer_urls: Vec<String>,
    #[serde(default)]
    pub(crate) icon_urls: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Currency {
    pub name: String,
    pub symbol: String,
    pub decimals: u8,
}

impl NewChain {
    fn parse(value: &Value) -> RpcResult<Self> {
        let id = parse_chain_id(&value["chainId"])?;
        let mut chain: Self = serde_json::from_value(value.clone()).map_err(RpcError::invalid_params)?;
        chain.id = id;
        for text in [&mut chain.chain_name, &mut chain.native_currency.name, &mut chain.native_currency.symbol] {
            *text = text.trim().into();
            if text.is_empty() {
                return Err(RpcError::invalid_params("names must not be empty"));
            }
        }
        if !(1..=5).contains(&chain.rpc_urls.len()) {
            return Err(RpcError::invalid_params("rpcUrls must hold 1 to 5 URLs"));
        }
        for text in chain.rpc_urls.iter().chain(&chain.block_explorer_urls).chain(&chain.icon_urls) {
            let url = Url::parse(text).map_err(RpcError::invalid_params)?;
            if url.scheme() != "https" {
                return Err(RpcError::invalid_params("must use HTTPS"));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err(RpcError::invalid_params("must not contain credentials"));
            }
        }
        Ok(chain)
    }
}

fn unauthorized() -> RpcError {
    RpcError::new(4100, "Origin is not authorized")
}

impl Wallet {
    pub async fn call(self: &Arc<Self>, call: Call<'_>) -> RpcResult {
        let Call { request, origin_id, chain } = &call;
        let (chain, method) = (*chain, request.method.as_str());

        if permission::requires_standing_permission(method) {
            let named = match method {
                "wallet_sendCalls" | "eth_sendTransaction" => request.param(0).and_then(|tx| tx.get("chainId")),
                _ => None,
            };
            let target = named.map_or(Ok(chain), parse_chain_id);
            // The companion's own control channel may list networks without an account.
            let internal = method == "wallet_getEthereumChains"
                && self.read(|main| main.origins.get(*origin_id).is_some_and(|origin| origin.provenance == "internal"));
            if !internal && !target.is_ok_and(|target| self.allows(origin_id, method, Some(target))) {
                let selected = self.read(|main| main.current_account().is_some());
                return Err(if selected { unauthorized() } else { RpcError::new(4100, "No Saf0o account selected") });
            }
        }

        match method {
            "wallet_getPermissions" => return self.permissions(&call),
            "wallet_requestPermissions" => return self.request_permissions(&call).await,
            "wallet_addEthereumChain" => return self.add_chain(&call).await,
            "wallet_switchEthereumChain" => return self.switch_chain(&call),
            _ => {}
        }

        if !self.chains.is_enabled(chain) {
            let named = request.chain_id.as_ref().and_then(Value::as_str).map_or_else(|| quantity(chain), String::from);
            return Err(RpcError::new(4901, format!("unknown chain: {named}")));
        }
        match method {
            "eth_accounts" => Ok(json!(self.visible_accounts(origin_id, method))),
            "eth_coinbase" => Ok(json!(self.visible_accounts(origin_id, method).first())),
            "eth_requestAccounts" => {
                self.request_access(&call).await?;
                Ok(json!(self.read(Main::current_account).as_slice()))
            }
            "web3_clientVersion" => Ok(json!(concat!("Saf0o/v", env!("CARGO_PKG_VERSION")))),
            "wallet_getEthereumChains" => Ok(self.active_chains()),
            "eth_sendTransaction" => self.send_transaction(&call).await,
            "wallet_sendCalls" => self.send_calls(&call).await,
            "wallet_getCallsStatus" => self.calls_status(origin_id, &request.params),
            "wallet_showCallsStatus" => {
                self.calls_status(origin_id, &request.params)?;
                self.emit(Event::Summon);
                done()
            }
            "wallet_getAssets" => self.get_assets(&call),
            "wallet_watchAsset" => self.watch_asset(&call).await,
            "wallet_getCapabilities" => self.capabilities(&call).await,
            "personal_sign" | "eth_sign" => self.sign_message(&call).await,
            "eth_signTypedData" | "eth_signTypedData_v1" | "eth_signTypedData_v3" | "eth_signTypedData_v4" => {
                self.sign_typed_data(&call).await
            }
            "personal_ecRecover" => message::recover(&request.params),
            "net_version" => Ok(json!(chain.to_string())),
            "eth_chainId" => Ok(json!(quantity(chain))),
            _ if is_forwardable(request)? => self.forward(chain, request).await,
            _ => Err(RpcError::new(4200, format!("Saf0o does not support {method}"))),
        }
    }

    /// Asks for access to the selected account on behalf of an app that is in use.
    pub(crate) async fn offer_access(self: &Arc<Self>, origin_id: &str, chain: u64) {
        let request = Request { method: "eth_requestAccounts".into(), params: json!([]), ..Request::default() };
        let _ = self.request_access(&Call { request, origin_id, chain }).await;
    }

    /// `wallet_watchAsset`: shows a token after the user agreed.
    async fn watch_asset(self: &Arc<Self>, call: &Call<'_>) -> RpcResult {
        let request = call.request.params.get(0).unwrap_or(&call.request.params);
        let options = &request["options"];
        let kind = request["type"].as_str().unwrap_or_default().to_uppercase();
        if !["ERC20", "ERC1046"].contains(&kind.as_str()) {
            return Err(RpcError::invalid_params(format!("unsupported asset type {}", plain(&kind))));
        }
        let address = options["address"].as_str().unwrap_or_default();
        let token = crate::accounts::parse_address(address)
            .map_err(|_| RpcError::invalid_params("address must be a valid checksummed hexadecimal address"))?;
        let chain = options["chainId"].as_u64().unwrap_or(call.chain);
        if !self.allows(call.origin_id, "wallet_watchAsset", Some(chain)) {
            return Err(unauthorized());
        }
        // The contract's own name counts. An app could call a worthless token USDC.
        let info = self.token(chain, token).await;
        let info = info.ok_or_else(|| RpcError::invalid_params("the address is not a token on this network"))?;
        let kind = Kind::WatchToken { token, symbol: info.symbol };
        let waiter = self.requests.push(self.pending(call.origin_id, chain, kind));
        self.emit(Event::Request);
        waiter.wait().await
    }

    pub async fn answer_watch_token(&self, id: &str) -> RpcResult<()> {
        let gone = || RpcError::new(-32603, "This request is no longer available");
        let request = self.requests.approve(id).ok_or_else(gone)?;
        let Kind::WatchToken { token, .. } = &request.kind else { return Err(gone()) };
        match self.add_token(request.chain, &token.to_string()).await {
            Ok(()) => {
                self.requests.finish(id, Ok(json!(true)));
                self.note_answer(&request, true);
            }
            Err(error) => {
                self.requests.reopen(id);
                return Err(error);
            }
        }
        self.emit(Event::Changed);
        Ok(())
    }

    /// `wallet_getAssets`: the older form without parameters, or ERC-7811.
    fn get_assets(&self, call: &Call) -> RpcResult {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Filter {
            account: Address,
            asset_filter: Option<std::collections::BTreeMap<String, Vec<Selector>>>,
            asset_type_filter: Option<Vec<String>>,
            chain_filter: Option<Vec<String>>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Selector {
            address: String,
            r#type: String,
        }
        let method = "wallet_getAssets";
        let account = self.visible_accounts(call.origin_id, method).into_iter().next().ok_or_else(unauthorized)?;
        let mut holdings = self.holdings(&account);
        holdings.retain(|holding| self.allows(call.origin_id, method, Some(holding.chain)));
        let filter = match call.request.params.as_array().map(Vec::as_slice) {
            None | Some([]) => {
                let coins = holdings.iter().filter(|holding| holding.token.is_none()).map(legacy_asset);
                let tokens = holdings.iter().filter(|holding| holding.token.is_some()).map(legacy_asset);
                return Ok(json!({ "nativeCurrency": coins.collect::<Value>(), "erc20": tokens.collect::<Value>() }));
            }
            Some([filter]) => Filter::deserialize(filter).map_err(RpcError::invalid_params)?,
            Some(_) => return Err(RpcError::invalid_params("wallet_getAssets requires one request object")),
        };
        if account.parse() != Ok(filter.account) {
            return Err(RpcError::new(4100, "Asset account is not authorized"));
        }
        let mut result = serde_json::Map::new();
        for holding in &holdings {
            let chain = quantity(holding.chain);
            let address = holding.token.map_or("native".into(), |token| format!("{token:?}").to_lowercase());
            let kind = if holding.token.is_some() { "erc20" } else { "native" };
            let wanted = match &filter.asset_filter {
                Some(assets) => assets.get(&chain).is_some_and(|assets| {
                    assets.iter().any(|asset| asset.r#type == kind && asset.address.eq_ignore_ascii_case(&address))
                }),
                None => {
                    filter.chain_filter.as_ref().is_none_or(|chains| chains.contains(&chain))
                        && filter.asset_type_filter.as_ref().is_none_or(|kinds| kinds.iter().any(|name| name == kind))
                }
            };
            if wanted {
                let mut asset = json!({ "address": address, "balance": holding.balance, "type": kind });
                if holding.token.is_some() {
                    asset["metadata"] =
                        json!({ "name": holding.name, "symbol": holding.symbol, "decimals": holding.decimals });
                }
                let list = result.entry(chain).or_insert_with(|| json!([]));
                list.as_array_mut().expect("a list").push(asset);
            }
        }
        Ok(Value::Object(result))
    }

    /// A request of the selected account, or of the operation's own account.
    pub(crate) fn pending(&self, origin_id: &str, chain: u64, kind: Kind) -> Pending {
        let account = match &kind {
            Kind::Operation(operation) => Some(format!("{:?}", operation.account).to_lowercase()),
            _ => self.read(Main::current_account),
        };
        let origin = self.read(|main| main.origins.get(origin_id).map(|origin| origin.name.clone()));
        Pending {
            id: uuid::Uuid::new_v4().to_string(),
            account: account.unwrap_or_default(),
            origin_id: origin_id.into(),
            origin: origin.unwrap_or_else(|| "Saf0o".into()),
            chain,
            kind,
        }
    }

    /// `wallet_getCapabilities`: on which networks a batch can run as one.
    async fn capabilities(&self, call: &Call<'_>) -> RpcResult {
        let params = call.request.params.as_array().filter(|params| (1..=2).contains(&params.len()));
        let invalid = || RpcError::invalid_params("wallet_getCapabilities requires [address, chainIds?]");
        let params = params.ok_or_else(invalid)?;
        let address: Address = params[0].as_str().and_then(|text| text.parse().ok()).ok_or_else(invalid)?;
        let account = self.visible_accounts(call.origin_id, "wallet_getCapabilities");
        if account.first().and_then(|account| account.parse().ok()) != Some(address) {
            return Err(RpcError::new(4100, "Account is not authorized for wallet-call capabilities"));
        }
        let mut chains = match params.get(1).filter(|list| !list.is_null()) {
            None => self.read(|main| main.enabled_chains().iter().map(|chain| chain.id).collect()),
            Some(list) => {
                let list = list.as_array().filter(|list| list.len() <= 64).ok_or_else(invalid)?;
                list.iter().map(parse_chain_id).collect::<RpcResult<Vec<_>>>()?
            }
        };
        chains.sort_unstable();
        chains.dedup();
        chains.retain(|chain| {
            self.chains.is_connected(*chain) && self.allows(call.origin_id, "wallet_getCapabilities", Some(*chain))
        });
        let describe = async |chain: u64| {
            let status = match self.atomic_status(chain, address).await {
                Atomic::Supported => "supported",
                Atomic::Ready => "ready",
                Atomic::Unsupported => "unsupported",
            };
            (quantity(chain), json!({ "atomic": { "status": status } }))
        };
        let described = futures_util::future::join_all(chains.into_iter().map(describe)).await;
        Ok(Value::Object(described.into_iter().collect()))
    }

    async fn forward(&self, chain: u64, request: &Request) -> RpcResult {
        // An app waits for the receipt just as the wallet does, so it gets the same fallbacks.
        if request.method == "eth_getTransactionReceipt"
            && let Ok([hash]) = serde_json::from_value::<[B256; 1]>(request.params.clone())
        {
            return self.chains.receipt(chain, hash).await;
        }
        let mut result = self.chains.request(chain, &request.method, request.params.clone()).await?;
        // Older libraries read gasPrice even on EIP-1559 transactions.
        if request.method == "eth_getTransactionByHash"
            && result["gasPrice"].as_str().is_none_or(str::is_empty)
            && result["maxFeePerGas"].is_string()
        {
            result["gasPrice"] = result["maxFeePerGas"].clone();
        }
        Ok(result)
    }

    /// The selected account if the origin may see it, as a list.
    pub(crate) fn visible_accounts(&self, origin_id: &str, method: &str) -> Vec<String> {
        if !self.allows(origin_id, method, None) {
            return vec![];
        }
        self.read(Main::current_account).into_iter().collect()
    }

    fn permissions(&self, call: &Call) -> RpcResult {
        if call.request.params != json!([]) {
            return Err(RpcError::invalid_params("expected no parameters"));
        }
        if !self.allows(call.origin_id, "eth_accounts", None) {
            return Ok(json!([]));
        }
        Ok(self.read(|main| {
            let account = main.current_account().unwrap_or_default();
            let grant = main.permission(&account, call.origin_id).map(Permission::to_eip2255);
            json!(grant.as_slice())
        }))
    }

    async fn request_permissions(self: &Arc<Self>, call: &Call<'_>) -> RpcResult {
        let required = permission::parse_request(&call.request.params)?;
        let signer = self.read(|main| {
            let account = main.current_account()?;
            let account = main.accounts.iter().find(|(id, _)| id.eq_ignore_ascii_case(&account))?.1;
            Some(account["lastSignerType"].as_str().unwrap_or_default().to_lowercase())
        });
        if let Some(signer) = signer
            && let Some(method) = required.iter().find(|method| !permission::signer_supports(&signer, method))
        {
            let message = format!("Selected account does not support required method: {method}");
            return Err(RpcError::new(4200, message));
        }
        self.request_access(call).await?;
        Ok(json!([{ "parentCapability": "eth_accounts", "date": now_ms() }]))
    }

    /// Asks the user to let the origin see the selected account, unless it already may on every chain.
    async fn request_access(self: &Arc<Self>, call: &Call<'_>) -> RpcResult<()> {
        let no_account = || RpcError::new(4100, "No account is available to grant permission");
        let (request, covered, blocked) = self
            .read(|main| {
                let account = main.current_account()?;
                let origin = main.origins.get(call.origin_id)?;
                let mut chains: Vec<u64> = main.enabled_chains().iter().map(|chain| chain.id).collect();
                chains.push(origin.chain.id);
                let covered = main.permission(&account, call.origin_id).is_some_and(|grant| {
                    let covers = |id: &u64| grant.covers(&account, call.origin_id, "eth_accounts", Some(*id), now_ms());
                    chains.iter().all(covers)
                });
                let blocked = main.blocked_apps.get(&account).is_some_and(|apps| apps.contains_key(call.origin_id));
                let request = Pending {
                    id: uuid::Uuid::new_v4().to_string(),
                    origin_id: call.origin_id.into(),
                    origin: origin.name.clone(),
                    chain: origin.chain.id,
                    kind: Kind::Access(Permission::new(&account, chains, call.origin_id, &origin.name, now_ms())),
                    account,
                };
                Some((request, covered, blocked))
            })
            .ok_or_else(no_account)?;
        if covered {
            return Ok(());
        }
        let rejected = || RpcError::new(4001, "User rejected the account request");
        if blocked {
            return Err(rejected());
        }
        let account = request.account.clone();
        let waiter = self.requests.push(request);
        self.emit(Event::Request);
        waiter.wait().await?;
        // The answer is about the account that was selected when the app asked.
        if self.read(Main::current_account) != Some(account) {
            return Err(RpcError::new(4100, "Account changed during permission request"));
        }
        if self.allows(call.origin_id, "eth_accounts", None) { Ok(()) } else { Err(rejected()) }
    }

    fn switch_chain(&self, call: &Call) -> RpcResult {
        let id = requested_chain(&call.request)?;
        match self.read(|main| main.chain(id).map(|chain| chain.on)) {
            None => Err(RpcError::new(4902, "Chain does not exist")),
            Some(false) => Err(RpcError::new(4901, format!("Saf0o is not connected to chain {id}"))),
            Some(true) if self.read(|main| main.origins.contains_key(call.origin_id)) => {
                self.switch_origin_chain(call.origin_id, id);
                done()
            }
            Some(true) => Err(RpcError::new(4100, "Unknown requesting origin")),
        }
    }

    async fn add_chain(self: &Arc<Self>, call: &Call<'_>) -> RpcResult {
        let id = requested_chain(&call.request)?;
        if self.read(|main| main.chain(id).is_some()) {
            return self.switch_chain(call);
        }
        let chain = NewChain::parse(call.request.param(0).unwrap_or(&Value::Null))?;
        let request = self.read(|main| {
            Some(Pending {
                id: uuid::Uuid::new_v4().to_string(),
                account: main.current_account()?,
                origin_id: call.origin_id.into(),
                origin: main.origins.get(call.origin_id)?.name.clone(),
                chain: call.chain,
                kind: Kind::AddChain(chain),
            })
        });
        let request =
            request.ok_or_else(|| RpcError::new(4100, "No account selected to approve the add-chain request"))?;
        let waiter = self.requests.push(request);
        self.emit(Event::Request);
        waiter.wait().await
    }

    /// The user's answer to a suggested network. The RPC must prove it serves that chain first.
    pub async fn answer_add_chain(self: &Arc<Self>, request_id: &str, allow: bool) -> Result<(), &'static str> {
        let Some(request) = self.requests.get(request_id) else { return Err("The request is no longer open") };
        let Kind::AddChain(chain) = &request.kind else { return Err("The request is not about a network") };
        if !allow {
            self.requests.finish(request_id, Err(RpcError::new(4001, "User declined transaction")));
            self.note_answer(&request, false);
            self.emit(Event::Request);
            return Ok(());
        }
        let url = chains::verify_rpc(&chain.rpc_urls, chain.id).await?;
        if self.requests.approve(request_id).is_none() {
            return Err("The request is no longer open");
        }
        self.add_network(chain, &url);
        self.switch_origin_chain(&request.origin_id, chain.id);
        self.requests.finish(request_id, done());
        self.note_answer(&request, true);
        self.emit(Event::Request);
        Ok(())
    }

    pub(crate) fn add_network(self: &Arc<Self>, new: &NewChain, url: &str) {
        let explorer = new.block_explorer_urls.first().cloned().unwrap_or_default();
        let network = json!({
            "id": new.id, "type": "ethereum", "layer": "", "name": new.chain_name, "isTestnet": false,
            "explorer": explorer, "on": true, "connection": { "endpoints": [Endpoint::custom(1, url)] },
        });
        let network: Chain = serde_json::from_value(network).expect("a new network matches the state");
        let currency = &new.native_currency;
        let meta = json!({
            "blockHeight": 0,
            "gas": { "price": { "selected": "standard", "levels": {} } },
            "icon": "",
            "primaryColor": "accent2",
            "nativeCurrency": {
                "symbol": currency.symbol, "name": currency.name, "decimals": currency.decimals, "icon": "",
                "usd": { "price": 0, "change24hr": 0 },
            },
        });
        self.change_chains(|main| {
            main.networks_meta.ethereum.insert(new.id.to_string(), meta);
            main.networks.ethereum.insert(new.id.to_string(), network);
        });
    }
}

fn legacy_asset(holding: &Holding) -> Value {
    json!({
        "chainId": holding.chain, "address": holding.token.unwrap_or_default(), "name": holding.name,
        "symbol": holding.symbol, "decimals": holding.decimals, "balance": holding.balance,
        "displayBalance": format_units(holding.balance, holding.decimals),
    })
}

fn requested_chain(request: &Request) -> RpcResult<u64> {
    let chain = request.param(0).and_then(|chain| chain.get("chainId"));
    parse_chain_id(chain.ok_or_else(|| RpcError::invalid_params("chainId is required"))?)
}

/// Whether a method may go to the chain's node. Anything that signs, unlocks or administers must not: a
/// local node could hold keys.
fn is_forwardable(request: &Request) -> RpcResult<bool> {
    const BLOCKED: [&str; 6] = ["account_", "admin_", "engine_", "miner_", "personal_", "wallet_"];
    const DEBUG: [&str; 12] = [
        "debug_getBadBlocks",
        "debug_getRawBlock",
        "debug_getRawBlockAccessList",
        "debug_getRawHeader",
        "debug_getRawReceipts",
        "debug_getRawTransaction",
        "debug_traceBlock",
        "debug_traceBlockByHash",
        "debug_traceBlockByNumber",
        "debug_traceCall",
        "debug_traceChain",
        "debug_traceTransaction",
    ];
    let method = request.method.as_str();
    if method == "eth_sendRawTransaction" {
        let raw = request.param(0).and_then(Value::as_str).unwrap_or_default().to_lowercase();
        let family = match raw.get(..4) {
            Some("0x03") => "EIP-4844 type-3 transactions",
            Some("0x04") => "EIP-7702 authorization transactions",
            _ => return Ok(true),
        };
        return Err(RpcError::new(4200, format!("Saf0o does not support {family}")));
    }
    // The wallet's own signing path handles eth_sendTransaction. A node must never see it.
    Ok(method != "eth_sendTransaction"
        && !method.starts_with("eth_sign")
        && !BLOCKED.iter().any(|prefix| method.starts_with(prefix))
        && (!method.starts_with("debug_") || DEBUG.contains(&method)))
}

/// The network list the companion shows, sorted by chain id.
pub fn active_chains(main: &Main, connected: impl Fn(u64) -> bool) -> Value {
    const ACCENTS: [(u8, u8, u8); 8] = [
        (0, 210, 190),
        (255, 153, 51),
        (255, 0, 174),
        (246, 36, 35),
        (90, 181, 178),
        (140, 97, 232),
        (62, 173, 241),
        (60, 40, 234),
    ];
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let describe = |chain: &Chain| {
        let meta = main.networks_meta.ethereum.get(&chain.id.to_string()).unwrap_or(&Value::Null);
        let currency = &meta["nativeCurrency"];
        let icon = text(&currency["icon"]);
        let icons = if icon.is_empty() { json!([]) } else { json!([{ "url": icon }]) };
        let accent = text(&meta["primaryColor"]).strip_prefix("accent").and_then(|n| n.parse::<usize>().ok());
        let colors: Vec<Value> = accent
            .and_then(|n| ACCENTS.get(n.checked_sub(1)?))
            .map(|(r, g, b)| json!({ "r": r, "g": g, "b": b, "hex": format!("#{r:02x}{g:02x}{b:02x}") }))
            .into_iter()
            .collect();
        json!({
            "chainId": chain.id,
            "networkId": chain.id,
            "name": chain.name,
            "connected": connected(chain.id),
            "nativeCurrency": {
                "name": text(&currency["name"]),
                "symbol": currency["symbol"].as_str().filter(|symbol| !symbol.is_empty()).unwrap_or("?"),
                "decimals": currency["decimals"].as_u64().unwrap_or(18),
            },
            "icon": icons,
            "explorers": [{ "url": chain.explorer }],
            "external": { "wallet": { "colors": colors } },
        })
    };
    main.enabled_chains().into_iter().map(describe).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, params: Value) -> Request {
        Request { id: json!(1), method: method.into(), params, ..Default::default() }
    }

    #[test]
    fn signing_and_admin_methods_never_reach_a_node() {
        for method in [
            "eth_sendTransaction",
            "eth_sign",
            "eth_signTransaction",
            "eth_signTypedData_v4",
            "personal_unlockAccount",
            "admin_peers",
            "wallet_sendCalls",
            "debug_setHead",
        ] {
            assert_eq!(is_forwardable(&request(method, json!([]))), Ok(false), "{method}");
        }
        assert_eq!(is_forwardable(&request("eth_call", json!([]))), Ok(true));
        assert_eq!(is_forwardable(&request("eth_sendRawTransaction", json!(["0x02aa"]))), Ok(true));
        assert!(is_forwardable(&request("eth_sendRawTransaction", json!(["0x04aa"]))).is_err());
    }

    #[test]
    fn suggested_networks_need_https_urls_without_credentials() {
        let chain = |rpc: &str| {
            json!({ "chainId": "0x2a", "chainName": " X ", "rpcUrls": [rpc],
                    "nativeCurrency": { "name": "X", "symbol": "X", "decimals": 18 } })
        };
        assert_eq!(NewChain::parse(&chain("https://a.b")).unwrap().chain_name, "X");
        for bad in ["http://a.b", "https://u:p@a.b", "nope"] {
            assert!(NewChain::parse(&chain(bad)).is_err(), "{bad}");
        }
    }
}
