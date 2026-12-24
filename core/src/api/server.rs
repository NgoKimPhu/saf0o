//! The local API on 127.0.0.1: WebSocket here, plain HTTP in `http.rs`. Only paired companions, paired local
//! programs, and pages whose browser-set Origin header is a real web origin, get past the first message.

use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{FutureExt, SinkExt, StreamExt, stream::FuturesUnordered};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, broadcast},
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request as Upgrade, Response},
        http::StatusCode,
        protocol::{CloseFrame, WebSocketConfig, frame::coding::CloseCode},
    },
};

use super::{
    extension_auth::{AuthError, Challenge, Extension},
    http::{self, Http},
    native_auth,
    peer_auth::ChannelRole,
};
use crate::{
    Wallet,
    origin::{self, Invoker},
    provider::Call,
    random,
    rpc::{MAX_REQUEST_BYTES, Request, RpcError, RpcResult, parse_chain_id, quantity, response},
    wallet::Event,
};

pub const PORT: u16 = 1248;
const MAX_CLIENTS: usize = 128;
const MAX_SUBSCRIPTIONS: usize = 256;
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const PROOF_TIMEOUT: Duration = Duration::from_secs(60);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// A client that does not read its messages for this long is disconnected.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub struct RateLimit {
    max: u32,
    window: Duration,
    count: u32,
    started: Instant,
}

impl RateLimit {
    pub fn new(max: u32, window: Duration) -> Self {
        Self { max, window, count: 0, started: Instant::now() }
    }

    pub fn allow(&mut self) -> bool {
        if self.started.elapsed() >= self.window {
            (self.started, self.count) = (Instant::now(), 0);
        }
        self.count += 1;
        self.count <= self.max
    }
}

/// How a client introduced itself in the HTTP upgrade.
pub enum Peer {
    Extension(Extension),
    Native,
    Web(String),
}

impl Peer {
    /// Who asks, when the connection itself says so.
    pub fn origin(&self, fingerprint: &str) -> (String, Invoker) {
        match self {
            Self::Extension(_) => (origin::EXTENSION.to_owned(), Invoker::Internal),
            Self::Native => (native_auth::NAME.to_owned(), native_auth::invoker(fingerprint)),
            Self::Web(origin) => (origin.clone(), Invoker::Direct),
        }
    }
}

/// A page on a rebound DNS name reaches this port with its own Host header.
pub fn is_local_host(host: &str, port: u16) -> bool {
    let host = host.to_ascii_lowercase();
    ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|name| host == *name || host.strip_prefix(name).is_some_and(|rest| rest == format!(":{port}")))
}

/// Decides whether an upgrade request may become a socket.
fn admit(upgrade: &Upgrade, port: u16) -> Result<Peer, &'static str> {
    let header = |name: &str| {
        let mut values = upgrade.headers().get_all(name).iter();
        match (values.next(), values.next()) {
            (Some(value), None) => value.to_str().ok(),
            _ => None,
        }
    };
    if !header("host").is_some_and(|host| is_local_host(host, port)) {
        return Err("host");
    }
    if upgrade.uri().path() != "/" {
        return Err("path");
    }
    let origin = header("origin").unwrap_or_default();
    if upgrade.uri().query() == Some("identity=saf0o-native&role=rpc&version=3") {
        // Browsers always name the page. A program that is not one has no reason to.
        return if upgrade.headers().contains_key("origin") { Err("origin") } else { Ok(Peer::Native) };
    }
    match upgrade.uri().query().unwrap_or_default() {
        "identity=frame-extension&role=control" => Extension::parse(origin, ChannelRole::Control),
        "identity=frame-extension&role=page" => Extension::parse(origin, ChannelRole::Page),
        query if url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key == "identity") => None,
        _ => return origin::canonical(origin).map(Peer::Web).ok_or("origin"),
    }
    .map(Peer::Extension)
    .ok_or("identity")
}

/// Serves until the listener fails. Port 0 picks a free port, for tests.
pub async fn listen(wallet: Arc<Wallet>, port: u16) -> io::Result<(SocketAddr, impl Future<Output = ()>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let address = listener.local_addr()?;
    let serve = async move {
        let clients = Arc::new(AtomicUsize::new(0));
        let challenges = Arc::new(Mutex::new(RateLimit::new(128, Duration::from_secs(60))));
        let http = Arc::new(Http::new(wallet.clone(), address.port()));
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    log::warn!("could not accept a connection: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let (wallet, clients, challenges, http) =
                (wallet.clone(), clients.clone(), challenges.clone(), http.clone());
            tokio::spawn(async move {
                if clients.fetch_add(1, Ordering::AcqRel) < MAX_CLIENTS {
                    match is_upgrade(&stream).await {
                        Some(true) => connection(wallet, stream, address.port(), &challenges).await,
                        Some(false) => http.connection(stream).await,
                        None => {}
                    }
                }
                clients.fetch_sub(1, Ordering::AcqRel);
            });
        }
    };
    Ok((address, serve))
}

/// Looks at the request without taking it from the stream. `None` when no request arrives.
async fn is_upgrade(stream: &TcpStream) -> Option<bool> {
    let mut head = vec![0; http::MAX_HEAD];
    let whole = async {
        loop {
            let size = stream.peek(&mut head).await.ok().filter(|size| *size > 0)?;
            let text = head[..size].to_ascii_lowercase();
            let end = text.windows(4).position(|end| end == b"\r\n\r\n");
            if end.is_some() || size == head.len() {
                let text = String::from_utf8_lossy(&text[..end.unwrap_or(size)]).into_owned();
                return Some(text.lines().any(|line| line.replace(' ', "") == "upgrade:websocket"));
            }
            // The rest of the head is still on its way, and `peek` returns at once until then.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(HELLO_TIMEOUT, whole).await.ok()?
}

type Socket = WebSocketStream<TcpStream>;

/// Why the wallet ends a connection. The companion shows some of these reasons.
struct Close(u16, &'static str);

const GONE: Close = Close(1000, "");

async fn connection(wallet: Arc<Wallet>, stream: TcpStream, port: u16, challenges: &Mutex<RateLimit>) {
    let mut peer = None;
    let config =
        WebSocketConfig::default().max_message_size(Some(MAX_REQUEST_BYTES)).max_frame_size(Some(MAX_REQUEST_BYTES));
    let check = |upgrade: &Upgrade, response: Response| match admit(upgrade, port) {
        Ok(admitted) => {
            peer = Some(admitted);
            Ok(response)
        }
        Err(reason) => {
            log::warn!("WebSocket upgrade refused: {reason}");
            let mut refusal = ErrorResponse::new(None);
            *refusal.status_mut() = StatusCode::UNAUTHORIZED;
            Err(refusal)
        }
    };
    let accepted = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config));
    let Ok(Ok(mut socket)) = timeout(HELLO_TIMEOUT, accepted).await else { return };
    let Some(peer) = peer else { return };

    let Close(code, reason) = match serve(&wallet, &mut socket, peer, challenges).await {
        Ok(never) => match never {},
        Err(close) => close,
    };
    let frame = CloseFrame { code: CloseCode::from(code), reason: reason.into() };
    let _ = timeout(HELLO_TIMEOUT, async {
        socket.close(Some(frame)).await?;
        while socket.next().await.is_some_and(|message| message.is_ok()) {}
        Ok::<_, tokio_tungstenite::tungstenite::Error>(())
    })
    .await;
}

async fn receive(socket: &mut Socket) -> Result<String, Close> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => return Ok(text.as_str().to_owned()),
            Some(Ok(Message::Binary(bytes))) => {
                return String::from_utf8(bytes.into()).map_err(|_| Close(1007, "Invalid text"));
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(GONE),
            Some(Ok(_)) => {}
        }
    }
}

async fn send(socket: &mut Socket, message: &Value) -> Result<(), Close> {
    match timeout(SEND_TIMEOUT, socket.send(Message::text(message.to_string()))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(GONE),
        Err(_) => Err(Close(1013, "Subscription delivery limit exceeded")),
    }
}

/// Runs the handshake and returns the companion's fingerprint.
async fn authenticate(
    wallet: &Wallet,
    socket: &mut Socket,
    extension: &Extension,
    challenges: &Mutex<RateLimit>,
) -> Result<String, Close> {
    let timed_out = |reason| move |_| Close(1008, reason);
    let hello = timeout(HELLO_TIMEOUT, receive(socket)).await.map_err(timed_out("Peer authentication timed out"))??;
    if !challenges.lock().await.allow() {
        return Err(Close(1013, "Extension authentication rate limit exceeded"));
    }
    let challenge = match Challenge::issue(wallet, extension, &hello) {
        Ok(challenge) => challenge,
        Err(error) => return Err(refuse(socket, error).await),
    };
    send(socket, &challenge.message).await?;
    let answer = timeout(PROOF_TIMEOUT, receive(socket))
        .await
        .map_err(timed_out("Extension authentication proof timed out"))??;
    // The user may be reading the pairing dialog now. Any message or a closed socket withdraws the question.
    let result = tokio::select! {
        result = timeout(CONSENT_TIMEOUT, challenge.finish(wallet, &answer)) => {
            result.map_err(timed_out("Extension authentication consent timed out"))?
        }
        early = receive(socket) => {
            early?;
            return Err(Close(1008, "Extension authentication already in progress"));
        }
    };
    match result {
        Ok((acknowledgement, fingerprint)) => {
            send(socket, &acknowledgement).await?;
            Ok(fingerprint)
        }
        Err(error) => Err(refuse(socket, error).await),
    }
}

/// The same for a local program. Returns its session and fingerprint.
async fn authenticate_native(wallet: &Wallet, socket: &mut Socket) -> Result<(String, String), Close> {
    let refused = |reason| Close(1008, reason);
    let message = |text: String, step: &str| {
        let mut value: Value = serde_json::from_str(&text).ok()?;
        let fields = value.as_object_mut()?;
        let ours = fields.remove("type")? == "saf0o-native-auth" && fields["version"] == 3 && fields["step"] == step;
        ours.then_some(value)
    };
    let send_step = |mut answer: Value| {
        answer["type"] = json!("saf0o-native-auth");
        answer["version"] = json!(3);
        answer
    };
    let hello =
        timeout(HELLO_TIMEOUT, receive(socket)).await.map_err(|_| refused("Native authentication timed out"))??;
    let mut hello = message(hello, "hello").ok_or(refused("Invalid native authentication message"))?;
    hello.as_object_mut().into_iter().for_each(|fields| fields.retain(|key, _| key != "version" && key != "step"));
    let challenge =
        native_auth::Challenge::issue(wallet, hello).ok_or(refused("Native authentication challenge rejected"))?;
    send(socket, &send_step(challenge.message.clone())).await?;
    let answer = timeout(PROOF_TIMEOUT, receive(socket))
        .await
        .map_err(|_| refused("Native authentication proof timed out"))??;
    let answer = message(answer, "prove").ok_or(refused("Invalid native authentication message"))?;
    let done = tokio::select! {
        result = timeout(CONSENT_TIMEOUT, challenge.finish(wallet, answer)) => result.ok().flatten(),
        early = receive(socket) => {
            early?;
            return Err(refused("Native authentication already in progress"));
        }
    }
    .ok_or(refused("Native authentication failed"))?;
    send(socket, &send_step(done.message)).await?;
    Ok((done.session, done.fingerprint))
}

/// Takes the request out of its signed envelope.
fn open_envelope(wallet: &Wallet, session: &str, text: &str) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Envelope {
        r#type: String,
        version: u64,
        proof: Value,
        payload_base64: String,
    }
    let envelope: Envelope = serde_json::from_str(text).ok()?;
    let body = URL_SAFE_NO_PAD.decode(envelope.payload_base64).ok()?;
    let (signed, _) = wallet.check_native_request(envelope.proof, "/native/v3/ws", &body)?;
    (envelope.r#type == "saf0o-native-rpc" && envelope.version == 3 && signed == session)
        .then(|| String::from_utf8(body).ok())?
}

async fn refuse(socket: &mut Socket, error: AuthError) -> Close {
    match send(socket, &error.to_json()).await {
        Ok(()) => Close(1008, error.code),
        Err(close) => close,
    }
}

/// Where a subscription's messages come from.
#[derive(Clone, Copy, PartialEq)]
enum Topic {
    Accounts,
    Assets,
    Chain,
    Chains,
    Network,
}

impl Topic {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "accountsChanged" => Self::Accounts,
            "assetsChanged" => Self::Assets,
            "chainChanged" => Self::Chain,
            "chainsChanged" => Self::Chains,
            "networkChanged" => Self::Network,
            _ => return None,
        })
    }
}

enum Source {
    Wallet(Topic),
    Node { chain: u64, id: String },
}

pub struct Subscription {
    origin_id: String,
    /// The chain named when subscribing. Unsubscribing must name the same one.
    chain: u64,
    source: Source,
}

/// Outcome of one request: what to send, and a subscription to register first.
pub struct Outcome {
    id: Value,
    result: RpcResult,
    pub subscribed: Option<Subscription>,
}

/// What one client may do and what it subscribed to.
pub struct Session {
    wallet: Arc<Wallet>,
    peer: Peer,
    pub fingerprint: String,
    pub subscriptions: HashMap<String, Subscription>,
}

impl Drop for Session {
    fn drop(&mut self) {
        for (_, subscription) in self.subscriptions.drain() {
            unsubscribe_node(&self.wallet, subscription);
        }
    }
}

enum Never {}

async fn serve(
    wallet: &Arc<Wallet>,
    socket: &mut Socket,
    peer: Peer,
    challenges: &Mutex<RateLimit>,
) -> Result<Never, Close> {
    // Subscribed before the handshake ends, so a revocation in between is not missed.
    let mut events = wallet.events();
    let mut signed = String::new();
    let fingerprint = match &peer {
        Peer::Extension(extension) => authenticate(wallet, socket, extension, challenges).await?,
        Peer::Native => {
            let fingerprint;
            (signed, fingerprint) = authenticate_native(wallet, socket).await?;
            fingerprint
        }
        Peer::Web(_) => String::new(),
    };
    let native = matches!(peer, Peer::Native);
    let expiry = tokio::time::sleep(native_auth::SESSION_TTL);
    tokio::pin!(expiry);
    let mut session = Session::new(wallet.clone(), peer, fingerprint);
    let mut limit = RateLimit::new(300, Duration::from_secs(10));
    // Dropping this set when the client leaves cancels its open requests.
    let mut running: FuturesUnordered<Running> = FuturesUnordered::new();

    // Dropping the session on return ends its node subscriptions.
    Err(loop {
        tokio::select! {
            () = &mut expiry, if native => break Close(1008, "Native authentication session expired"),
            text = receive(socket) => {
                let text = match text {
                    Ok(text) => text,
                    Err(close) => break close,
                };
                if !limit.allow() {
                    break Close(1013, "Request rate limit exceeded");
                }
                let text = if native {
                    match open_envelope(wallet, &signed, &text) {
                        Some(text) => text,
                        None => break Close(1008, "Invalid signed native request"),
                    }
                } else {
                    text
                };
                let reply = match session.accept_text(&text) {
                    // Run up to the first wait right away, so quick requests are answered in order.
                    Ok(mut future) => match (&mut future).now_or_never() {
                        Some(outcome) => session.complete(outcome),
                        None => {
                            running.push(future);
                            continue;
                        }
                    },
                    Err(Some(reply)) => reply,
                    Err(None) => continue,
                };
                if let Err(close) = send(socket, &reply).await {
                    break close;
                }
            }
            Some(outcome) = running.next() => {
                let reply = session.complete(outcome);
                if let Err(close) = send(socket, &reply).await {
                    break close;
                }
            }
            event = events.recv() => {
                let event = match event {
                    Ok(event) => event,
                    Err(broadcast::error::RecvError::Lagged(_)) => break Close(1013, "Subscription delivery limit exceeded"),
                    Err(broadcast::error::RecvError::Closed) => break GONE,
                };
                match &event {
                    Event::PeerRevoked(revoked) if *revoked == session.fingerprint => {
                        let reason = if native { "Native credential revoked" } else { "Extension credential revoked" };
                        break Close(1008, reason);
                    }
                    _ => {}
                }
                let mut failed = None;
                for message in session.messages(&event) {
                    if let Err(close) = send(socket, &message).await {
                        failed = Some(close);
                        break;
                    }
                }
                if let Some(close) = failed {
                    break close;
                }
            }
        }
    })
}

pub fn unsubscribe_node(wallet: &Arc<Wallet>, subscription: Subscription) {
    if let Source::Node { chain, id } = subscription.source {
        let wallet = wallet.clone();
        tokio::spawn(async move { wallet.chains.request(chain, "eth_unsubscribe", json!([id])).await });
    }
}

pub type Running = Pin<Box<dyn Future<Output = Outcome> + Send>>;

impl Session {
    pub fn new(wallet: Arc<Wallet>, peer: Peer, fingerprint: String) -> Self {
        Self { wallet, peer, fingerprint, subscriptions: HashMap::new() }
    }

    /// Checks one message and starts it. `Err(Some)` is an immediate answer, `Err(None)` needs none.
    fn accept_text(&mut self, text: &str) -> Result<Running, Option<Value>> {
        self.accept(Request::parse(text).map_err(|(id, error)| Some(response(&id, Err(error))))?)
    }

    pub fn accept(&mut self, mut request: Request) -> Result<Running, Option<Value>> {
        let id = request.id.clone();
        let reply = |result: RpcResult| Some(response(&id, result));
        let invalid = |message: &str| reply(Err(RpcError::new(-32600, message)));

        let page = request.extra.remove("__frameOrigin");
        let probe = request.extra.remove("__extensionConnecting");
        let (name, invoker, control) = match (&self.peer, page) {
            (Peer::Web(_) | Peer::Native, None) if probe.is_none() => {
                let (name, invoker) = self.peer.origin(&self.fingerprint);
                (name, invoker, false)
            }
            (Peer::Web(_) | Peer::Native, _) => return Err(invalid("Extension metadata is not allowed")),
            (Peer::Extension(extension), page) => match (extension.role, page) {
                (ChannelRole::Control, None) => (origin::EXTENSION.to_owned(), Invoker::Internal, true),
                (ChannelRole::Control, Some(_)) => {
                    return Err(invalid("Companion page origin is not allowed on the control channel"));
                }
                (ChannelRole::Page, None) => {
                    return Err(invalid("Companion page origin is required on the page channel"));
                }
                (ChannelRole::Page, Some(Value::String(page))) if origin::is_page_origin(&page) => {
                    (page, Invoker::Companion { source_id: self.fingerprint.clone() }, false)
                }
                (ChannelRole::Page | ChannelRole::Rpc, _) => return Err(invalid("Invalid companion page origin")),
            },
        };
        let probe = match probe {
            None => false,
            Some(Value::Bool(true)) if matches!(request.method.as_str(), "eth_chainId" | "net_version") => true,
            Some(_) => return Err(invalid("Invalid companion connection request")),
        };
        let named = match request.chain_id.as_ref().map(|value| (value, parse_chain_id(value))) {
            None => None,
            Some((_, Ok(chain))) => Some(chain),
            Some((value, Err(_))) => {
                let shown = value.as_str().map_or_else(|| value.to_string(), String::from);
                let message = format!("Invalid chain id ({shown}), chain id must be a canonical hex quantity");
                return Err(reply(Err(RpcError::new(-32602, message))));
            }
        };

        let (origin_id, current) = self.wallet.touch_origin(&name, &invoker, probe);
        let chain = named.unwrap_or(current);
        if control {
            match request.method.as_str() {
                "frame_summon" => {
                    self.wallet.emit(Event::Summon);
                    return Err(None);
                }
                "eth_chainId" => return Err(reply(Ok(json!(quantity(chain))))),
                "net_version" => return Err(reply(Ok(json!(chain.to_string())))),
                _ => {}
            }
        }

        match request.method.as_str() {
            "eth_unsubscribe" => {
                let owned = request.param(0).and_then(Value::as_str).and_then(|key| {
                    (self.subscriptions.get(key)?.chain == chain).then(|| self.subscriptions.remove(key))?
                });
                let found = owned.is_some();
                if let Some(subscription) = owned {
                    unsubscribe_node(&self.wallet, subscription);
                }
                Err(reply(Ok(json!(found))))
            }
            "eth_subscribe" => {
                if let Some(topic) = request.param(0).and_then(Value::as_str).and_then(Topic::parse) {
                    let subscribed = Subscription { origin_id, chain, source: Source::Wallet(topic) };
                    return Ok(Box::pin(std::future::ready(Outcome {
                        id,
                        result: Ok(Value::Null),
                        subscribed: Some(subscribed),
                    })));
                }
                let wallet = self.wallet.clone();
                Ok(Box::pin(async move {
                    let result = wallet.call(Call { request, origin_id: &origin_id, chain }).await;
                    let node = result.as_ref().ok().and_then(Value::as_str).filter(|id| (1..=256).contains(&id.len()));
                    let subscribed = node.map(|id| Subscription {
                        origin_id: origin_id.clone(),
                        chain,
                        source: Source::Node { chain, id: id.into() },
                    });
                    let result = match (&subscribed, result) {
                        (None, Ok(_)) => Err(RpcError::new(-32603, "Invalid subscription response")),
                        (_, result) => result,
                    };
                    Outcome { id, result, subscribed }
                }))
            }
            _ => {
                let wallet = self.wallet.clone();
                Ok(Box::pin(async move {
                    let result = wallet.call(Call { request, origin_id: &origin_id, chain }).await;
                    Outcome { id, result, subscribed: None }
                }))
            }
        }
    }

    pub fn complete(&mut self, outcome: Outcome) -> Value {
        let Outcome { id, result, subscribed } = outcome;
        let Some(subscription) = subscribed else { return response(&id, result) };
        if self.subscriptions.len() >= MAX_SUBSCRIPTIONS {
            unsubscribe_node(&self.wallet, subscription);
            return response(&id, Err(RpcError::new(-32005, "Subscription client limit exceeded")));
        }
        let key = crate::hex(&random::<16>());
        self.subscriptions.insert(key.clone(), subscription);
        response(&id, Ok(json!(key)))
    }

    /// What an event means for this client. Permissions are checked now, not when it subscribed.
    pub fn messages(&self, event: &Event) -> Vec<Value> {
        let wallet = &self.wallet;
        let mut messages = Vec::new();
        for (key, subscription) in &self.subscriptions {
            let origin = &subscription.origin_id;
            let result = match (&subscription.source, event) {
                (Source::Wallet(Topic::Accounts), Event::Accounts(only))
                    if only.as_ref().is_none_or(|only| only.contains(origin)) =>
                {
                    json!(wallet.visible_accounts(origin, "eth_accounts"))
                }
                (Source::Wallet(Topic::Chain), Event::OriginChain { origin_id, chain }) if origin_id == origin => {
                    json!(quantity(*chain))
                }
                (Source::Wallet(Topic::Network), Event::OriginChain { origin_id, chain }) if origin_id == origin => {
                    json!(chain)
                }
                (Source::Wallet(Topic::Chains), Event::Chains)
                    if *origin == Invoker::Internal.origin_id(origin::EXTENSION)
                        || wallet.allows(origin, "eth_accounts", None) =>
                {
                    wallet.active_chains()
                }
                (Source::Node { chain, id }, Event::Node { chain: from, subscription, result })
                    if chain == from && id == subscription =>
                {
                    result.clone()
                }
                _ => continue,
            };
            messages.push(json!({
                "jsonrpc": "2.0", "method": "eth_subscription", "params": { "subscription": key, "result": result }
            }));
        }
        messages
    }
}
