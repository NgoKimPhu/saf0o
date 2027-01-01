//! Connections to chain nodes: one task per enabled chain, trying its endpoints in order.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use alloy_primitives::B256;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    task::AbortHandle,
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    Wallet,
    gas::{Predictor, parse_quantity},
    rpc::{RpcError, RpcResult, quantity},
    state::{Chain, Endpoint},
    wallet::Event,
    web,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// Failed polls in a row before the next endpoint gets its turn.
const MAX_FAILED_POLLS: u32 = 2;

fn publicnode(chain: u64) -> Option<&'static str> {
    Some(match chain {
        1 => "https://ethereum-rpc.publicnode.com",
        10 => "https://optimism-rpc.publicnode.com",
        137 => "https://polygon-bor-rpc.publicnode.com",
        8453 => "https://base-rpc.publicnode.com",
        42161 => "https://arbitrum-one-rpc.publicnode.com",
        84532 => "https://base-sepolia-rpc.publicnode.com",
        11155111 => "https://ethereum-sepolia-rpc.publicnode.com",
        11155420 => "https://optimism-sepolia-rpc.publicnode.com",
        _ => return None,
    })
}

fn targets(chain: u64, endpoint: &Endpoint) -> Vec<String> {
    match endpoint.current.as_str() {
        "custom" => vec![endpoint.custom.clone()],
        "local" => vec!["ws://127.0.0.1:8546".into(), "http://127.0.0.1:8545".into()],
        _ => publicnode(chain).map(String::from).into_iter().collect(),
    }
}

/// A connected node. Cloning is cheap; the socket closes when the last clone is dropped.
#[derive(Clone)]
enum Node {
    Http { client: reqwest::Client, url: Arc<str> },
    Socket(mpsc::Sender<Call>),
}

struct Call {
    method: String,
    params: Value,
    reply: oneshot::Sender<RpcResult>,
}

struct Connection {
    /// The configuration this task was started for. A change restarts it.
    targets: Vec<(String, String)>,
    task: AbortHandle,
    node: Option<Node>,
    /// Id of the endpoint in use, or being tried.
    endpoint: String,
}

#[derive(Default)]
pub struct Chains(Mutex<HashMap<u64, Connection>>, pub(crate) Mutex<HashMap<u64, Predictor>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Off,
    Standby,
    Connecting,
    Connected,
}

impl Chains {
    pub fn is_connected(&self, chain: u64) -> bool {
        self.0.lock().unwrap().get(&chain).is_some_and(|connection| connection.node.is_some())
    }

    pub fn is_enabled(&self, chain: u64) -> bool {
        self.0.lock().unwrap().contains_key(&chain)
    }

    pub fn endpoint_status(&self, chain: u64, endpoint: &str) -> Status {
        match self.0.lock().unwrap().get(&chain) {
            None => Status::Off,
            Some(connection) if connection.endpoint != endpoint => Status::Standby,
            Some(connection) if connection.node.is_some() => Status::Connected,
            Some(_) => Status::Connecting,
        }
    }

    pub async fn request(&self, chain: u64, method: &str, params: Value) -> RpcResult {
        let offline = || RpcError::new(4901, format!("Saf0o is not connected to chain {chain}"));
        let node = self.0.lock().unwrap().get(&chain).and_then(|connection| connection.node.clone());
        node.ok_or_else(offline)?.request(method, params).await
    }

    /// The receipt of a transaction, or null. Some nodes refuse it, such as rpc.mevblocker.io/fast with HTTP 404. Then the
    /// receipts of the whole block may have it, and after that publicnode. The caller checks the hash.
    pub(crate) async fn receipt(&self, chain: u64, hash: B256) -> RpcResult {
        let refusal = match self.request(chain, "eth_getTransactionReceipt", json!([hash])).await {
            Err(refusal) => refusal,
            known => return known,
        };
        let own = self.receipt_in_block(chain, hash).await;
        if own.as_ref().is_ok_and(|receipt| !receipt.is_null()) {
            return own;
        }
        match self.public_receipt(chain, hash).await {
            Some(answer) => answer,
            None => own.map_err(|_| refusal),
        }
    }

    /// publicnode without a key refuses single receipts on Arbitrum and Optimism as an "archive request", but gives those of
    /// the whole block.
    async fn receipt_in_block(&self, chain: u64, hash: B256) -> RpcResult {
        let transaction = self.request(chain, "eth_getTransactionByHash", json!([hash])).await?;
        if transaction["blockHash"].is_null() {
            return Ok(Value::Null);
        }
        let mut receipts = self.request(chain, "eth_getBlockReceipts", json!([transaction["blockHash"]])).await?;
        let same = |receipt: &&mut Value| receipt["transactionHash"] == json!(hash);
        receipts
            .as_array_mut()
            .and_then(|all| all.iter_mut().find(same))
            .map(Value::take)
            .ok_or_else(|| RpcError::new(-32603, "No receipt"))
    }

    /// The receipt from publicnode, or null once it is as far as the user's node. Before that a missing receipt means
    /// nothing, and the transaction would look replaced.
    async fn public_receipt(&self, chain: u64, hash: B256) -> Option<RpcResult> {
        let url = publicnode(chain)?;
        let node = self.0.lock().unwrap().get(&chain).and_then(|connection| connection.node.clone())?;
        if matches!(&node, Node::Http { url: own, .. } if **own == *url) {
            return None;
        }
        let head = parse_quantity(&node.request("eth_blockNumber", json!([])).await.ok()?)?;
        #[cfg(debug_assertions)]
        let url = &*web::redirected(url.parse().ok()?).to_string();
        let public = Node::Http { client: web::client(CONNECT_TIMEOUT)?, url: url.into() };
        for _ in 0..5 {
            let reached = parse_quantity(&public.request("eth_blockNumber", json!([])).await.ok()?)? >= head;
            let receipt = public.request("eth_getTransactionReceipt", json!([hash])).await.ok()?;
            if reached || !receipt.is_null() {
                return Some(Ok(receipt));
            }
            sleep(Duration::from_secs(1)).await;
        }
        Some(Err(RpcError::new(-32603, "The network is behind")))
    }
}

impl Wallet {
    /// Makes the running connections match the enabled networks.
    pub(crate) fn sync_chains(self: &Arc<Self>) {
        let configured = |chain: &Chain| {
            let enabled = chain.connection.endpoints.iter().filter(|endpoint| endpoint.on);
            let targets = enabled.flat_map(|endpoint| {
                targets(chain.id, endpoint).into_iter().map(|target| (endpoint.id.clone(), target))
            });
            (chain.id, targets.collect::<Vec<_>>())
        };
        let mut wanted: HashMap<u64, _> = self.read(|main| main.enabled_chains().into_iter().map(configured).collect());
        let mut connections = self.chains.0.lock().unwrap();
        connections.retain(|id, connection| {
            let keep = wanted.get(id) == Some(&connection.targets);
            if keep {
                wanted.remove(id);
            } else {
                connection.task.abort();
            }
            keep
        });
        for (id, targets) in wanted {
            let task = tokio::spawn(maintain(Arc::downgrade(self), id, targets.clone())).abort_handle();
            let endpoint = targets.first().map(|(id, _)| id.clone()).unwrap_or_default();
            connections.insert(id, Connection { targets, task, node: None, endpoint });
        }
    }

    /// Reconnects everything, for example after the computer woke up: sockets from before are dead.
    pub fn reconnect_chains(self: &Arc<Self>) {
        for (_, connection) in self.chains.0.lock().unwrap().drain() {
            connection.task.abort();
        }
        self.sync_chains();
        self.emit(Event::Chains);
    }

    fn set_node(&self, chain: u64, endpoint: &str, node: Option<Node>) {
        let mut connections = self.chains.0.lock().unwrap();
        let Some(connection) = connections.get_mut(&chain) else { return };
        let changed = connection.node.is_some() != node.is_some();
        connection.endpoint = endpoint.into();
        connection.node = node;
        drop(connections);
        self.emit(if changed { Event::Chains } else { Event::Changed });
    }
}

/// Runs one chain until its configuration changes. An endpoint that fails or serves another chain gives way
/// to the next one; after the last, it starts over.
async fn maintain(wallet: Weak<Wallet>, chain: u64, targets: Vec<(String, String)>) {
    let mut last_block = Value::Null;
    loop {
        for (endpoint, target) in &targets {
            let Some(strong) = wallet.upgrade() else { return };
            strong.set_node(chain, endpoint, None);
            drop(strong);
            let Ok(Ok(node)) = timeout(CONNECT_TIMEOUT, connect(&wallet, chain, target)).await else {
                log::info!("endpoint {endpoint} of chain {chain} is not usable");
                continue;
            };
            let Some(strong) = wallet.upgrade() else { return };
            strong.set_node(chain, endpoint, Some(node.clone()));
            drop(strong);
            follow(&wallet, chain, node, &mut last_block).await;
            log::info!("lost endpoint {endpoint} of chain {chain}");
        }
        let Some(strong) = wallet.upgrade() else { return };
        strong.set_node(chain, targets.first().map_or("", |(id, _)| id), None);
        drop(strong);
        sleep(RETRY).await;
    }
}

async fn connect(wallet: &Weak<Wallet>, chain: u64, target: &str) -> RpcResult<Node> {
    let failed = |error: &dyn std::fmt::Display| {
        // Provider URLs carry API keys, so the error text must not reach the log.
        let _ = error;
        RpcError::new(4900, "could not connect")
    };
    let node = if target.starts_with("ws://") || target.starts_with("wss://") {
        let (socket, _) = tokio_tungstenite::connect_async(target).await.map_err(|error| failed(&error))?;
        let (sender, receiver) = mpsc::channel(256);
        tokio::spawn(run_socket(wallet.clone(), chain, socket, receiver));
        Node::Socket(sender)
    } else {
        let client = web::client(REQUEST_TIMEOUT).ok_or_else(|| failed(&""))?;
        Node::Http { client, url: target.into() }
    };
    let id = node.request("eth_chainId", json!([])).await?;
    let id = id.as_str().and_then(|id| u64::from_str_radix(id.trim_start_matches("0x"), 16).ok());
    if id == Some(chain) { Ok(node) } else { Err(RpcError::new(4901, "chain mismatch")) }
}

/// Watches for new blocks until the node stops answering.
async fn follow(wallet: &Weak<Wallet>, chain: u64, node: Node, last_block: &mut Value) {
    let mut ticks = interval(POLL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut failures = 0;
    loop {
        ticks.tick().await;
        match node.request("eth_blockNumber", json!([])).await {
            Ok(block) => {
                failures = 0;
                if block != *last_block {
                    *last_block = block;
                    let Some(wallet) = wallet.upgrade() else { return };
                    wallet.emit(Event::Block { chain });
                }
            }
            Err(_) => {
                failures += 1;
                if failures >= MAX_FAILED_POLLS || matches!(&node, Node::Socket(sender) if sender.is_closed()) {
                    return;
                }
            }
        }
    }
}

impl Node {
    async fn request(&self, method: &str, params: Value) -> RpcResult {
        let lost = || RpcError::new(4900, "The network connection was lost");
        match self {
            Self::Http { client, url } => {
                let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
                let mut response = client.post(&**url).json(&body).send().await.map_err(|_| lost())?;
                let mut text = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|_| lost())? {
                    if text.len() + chunk.len() > MAX_RESPONSE_BYTES {
                        return Err(RpcError::new(-32603, "The network response is too large"));
                    }
                    text.extend_from_slice(&chunk);
                }
                let invalid = |_| RpcError::new(-32603, format!("The network answered HTTP {}", response.status()));
                parse_reply(serde_json::from_slice(&text).map_err(invalid)?)
            }
            Self::Socket(sender) => {
                let (reply, receiver) = oneshot::channel();
                let call = Call { method: method.into(), params, reply };
                sender.send(call).await.map_err(|_| lost())?;
                timeout(REQUEST_TIMEOUT, receiver).await.map_err(|_| lost())?.map_err(|_| lost())?
            }
        }
    }
}

fn parse_reply(mut reply: Value) -> RpcResult {
    if let Some(error) = reply.get("error").filter(|error| !error.is_null()) {
        return Err(RpcError {
            code: error["code"].as_i64().unwrap_or(-32603),
            message: error["message"].as_str().unwrap_or("Internal error").into(),
            data: error.get("data").cloned(),
        });
    }
    match reply.get_mut("result") {
        Some(result) => Ok(result.take()),
        None => Err(RpcError::new(-32603, "Invalid network response")),
    }
}

/// Owns one node socket: matches replies to calls and publishes subscription messages.
async fn run_socket<S>(
    wallet: Weak<Wallet>,
    chain: u64,
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    mut calls: mpsc::Receiver<Call>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut pending: HashMap<u64, (Instant, oneshot::Sender<RpcResult>)> = HashMap::new();
    let mut next = 0;
    loop {
        tokio::select! {
            call = calls.recv() => {
                let Some(Call { method, params, reply }) = call else { break };
                next += 1;
                let body = json!({ "jsonrpc": "2.0", "id": next, "method": method, "params": params });
                if socket.send(Message::text(body.to_string())).await.is_err() {
                    break;
                }
                pending.retain(|_, (sent, _)| sent.elapsed() < REQUEST_TIMEOUT);
                pending.insert(next, (Instant::now(), reply));
            }
            message = socket.next() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                };
                let Ok(mut body) = serde_json::from_str::<Value>(&text) else { continue };
                if body["method"] == "eth_subscription" {
                    let Some(wallet) = wallet.upgrade() else { break };
                    let result = body["params"]["result"].take();
                    let subscription = body["params"]["subscription"].as_str().unwrap_or_default().to_owned();
                    wallet.emit(Event::Node { chain, subscription, result });
                } else if let Some((_, reply)) = body["id"].as_u64().and_then(|id| pending.remove(&id)) {
                    let _ = reply.send(parse_reply(body));
                }
            }
        }
    }
}

/// Encrypted, or on this computer.
pub fn is_node_address(url: &str) -> bool {
    let secure = |url: &url::Url| {
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        matches!(url.scheme(), "https" | "wss") || (local && matches!(url.scheme(), "http" | "ws"))
    };
    url::Url::parse(url).is_ok_and(|url| secure(&url))
}

/// Finds an RPC URL that really serves `expected`. Used before a network an app suggested is added.
pub async fn verify_rpc(urls: &[String], expected: u64) -> Result<String, &'static str> {
    let mut wrong_chain = false;
    for url in urls {
        let Some(client) = web::client(RETRY) else { continue };
        let node = Node::Http { client, url: url.as_str().into() };
        match node.request("eth_chainId", json!([])).await {
            Ok(id) if id == quantity(expected) => return Ok(url.clone()),
            Ok(_) => wrong_chain = true,
            Err(_) => {}
        }
    }
    Err(if wrong_chain {
        "RPC endpoint reports a different chain ID"
    } else {
        "Could not verify the chain ID with the supplied RPC endpoints"
    })
}
