//! The local API over plain HTTP: one JSON-RPC request for each POST. Subscriptions are collected here and
//! fetched with `eth_pollSubscriptions`.

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{Notify, broadcast::error::RecvError},
    time::{Instant, timeout},
};

use super::{
    peer_auth,
    server::{Peer, RateLimit, Session, is_local_host, unsubscribe_node},
};
use crate::{
    Wallet, origin,
    rpc::{MAX_REQUEST_BYTES, Request, RpcError, response},
    wallet::Event,
};

pub const MAX_HEAD: usize = 32 * 1024;
const MAX_AUTH_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const WINDOW: Duration = Duration::from_secs(10);
const MAX_POLLS: usize = 256;
const MAX_EVENTS: usize = 256;
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
const POLL_WAIT: Duration = Duration::from_secs(15);
const POLL_IDLE: Duration = Duration::from_secs(20);

/// One client's subscriptions and the events it has not fetched.
struct Poll {
    session: Session,
    events: Vec<String>,
    bytes: usize,
    overflowed: bool,
    /// Whether a request waits for events now. Only one may.
    waiting: bool,
    seen: Instant,
    changed: Arc<Notify>,
}

impl Poll {
    fn push(&mut self, event: String) {
        self.bytes += event.len();
        self.events.push(event);
        if self.events.len() > MAX_EVENTS || self.bytes > MAX_EVENT_BYTES {
            self.overflowed = true;
            self.events.clear();
        }
        self.changed.notify_one();
    }
}

/// Origin id and the client's own name for itself.
type PollKey = (String, String);

pub struct Http {
    wallet: Arc<Wallet>,
    port: u16,
    limit: Mutex<RateLimit>,
    polls: Mutex<HashMap<PollKey, Poll>>,
}

struct Head {
    method: String,
    path: String,
    /// Names in lower case.
    headers: Vec<(String, String)>,
}

impl Head {
    /// The value of a header that must appear once at most.
    fn get(&self, name: &str) -> Option<&str> {
        let mut found = self.headers.iter().filter(|(key, _)| key == name);
        found.next().filter(|_| found.next().is_none()).map(|(_, value)| value.as_str())
    }

    fn has(&self, name: &str) -> bool {
        self.headers.iter().any(|(key, _)| key == name)
    }
}

struct Reply {
    status: u16,
    body: Option<Value>,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply { status, body: Some(body) }
}

fn refuse(status: u16, code: i64, message: &str) -> Reply {
    reply(status, response(&Value::Null, Err(RpcError::new(code, message))))
}

/// Clears `waiting` also when the client leaves while it waits.
struct Waiting<'a>(&'a Http, &'a PollKey);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(poll) = self.0.polls.lock().unwrap().get_mut(self.1) {
            (poll.waiting, poll.seen) = (false, Instant::now());
        }
    }
}

impl Http {
    pub fn new(wallet: Arc<Wallet>, port: u16) -> Self {
        let limit = Mutex::new(RateLimit::new(3000, WINDOW));
        Self { wallet, port, limit, polls: Mutex::default() }
    }

    pub async fn connection(self: Arc<Self>, mut stream: TcpStream) {
        let mut buffer = Vec::new();
        let mut limit = RateLimit::new(300, WINDOW);
        loop {
            let read = timeout(READ_TIMEOUT, read_head(&mut stream, &mut buffer)).await;
            let Ok(Ok(Some(head))) = read else { return };
            let native = head.path.starts_with("/native/");
            let mut last = head.get("connection").is_some_and(|value| value.eq_ignore_ascii_case("close"));

            let refusal = if !self.limit.lock().unwrap().allow() || !limit.allow() {
                Some(refuse(429, -32005, "Request rate limit exceeded"))
            } else {
                self.admit(&head)
            };
            let reply = match refusal {
                // The body was not read, so the next request cannot be found.
                Some(reply) => {
                    last |= reply.status != 200;
                    reply
                }
                None => {
                    let limit = if matches!(head.path.as_str(), CHALLENGE | PROVE) {
                        MAX_AUTH_BYTES
                    } else {
                        MAX_REQUEST_BYTES
                    };
                    let body = timeout(READ_TIMEOUT, read_body(&mut stream, &mut buffer, &head, limit)).await;
                    match body {
                        Err(_) | Ok(Err(_)) => return,
                        Ok(Ok(None)) => {
                            last = true;
                            refuse(413, -32600, &format!("Request exceeds {limit} byte limit"))
                        }
                        // Dropping the work when the client leaves withdraws what it asked.
                        Ok(Ok(Some(body))) => tokio::select! {
                            reply = self.answer(&head, &body) => reply,
                            () = left(&mut stream, &mut buffer) => return,
                        },
                    }
                }
            };
            if !matches!(timeout(IDLE_TIMEOUT, write(&mut stream, &reply, !native, last)).await, Ok(Ok(()))) || last {
                return;
            }
            if buffer.is_empty() && !matches!(timeout(IDLE_TIMEOUT, stream.read_buf(&mut buffer)).await, Ok(Ok(1..))) {
                return;
            }
        }
    }

    /// Checks everything that needs no body. `None` lets the request in.
    fn admit(&self, head: &Head) -> Option<Reply> {
        let native = matches!(head.path.as_str(), CHALLENGE | PROVE | RPC);
        let unpaired = || refuse(401, 4100, "Saf0o requires a paired native protocol 3 client for local requests.");
        if !head.get("host").is_some_and(|host| is_local_host(host, self.port)) {
            return Some(refuse(421, -32600, "Invalid local RPC host"));
        }
        if native {
            if head.has("origin") {
                return Some(refuse(403, 4100, "Native authentication is not available to browser origins"));
            }
        } else if head.path.starts_with("/native/") {
            return Some(unpaired());
        } else if head.path != "/" {
            return Some(refuse(404, -32601, "Local RPC endpoint not found"));
        } else if head.get("origin").and_then(origin::canonical).is_none() {
            return Some(unpaired());
        }
        match head.method.as_str() {
            "POST" => None,
            "OPTIONS" if !native => Some(Reply { status: 200, body: None }),
            _ => Some(refuse(405, -32600, "Method Not Allowed")),
        }
    }

    async fn answer(self: &Arc<Self>, head: &Head, body: &[u8]) -> Reply {
        let json = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap_or_default();
        let (peer, fingerprint) = match head.path.as_str() {
            CHALLENGE => {
                let challenge = self.wallet.issue_native_challenge(json(body));
                return challenge.map_or_else(|| refuse(400, 4100, "Native challenge request was rejected"), ok);
            }
            PROVE => {
                let done = self.wallet.finish_native_challenge(json(body)).await;
                return done.map_or_else(|| refuse(401, 4100, "Native authentication failed"), ok);
            }
            RPC => {
                let proof = head.get("x-saf0o-native-proof").and_then(peer_auth::unb64_text);
                let checked = proof.and_then(|proof| self.wallet.check_native_request(json(&proof), RPC, body));
                let Some((_, fingerprint)) = checked else {
                    return refuse(401, 4100, "Native request proof is invalid");
                };
                (Peer::Native, fingerprint)
            }
            _ => (Peer::Web(head.get("origin").and_then(origin::canonical).unwrap_or_default()), String::new()),
        };
        let request = match Request::parse(&String::from_utf8_lossy(body)) {
            Ok(request) => request,
            Err((id, error)) => return reply(400, response(&id, Err(error))),
        };
        reply(200, self.run(peer, fingerprint, request).await)
    }

    async fn run(self: &Arc<Self>, peer: Peer, fingerprint: String, mut request: Request) -> Value {
        let id = request.id.clone();
        let fail = |code, message: &str| response(&id, Err(RpcError::new(code, message)));
        let (name, invoker) = peer.origin(&fingerprint);
        let origin_id = invoker.origin_id(&name);
        let poll_id = request.extra.remove("pollId");
        let mut session = Session::new(self.wallet.clone(), peer, fingerprint);

        let subscribes = match request.method.as_str() {
            "eth_pollSubscriptions" => {
                let Some(client) = request.param(0).filter(|id| is_poll_id(id)).and_then(Value::as_str) else {
                    return fail(-32602, "Invalid Client ID");
                };
                let key = (origin_id, client.to_owned());
                let immediate = request.param(1).is_some_and(|mode| mode == "immediate");
                return match self.poll(session, &key, immediate).await {
                    Ok(events) => response(&id, Ok(json!(events))),
                    Err((code, message)) => fail(code, message),
                };
            }
            "eth_unsubscribe" => {
                let mut polls = self.polls.lock().unwrap();
                let wanted = request.param(0).and_then(Value::as_str).unwrap_or_default();
                let owner = polls.iter_mut().find(|((origin, _), poll)| {
                    *origin == origin_id && poll.session.subscriptions.contains_key(wanted)
                });
                let session = owner.map_or(&mut session, |(_, poll)| &mut poll.session);
                return session.accept(request).err().flatten().unwrap_or_default();
            }
            "eth_subscribe" => {
                let Some(client) = poll_id.as_ref().filter(|id| is_poll_id(id)).and_then(Value::as_str) else {
                    return fail(-32602, "Invalid subscription client ID");
                };
                Some((origin_id, client.to_owned()))
            }
            _ => None,
        };
        let mut outcome = match session.accept(request) {
            Ok(running) => running.await,
            Err(answer) => return answer.unwrap_or_default(),
        };
        let Some(key) = subscribes.filter(|_| outcome.subscribed.is_some()) else { return session.complete(outcome) };
        if !self.open_poll(session, &key) {
            outcome.subscribed.into_iter().for_each(|subscribed| unsubscribe_node(&self.wallet, subscribed));
            return fail(-32005, "Subscription client limit exceeded");
        }
        match self.polls.lock().unwrap().get_mut(&key) {
            Some(poll) => poll.session.complete(outcome),
            None => {
                outcome.subscribed.take().into_iter().for_each(|node| unsubscribe_node(&self.wallet, node));
                fail(4100, "Origin access was revoked")
            }
        }
    }

    /// Makes sure this client has a queue. `false` when there are too many.
    fn open_poll(self: &Arc<Self>, session: Session, key: &PollKey) -> bool {
        let mut polls = self.polls.lock().unwrap();
        if let Some(poll) = polls.get_mut(key) {
            poll.seen = Instant::now();
            return true;
        }
        if polls.len() >= MAX_POLLS {
            return false;
        }
        let poll = Poll {
            session,
            events: vec![],
            bytes: 0,
            overflowed: false,
            waiting: false,
            seen: Instant::now(),
            changed: Arc::default(),
        };
        polls.insert(key.clone(), poll);
        tokio::spawn(self.clone().collect(key.clone(), self.wallet.events()));
        true
    }

    /// Fills one queue until its client stops asking or loses its pairing.
    async fn collect(self: Arc<Self>, key: PollKey, mut events: tokio::sync::broadcast::Receiver<Event>) {
        loop {
            let event = timeout(Duration::from_secs(1), events.recv()).await;
            let mut polls = self.polls.lock().unwrap();
            let Some(poll) = polls.get_mut(&key) else { return };
            match event {
                Ok(Ok(Event::PeerRevoked(revoked))) if revoked == poll.session.fingerprint => {
                    poll.changed.notify_one();
                    polls.remove(&key);
                    return;
                }
                Ok(Ok(event)) => {
                    for message in poll.session.messages(&event) {
                        poll.push(message.to_string());
                    }
                }
                Ok(Err(RecvError::Lagged(_))) => {
                    poll.overflowed = true;
                    poll.changed.notify_one();
                }
                Ok(Err(RecvError::Closed)) => return,
                Err(_) => {}
            }
            if !poll.waiting && poll.seen.elapsed() > POLL_IDLE {
                polls.remove(&key);
                return;
            }
        }
    }

    async fn poll(
        self: &Arc<Self>,
        session: Session,
        key: &PollKey,
        immediate: bool,
    ) -> Result<Vec<String>, (i64, &'static str)> {
        if !self.open_poll(session, key) {
            return Err((-32005, "Subscription client limit exceeded"));
        }
        let deadline = Instant::now() + if immediate { Duration::ZERO } else { POLL_WAIT };
        let mut waiting = None;
        loop {
            let changed = {
                let mut polls = self.polls.lock().unwrap();
                let Some(poll) = polls.get_mut(key) else { return Err((4100, "Origin access was revoked")) };
                if poll.waiting && waiting.is_none() {
                    return Err((-32000, "Subscription poll already pending"));
                }
                if poll.overflowed {
                    polls.remove(key);
                    return Err((-32005, "Subscription queue limit exceeded"));
                }
                if !poll.events.is_empty() || Instant::now() >= deadline {
                    poll.bytes = 0;
                    return Ok(std::mem::take(&mut poll.events));
                }
                poll.waiting = true;
                poll.changed.clone()
            };
            waiting.get_or_insert_with(|| Waiting(self, key));
            let _ = tokio::time::timeout_at(deadline, changed.notified()).await;
        }
    }
}

const CHALLENGE: &str = "/native/v3/challenge";
const PROVE: &str = "/native/v3/prove";
const RPC: &str = "/native/v3/rpc";

fn ok(body: Value) -> Reply {
    reply(200, body)
}

fn is_poll_id(id: &Value) -> bool {
    id.as_str().is_some_and(|id| {
        id.len() <= 128
            && id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    })
}

fn broken() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// Reads more bytes. The end of the stream is an error, because every caller needs more.
async fn more(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> io::Result<()> {
    match stream.read_buf(buffer).await? {
        0 => Err(io::ErrorKind::UnexpectedEof.into()),
        _ => Ok(()),
    }
}

/// Resolves when the client closes the connection. Bytes of a next request are kept.
async fn left(stream: &mut TcpStream, buffer: &mut Vec<u8>) {
    while buffer.len() < MAX_HEAD {
        if more(stream, buffer).await.is_err() {
            return;
        }
    }
    std::future::pending().await
}

/// Takes one request head off the buffer. `None` when it is not HTTP.
async fn read_head(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> io::Result<Option<Head>> {
    loop {
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(buffer) {
            Err(_) => return Ok(None),
            Ok(httparse::Status::Partial) if buffer.len() > MAX_HEAD => return Ok(None),
            Ok(httparse::Status::Partial) => {}
            Ok(httparse::Status::Complete(size)) => {
                let target = request.path.unwrap_or("/");
                let headers = request.headers.iter().map(|header| {
                    // A value that is not text matches nothing we look for.
                    let value = std::str::from_utf8(header.value).unwrap_or("\u{fffd}");
                    (header.name.to_ascii_lowercase(), value.trim().to_owned())
                });
                let head = Head {
                    method: request.method.unwrap_or_default().into(),
                    path: target.split('?').next().unwrap_or_default().into(),
                    headers: headers.collect(),
                };
                buffer.drain(..size);
                return Ok(Some(head));
            }
        }
        more(stream, buffer).await?;
    }
}

/// Takes the body off the buffer. `None` when it is larger than `limit`.
async fn read_body(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    head: &Head,
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    if !head.has("transfer-encoding") {
        let size = match head.get("content-length") {
            Some(size) if size.bytes().all(|b| b.is_ascii_digit()) => size.parse().map_err(|_| broken())?,
            None if !head.has("content-length") => 0,
            _ => return Err(broken()),
        };
        if size > limit {
            return Ok(None);
        }
        while buffer.len() < size {
            more(stream, buffer).await?;
        }
        return Ok(Some(buffer.drain(..size).collect()));
    }
    // Two lengths in one request are a known way to hide a second request.
    if head.has("content-length") || head.get("transfer-encoding") != Some("chunked") {
        return Err(broken());
    }
    let mut body = Vec::new();
    loop {
        let (start, size) = match httparse::parse_chunk_size(buffer).map_err(|_| broken())? {
            httparse::Status::Complete((start, size)) => (start, usize::try_from(size).map_err(|_| broken())?),
            httparse::Status::Partial => {
                more(stream, buffer).await?;
                continue;
            }
        };
        if size > limit - body.len() {
            return Ok(None);
        }
        // ponytail: trailers are refused. No client of this API sends them.
        while buffer.len() < start + size + 2 {
            more(stream, buffer).await?;
        }
        if &buffer[start + size..start + size + 2] != b"\r\n" {
            return Err(broken());
        }
        body.extend_from_slice(&buffer[start..start + size]);
        buffer.drain(..start + size + 2);
        if size == 0 {
            return Ok(Some(body));
        }
    }
}

async fn write(stream: &mut TcpStream, reply: &Reply, web: bool, last: bool) -> io::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        421 => "Misdirected Request",
        _ => "Too Many Requests",
    };
    let body = reply.body.as_ref().map(Value::to_string).unwrap_or_default();
    let mut text = format!("HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\n", reply.status, body.len());
    if reply.body.is_some() {
        text += "Content-Type: application/json\r\n";
    }
    if web {
        text += "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: POST, OPTIONS\r\n\
                 Access-Control-Allow-Headers: X-Requested-With, X-HTTP-Method-Override, Content-Type, Accept\r\n";
    }
    if last {
        text += "Connection: close\r\n";
    }
    stream.write_all(format!("{text}\r\n{body}").as_bytes()).await?;
    if last {
        stream.shutdown().await?;
        // Closing with unread bytes resets the connection, and the client would lose the answer.
        let mut rest = [0; 4096];
        for _ in 0..1024 {
            if stream.read(&mut rest).await? == 0 {
                break;
            }
        }
    }
    Ok(())
}
