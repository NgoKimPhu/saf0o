//! Requests waiting for the user. Whoever asked holds a `Waiter`; when the last one goes away, for example
//! because the browser tab closed, the request leaves the queue too.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::oneshot;

use alloy_primitives::Address;

use crate::{
    message::{Message, TypedRequest},
    operation::Operation,
    permission::Permission,
    provider::NewChain,
    rpc::{RpcError, RpcResult},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Access(Permission),
    AddChain(NewChain),
    /// An app suggests to show a token.
    WatchToken {
        token: Address,
        symbol: String,
    },
    Message(Message),
    TypedData(TypedRequest),
    Operation(Box<Operation>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub id: String,
    pub account: String,
    pub origin_id: String,
    pub origin: String,
    /// The origin's chain when it asked. A chain switch invalidates requests made for the old one.
    pub chain: u64,
    pub kind: Kind,
}

struct Entry {
    request: Pending,
    /// Set once the user approved. From then on the work finishes even if the app disconnects.
    approved: bool,
    waiters: Vec<oneshot::Sender<RpcResult>>,
}

#[derive(Default)]
pub struct Queue(Mutex<Vec<Entry>>);

pub struct Waiter {
    queue: Arc<Queue>,
    id: String,
    receiver: oneshot::Receiver<RpcResult>,
}

impl Waiter {
    pub async fn wait(mut self) -> RpcResult {
        (&mut self.receiver).await.unwrap_or_else(|_| Err(RpcError::new(4900, "Request was cancelled")))
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.receiver.close();
        let mut entries = self.queue.0.lock().unwrap();
        entries.retain(|entry| {
            entry.request.id != self.id || entry.approved || entry.waiters.iter().any(|waiter| !waiter.is_closed())
        });
    }
}

impl Queue {
    /// Queues a request. An access request for the same account, origin and scope joins the one already open.
    pub fn push(self: &Arc<Self>, request: Pending) -> Waiter {
        let (sender, receiver) = oneshot::channel();
        let mut entries = self.0.lock().unwrap();
        let same = |entry: &&mut Entry| {
            matches!(entry.request.kind, Kind::Access(_))
                && matches!(request.kind, Kind::Access(_))
                && entry.request.account == request.account
                && entry.request.origin_id == request.origin_id
        };
        let id = if let Some(entry) = entries.iter_mut().find(same) {
            entry.waiters.push(sender);
            entry.request.id.clone()
        } else {
            let id = request.id.clone();
            entries.push(Entry { request, approved: false, waiters: vec![sender] });
            id
        };
        Waiter { queue: self.clone(), id, receiver }
    }

    pub fn list(&self) -> Vec<Pending> {
        self.0.lock().unwrap().iter().map(|entry| entry.request.clone()).collect()
    }

    /// Requests the user has not approved yet.
    pub fn open(&self) -> Vec<String> {
        let entries = self.0.lock().unwrap();
        entries.iter().filter(|entry| !entry.approved).map(|entry| entry.request.id.clone()).collect()
    }

    /// The request to show first. Apps wait for signatures; access questions can wait.
    pub fn next(&self) -> Option<Pending> {
        let list = self.0.lock().unwrap();
        let open = || list.iter().filter(|entry| !entry.approved).map(|entry| &entry.request);
        let urgent =
            |request: &&Pending| matches!(request.kind, Kind::Message(_) | Kind::TypedData(_) | Kind::Operation(_));
        open().find(urgent).or_else(|| open().next()).cloned()
    }

    pub fn get(&self, id: &str) -> Option<Pending> {
        self.0.lock().unwrap().iter().find(|entry| entry.request.id == id).map(|entry| entry.request.clone())
    }

    /// Takes a request for work after approval. `None` when it is gone or was approved before, so a double
    /// click can never sign twice.
    pub fn approve(&self, id: &str) -> Option<Pending> {
        let mut entries = self.0.lock().unwrap();
        let entry = entries.iter_mut().find(|entry| entry.request.id == id && !entry.approved)?;
        entry.approved = true;
        Some(entry.request.clone())
    }

    /// Gives an approved request back to the user after a failure they can fix. If the app left meanwhile, it
    /// is dropped instead.
    pub fn reopen(&self, id: &str) {
        self.0.lock().unwrap().retain_mut(|entry| {
            if entry.request.id != id {
                return true;
            }
            entry.approved = false;
            entry.waiters.iter().any(|waiter| !waiter.is_closed())
        });
    }

    /// Changes requests the user has not approved yet.
    pub fn modify(&self, mut change: impl FnMut(&mut Pending)) {
        for entry in self.0.lock().unwrap().iter_mut().filter(|entry| !entry.approved) {
            change(&mut entry.request);
        }
    }

    pub fn finish(&self, id: &str, result: RpcResult) {
        let mut entries = self.0.lock().unwrap();
        if let Some(index) = entries.iter().position(|entry| entry.request.id == id) {
            for waiter in entries.remove(index).waiters {
                let _ = waiter.send(result.clone());
            }
        }
    }

    pub fn reject_unapproved(&self, error: &RpcError, matches: impl Fn(&Pending) -> bool) {
        let mut entries = self.0.lock().unwrap();
        let (rejected, kept) = entries.drain(..).partition(|entry| !entry.approved && matches(&entry.request));
        *entries = kept;
        let rejected: Vec<Entry> = rejected;
        for waiter in rejected.into_iter().flat_map(|entry| entry.waiters) {
            let _ = waiter.send(Err(error.clone()));
        }
    }
}

pub fn done() -> RpcResult {
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_the_queue_leaves_what_the_user_approved() {
        let queue = Arc::new(Queue::default());
        let request = |id: &str| Pending {
            id: id.into(),
            account: String::new(),
            origin_id: String::new(),
            origin: String::new(),
            chain: 1,
            kind: Kind::WatchToken { token: Address::ZERO, symbol: String::new() },
        };
        let _waiters = ["a", "b", "c"].map(|id| queue.push(request(id)));
        queue.approve("b").unwrap();
        // The transaction of "b" may be out already. The app must hear its real result.
        assert_eq!(queue.open(), ["a", "c"]);
    }
}
