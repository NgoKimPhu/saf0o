//! Persisted state. The JSON has the same shape as the Electron app's `main` state, and fields this code
//! does not know are kept as they are, so a profile survives the move in both directions.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    activity::{Cursor, Seen},
    api::{native_auth::NativeCredential, pairing::Credential, peer_auth::DesktopIdentity},
    assets::Holding,
    history::Record,
    now_ms,
    permission::Permission,
};

type Rest = Map<String, Value>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    pub id: String,
    pub on: bool,
    pub current: String,
    #[serde(default)]
    pub custom: String,
    #[serde(flatten)]
    rest: Rest,
}

impl Endpoint {
    pub fn custom(id: usize, url: &str) -> Self {
        let rest = json!({ "status": "loading", "connected": false, "type": "", "network": "" });
        Self {
            id: format!("rpc-{id}"),
            on: true,
            current: "custom".into(),
            custom: url.into(),
            rest: rest.as_object().cloned().unwrap_or_default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Endpoints {
    pub endpoints: Vec<Endpoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chain {
    pub id: u64,
    pub name: String,
    pub on: bool,
    pub connection: Endpoints,
    #[serde(default)]
    pub is_testnet: bool,
    #[serde(default)]
    pub explorer: String,
    #[serde(flatten)]
    rest: Rest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ByFamily<T> {
    pub ethereum: BTreeMap<String, T>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OriginChain {
    pub id: u64,
    #[serde(rename = "type")]
    family: String,
}

impl OriginChain {
    pub fn new(id: u64) -> Self {
        Self { id, family: "ethereum".into() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub requests: u64,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    pub last_updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Origin {
    pub name: String,
    #[serde(default = "legacy")]
    pub provenance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default)]
    pub session_only: bool,
    pub chain: OriginChain,
    pub session: Session,
}

fn legacy() -> String {
    "legacy".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Main {
    pub networks: ByFamily<Chain>,
    pub networks_meta: ByFamily<Value>,
    #[serde(default)]
    pub origins: BTreeMap<String, Origin>,
    #[serde(default)]
    pub extension_credentials: BTreeMap<String, Credential>,
    #[serde(default)]
    pub native_peer_credentials: BTreeMap<String, NativeCredential>,
    pub desktop_auth_identity: DesktopIdentity,
    #[serde(default)]
    pub permissions: BTreeMap<String, BTreeMap<String, Permission>>,
    #[serde(default)]
    pub blocked_apps: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default)]
    pub accounts: BTreeMap<String, Value>,
    /// Transactions this wallet sent, by request id.
    #[serde(default)]
    pub history: BTreeMap<String, Record>,
    /// Transactions of the accounts that this wallet did not send, newest first.
    #[serde(default)]
    pub seen: Vec<Seen>,
    /// Where the search for those stopped, by network.
    #[serde(default)]
    pub scans: BTreeMap<u64, Cursor>,
    /// Balances by account.
    #[serde(default)]
    pub holdings: BTreeMap<String, Vec<Holding>>,
    #[serde(flatten)]
    pub rest: Rest,
}

impl Default for Main {
    fn default() -> Self {
        let mut defaults: Value =
            serde_json::from_str(include_str!("../assets/networks.json")).expect("bundled networks are valid JSON");
        defaults["desktopAuthIdentity"] = json!(DesktopIdentity::generate(now_ms()));
        serde_json::from_value(defaults).expect("bundled networks match the state")
    }
}

impl Main {
    pub fn chain(&self, id: u64) -> Option<&Chain> {
        self.networks.ethereum.get(&id.to_string())
    }

    pub fn enabled_chains(&self) -> Vec<&Chain> {
        let mut chains: Vec<_> = self.networks.ethereum.values().filter(|chain| chain.on && chain.id > 0).collect();
        chains.sort_unstable_by_key(|chain| chain.id);
        chains
    }

    /// Lowercase address of the account the user has selected.
    pub fn current_account(&self) -> Option<String> {
        let active = |account: &&Value| account["active"] == true;
        let account = self.accounts.values().find(active)?;
        account["address"].as_str().or_else(|| account["id"].as_str()).map(str::to_lowercase)
    }

    pub fn permission(&self, account: &str, origin_id: &str) -> Option<&Permission> {
        self.permissions.get(&account.to_lowercase())?.get(origin_id)
    }
}

/// The state file: one JSON document, replaced atomically, readable by the user only.
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(directory: &Path) -> io::Result<Self> {
        fs::create_dir_all(directory)?;
        Ok(Self { path: directory.join("state.json") })
    }

    /// `None` when there is no file yet. A damaged file is an error: starting empty would hide the user's
    /// accounts and then overwrite them.
    pub fn load(&self) -> io::Result<Option<Main>> {
        let text = match fs::read(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let main: Main = serde_json::from_slice(&text)?;
        if !main.desktop_auth_identity.is_valid() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the stored wallet identity is invalid"));
        }
        Ok(Some(main))
    }

    pub fn save(&self, main: &Main) -> io::Result<()> {
        write_private(&self.path, &serde_json::to_vec(main)?)
    }
}

/// Replaces a file atomically. On Unix only the owner can read it; on Windows the profile folder's ACL applies.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use io::Write;
    let temporary = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_fields_survive_a_round_trip() {
        let mut stored = serde_json::to_value(Main::default()).unwrap();
        stored["addressBook"] = json!({ "0xabc": { "name": "x" } });
        stored["networks"]["ethereum"]["1"]["layer"] = json!("mainnet");
        let main: Main = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(main).unwrap(), stored);
    }

    #[test]
    fn a_damaged_file_is_an_error_and_is_left_alone() {
        let directory = std::env::temp_dir().join(format!("saf0o-{}", uuid::Uuid::new_v4()));
        let store = Store::new(&directory).unwrap();
        assert!(store.load().unwrap().is_none());
        store.save(&Main::default()).unwrap();
        assert!(store.load().unwrap().is_some());
        fs::write(&store.path, "{\"networks\":").unwrap();
        assert!(store.load().is_err());
        assert_eq!(fs::read_to_string(&store.path).unwrap(), "{\"networks\":");
        fs::remove_dir_all(directory).unwrap();
    }
}
