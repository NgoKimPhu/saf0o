//! Ledger and Trezor devices. They are asked only when the user adds, shows or uses an account of theirs: nothing
//! looks for devices in between.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, eip191_hash_message};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use zeroize::Zeroizing;

use crate::{
    Wallet,
    keys::Signature,
    rpc::{RpcError, RpcResult},
    state::Main,
    tx::{Delegation, Signed, Transaction},
    typed_data::{TypedData, Version},
    wallet::Event,
    web::Ask,
};

mod ledger;
mod trezor;
mod usb;

use ledger::Ledger;
use trezor::{Definitions, Trezor};

/// How long a device may be silent while it does not wait for the user.
const PATIENCE: Duration = Duration::from_secs(30);
const STEP: Duration = Duration::from_millis(250);
/// The chains where the firmware of a Trezor knows the Ambire contract.
const TREZOR_AMBIRE_CHAINS: [u64; 4] = [1, 100, 8453, 42161];

type Rs = ([u8; 32], [u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ledger,
    Trezor,
}

impl Kind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Ledger => "ledger",
            Self::Trezor => "trezor",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Ledger => "Ledger",
            Self::Trezor => "Trezor",
        }
    }

    fn parse(id: &str) -> Option<Self> {
        [Self::Ledger, Self::Trezor].into_iter().find(|kind| kind.id() == id)
    }
}

/// How the accounts of a device are numbered. The names are the ones the Electron app stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Live,
    Legacy,
    Standard,
    Testnet,
}

impl Scheme {
    pub const ALL: [Self; 4] = [Self::Live, Self::Legacy, Self::Standard, Self::Testnet];

    fn id(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Legacy => "legacy",
            Self::Standard => "standard",
            Self::Testnet => "testnet",
        }
    }

    pub fn path(self, index: u32) -> String {
        match self {
            Self::Live => format!("44'/60'/{index}'/0/0"),
            Self::Legacy => format!("44'/60'/0'/{index}"),
            Self::Standard => format!("44'/60'/0'/0/{index}"),
            Self::Testnet => format!("44'/1'/0'/0/{index}"),
        }
    }
}

fn parse_path(path: &str) -> Option<Vec<u32>> {
    let step = |step: &str| {
        let (number, hard) = step.strip_suffix('\'').map_or((step, 0), |number| (number, 1 << 31));
        number.parse::<u32>().ok().filter(|number| *number < 1 << 31).map(|number| number | hard)
    };
    path.split('/').map(step).collect::<Option<Vec<_>>>().filter(|path| (3..=10).contains(&path.len()))
}

fn path_bytes(path: &[u32]) -> Vec<u8> {
    let mut bytes = vec![path.len() as u8];
    path.iter().for_each(|step| bytes.extend(step.to_be_bytes()));
    bytes
}

#[derive(Debug)]
enum Problem {
    /// On the device, or in this app.
    Declined,
    Text(String),
}

impl Problem {
    fn text(text: &str) -> Self {
        Self::Text(text.into())
    }
}

impl From<Problem> for RpcError {
    fn from(problem: Problem) -> Self {
        match problem {
            Problem::Declined => Self::new(4001, "Declined on the device. Nothing was signed"),
            Problem::Text(text) => Self::new(-32000, text),
        }
    }
}

/// What the user has to do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// Look at the device and confirm there.
    Confirm,
    /// The device shows nine positions with digits, and the user types the positions.
    Pin,
    Passphrase,
}

pub enum Passphrase {
    Typed(Zeroizing<String>),
    OnDevice,
}

/// A connection, with what it needs from the user.
struct Conversation<'a> {
    link: Box<dyn usb::Link>,
    kind: Kind,
    hardware: &'a Hardware,
}

impl Conversation<'_> {
    fn gone(&self) -> Problem {
        Problem::Text(format!("The {} is no longer connected", self.kind.name()))
    }

    fn write(&mut self, packet: &[u8; usb::PACKET]) -> Result<(), Problem> {
        self.link.write(packet).map_err(|_| self.gone())
    }

    fn read(&mut self) -> Result<[u8; usb::PACKET], Problem> {
        let start = Instant::now();
        loop {
            if let Some(packet) = self.link.read(STEP).map_err(|_| self.gone())? {
                return Ok(packet);
            }
            if self.hardware.cancelled.load(Ordering::Relaxed) {
                return Err(Problem::Declined);
            }
            if self.hardware.prompt().is_none() && start.elapsed() > PATIENCE {
                return Err(Problem::Text(format!("The {} does not answer. Connect it again", self.kind.name())));
            }
        }
    }

    /// Throws away what the device still sends, so that the next exchange starts clean.
    fn drain(&mut self) {
        while let Ok(Some(_)) = self.link.read(STEP * 2) {}
    }

    fn show(&self, prompt: Prompt) {
        self.hardware.set_prompt(Some((self.kind, prompt)));
    }

    /// Waits for the user. `None` when they cancel.
    fn ask(&self, prompt: Prompt) -> Option<Passphrase> {
        let (sender, answer) = mpsc::channel();
        *self.hardware.answer.lock().unwrap() = Some(sender);
        self.show(prompt);
        let answer = answer.recv().ok();
        self.hardware.set_prompt(None);
        answer
    }
}

enum Device<'a> {
    Ledger(Ledger<'a>),
    Trezor(Trezor<'a>),
}

impl Device<'_> {
    fn address(&mut self, path: &[u32], show: bool) -> Result<Address, Problem> {
        match self {
            Self::Ledger(device) => {
                if show {
                    device.0.show(Prompt::Confirm);
                }
                device.address(path, show)
            }
            Self::Trezor(device) => device.address(path, show),
        }
    }
}

/// An account whose key is on a device.
#[derive(Clone, Debug)]
pub struct Holder {
    pub kind: Kind,
    address: Address,
    /// Where the key is on the device. Not known for accounts of the Electron app.
    path: Option<String>,
    scheme: Option<Scheme>,
}

pub struct Hardware {
    /// One exchange at a time.
    busy: Mutex<()>,
    prompt: Mutex<Option<(Kind, Prompt)>>,
    answer: Mutex<Option<mpsc::Sender<Passphrase>>>,
    cancelled: AtomicBool,
    /// Lets a Trezor remember the passphrase the user typed, until the wallet locks.
    // ponytail: one session, so two Trezors with passphrases ask again after each change.
    session: Mutex<Option<Vec<u8>>>,
    events: broadcast::Sender<Event>,
}

impl Hardware {
    pub(crate) fn new(events: broadcast::Sender<Event>) -> Self {
        Self {
            busy: Mutex::default(),
            prompt: Mutex::default(),
            answer: Mutex::default(),
            cancelled: AtomicBool::new(false),
            session: Mutex::default(),
            events,
        }
    }

    pub fn prompt(&self) -> Option<(Kind, Prompt)> {
        *self.prompt.lock().unwrap()
    }

    fn set_prompt(&self, prompt: Option<(Kind, Prompt)>) {
        *self.prompt.lock().unwrap() = prompt;
        let _ = self.events.send(Event::Changed);
    }

    /// The user's answer to `Prompt::Pin` or `Prompt::Passphrase`.
    pub fn answer(&self, answer: Passphrase) {
        if let Some(sender) = self.answer.lock().unwrap().take() {
            let _ = sender.send(answer);
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.answer.lock().unwrap().take();
    }

    /// The device asks for the passphrase again.
    pub(crate) fn lock(&self) {
        self.session.lock().unwrap().take();
    }

    /// Opens the connected devices one after the other, until `work` returns something.
    fn each<T>(
        &self,
        kind: Kind,
        mut work: impl FnMut(&mut Device) -> Result<Option<T>, Problem>,
    ) -> Result<Option<T>, Problem> {
        let _one_at_a_time = self.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cancelled.store(false, Ordering::Relaxed);
        let name = kind.name();
        let links = usb::open(kind).map_err(|error| {
            log::warn!("could not open the {name}: {error}");
            match error.kind() {
                std::io::ErrorKind::Unsupported => Problem::text("Hardware wallets do not work on this system yet"),
                _ => Problem::Text(format!("The {name} is in use by another program, or this user may not open it")),
            }
        })?;
        if links.is_empty() {
            return Err(Problem::Text(format!("Connect the {name} with a cable and unlock it")));
        }
        let mut result = Ok(None);
        for link in links {
            let talk = Conversation { link, kind, hardware: self };
            result = match kind {
                Kind::Ledger => {
                    let mut device = Ledger(talk);
                    device.check_version().and_then(|()| work(&mut Device::Ledger(device)))
                }
                Kind::Trezor => {
                    let mut device = Trezor::new(talk);
                    let session = self.session.lock().unwrap().clone();
                    device.start(session.as_deref()).and_then(|session| {
                        *self.session.lock().unwrap() = session;
                        work(&mut Device::Trezor(device))
                    })
                }
            };
            if !matches!(result, Ok(None)) {
                break;
            }
        }
        self.set_prompt(None);
        result
    }

    fn accounts(&self, kind: Kind, scheme: Scheme, start: u32, count: u32) -> Result<Vec<(String, Address)>, Problem> {
        let found = self.each(kind, |device| {
            let account = |index| {
                let path = scheme.path(index);
                let address = device.address(&parse_path(&path).expect("our own path"), false)?;
                Ok((path, address))
            };
            (start..start + count).map(account).collect::<Result<Vec<_>, _>>().map(Some)
        })?;
        Ok(found.unwrap_or_default())
    }

    /// Runs `work` on the device that holds an account. Also returns where the key is.
    fn with_account<T>(
        &self,
        holder: &Holder,
        mut work: impl FnMut(&mut Device, &[u32]) -> Result<T, Problem>,
    ) -> Result<(String, T), Problem> {
        let places: Vec<String> = match &holder.path {
            Some(path) => vec![path.clone()],
            None => {
                let first = holder.scheme.into_iter().flat_map(|scheme| (0..20).map(move |index| scheme.path(index)));
                first
                    .chain(Scheme::ALL.into_iter().flat_map(|scheme| (0..5).map(move |index| scheme.path(index))))
                    .collect()
            }
        };
        let done = self.each(holder.kind, |device| {
            for place in &places {
                let path = parse_path(place).ok_or_else(|| Problem::text("The account has a damaged path"))?;
                if device.address(&path, false)? == holder.address {
                    return Ok(Some((place.clone(), work(device, &path)?)));
                }
            }
            Ok(None)
        })?;
        done.ok_or_else(|| {
            // The next try asks for the passphrase again.
            self.lock();
            let name = holder.kind.name();
            Problem::Text(match holder.path {
                Some(_) => format!("This {name} holds other accounts. If you use a passphrase, check it"),
                None => format!("The account was not found on this {name}. Add it again under \"Add account\""),
            })
        })
    }
}

/// The devices give two numbers. This finds the third part, and proves that the right key signed the right thing.
fn complete((r, s): Rs, digest: B256, account: Address) -> Result<Signature, &'static str> {
    let signature = |odd| Signature { r, s, odd };
    let right = [signature(false), signature(true)].into_iter().find(|it| it.recover(digest) == Some(account));
    right.ok_or("The device signed something else. Nothing was sent")
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

/// The device that holds the key of an account.
fn holder(main: &Main, address: Address) -> Option<Holder> {
    let account = main.accounts.get(&format!("{address:?}").to_lowercase())?;
    let kind = Kind::parse(account["lastSignerType"].as_str()?)?;
    let scheme = main.rest.get(kind.id()).and_then(|settings| settings["derivation"].as_str());
    Some(Holder {
        kind,
        address,
        path: account["path"].as_str().map(str::to_owned),
        scheme: Scheme::ALL.into_iter().find(|known| Some(known.id()) == scheme),
    })
}

impl Wallet {
    /// `None` for watched accounts and for keys in this app, which come first.
    pub fn holder(&self, address: Address) -> Option<Holder> {
        if self.signers.contains(address) { None } else { self.read(|main| holder(main, address)) }
    }

    pub fn can_sign_for(&self, address: Address) -> bool {
        self.signers.contains(address) || self.holder(address).is_some()
    }

    async fn on_device<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Hardware) -> Result<T, Problem> + Send + 'static,
    ) -> RpcResult<T> {
        let hardware = self.hardware.clone();
        let done = tokio::task::spawn_blocking(move || work(&hardware)).await;
        done.map_err(|error| failed(error.to_string()))?.map_err(Into::into)
    }

    async fn with_holder<T: Send + 'static>(
        &self,
        holder: Holder,
        work: impl FnMut(&mut Device, &[u32]) -> Result<T, Problem> + Send + 'static,
    ) -> RpcResult<T> {
        let address = format!("{:?}", holder.address).to_lowercase();
        let known = holder.path.is_some();
        let (path, value) = self.on_device(move |hardware| hardware.with_account(&holder, work)).await?;
        if !known {
            self.update(|main| {
                if let Some(account) = main.accounts.get_mut(&address) {
                    account["path"] = path.into();
                }
            });
        }
        Ok(value)
    }

    /// Accounts of a connected device, with their paths.
    pub async fn hardware_accounts(&self, kind: Kind, scheme: Scheme, start: u32) -> RpcResult<Vec<(String, Address)>> {
        self.update(|main| {
            let settings = main.rest.entry(kind.id()).or_insert_with(|| json!({}));
            settings["derivation"] = scheme.id().into();
        });
        self.on_device(move |hardware| hardware.accounts(kind, scheme, start, 5)).await
    }

    /// The numbering the user chose last.
    pub fn hardware_scheme(&self, kind: Kind) -> Scheme {
        let stored = self.read(|main| main.rest.get(kind.id()).map(|settings| settings["derivation"].clone()));
        let default = if kind == Kind::Ledger { Scheme::Live } else { Scheme::Standard };
        Scheme::ALL.into_iter().find(|scheme| stored.as_ref().is_some_and(|id| id == scheme.id())).unwrap_or(default)
    }

    /// Shows the address on the screen of the device, where no program on this computer can change it.
    pub async fn show_on_device(&self, address: Address) -> RpcResult<()> {
        let holder = self.holder(address).ok_or_else(|| failed("This account is not on a hardware wallet"))?;
        let shown = self.with_holder(holder, |device, path| device.address(path, true)).await?;
        if shown == address { Ok(()) } else { Err(failed("The device showed another address")) }
    }

    /// Names and amounts that a Trezor may show for this transaction.
    async fn definitions(&self, chain: u64, token: Option<Address>) -> Definitions {
        let get = async |file: String| {
            let url = format!("https://data.trezor.io/firmware/definitions/eth/chain-id/{chain}/{file}.dat");
            let (status, bytes) = Ask::get(&url).ok()?.limit(16 * 1024).bytes().await.ok()?;
            status.is_success().then(|| bytes.into())
        };
        let token = async {
            match token {
                Some(token) => get(format!("token-{}", format!("{token:?}").to_lowercase())).await,
                None => None,
            }
        };
        let (network, token) = tokio::join!(get("network".into()), token);
        Definitions { network, token }
    }

    pub(crate) async fn sign_on_device(&self, holder: Holder, tx: Transaction) -> RpcResult<Signed> {
        tx.validate().map_err(failed)?;
        let definitions = match holder.kind {
            Kind::Trezor => self.definitions(tx.chain, tx.to.filter(|_| !tx.data.is_empty())).await,
            Kind::Ledger => Definitions::default(),
        };
        let (account, asked) = (holder.address, tx.clone());
        let signature = self.with_holder(holder, move |device, path| match device {
            Device::Ledger(device) => {
                device.0.show(Prompt::Confirm);
                let (payload, tail) = asked.payload();
                device.sign_transaction(path, &payload, tail)
            }
            Device::Trezor(device) => device.sign_transaction(path, &asked, &definitions),
        });
        let signature = signature.await?;
        tx.complete(|digest| complete(signature, digest, account)).map_err(failed)
    }

    pub(crate) async fn delegate_on_device(&self, holder: Holder, delegation: Delegation) -> RpcResult<Signed> {
        if holder.kind == Kind::Ledger {
            return Err(failed("Saf0o cannot change the code of an account with a Ledger"));
        }
        if delegation.delegate.is_some() && !TREZOR_AMBIRE_CHAINS.contains(&delegation.chain) {
            return Err(failed("The Trezor does not know the Ambire contract on this network"));
        }
        let definitions = self.definitions(delegation.chain, None).await;
        let (account, asked) = (holder.address, delegation.clone());
        let (first, second) = self
            .with_holder(holder, move |device, path| match device {
                Device::Trezor(device) => device.sign_delegation(path, &asked, &definitions),
                Device::Ledger(_) => Err(Problem::Declined),
            })
            .await?;
        let mut signatures = [first, second].into_iter();
        let next = |digest| complete(signatures.next().ok_or("A signature is missing")?, digest, account);
        delegation.complete(account, next).map_err(failed)
    }

    pub(crate) async fn message_on_device(&self, holder: Holder, message: Vec<u8>) -> RpcResult<Signature> {
        let (account, digest) = (holder.address, eip191_hash_message(&message));
        let signature = self.with_holder(holder, move |device, path| match device {
            Device::Ledger(device) => {
                device.0.show(Prompt::Confirm);
                device.sign_message(path, &message)
            }
            Device::Trezor(device) => device.sign_message(path, &message),
        });
        complete(signature.await?, digest, account).map_err(failed)
    }

    pub(crate) async fn typed_on_device(&self, holder: Holder, typed: TypedData) -> RpcResult<Signature> {
        if typed.version == Version::V1 {
            return Err(failed("A hardware wallet cannot sign this old format"));
        }
        let (account, digest) = (holder.address, typed.digest);
        let signature = self.with_holder(holder, move |device, path| match device {
            Device::Ledger(device) => {
                let (domain, message) = typed.hashes().ok_or_else(|| Problem::text("Invalid typed data"))?;
                let message =
                    message.ok_or_else(|| Problem::text("The Ledger cannot sign a message without content"))?;
                device.0.show(Prompt::Confirm);
                device.sign_typed(path, domain, message)
            }
            Device::Trezor(device) => device.sign_typed(path, &typed),
        });
        complete(signature.await?, digest, account).map_err(failed)
    }

    /// Whether this wallet can give an account the Ambire code on a chain.
    pub fn can_upgrade(&self, chain: u64, account: Address) -> bool {
        match self.holder(account) {
            Some(holder) => holder.kind == Kind::Trezor && TREZOR_AMBIRE_CHAINS.contains(&chain),
            None => self.signers.contains(account) && crate::tx::is_allowed_delegate(chain, crate::tx::AMBIRE),
        }
    }
}

/// How an account on a device is stored.
pub(crate) fn mark(account: &mut Value, kind: Kind, path: &str) {
    account["lastSignerType"] = kind.id().into();
    account["path"] = path.into();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_the_ones_of_the_electron_app() {
        let hard = |step: u32| step | 1 << 31;
        assert_eq!(parse_path(&Scheme::Live.path(3)), Some(vec![hard(44), hard(60), hard(3), 0, 0]));
        assert_eq!(parse_path(&Scheme::Standard.path(3)), Some(vec![hard(44), hard(60), hard(0), 0, 3]));
        assert_eq!(parse_path(&Scheme::Legacy.path(3)), Some(vec![hard(44), hard(60), hard(0), 3]));
        assert_eq!(parse_path(&Scheme::Testnet.path(0)), Some(vec![hard(44), hard(1), hard(0), 0, 0]));
        assert_eq!(parse_path("44'/x"), None);
    }
}
