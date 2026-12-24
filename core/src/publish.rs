//! Publishes the source code of a contract, so that everyone can read it: on Sourcify, which passes it on to other
//! explorers, and on Etherscan with the user's key. The source itself is never stored here.

use std::time::Duration;

use alloy_primitives::{Address, Bytes, hex, keccak256};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Wallet, now_ms,
    rpc::{RpcError, RpcResult},
    secrets::{ETHERSCAN, is_key},
    web::Ask,
};

/// The Electron app's place for these records, with the same shape.
const FIELD: &str = "contractVerificationJobs";
const MAX_JOBS: usize = 128;
/// Build files hold every contract of a project.
pub const MAX_FILE: u64 = 48 * 1024 * 1024;
const MAX_INPUT: usize = 16 * 1024 * 1024;
const ETHERSCAN_CHAINS: [u64; 10] = [1, 10, 100, 137, 8453, 42161, 84532, 747474, 11155111, 11155420];
const FORWARDED: [(&str, &str); 3] = [
    ("etherscan", "etherscan-forwarded"),
    ("blockscout", "blockscout-forwarded"),
    ("routescan", "routescan-forwarded"),
];

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

/// What a compiler read, and if the file has it, what it wrote.
pub struct Source {
    pub language: String,
    pub compiler: Option<String>,
    /// `path:Name` of each contract with code, when the file has the compiler's output.
    pub contracts: Vec<String>,
    pub files: usize,
    input: Value,
    output: Value,
}

#[derive(Clone, Debug, Default)]
pub struct Form {
    pub chain: u64,
    pub address: Address,
    pub contract: String,
    pub compiler: String,
    pub arguments: String,
    pub etherscan: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    address: String,
    chain_id: u64,
    runtime_code_hash: String,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Place {
    pub destination: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explorer_url: Option<String>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

impl Place {
    fn new(destination: &str, status: &str, remote_id: Option<String>) -> Self {
        Self { destination: destination.into(), status: status.into(), remote_id, explorer_url: None, rest: Map::new() }
    }

    fn is_open(&self) -> bool {
        self.status == "checking" && self.remote_id.is_some()
    }
}

/// One publication and where it stands.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    target: Target,
    language: String,
    compiler_version: String,
    pub contract_identifier: String,
    source_hash: String,
    submission_hash: String,
    status: String,
    pub destinations: Vec<Place>,
    pub created_at: u64,
    updated_at: u64,
}

impl Job {
    pub fn chain(&self) -> u64 {
        self.target.chain_id
    }

    pub fn address(&self) -> &str {
        &self.target.address
    }

    fn judge(&mut self) {
        let direct = |name: &str| self.destinations.iter().find(|place| place.destination == name);
        let status = direct("sourcify").map_or("unknown", |place| place.status.as_str());
        self.status = match status {
            "checking" => "publishing",
            "published" | "already-published" => "published",
            "rejected" => "rejected",
            _ => "unknown",
        }
        .into();
        self.updated_at = now_ms();
    }
}

fn is_compiler(version: &str) -> bool {
    let version = version.strip_prefix('v').unwrap_or(version);
    let mut numbers = version.splitn(3, '.');
    let number = |text: Option<&str>| text.is_some_and(|text| text.starts_with(|c: char| c.is_ascii_digit()));
    version.len() <= 96
        && version.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
        && (0..3).all(|_| number(numbers.next()))
}

impl Source {
    /// Reads the files of one build: Foundry or Hardhat build info, or the compiler's "standard JSON" input.
    /// Hardhat 3 writes two files, one with the input and one with the output.
    pub fn read(files: &[Vec<u8>]) -> RpcResult<Self> {
        let parse = |file: &Vec<u8>| {
            serde_json::from_slice::<Value>(file).ok().filter(Value::is_object).ok_or_else(|| failed("Not a JSON file"))
        };
        let mut parts = files.iter().map(parse).collect::<RpcResult<Vec<_>>>()?;
        if parts.len() == 2 && parts[0]["input"].is_null() {
            parts.swap(0, 1);
        }
        let (mut main, output) = match parts.as_mut_slice() {
            [main] => (main.take(), None),
            [main, second] if main["id"] == second["id"] && !main["id"].is_null() => {
                (main.take(), Some(second["output"].take()))
            }
            [_, _] => return Err(failed("These two files are not from the same build")),
            _ => return Err(failed("Choose one file, or both files of a Hardhat 3 build")),
        };
        let mut output = output.unwrap_or_else(|| main["output"].take());
        let compiler = ["solcLongVersion", "solcVersion", "compiler_version"]
            .iter()
            .find_map(|field| main[field].as_str())
            .filter(|version| is_compiler(version))
            .map(str::to_owned);
        let mut input = if main["input"].is_object() { main["input"].take() } else { main };

        let language = input["language"].as_str().filter(|name| ["Solidity", "Vyper"].contains(name));
        let language = language.ok_or_else(|| failed("This file has no Solidity or Vyper input"))?.to_owned();
        let sources = input["sources"].as_object_mut().filter(|sources| (1..=1024).contains(&sources.len()));
        let sources = sources.ok_or_else(|| failed("This file has no source code"))?;
        for (path, source) in sources.iter_mut() {
            let content = source["content"].as_str().map(str::to_owned);
            let content = content.ok_or_else(|| failed(format!("The file has no content for {path}")))?;
            // A Vyper archive states a checksum. One that differs means the file was changed.
            if source["sha256sum"].as_str().is_some_and(|sum| sum != hex::encode(Sha256::digest(&content))) {
                return Err(failed(format!("The checksum of {path} does not match its content")));
            }
            *source = json!({ "content": content });
        }
        let files = sources.len();
        // Only what a compiler reads goes out. Other fields may hold paths of the user's computer.
        let fields = input.as_object_mut().expect("it has a language");
        fields.retain(|name, _| ["language", "sources", "settings", "storage_layout_overrides"].contains(&&**name));
        fields.entry("settings").or_insert_with(|| json!({}));

        let mut contracts = Vec::new();
        if let Some(paths) = output["contracts"].as_object() {
            for (path, names) in paths {
                let has_code = |contract: &Value| {
                    let code = contract["evm"]["deployedBytecode"]["object"].as_str();
                    code.is_some_and(|code| !code.trim_start_matches("0x").is_empty())
                };
                let names = names.as_object().into_iter().flatten().filter(|(_, contract)| has_code(contract));
                contracts.extend(names.map(|(name, _)| format!("{path}:{name}")));
            }
        }
        if contracts.is_empty() {
            output = Value::Null;
        }
        Ok(Self { language, compiler, contracts, files, input, output })
    }

    /// Whether the code on chain is this contract. `None` when the file has no compiler output to compare with.
    fn is_code(&self, contract: &str, code: &[u8]) -> Option<bool> {
        let (path, name) = contract.rsplit_once(':')?;
        let deployed = self.output.get("contracts")?.get(path)?.get(name)?["evm"].get("deployedBytecode")?;
        let object = deployed["object"].as_str()?.trim_start_matches("0x").as_bytes();
        if object.len() != code.len() * 2 {
            return Some(false);
        }
        // Library addresses and immutable values are filled in later, so they may differ.
        let libraries = deployed["linkReferences"].as_object().into_iter().flatten();
        let libraries = libraries.flat_map(|(_, names)| names.as_object().into_iter().flatten());
        let immutables = deployed["immutableReferences"].as_object().into_iter().flatten();
        let mut open = vec![false; code.len()];
        for (_, places) in libraries.chain(immutables) {
            for place in places.as_array().into_iter().flatten() {
                let number = |field: &str| usize::try_from(place[field].as_u64()?).ok();
                let (start, length) = (number("start")?, number("length")?);
                open.get_mut(start..start.checked_add(length)?)?.fill(true);
            }
        }
        let same = |(index, byte): (usize, &u8)| {
            let digits = hex::encode([*byte]);
            open[index] || object[index * 2..index * 2 + 2].eq_ignore_ascii_case(digits.as_bytes())
        };
        Some(code.iter().enumerate().all(same))
    }
}

fn sha(value: &Value) -> String {
    hex::encode(Sha256::digest(value.to_string()))
}

/// A link another service sent. Only to the explorers it claims to be from.
fn explorer(url: &Value, name: &str) -> Option<String> {
    const ETHERSCAN: [&str; 8] = [
        "etherscan.io",
        "arbiscan.io",
        "basescan.org",
        "bscscan.com",
        "celoscan.io",
        "lineascan.build",
        "polygonscan.com",
        "scrollscan.com",
    ];
    let url = url::Url::parse(url.as_str()?).ok()?;
    let host = url.host_str()?;
    let is = |known: &str| host == known || host.strip_suffix(known).is_some_and(|rest| rest.ends_with('.'));
    let known = match name {
        "etherscan" => ETHERSCAN.iter().any(|known| is(known)),
        "blockscout" => is("blockscout.com"),
        _ => is("routescan.io"),
    };
    (known && url.scheme() == "https" && url.username().is_empty() && url.password().is_none()).then(|| url.into())
}

impl Wallet {
    pub fn publications(&self) -> Vec<Job> {
        let jobs = self.read(|main| main.rest.get(FIELD).cloned()).unwrap_or_default();
        let mut jobs: Vec<Job> =
            jobs.as_array().into_iter().flatten().filter_map(|job| serde_json::from_value(job.clone()).ok()).collect();
        jobs.sort_by_key(|job| std::cmp::Reverse(job.created_at));
        jobs
    }

    fn keep_job(&self, job: &Job) {
        let mut jobs = self.publications();
        jobs.retain(|known| known.id != job.id);
        jobs.insert(0, job.clone());
        jobs.truncate(MAX_JOBS);
        self.update(|main| main.rest.insert(FIELD.into(), json!(jobs)));
        self.emit(crate::wallet::Event::Changed);
    }

    /// Checks everything that can be checked here. Returns whether the code on chain was compared with the file.
    pub async fn check_source(&self, form: &Form, source: &Source) -> RpcResult<bool> {
        self.checked_code(form, source).await.map(|(_, compared)| compared)
    }

    async fn checked_code(&self, form: &Form, source: &Source) -> RpcResult<(Bytes, bool)> {
        let known = match form.contract.rsplit_once(':') {
            _ if !source.contracts.is_empty() => source.contracts.contains(&form.contract),
            Some((path, name)) => source.input["sources"].get(path).is_some() && !name.is_empty(),
            None => false,
        };
        if !known {
            return Err(failed("Name the contract as path:Name, for example src/Token.sol:Token"));
        }
        if !is_compiler(&form.compiler) {
            return Err(failed("Enter the full compiler version, for example 0.8.30+commit.73712a01"));
        }
        let code = self.code(form.chain, form.address).await?;
        if code.is_empty() {
            return Err(failed("There is no contract at this address on this network"));
        }
        match source.is_code(&form.contract, &code) {
            Some(false) => Err(failed("The contract at this address has other code than this file")),
            compared => Ok((code, compared.is_some())),
        }
    }

    /// Sends the source code out. Nobody can take it back afterwards.
    pub async fn publish_source(&self, form: &Form, source: &Source) -> RpcResult<()> {
        let (code, _) = self.checked_code(form, source).await?;
        let key = self.secrets.get(ETHERSCAN).filter(|key| is_key(key));
        let direct = match form.etherscan {
            true => Some(etherscan_fields(form, source, key.as_deref())?),
            false => None,
        };
        let compiler = form.compiler.trim_start_matches('v');
        let submission =
            json!({ "stdJsonInput": source.input, "compilerVersion": compiler, "contractIdentifier": form.contract });
        if submission.to_string().len() > MAX_INPUT {
            return Err(failed("The source code is too large"));
        }
        let now = now_ms();
        let mut job = Job {
            id: uuid::Uuid::new_v4().to_string(),
            target: Target {
                address: format!("{:?}", form.address).to_lowercase(),
                chain_id: form.chain,
                runtime_code_hash: keccak256(&code).to_string(),
                rest: Map::new(),
            },
            language: source.language.clone(),
            compiler_version: form.compiler.clone(),
            contract_identifier: form.contract.clone(),
            source_hash: sha(&source.input["sources"]),
            submission_hash: sha(&submission),
            status: "preparing".into(),
            destinations: vec![],
            created_at: now,
            updated_at: now,
        };
        // Stored first: the source is out even if the wallet closes before the answer.
        self.keep_job(&job);
        let (sourcify, etherscan) = tokio::join!(send_to_sourcify(&job, submission.to_string()), async {
            Some(send_to_etherscan(form.chain, direct?, key.as_deref()?).await)
        });
        job.destinations = std::iter::once(sourcify).chain(etherscan).collect();
        job.judge();
        self.keep_job(&job);
        Ok(())
    }

    /// Asks how the open publications went.
    pub async fn refresh_publications(&self) {
        let key = self.secrets.get(ETHERSCAN).filter(|key| is_key(key));
        for mut job in self.publications() {
            if !job.destinations.iter().any(Place::is_open) {
                continue;
            }
            let mut forwarded = vec![];
            for place in job.destinations.iter_mut().filter(|place| place.is_open()) {
                let id = place.remote_id.clone().unwrap_or_default();
                match place.destination.as_str() {
                    "sourcify" => forwarded = ask_sourcify(place, &id, &job.target).await,
                    "etherscan-direct" => {
                        if let Some(key) = &key {
                            ask_etherscan(place, &id, job.target.chain_id, key).await;
                        }
                    }
                    _ => {}
                }
            }
            job.destinations.retain(|place| !forwarded.iter().any(|new| new.destination == place.destination));
            job.destinations.extend(forwarded);
            job.judge();
            self.keep_job(&job);
        }
    }
}

async fn send_to_sourcify(job: &Job, body: String) -> Place {
    let url = format!("https://sourcify.dev/server/v2/verify/{}/{}", job.target.chain_id, job.target.address);
    let headers = [("content-type", "application/json"), ("accept", "application/json")];
    let Ok(ask) = Ask::get(&url) else { return Place::new("sourcify", "rejected", None) };
    let mut ask = ask.post(&headers, body);
    ask.timeout = Duration::from_secs(60);
    // Without an answer the source may still have arrived, so this must not say that nothing happened.
    let Ok((status, bytes)) = ask.bytes().await else { return Place::new("sourcify", "unknown", None) };
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let id = answer["verificationId"].as_str().filter(|id| uuid::Uuid::parse_str(id).is_ok());
    match status.as_u16() {
        202 if id.is_some() => Place::new("sourcify", "checking", id.map(str::to_owned)),
        409 if answer["customCode"] == "already_verified" => Place::new("sourcify", "already-published", None),
        200..300 => Place::new("sourcify", "unknown", None),
        429 | 500.. => Place::new("sourcify", "unavailable", None),
        _ => Place::new("sourcify", "rejected", None),
    }
}

async fn ask_sourcify(place: &mut Place, id: &str, target: &Target) -> Vec<Place> {
    let Ok(ask) = Ask::get(&format!("https://sourcify.dev/server/v2/verify/{id}")) else { return vec![] };
    let Ok(answer) = ask.json().await else { return vec![] };
    let contract = &answer["contract"];
    let ours = answer["verificationId"] == id
        && contract["chainId"].as_str() == Some(&*target.chain_id.to_string())
        && contract["address"].as_str().is_some_and(|address| address.eq_ignore_ascii_case(&target.address));
    if !ours || answer["isJobCompleted"] != true {
        return vec![];
    }
    if !matches!(contract["match"].as_str(), Some("match" | "exact_match")) {
        place.status = "rejected".into();
        return vec![];
    }
    place.status = "published".into();
    let forwarded = |(name, destination): &(&str, &str)| {
        let result = answer["externalVerifications"].get(name).filter(|result| result.is_object())?;
        let status = if result["error"].is_string() { "rejected" } else { "unknown" };
        let mut place = Place::new(destination, status, None);
        place.explorer_url = explorer(&result["explorerUrl"], name);
        Some(place)
    };
    FORWARDED.iter().filter_map(forwarded).collect()
}

fn etherscan_fields(form: &Form, source: &Source, key: Option<&str>) -> RpcResult<String> {
    if key.is_none() {
        return Err(failed("Add an Etherscan API key in Settings first"));
    }
    if !ETHERSCAN_CHAINS.contains(&form.chain) {
        return Err(failed("Etherscan does not cover this network"));
    }
    let arguments = form.arguments.trim();
    let arguments = arguments.strip_prefix("0x").unwrap_or(arguments);
    if hex::decode(arguments).is_err() {
        return Err(failed("The constructor arguments must have pairs of the digits 0-9 and a-f"));
    }
    let version = form.compiler.trim_start_matches('v');
    let settings = &source.input["settings"];
    let optimizer = &settings["optimizer"];
    let solidity = source.language == "Solidity";
    if solidity && !version.contains("+commit.") {
        return Err(failed("Etherscan needs the full compiler version, for example 0.8.30+commit.73712a01"));
    }
    let mut fields = url::form_urlencoded::Serializer::new(String::new());
    fields
        .append_pair("contractaddress", &form.address.to_string())
        .append_pair("sourceCode", &source.input.to_string())
        .append_pair("codeformat", if solidity { "solidity-standard-json-input" } else { "vyper-json" })
        .append_pair("contractname", &form.contract)
        .append_pair("compilerversion", &if solidity { format!("v{version}") } else { format!("vyper:{version}") })
        .append_pair("optimizationUsed", if optimizer["enabled"] == true { "1" } else { "0" })
        .append_pair("constructorArguments", arguments);
    if solidity {
        fields
            .append_pair("runs", &optimizer["runs"].as_u64().unwrap_or_default().to_string())
            .append_pair("evmVersion", settings["evmVersion"].as_str().unwrap_or("default"))
            .append_pair("licenseType", "1");
    }
    Ok(fields.finish())
}

/// The fixed part of a request about source code.
fn etherscan<'a>(chain: u64, action: &str, key: &str) -> Option<Ask<'a>> {
    let mut ask = Ask::get("https://api.etherscan.io/v2/api").ok()?;
    ask.url
        .query_pairs_mut()
        .append_pair("chainid", &chain.to_string())
        .append_pair("module", "contract")
        .append_pair("action", action)
        .append_pair("apikey", key);
    Some(ask)
}

async fn send_to_etherscan(chain: u64, fields: String, key: &str) -> Place {
    let place = |status: &str, id: Option<&str>| Place::new("etherscan-direct", status, id.map(str::to_owned));
    let Some(ask) = etherscan(chain, "verifysourcecode", key) else { return place("rejected", None) };
    let mut ask = ask.post(&[("content-type", "application/x-www-form-urlencoded")], fields);
    ask.timeout = Duration::from_secs(60);
    let Ok(answer) = ask.json().await else { return place("unknown", None) };
    let result = answer["result"].as_str().unwrap_or_default();
    let is_id = (8..=128).contains(&result.len()) && result.bytes().all(|b| b.is_ascii_alphanumeric());
    if answer["status"] == "1" && is_id {
        return place("checking", Some(result));
    }
    place(etherscan_status(result).unwrap_or("rejected"), None)
}

/// What a sentence from Etherscan means. `None` when it says no.
fn etherscan_status(result: &str) -> Option<&'static str> {
    let text = result.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
    if has(&["already verified"]) {
        Some("already-verified")
    } else if text.starts_with("pass") {
        Some("verified")
    } else if has(&["pending", "queue", "in progress"]) {
        Some("checking")
    } else if has(&["invalid api key"]) {
        Some("needs-api-key")
    } else if has(&["rate limit", "timeout", "try again", "unavailable", "busy"]) {
        Some("unavailable")
    } else {
        None
    }
}

async fn ask_etherscan(place: &mut Place, id: &str, chain: u64, key: &str) {
    let Some(mut ask) = etherscan(chain, "checkverifystatus", key) else { return };
    ask.url.query_pairs_mut().append_pair("guid", id);
    let Ok(answer) = ask.json().await else { return };
    let Some(result) = answer["result"].as_str() else { return };
    match etherscan_status(result) {
        // Not an answer about the source. Ask again later.
        Some("unavailable" | "needs-api-key") => {}
        status => place.status = status.unwrap_or("rejected").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(deployed: Value) -> Vec<u8> {
        json!({
            "id": "1", "solcVersion": "0.8.30", "solcLongVersion": "0.8.30+commit.73712a01",
            "input": { "language": "Solidity", "sources": { "src/A.sol": { "content": "contract A {}" } }, "secretPath": "/home/me" },
            "output": { "contracts": { "src/A.sol": {
                "A": { "evm": { "deployedBytecode": deployed } }, "I": { "evm": { "deployedBytecode": { "object": "" } } }
            } } }
        })
        .to_string()
        .into()
    }

    #[test]
    fn a_build_offers_contracts_with_code_and_leaks_nothing_else() {
        let source = Source::read(&[build(json!({ "object": "6001" }))]).unwrap();
        assert_eq!(source.contracts, ["src/A.sol:A"]);
        assert_eq!(source.compiler.as_deref(), Some("0.8.30+commit.73712a01"));
        assert!(!source.input.to_string().contains("/home/me"));
        assert!(Source::read(&[b"[]".to_vec()]).is_err());
    }

    #[test]
    fn only_immutable_values_and_libraries_may_differ_from_the_build() {
        let deployed = json!({
            "object": "60aa0000bb", "immutableReferences": { "7": [{ "start": 2, "length": 2 }] }
        });
        let source = Source::read(&[build(deployed)]).unwrap();
        let is_code = |code: [u8; 5]| source.is_code("src/A.sol:A", &code);
        assert_eq!(is_code([0x60, 0xaa, 1, 2, 0xbb]), Some(true));
        assert_eq!(is_code([0x60, 0xaa, 1, 2, 0xbc]), Some(false));
        assert_eq!(source.is_code("src/A.sol:A", &[0x60, 0xaa]), Some(false));
    }

    #[test]
    fn the_two_files_of_a_build_belong_together() {
        let input = json!({ "id": "x", "solcLongVersion": "0.8.30+commit.73712a01",
            "input": { "language": "Solidity", "sources": { "A.sol": { "content": "" } } } });
        let output = |id: &str| json!({ "id": id, "output": { "contracts": { "A.sol": { "A": { "evm": { "deployedBytecode": { "object": "00" } } } } } } });
        let files = |id: &str| [output(id).to_string().into_bytes(), input.to_string().into_bytes()];
        assert_eq!(Source::read(&files("x")).unwrap().contracts, ["A.sol:A"]);
        assert!(Source::read(&files("y")).is_err());
    }

    #[test]
    fn a_changed_vyper_archive_is_refused() {
        let archive = |sum: String| {
            json!({ "language": "Vyper", "compiler_version": "v0.4.3+commit.bff19ea2", "settings": {}, "integrity": "",
                "sources": { "a.vy": { "content": "x: uint256", "sha256sum": sum } } })
            .to_string()
            .into_bytes()
        };
        assert!(Source::read(&[archive(hex::encode(Sha256::digest("x: uint256")))]).is_ok());
        assert!(Source::read(&[archive("00".repeat(32))]).is_err());
    }

    #[test]
    fn a_link_leads_only_to_the_explorer_it_names() {
        let ok = |url: &str| explorer(&json!(url), "etherscan").is_some();
        assert!(ok("https://sepolia.etherscan.io/address/0x1"));
        assert!(!ok("https://etherscan.io.evil.example/"));
        assert!(!ok("https://notetherscan.io/"));
        assert!(!ok("http://etherscan.io/"));
    }
}
