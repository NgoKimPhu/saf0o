//! What outside services know about the addresses of a request: the names and functions of contracts, and
//! labels that warn. Everything here arrives after the review opened, and nothing here can block signing.
//! Whoever made a contract chose its name, so a name alone never makes an address look safe.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy_primitives::{Address, B256};
use serde_json::{Value as Json, json};
use tokio::time::{Instant, sleep_until};

use crate::{
    Wallet,
    abi::{self, Action},
    codec::{self, Function, Param, Value},
    now_ms,
    operation::{Call, delegate_of},
    recipients::{self, Familiar},
    requests::{Kind, Pending},
    secrets::{ETHERSCAN, is_key},
    state::Main,
    wallet::Event,
    web::{Ask, Problem},
};

/// The key of the old app for contract names, used when the user has no own key.
const SHARED_KEY: &str = "3SYU5MW5QK8RPCJV1XVICHWKT774993S24";
const MAX_SOURCE: usize = 8 * 1024 * 1024;
const MAX_ROWS: usize = 4 * 1024 * 1024;
/// The free plan allows three requests a second.
const GAP: Duration = Duration::from_millis(400);
const KEEP: Duration = Duration::from_secs(10 * 60);
const KEEP_FAILED: Duration = Duration::from_secs(60);
const MAX_KEPT: usize = 256;
const MAX_TARGETS: usize = 5;
const PAGE: usize = 250;
const PAGES: usize = 4;
const WEEK: u64 = 7 * 24 * 60 * 60;
const FEW_SENDERS: usize = 50;

/// Functions so common that their data explains itself, also without a verified contract.
const COMMON: [&str; 21] = [
    "transfer(address,uint256)",
    "transferFrom(address,address,uint256)",
    "approve(address,uint256)",
    "setApprovalForAll(address,bool)",
    "safeTransferFrom(address,address,uint256)",
    "safeTransferFrom(address,address,uint256,bytes)",
    "safeTransferFrom(address,address,uint256,uint256,bytes)",
    "permit(address,address,uint256,uint256,uint8,bytes32,bytes32)",
    "deposit()",
    "deposit(uint256)",
    "deposit(uint256,address)",
    "withdraw(uint256)",
    "withdraw(uint256,address,address)",
    "multicall(bytes[])",
    "execute(address,uint256,bytes)",
    "upgradeToAndCall(address,bytes)",
    "changeAdmin(address)",
    "grantRole(bytes32,address)",
    "revokeRole(bytes32,address)",
    "renounceOwnership()",
    "transferOwnership(address)",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contract {
    pub name: String,
    pub source: &'static str,
    pub functions: Vec<Function>,
}

/// Why a service has no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gap {
    NoKey,
    BadKey,
    Network,
    Busy,
    /// The service does not accept this app.
    Refused,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Usage {
    pub transactions: usize,
    pub senders: usize,
    /// There are more transactions than the sample holds.
    pub more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Yours {
    pub count: usize,
    pub scanned: usize,
}

type Fact<T> = Option<Result<T, Gap>>;

/// `None` means that the service was not asked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// When the contract was made, in seconds. `None` inside: this is no contract.
    pub created: Fact<Option<u64>>,
    /// The verified name, or `None` inside for a contract without public source code.
    pub verified: Fact<Option<String>>,
    pub usage: Fact<Usage>,
    pub yours: Fact<Yours>,
    pub label: Fact<Option<String>>,
    /// 1 to 5. 0 means that the service gave no score.
    pub risk: Fact<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Danger,
    Caution,
    Unknown,
    Trusted,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Standing {
    /// The user named it, or added it as a token.
    Yours,
    Waiting,
    Assessed(Level, Facts),
}

struct Kept<T> {
    until: Instant,
    value: T,
}

/// Where the user already sent transactions, by address, with the number of transactions looked at.
type Sent = Result<Arc<(HashMap<Address, usize>, usize)>, Gap>;

type Published = Kept<Arc<Vec<Contract>>>;

#[derive(Default)]
pub struct Insights {
    contracts: Mutex<HashMap<(u64, Address), Published>>,
    facts: Mutex<HashMap<(u64, Address, Address), Kept<Facts>>>,
    sent: tokio::sync::Mutex<HashMap<(u64, Address), Kept<Sent>>>,
    /// Lookups in progress.
    running: Mutex<HashSet<(u64, Address, Address)>>,
    next_start: Mutex<Option<Instant>>,
    /// After "too many requests" or a refusal, that service rests.
    etherscan_rests: Mutex<Option<(Instant, Gap, String)>>,
    metasleuth_rests: Mutex<Option<(Instant, Gap)>>,
}

fn keep<K: std::hash::Hash + Eq, T>(map: &mut HashMap<K, Kept<T>>, key: K, value: T, time: Duration) {
    if map.len() >= MAX_KEPT {
        let now = Instant::now();
        map.retain(|_, kept| kept.until > now);
        if map.len() >= MAX_KEPT {
            map.clear();
        }
    }
    map.insert(key, Kept { until: Instant::now() + time, value });
}

/// A name from outside, made safe to show.
pub fn clean_name(text: &str) -> Option<String> {
    let visible: String = text.chars().map(|c| if abi::is_visible(c) { c } else { ' ' }).collect();
    let name: String = visible.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(64).collect();
    (!name.is_empty()).then_some(name)
}

/// The function a call runs and its arguments. `true` when the contract's own published code says so.
pub fn explain(contracts: &[Contract], data: &[u8]) -> Option<(Function, Vec<Value>, bool)> {
    let find = |function: &Function| Some((function.clone(), function.decode(data)?));
    let published = contracts.iter().flat_map(|contract| &contract.functions).find_map(find);
    if let Some((function, values)) = published {
        return Some((function, values, true));
    }
    let common = COMMON.iter().filter_map(|signature| Function::parse(signature));
    common.into_iter().find_map(|function| find(&function)).map(|(function, values)| (function, values, false))
}

/// One line for each argument.
pub fn arguments(params: &[Param], values: &[Value]) -> Vec<(String, String)> {
    let line = |(index, (param, value)): (usize, (&Param, &Value))| {
        let name = if param.name.is_empty() {
            format!("{}: {}", index + 1, param.kind.canonical())
        } else {
            param.name.clone()
        };
        (name, param.kind.show(value))
    };
    params.iter().zip(values).enumerate().map(line).collect()
}

fn is_alarming(label: &str) -> bool {
    let label = label.to_lowercase();
    ["exploit", "phish", "scam", "hack", "sanction", "drainer", "mixer", "ransom"]
        .iter()
        .any(|word| label.contains(word))
}

pub fn level(facts: &Facts, lookalike: bool, now: u64) -> Level {
    let label = facts.label.as_ref().and_then(|label| label.as_ref().ok()?.as_deref());
    let risk = facts.risk.and_then(Result::ok).unwrap_or(0);
    if risk >= 4 || label.is_some_and(is_alarming) {
        return Level::Danger;
    }
    let created = facts.created.and_then(Result::ok).flatten();
    let usage = facts.usage.as_ref().and_then(|usage| usage.as_ref().ok());
    // Etherscan facts only make the level worse: an attacker can choose a verified name.
    let trusted = label.is_some() && (1..=2).contains(&risk);
    let doubtful = risk == 3
        || lookalike
        || created.is_some_and(|created| now.saturating_sub(created) < WEEK)
        || (created.is_some() && matches!(facts.verified, Some(Ok(None))))
        || usage.is_some_and(|usage| usage.transactions == 0)
        || (created.is_some() && usage.is_some_and(|usage| usage.senders < FEW_SENDERS));
    match (trusted && !lookalike, doubtful) {
        (true, _) => Level::Trusted,
        (_, true) => Level::Caution,
        _ => Level::Unknown,
    }
}

fn sourcify(reply: &Json) -> Option<Contract> {
    if !matches!(reply["match"].as_str(), Some("match" | "exact_match")) {
        return None;
    }
    let compilation = &reply["compilation"];
    let full = compilation["fullyQualifiedName"].as_str().and_then(|name| name.rsplit(':').next());
    let names = [compilation["name"].as_str(), full, reply["devdoc"]["title"].as_str()];
    let name = names.into_iter().flatten().find_map(clean_name)?;
    reply["abi"].is_array().then(|| Contract { name, source: "Sourcify", functions: codec::functions(&reply["abi"]) })
}

/// The services know these networks under own names.
fn metasleuth_name(chain: u64) -> Option<&'static str> {
    Some(match chain {
        1 => "eth",
        10 => "optimism",
        56 => "bsc",
        100 => "gnosis",
        137 => "polygon",
        4663 => "robinhood",
        8453 => "base",
        42161 => "arbitrum",
        42170 => "nova.arbitrum",
        43114 => "avalanche",
        59144 => "linea",
        11155111 => "sepolia.eth",
        _ => return None,
    })
}

/// The headers of the old app. The service refuses this app all the same since December 2026 (a bot check by
/// Cloudflare), so the setting is off unless the user turns it on. Do not work around the refusal.
const METASLEUTH_HEADERS: [(&str, &str); 6] = [
    ("user-agent", "Mozilla/5.0 (X11; Linux x86_64; rv:161.0) Gecko/20100101 Firefox/161.0"),
    ("accept", "*/*"),
    ("content-type", "application/json"),
    ("blocksec-meta-dock", "v5.13.4"),
    ("origin", "moz-extension://00000000-0000-4000-8000-000000000000"),
    ("sec-fetch-site", "cross-site"),
];

fn text(address: Address) -> String {
    format!("{address:?}").to_lowercase()
}

fn is_address(value: &Json, address: Address) -> bool {
    value.as_str().is_some_and(|text| text.parse() == Ok(address))
}

impl Insights {
    /// One request to Etherscan. An empty list is an answer.
    pub async fn etherscan(&self, chain: u64, key: &str, query: &[(&str, &str)], limit: usize) -> Result<Json, Gap> {
        if !is_key(key) {
            return Err(Gap::BadKey);
        }
        if let Some((until, gap, of)) = &*self.etherscan_rests.lock().unwrap()
            && *until > Instant::now()
            && of == key
        {
            return Err(*gap);
        }
        let start = {
            let mut next = self.next_start.lock().unwrap();
            let start = next.map_or_else(Instant::now, |next| next.max(Instant::now()));
            *next = Some(start + GAP);
            start
        };
        sleep_until(start).await;
        let mut ask = Ask::get("https://api.etherscan.io/v2/api").map_err(|_| Gap::Failed)?.limit(limit);
        ask.timeout = Duration::from_secs(5);
        ask.url
            .query_pairs_mut()
            .append_pair("chainid", &chain.to_string())
            .extend_pairs(query)
            .append_pair("apikey", key);
        let reply = ask.json().await.map_err(|_| Gap::Failed)?;
        if reply["status"] == "1" {
            return Ok(reply["result"].clone());
        }
        let result = &reply["result"];
        let words =
            format!("{} {}", reply["message"].as_str().ok_or(Gap::Failed)?, result.as_str().unwrap_or_default());
        let words = words.to_lowercase();
        let has = |texts: &[&str]| texts.iter().any(|text| words.contains(text));
        if result.as_array().is_some_and(Vec::is_empty)
            || has(&["no data found", "no transactions found", "no records found"])
        {
            return Ok(json!([]));
        }
        let (gap, rest) = if has(&["rate limit"]) {
            (Gap::Busy, 10)
        } else if has(&["invalid api key", "too many invalid"]) {
            (Gap::BadKey, 5 * 60)
        } else if has(&["chainid", "not supported", "upgrade"]) {
            return Err(Gap::Network);
        } else {
            return Err(Gap::Failed);
        };
        *self.etherscan_rests.lock().unwrap() = Some((Instant::now() + Duration::from_secs(rest), gap, key.into()));
        Err(gap)
    }

    /// Verified source, following a proxy to the contract that does the work.
    async fn etherscan_contract(&self, chain: u64, key: &str, mut address: Address) -> Option<Contract> {
        for _ in 0..4 {
            let query = [("module", "contract"), ("action", "getsourcecode"), ("address", &*text(address))];
            let reply = self.etherscan(chain, key, &query, MAX_SOURCE).await.ok()?;
            let row = &reply[0];
            match row["Implementation"].as_str().and_then(|next| next.parse().ok()) {
                Some(next) if next != address => address = next,
                _ => {
                    let functions = codec::functions(&serde_json::from_str(row["ABI"].as_str()?).ok()?);
                    return Some(Contract {
                        name: clean_name(row["ContractName"].as_str()?)?,
                        source: "Etherscan",
                        functions,
                    });
                }
            }
        }
        None
    }

    async fn metasleuth(&self, chain: u64, path: &str, mut body: Json) -> Result<Json, Gap> {
        body["chain"] = metasleuth_name(chain).ok_or(Gap::Network)?.into();
        if let Some((until, gap)) = *self.metasleuth_rests.lock().unwrap()
            && until > Instant::now()
        {
            return Err(gap);
        }
        let ask = Ask::get(&format!("https://extension.blocksec.com/api/v1/{path}")).map_err(|_| Gap::Failed)?;
        ask.limit(256 * 1024).post(&METASLEUTH_HEADERS, body.to_string()).json().await.map_err(
            |problem| match problem {
                Problem::Status(status) if matches!(status.as_u16(), 403 | 429) => {
                    let gap = if status.as_u16() == 403 { Gap::Refused } else { Gap::Busy };
                    *self.metasleuth_rests.lock().unwrap() = Some((Instant::now() + Duration::from_secs(10 * 60), gap));
                    gap
                }
                _ => Gap::Failed,
            },
        )
    }

    async fn label(&self, chain: u64, address: Address) -> Result<Option<String>, Gap> {
        let reply = self.metasleuth(chain, "address-label", json!({ "addresses": [text(address)] })).await?;
        let mine = reply.as_array().ok_or(Gap::Failed)?.iter().find(|entry| is_address(&entry["address"], address));
        Ok(mine.and_then(|entry| clean_name(entry["label"].as_str()?)))
    }

    /// The label request gives no risk even for known thieves, so this one decides.
    async fn risk(&self, chain: u64, address: Address) -> Result<u8, Gap> {
        let reply = self.metasleuth(chain, "address-risk-score", json!({ "address": text(address) })).await?;
        let risk = reply["risk"].as_u64().filter(|risk| *risk <= 5 && is_address(&reply["address"], address));
        risk.map(|risk| risk as u8).ok_or(Gap::Failed)
    }

    async fn created(&self, chain: u64, key: &str, address: Address) -> Result<Option<u64>, Gap> {
        let address_text = text(address);
        let query = [("module", "contract"), ("action", "getcontractcreation"), ("contractaddresses", &*address_text)];
        let reply = self.etherscan(chain, key, &query, MAX_ROWS).await?;
        let rows = reply.as_array().ok_or(Gap::Failed)?;
        let Some(row) = rows.iter().find(|row| is_address(&row["contractAddress"], address)) else { return Ok(None) };
        let time = row["timestamp"].as_str().and_then(|time| time.parse().ok()).filter(|time| *time > 0);
        time.map(Some).ok_or(Gap::Failed)
    }

    async fn verified(&self, chain: u64, key: &str, address: Address) -> Result<Option<String>, Gap> {
        let query = [("module", "contract"), ("action", "getsourcecode"), ("address", &*text(address))];
        let reply = self.etherscan(chain, key, &query, MAX_SOURCE).await?;
        let abi = reply[0]["ABI"].as_str().ok_or(Gap::Failed)?;
        let name = reply[0]["ContractName"]
            .as_str()
            .and_then(clean_name)
            .unwrap_or_else(|| "a contract without a name".into());
        Ok((abi != "Contract source code not verified").then_some(name))
    }

    /// Sender and receiver of an account's newest transactions.
    pub async fn transactions(
        &self,
        chain: u64,
        key: &str,
        address: Address,
        page: usize,
        size: usize,
    ) -> Result<Vec<Json>, Gap> {
        let (address, page, size) = (text(address), page.to_string(), size.to_string());
        let query = [
            ("module", "account"),
            ("action", "txlist"),
            ("address", &*address),
            ("startblock", "0"),
            ("endblock", "99999999"),
            ("page", &*page),
            ("offset", &*size),
            ("sort", "desc"),
        ];
        match self.etherscan(chain, key, &query, MAX_ROWS).await? {
            Json::Array(rows) => Ok(rows),
            _ => Err(Gap::Failed),
        }
    }

    async fn usage(&self, chain: u64, key: &str, address: Address) -> Result<Usage, Gap> {
        const SAMPLE: usize = 200;
        let rows = self.transactions(chain, key, address, 1, SAMPLE).await?;
        let senders: HashSet<&str> = rows.iter().filter_map(|row| row["from"].as_str()).collect();
        Ok(Usage { transactions: rows.len(), senders: senders.len(), more: rows.len() >= SAMPLE })
    }

    /// One look at the account's newest transactions serves every address.
    async fn yours(&self, chain: u64, key: &str, account: Address, address: Address) -> Result<Yours, Gap> {
        let mut kept = self.sent.lock().await;
        let known = kept.get(&(chain, account)).filter(|kept| kept.until > Instant::now());
        let sent = match known {
            Some(known) => known.value.clone(),
            None => {
                let sent = async {
                    let (mut counts, mut scanned) = (HashMap::new(), 0);
                    for page in 1..=PAGES {
                        let rows = self.transactions(chain, key, account, page, PAGE).await?;
                        for row in rows.iter().filter(|row| is_address(&row["from"], account)) {
                            if let Some(to) = row["to"].as_str().and_then(|to| to.parse().ok()) {
                                *counts.entry(to).or_default() += 1;
                            }
                        }
                        scanned += rows.len();
                        if rows.len() < PAGE {
                            break;
                        }
                    }
                    Ok(Arc::new((counts, scanned)))
                }
                .await;
                let time = if sent.is_ok() { KEEP } else { KEEP_FAILED };
                keep(&mut kept, (chain, account), sent.clone(), time);
                sent
            }
        };
        sent.map(|sent| Yours { count: sent.0.get(&address).copied().unwrap_or(0), scanned: sent.1 })
    }

    async fn look_up(
        &self,
        chain: u64,
        account: Address,
        address: Address,
        etherscan: Option<Option<String>>,
        labels: bool,
    ) -> Facts {
        let explorer = async {
            let mut facts = Facts::default();
            let Some(key) = &etherscan else { return facts };
            let Some(key) = key else {
                facts.created = Some(Err(Gap::NoKey));
                return facts;
            };
            let source = async {
                let created = self.created(chain, key, address).await;
                let verified = match created {
                    Ok(Some(_)) => Some(self.verified(chain, key, address).await),
                    _ => None,
                };
                (created, verified)
            };
            let ((created, verified), usage, yours) =
                tokio::join!(source, self.usage(chain, key, address), self.yours(chain, key, account, address));
            Facts { created: Some(created), verified, usage: Some(usage), yours: Some(yours), ..facts }
        };
        let labels = async {
            match labels {
                true => {
                    let (label, risk) = tokio::join!(self.label(chain, address), self.risk(chain, address));
                    (Some(label), Some(risk))
                }
                false => (None, None),
            }
        };
        let (facts, (label, risk)) = tokio::join!(explorer, labels);
        Facts { label, risk, ..facts }
    }
}

impl Facts {
    fn has_gap(&self) -> bool {
        let failed = |gap: Option<Gap>| gap.is_some();
        failed(self.created.and_then(Result::err))
            || failed(self.usage.as_ref().and_then(|fact| fact.as_ref().err().copied()))
            || failed(self.yours.as_ref().and_then(|fact| fact.as_ref().err().copied()))
            || failed(self.label.as_ref().and_then(|fact| fact.as_ref().err().copied()))
            || failed(self.risk.and_then(Result::err))
    }
}

impl Main {
    fn is_on(&self, setting: &str, default: bool) -> bool {
        self.rest.get(setting).and_then(Json::as_bool).unwrap_or(default)
    }

    /// A named address, or a token the user added. Tokens that were found do not count: anyone can send those.
    fn vouched(&self, chain: u64, address: Address) -> bool {
        let added = self.rest.get("tokens").and_then(|tokens| tokens["custom"].as_array()).into_iter().flatten();
        self.name_of(address).is_some()
            || added.into_iter().any(|token| token["chainId"] == chain && is_address(&token["address"], address))
    }
}

/// The addresses to judge. The ones that get something come first, because only a few are looked up.
pub fn targets(request: &Pending) -> Vec<Address> {
    let mut all = match &request.kind {
        Kind::Operation(operation) => {
            let mut all = recipients::receivers(operation);
            all.extend(operation.calls.iter().filter_map(|call| call.to));
            all.retain(|address| *address != operation.account && *address != operation.sender);
            all
        }
        Kind::TypedData(typed) => typed.parties(request.chain),
        _ => vec![],
    };
    let mut seen = HashSet::new();
    all.retain(|address| seen.insert(*address));
    all.truncate(MAX_TARGETS);
    all
}

impl Wallet {
    /// Contracts whose published code explains calls to `address`, as far as known now.
    pub fn contracts(&self, chain: u64, address: Address) -> Arc<Vec<Contract>> {
        let kept = self.insights.contracts.lock().unwrap();
        kept.get(&(chain, address)).map(|kept| kept.value.clone()).unwrap_or_default()
    }

    pub fn standing(&self, main: &Main, chain: u64, account: Address, address: Address) -> Standing {
        if main.vouched(chain, address) {
            return Standing::Yours;
        }
        match self.insights.facts.lock().unwrap().get(&(chain, account, address)) {
            None => Standing::Waiting,
            Some(kept) => {
                let lookalike = main.familiar(address, now_ms()) == Familiar::Lookalike;
                Standing::Assessed(level(&kept.value, lookalike, now_ms() / 1000), kept.value.clone())
            }
        }
    }

    /// Looks up everything a new request mentions, without making the user wait.
    pub(crate) fn look_into(self: &Arc<Self>, request: &Pending) {
        let (chain, account) = (request.chain, request.account.parse().unwrap_or_default());
        for address in targets(request) {
            if self.read(|main| main.vouched(chain, address)) {
                continue;
            }
            let key = (chain, account, address);
            let known = self.insights.facts.lock().unwrap().get(&key).is_some_and(|kept| kept.until > Instant::now());
            if known || !self.insights.running.lock().unwrap().insert(key) {
                continue;
            }
            let wallet = self.clone();
            tokio::spawn(async move {
                let (explorer, labels) = wallet
                    .read(|main| (main.is_on("etherscanReputation", true), main.is_on("metasleuthLabels", false)));
                let explorer = explorer.then(|| wallet.secrets.get(ETHERSCAN));
                let facts = wallet.insights.look_up(chain, account, address, explorer, labels).await;
                let time = if facts.has_gap() { KEEP_FAILED } else { KEEP };
                keep(&mut wallet.insights.facts.lock().unwrap(), key, facts, time);
                wallet.insights.running.lock().unwrap().remove(&key);
                wallet.emit(Event::Changed);
            });
        }
        let Kind::Operation(operation) = &request.kind else { return };
        let moved: HashSet<_> = operation.changes.iter().map(|change| (chain, change.token)).collect();
        if !moved.is_empty() {
            let wallet = self.clone();
            tokio::spawn(async move { wallet.load_prices(moved).await });
        }
        let unexplained = |call: &&Call| !call.data.is_empty() && Action::decode(call).is_none();
        let mut called: Vec<Address> = operation.calls.iter().filter(unexplained).filter_map(|call| call.to).collect();
        called.sort_unstable();
        called.dedup();
        for address in called.into_iter().take(MAX_TARGETS) {
            let wallet = self.clone();
            tokio::spawn(async move { wallet.find_contract(chain, address).await });
        }
    }

    /// Where a proxy sends its calls: the standard storage slot, or else its own answer.
    async fn implementation(&self, chain: u64, proxy: Address) -> Option<Address> {
        const SLOT: &str = "0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc";
        let call = json!([{ "to": proxy, "data": "0x5c60da1b" }, "latest"]);
        for (method, params) in [("eth_getStorageAt", json!([proxy, SLOT, "latest"])), ("eth_call", call)] {
            let word = self.chains.request(chain, method, params).await.ok();
            let word: Option<B256> = word.and_then(|word| serde_json::from_value(word).ok());
            if let Some(word) = word.filter(|word| !word.is_zero() && word[..12] == [0; 12]) {
                return Some(Address::from_word(word));
            }
        }
        None
    }

    pub async fn find_contract(&self, chain: u64, address: Address) -> Arc<Vec<Contract>> {
        if let Some(kept) = self.insights.contracts.lock().unwrap().get(&(chain, address))
            && kept.until > Instant::now()
        {
            return kept.value.clone();
        }
        // An upgraded account runs the code of its delegate, and a proxy that of its implementation.
        let delegate = self.code(chain, address).await.ok().and_then(|code| delegate_of(&code));
        let place = delegate.unwrap_or(address);
        let mut places = vec![place];
        places.extend(self.implementation(chain, place).await.filter(|next| *next != place));
        let key = self.secrets.get(ETHERSCAN).unwrap_or_else(|| SHARED_KEY.into());
        let look = async |place: Address| {
            let url = format!("https://sourcify.dev/server/v2/contract/{chain}/{place}?fields=abi,devdoc,compilation");
            let first = async { sourcify(&Ask::get(&url).ok()?.limit(MAX_SOURCE).json().await.ok()?) };
            let first = first.await;
            if first.is_some() { first } else { self.insights.etherscan_contract(chain, &key, place).await }
        };
        let found = futures_util::future::join_all(places.into_iter().map(look)).await;
        let found = Arc::new(found.into_iter().flatten().collect::<Vec<_>>());
        let time = if found.is_empty() { KEEP_FAILED } else { KEEP };
        keep(&mut self.insights.contracts.lock().unwrap(), (chain, address), found.clone(), time);
        self.emit(Event::Changed);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 2_000_000_000;

    fn contract() -> Facts {
        Facts {
            created: Some(Ok(Some(NOW - 10 * WEEK))),
            verified: Some(Ok(Some("Router".into()))),
            usage: Some(Ok(Usage { transactions: 200, senders: 150, more: true })),
            ..Facts::default()
        }
    }

    #[test]
    fn only_a_label_with_a_low_risk_earns_trust() {
        assert_eq!(level(&contract(), false, NOW), Level::Unknown, "a verified name is the attacker's choice");
        let labelled = Facts { label: Some(Ok(Some("Uniswap".into()))), risk: Some(Ok(1)), ..contract() };
        assert_eq!(level(&labelled, false, NOW), Level::Trusted);
        assert_eq!(level(&labelled, true, NOW), Level::Caution, "it imitates an address the user knows");
        assert_eq!(level(&Facts { risk: Some(Ok(0)), ..labelled.clone() }, false, NOW), Level::Unknown, "no score");
        assert_eq!(level(&Facts { risk: Some(Ok(4)), ..labelled }, false, NOW), Level::Danger);
        let label = Some(Ok(Some("Fake_Phishing123".into())));
        assert_eq!(level(&Facts { label, risk: Some(Ok(1)), ..contract() }, false, NOW), Level::Danger);
    }

    #[test]
    fn new_hidden_or_unused_contracts_need_care() {
        for doubtful in [
            Facts { created: Some(Ok(Some(NOW - 100))), ..contract() },
            Facts { verified: Some(Ok(None)), ..contract() },
            Facts { usage: Some(Ok(Usage { transactions: 200, senders: 3, more: true })), ..contract() },
            Facts { usage: Some(Ok(Usage { transactions: 0, senders: 0, more: false })), ..Facts::default() },
            Facts { risk: Some(Ok(3)), ..contract() },
        ] {
            assert_eq!(level(&doubtful, false, NOW), Level::Caution, "{doubtful:?}");
        }
        let failed = Facts { verified: Some(Err(Gap::Failed)), usage: Some(Err(Gap::Failed)), ..contract() };
        assert_eq!(level(&failed, false, NOW), Level::Unknown, "no answer is no evidence");
    }

    #[test]
    fn names_from_outside_cannot_break_the_screen() {
        assert_eq!(clean_name("  Good\u{202e}\nName "), Some("Good Name".into()));
        assert_eq!(clean_name("\u{200b}"), None);
        assert_eq!(clean_name(&"x".repeat(500)).unwrap().len(), 64);
    }

    #[test]
    fn a_verified_contract_explains_before_the_common_list() {
        let data = [&Function::parse("deposit(uint256)").unwrap().selector()[..], &[0; 32]].concat();
        let (function, _, published) = explain(&[], &data).unwrap();
        assert_eq!((function.signature().as_str(), published), ("deposit(uint256)", false));
        let abi =
            json!([{ "type": "function", "name": "deposit", "inputs": [{ "name": "shares", "type": "uint256" }] }]);
        let contract = Contract { name: "Vault".into(), source: "Sourcify", functions: codec::functions(&abi) };
        let (function, values, published) = explain(&[contract], &data).unwrap();
        assert!(published);
        assert_eq!(arguments(&function.inputs, &values), [("shares".into(), "0".into())]);
        assert!(explain(&[], &[1, 2, 3, 4]).is_none());
    }
}
