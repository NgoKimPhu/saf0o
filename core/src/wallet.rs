//! The one shared object: state, open requests, chain connections and the events the rest listens to.

use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::Address;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::{
    activity::Seen,
    api::{native_auth::NativeAuth, pairing::Pairing},
    chains::Chains,
    hardware::Hardware,
    insight::Insights,
    now_ms,
    operation::Token,
    origin::Invoker,
    permission::Permission,
    provider,
    requests::{Kind, Pending, Queue, done},
    rpc::RpcError,
    secrets::Secrets,
    signers::Signers,
    state::{Main, Origin, OriginChain, Session, Store},
};

const SAVE_DELAY: Duration = Duration::from_secs(2);
const SESSION_TIMEOUT_MS: u64 = 60 * 1000;

#[derive(Clone, Debug)]
pub enum Event {
    /// Something a screen may show has changed.
    Changed,
    /// The selected account or its visibility changed, for all origins or only the named ones.
    Accounts(Option<HashSet<String>>),
    OriginChain {
        origin_id: String,
        chain: u64,
    },
    Chains,
    PeerRevoked(String),
    /// A subscription message from a chain's node.
    Node {
        chain: u64,
        subscription: String,
        result: Value,
    },
    Block {
        chain: u64,
    },
    /// An app or the wallet itself asks the user something.
    Request,
    /// A sent transaction reached its end. Holds the record id.
    Finished(String),
    /// A sent transaction is still pending after a while. Holds the record id.
    Slow(String),
    /// Another wallet or person moved something in one of the accounts.
    Seen(Box<Seen>),
    /// The wallet came on screen.
    Visible,
    /// The companion asked to show or hide the wallet.
    Summon,
}

pub struct Wallet {
    folder: PathBuf,
    main: RwLock<Main>,
    store: Store,
    dirty: AtomicBool,
    pub(crate) saving: Mutex<()>,
    pub(crate) pairing: Pairing,
    pub(crate) native: NativeAuth,
    pub requests: Arc<Queue>,
    /// What the inspector shows.
    pub(crate) inspected: Mutex<Option<crate::requests::Pending>>,
    pub(crate) offered: Mutex<Option<crate::update::Update>>,
    pub chains: Chains,
    pub signers: Signers,
    pub hardware: Arc<Hardware>,
    /// API keys of outside services.
    pub secrets: Secrets,
    pub(crate) insights: Insights,
    /// Held while a transaction is signed and sent.
    pub(crate) sending: tokio::sync::Mutex<()>,
    pub(crate) tokens: Mutex<HashMap<(u64, Address), Token>>,
    /// The last price of each asset by `price_id`, also of tokens that no account holds.
    pub(crate) prices: Mutex<HashMap<String, f64>>,
    /// Prices a scam token cannot easily fake, with the time of the quote in seconds.
    pub(crate) trusted_prices: Mutex<HashMap<String, (f64, u64)>>,
    pub(crate) allowance_checks: Mutex<crate::allowances::Checks>,
    /// Records that were reported as slow already.
    pub(crate) slow: Mutex<HashSet<String>>,
    /// Explorers that were asked for their icon.
    pub(crate) explorers: Mutex<HashSet<String>>,
    /// Whether a window is open. Balances and prices rest while nobody looks.
    visible: AtomicBool,
    events: broadcast::Sender<Event>,
}

impl Wallet {
    /// Opens the profile in `directory` and starts connecting to the enabled chains.
    pub fn open(directory: &Path) -> io::Result<Arc<Self>> {
        // Fails only when a provider is installed already, which is just as good.
        #[expect(deprecated, reason = "ring has no post-quantum key exchange; aws-lc does not cross-compile here")]
        let _ = rustls::crypto::ring::default_provider().install_default();
        crate::backup::apply_reset(directory)?;
        crate::backup::apply_staged(directory)?;
        let store = Store::new(directory)?;
        let stored = store.load()?;
        let fresh = stored.is_none();
        let events = broadcast::channel(1024).0;
        let wallet = Arc::new(Self {
            folder: directory.into(),
            main: RwLock::new(stored.unwrap_or_default()),
            store,
            dirty: AtomicBool::new(fresh),
            saving: Mutex::default(),
            pairing: Pairing::default(),
            native: NativeAuth::default(),
            requests: Arc::default(),
            inspected: Mutex::default(),
            offered: Mutex::default(),
            chains: Chains::default(),
            signers: Signers::open(directory)?,
            hardware: Arc::new(Hardware::new(events.clone())),
            secrets: Secrets::open(directory),
            insights: Insights::default(),
            sending: tokio::sync::Mutex::default(),
            tokens: Mutex::default(),
            prices: Mutex::default(),
            trusted_prices: Mutex::default(),
            allowance_checks: Mutex::default(),
            slow: Mutex::default(),
            explorers: Mutex::default(),
            visible: AtomicBool::new(false),
            events,
        });
        wallet.list_lost_keys();
        // The identity must be on disk before a companion pins it.
        wallet.save()?;
        wallet.sync_chains();
        tokio::spawn(housekeeping(Arc::downgrade(&wallet)));
        tokio::spawn(crate::history::follow_blocks(Arc::downgrade(&wallet), wallet.events()));
        tokio::spawn(crate::assets::follow_assets(Arc::downgrade(&wallet), wallet.events()));
        tokio::spawn(crate::activity::follow_activity(Arc::downgrade(&wallet)));
        tokio::spawn(crate::ens::follow_names(Arc::downgrade(&wallet)));
        tokio::spawn(crate::lock::watch(Arc::downgrade(&wallet)));
        Ok(wallet)
    }

    /// Where the profile is stored.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
        if visible {
            self.emit(Event::Visible);
        }
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Relaxed)
    }

    pub fn read<T>(&self, read: impl FnOnce(&Main) -> T) -> T {
        read(&self.main.read().unwrap())
    }

    /// Changes the state and schedules a save. The closure must not call back into the wallet.
    pub fn update<T>(&self, change: impl FnOnce(&mut Main) -> T) -> T {
        let result = change(&mut self.main.write().unwrap());
        self.dirty.store(true, Ordering::Release);
        self.emit(Event::Changed);
        result
    }

    pub fn save(&self) -> io::Result<()> {
        let _one_at_a_time = self.saving.lock().unwrap();
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let main = self.read(Main::clone);
        self.store.save(&main).inspect_err(|_| self.dirty.store(true, Ordering::Release))
    }

    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn emit(&self, event: Event) {
        // No listener is fine: nothing is connected and no window is open.
        let _ = self.events.send(event);
    }

    pub fn add_account(&self, address: &str, account: Value) {
        self.update(|main| main.accounts.insert(address.to_lowercase(), account));
    }

    pub fn select_account(self: &Arc<Self>, address: &str) {
        self.update(|main| {
            for (id, account) in &mut main.accounts {
                account["active"] = id.eq_ignore_ascii_case(address).into();
            }
        });
        self.emit(Event::Accounts(None));
        self.ask_active_apps();
    }

    /// Apps in use that know another account would now see none and fail. Offer to connect this one too.
    fn ask_active_apps(self: &Arc<Self>) {
        let Some(account) = self.read(Main::current_account) else { return };
        let apps: Vec<(String, u64)> = self.read(|main| {
            let elsewhere =
                |id: &str| main.permissions.iter().any(|(other, apps)| *other != account && apps.contains_key(id));
            let blocked = |id: &str| main.blocked_apps.get(&account).is_some_and(|apps| apps.contains_key(id));
            let active = main.origins.iter().filter(|(_, origin)| origin.session.ended_at.is_none());
            active
                .filter(|(id, _)| elsewhere(id) && !blocked(id) && main.permission(&account, id).is_none())
                .map(|(id, origin)| (id.clone(), origin.chain.id))
                .collect()
        });
        for (origin_id, chain) in apps {
            let wallet = self.clone();
            tokio::spawn(async move { wallet.offer_access(&origin_id, chain).await });
        }
    }

    /// Records a request from an origin and returns its id and chain. Pages the user merely visits also ask
    /// for the chain id; those `probe` requests must not fill the list of known apps.
    pub(crate) fn touch_origin(&self, name: &str, invoker: &Invoker, probe: bool) -> (String, u64) {
        let id = invoker.origin_id(name);
        let default = |main: &Main| match main.enabled_chains()[..] {
            [first, ..] => first.id,
            [] => 1,
        };
        if probe {
            let chain = self.read(|main| main.origins.get(&id).map_or_else(|| default(main), |origin| origin.chain.id));
            return (id, chain);
        }
        let now = now_ms();
        let chain = self.update(|main| {
            let fallback = default(main);
            let origin = main.origins.entry(id.clone()).or_insert_with(|| Origin {
                name: name.into(),
                provenance: invoker.provenance().into(),
                source_id: match invoker {
                    Invoker::Companion { source_id } | Invoker::Native { source_id } => Some(source_id.clone()),
                    _ => None,
                },
                session_only: name.starts_with("Unknown"),
                chain: OriginChain::new(fallback),
                session: Session { requests: 0, started_at: now, ended_at: None, last_updated_at: now },
            });
            let session = &mut origin.session;
            if session.ended_at.take().is_some_and(|ended| session.started_at < ended) {
                (session.started_at, session.requests) = (now, 0);
            }
            session.requests += 1;
            session.last_updated_at = now;
            origin.chain.id
        });
        (id, chain)
    }

    /// Whether the origin may call `method` for the selected account right now.
    pub fn allows(&self, origin_id: &str, method: &str, chain: Option<u64>) -> bool {
        self.read(Main::current_account).is_some_and(|account| self.allows_for(&account, origin_id, method, chain))
    }

    /// Whether a request may still be answered: it is the wallet's own, or its app kept the permission.
    pub(crate) fn request_allowed(&self, request: &Pending, method: &str, chain: u64) -> bool {
        request.origin_id == Invoker::Internal.origin_id("saf0o-internal")
            || self.allows_for(&request.account, &request.origin_id, method, Some(chain))
    }

    fn allows_for(&self, account: &str, origin_id: &str, method: &str, chain: Option<u64>) -> bool {
        self.read(|main| {
            main.origins.contains_key(origin_id)
                && main
                    .permission(account, origin_id)
                    .is_some_and(|grant| grant.covers(account, origin_id, method, chain, now_ms()))
        })
    }

    /// The user's answer to an access request.
    pub fn answer_access(&self, request_id: &str, allow: bool, remember_decline: bool) {
        let Some(request) = self.requests.approve(request_id) else { return };
        let Kind::Access(permission) = &request.kind else { return };
        if allow {
            self.grant(&request.account, permission.clone());
        } else if remember_decline {
            let app = serde_json::json!({ "origin": request.origin_id });
            self.update(|main| {
                main.blocked_apps.entry(request.account.clone()).or_default().insert(request.origin_id.clone(), app)
            });
        }
        let rejected = || Err(RpcError::new(4001, "User rejected the account request"));
        self.requests.finish(request_id, if allow { done() } else { rejected() });
        self.note_answer(&request, allow);
        self.emit(Event::Changed);
    }

    fn grant(&self, account: &str, permission: Permission) {
        let origin_id = permission.handler_id.clone();
        self.update(|main| {
            main.permissions.entry(account.to_lowercase()).or_default().insert(origin_id.clone(), permission)
        });
        self.emit(Event::Accounts(Some(HashSet::from([origin_id]))));
    }

    /// Declines any request.
    pub fn decline(&self, request_id: &str) {
        if let Some(request) = self.requests.get(request_id) {
            self.note_answer(&request, false);
        }
        self.requests
            .reject_unapproved(&RpcError::new(4001, "User rejected the request"), |request| request.id == request_id);
        self.emit(Event::Changed);
    }

    /// Declines every request. One the user approved goes on: it may be signed already.
    pub fn decline_all(&self) {
        self.requests.open().iter().for_each(|id| self.decline(id));
    }

    pub fn revoke_access(&self, account: &str, origin_id: &str) {
        self.update(|main| {
            if let Some(granted) = main.permissions.get_mut(&account.to_lowercase()) {
                granted.remove(origin_id);
            }
        });
        self.requests.reject_unapproved(&RpcError::new(4100, "Origin access was revoked"), |request| {
            request.origin_id == origin_id && request.account.eq_ignore_ascii_case(account)
        });
        self.emit(Event::Accounts(Some(HashSet::from([origin_id.to_owned()]))));
    }

    /// Takes an app's access away and stops it from asking again.
    pub fn block_app(&self, account: &str, origin_id: &str) {
        self.update(|main| {
            let app = serde_json::json!({ "origin": origin_id });
            main.blocked_apps.entry(account.to_lowercase()).or_default().insert(origin_id.into(), app)
        });
        self.revoke_access(account, origin_id);
    }

    pub fn switch_origin_chain(&self, origin_id: &str, chain: u64) {
        let previous = self.update(|main| {
            main.origins.get_mut(origin_id).map(|origin| std::mem::replace(&mut origin.chain.id, chain))
        });
        if previous.is_some_and(|previous| previous != chain) {
            self.requests.reject_unapproved(&RpcError::new(4901, "The app switched to another chain"), |request| {
                request.origin_id == origin_id && Some(request.chain) == previous
            });
            self.emit(Event::OriginChain { origin_id: origin_id.into(), chain });
        }
    }

    pub fn set_chain_enabled(self: &Arc<Self>, id: u64, on: bool) {
        self.change_chains(|main| {
            if let Some(chain) = main.networks.ethereum.get_mut(&id.to_string()) {
                chain.on = on;
            }
        });
    }

    /// Every network change goes through here, so connections and subscribed apps follow the state.
    pub(crate) fn change_chains(self: &Arc<Self>, change: impl FnOnce(&mut Main)) {
        self.update(change);
        self.sync_chains();
        self.emit(Event::Chains);
    }

    pub(crate) fn active_chains(&self) -> Value {
        self.read(|main| provider::active_chains(main, |id| self.chains.is_connected(id)))
    }
}

/// Saves changes in the background and ends the sessions of apps that went quiet.
async fn housekeeping(wallet: std::sync::Weak<Wallet>) {
    loop {
        tokio::time::sleep(SAVE_DELAY).await;
        let Some(wallet) = wallet.upgrade() else { return };
        let now = now_ms();
        let quiet = |origin: &Origin| {
            origin.session.ended_at.is_none()
                && now.saturating_sub(origin.session.last_updated_at) >= SESSION_TIMEOUT_MS
        };
        if wallet.read(|main| main.origins.values().any(quiet)) {
            wallet.update(|main| {
                for origin in main.origins.values_mut().filter(|origin| quiet(origin)) {
                    origin.session.ended_at = Some(now);
                }
            });
        }
        if wallet.dirty.load(Ordering::Acquire) {
            let saved = tokio::task::spawn_blocking(move || wallet.save()).await;
            if let Ok(Err(error)) = saved {
                log::error!("could not save the profile: {error}");
            }
        }
    }
}
