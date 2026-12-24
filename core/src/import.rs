//! Copies the Electron app's profile into a new one. The old profile is only read, so that app keeps working.

use std::{fs, io, path::Path};

use base64::{Engine, prelude::BASE64_STANDARD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde_json::{Value, json};

use crate::{
    api::peer_auth::DesktopIdentity,
    now_ms,
    secrets::{self, Secrets, is_key},
    signers::{Stored, os},
    state::{Main, Store},
};

/// The only state version this code knows. The last Electron release writes it.
pub(crate) const VERSION: u64 = 77;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Records of the Electron app's own windows and transaction tracking, which mean nothing here.
const DROPPED: [&str; 13] = [
    "_version",
    "accountActivityCursors",
    "activityTransactionReferences",
    "balances",
    "dapp",
    "dapps",
    "frames",
    "inventory",
    "ipfs",
    "openDapps",
    "operationLifecycles",
    "rates",
    "walletCallBatches",
];

/// Name here, file and format of the API keys the old app stored.
const SERVICE_KEYS: [(&str, &str, &str); 2] = [
    (secrets::ETHERSCAN, ".etherscan-v2-api-key.json", "saf0o-contract-verification-credential-payload"),
    (secrets::ALCHEMY, ".alchemy-api-key.json", "saf0o-token-import-credential-payload"),
];

/// A profile that was read and checked, but not written yet.
pub struct Import {
    pub main: Main,
    signers: Vec<Stored>,
    /// API keys of outside services, by name.
    keys: Vec<(&'static str, String)>,
    /// Signer files that could not be read. Their accounts cannot sign in the new app.
    pub unreadable: Vec<String>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_json(path: &Path) -> io::Result<Value> {
    if fs::metadata(path)?.len() > MAX_FILE_BYTES {
        return Err(invalid("the file is too large"));
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

/// The state in the configuration of the Electron app. A backup has no identity for browsers, so it gets a new one.
fn state_of(mut config: Value, new_identity: bool) -> io::Result<Main> {
    let versions = config["main"]["__"].as_object_mut().ok_or_else(|| invalid("no wallet state in the profile"))?;
    let newest = versions.keys().filter_map(|version| version.parse::<u64>().ok()).max();
    if newest != Some(VERSION) {
        return Err(invalid("the profile has another version. Open it once in the newest old app, then try again"));
    }
    let mut state = versions[&VERSION.to_string()]["main"].take();
    if let Some(state) = state.as_object_mut() {
        state.retain(|field, _| !DROPPED.contains(&field.as_str()));
        if new_identity {
            state.insert("desktopAuthIdentity".into(), json!(DesktopIdentity::generate(now_ms())));
        }
    }
    let main: Main = serde_json::from_value(state)?;
    if !main.desktop_auth_identity.is_valid() {
        return Err(invalid("the stored wallet identity is invalid"));
    }
    Ok(main)
}

/// The profile in a backup.
pub(crate) fn restored(config: Value, signers: Vec<(String, Value)>) -> io::Result<Import> {
    let mut import = Import { main: state_of(config, true)?, signers: vec![], keys: vec![], unreadable: vec![] };
    for (id, signer) in signers {
        match Stored::parse(&serde_json::to_vec(&signer)?, &id) {
            Ok(signer) => import.signers.push(signer),
            Err(_) => import.unreadable.push(format!("{id}.json")),
        }
    }
    Ok(import)
}

/// Reads the profile in `old` without changing it.
pub fn read(old: &Path) -> io::Result<Import> {
    let mut import = Import {
        main: state_of(read_json(&old.join("config.json"))?, false)?,
        signers: vec![],
        keys: vec![],
        unreadable: vec![],
    };
    // The old app kept these in the state file.
    if let Some(Value::Array(keys)) = import.main.rest.remove("simulationRpcKeys") {
        let keys: Vec<&str> = keys.iter().filter_map(Value::as_str).filter(|key| is_key(key)).collect();
        if !keys.is_empty() {
            import.keys.push((secrets::DRPC, keys.join(",")));
        }
    }
    let key = std::cell::LazyCell::new(|| storage_key(old));
    for (name, file, format) in SERVICE_KEYS {
        if !old.join(file).exists() {
            continue;
        }
        let read = || {
            let key = key.as_ref().map_err(|error| invalid(&error.to_string()))?;
            let payload = open_payload(&read_json(&old.join(file))?, format, &file[1..file.len() - 5], key)?;
            payload["apiKey"].as_str().filter(|key| is_key(key)).map(str::to_owned).ok_or_else(|| invalid("no key"))
        };
        match read() {
            Ok(value) => import.keys.push((name, value)),
            Err(error) => {
                log::error!("could not import an API key: {error}");
                import.unreadable.push(format!("The API key of {name}"));
            }
        }
    }
    let entries = match fs::read_dir(old.join("signers")) {
        Ok(entries) => entries.collect::<io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => vec![],
        Err(error) => return Err(error),
    };
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json").filter(|id| !id.starts_with('.')) else { continue };
        let signer = (|| {
            let mut file = read_json(&entry.path())?;
            if file["format"] == "saf0o-os-protected-signer" {
                let key = key.as_ref().map_err(|error| invalid(&error.to_string()))?;
                file = open_wrapper(&file, &name, key)?;
            }
            Stored::parse(&serde_json::to_vec(&file)?, id)
        })();
        match signer {
            Ok(signer) => import.signers.push(signer),
            Err(error) => {
                log::error!("could not import a signer file: {error}");
                import.unreadable.push(name);
            }
        }
    }
    Ok(import)
}

impl Import {
    /// What the user must import again: the accounts of each unreadable signer file, or else the file's name.
    pub fn lost_accounts(&self) -> Vec<String> {
        let accounts = |file: &String| {
            let id = file.trim_end_matches(".json");
            let held = self.main.accounts.values().filter(|account| account["signer"] == id);
            let label = |account: &Value| {
                let text = |field: &str| account[field].as_str().unwrap_or_default().to_owned();
                format!("{} {}", text("name"), text("address")).trim().to_owned()
            };
            let labels: Vec<String> = held.map(label).collect();
            if labels.is_empty() { vec![file.clone()] } else { labels }
        };
        self.unreadable.iter().flat_map(accounts).collect()
    }

    pub fn signer_count(&self) -> usize {
        self.signers.len()
    }

    /// Writes the new profile. The state comes last: without it, the next start offers the import again.
    pub fn write(&self, new: &Path) -> io::Result<()> {
        let store = Store::new(new)?;
        if store.load()?.is_some() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "there is a profile already"));
        }
        let directory = new.join("signers");
        fs::create_dir_all(&directory)?;
        for signer in &self.signers {
            signer.save(&directory)?;
        }
        let secrets = Secrets::open(new);
        for (name, value) in &self.keys {
            secrets.set(name, value)?;
        }
        store.save(&self.main)
    }
}

/// The key of Electron's `safeStorage`. Windows protects it for the current user.
fn storage_key(old: &Path) -> io::Result<Vec<u8>> {
    let state = read_json(&old.join("Local State"))?;
    let sealed = state["os_crypt"]["encrypted_key"].as_str().and_then(|key| BASE64_STANDARD.decode(key).ok());
    let sealed = sealed.ok_or_else(|| invalid("the profile has no storage key"))?;
    os::unprotect(sealed.strip_prefix(b"DPAPI").ok_or_else(|| invalid("unknown storage key format"))?)
}

fn decode(value: &Value) -> io::Result<Vec<u8>> {
    value.as_str().and_then(|text| BASE64_STANDARD.decode(text).ok()).ok_or_else(|| invalid("damaged protected file"))
}

fn open_payload(file: &Value, format: &str, name: &str, key: &[u8]) -> io::Result<Value> {
    let payload: Value = serde_json::from_slice(&decrypt(&decode(&file["ciphertext"])?, key)?)?;
    if payload["format"] != format || payload["version"] != 1 || payload["name"] != name {
        return Err(invalid("the protected data belongs to another file"));
    }
    Ok(payload)
}

fn open_wrapper(file: &Value, name: &str, key: &[u8]) -> io::Result<Value> {
    let payload = open_payload(file, "saf0o-os-protected-signer-payload", name, key)?;
    Ok(serde_json::from_slice(&decode(&payload["bytes"])?)?)
}

/// `v10`, a 12-byte nonce, then AES-256-GCM.
fn decrypt(sealed: &[u8], key: &[u8]) -> io::Result<Vec<u8>> {
    let open = || {
        let (nonce, sealed) = sealed.strip_prefix(b"v10")?.split_first_chunk::<12>()?;
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).ok()?);
        let mut bytes = sealed.to_vec();
        let length = key.open_in_place(Nonce::assume_unique_for_key(*nonce), Aad::empty(), &mut bytes).ok()?.len();
        bytes.truncate(length);
        Some(bytes)
    };
    open().ok_or_else(|| invalid("the protected signer could not be decrypted"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{keys::tests::vectors, signers::Signers};
    use std::path::PathBuf;

    fn wrap(name: &str, signer: &Value, key: &[u8]) -> Value {
        let payload = json!({
            "format": "saf0o-os-protected-signer-payload", "version": 1, "name": name,
            "bytes": BASE64_STANDARD.encode(signer.to_string()),
        });
        let mut bytes = payload.to_string().into_bytes();
        let aead = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).unwrap());
        aead.seal_in_place_append_tag(Nonce::assume_unique_for_key([7; 12]), Aad::empty(), &mut bytes).unwrap();
        let sealed = [b"v10".as_slice(), &[7; 12], &bytes].concat();
        json!({ "format": "saf0o-os-protected-signer", "version": 1, "ciphertext": BASE64_STANDARD.encode(sealed) })
    }

    /// An old profile with one signer. Returns its folder, the signer's id and its password.
    fn old_profile(version: u64, protect: impl Fn(&str, Value) -> Value) -> (PathBuf, String, String) {
        let secrets = vectors().0["secrets"].clone();
        let (id, password) = (secrets["id"].as_str().unwrap(), secrets["password"].as_str().unwrap());
        let folder = std::env::temp_dir().join(format!("saf0o-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(folder.join("signers")).unwrap();
        let mut state = serde_json::to_value(Main::default()).unwrap();
        state["addressBook"] = json!({ "a": 1 });
        state["frames"] = json!({ "a": 1 });
        let config = json!({ "main": { "__": { version.to_string(): { "main": state }, "12": {} } } });
        fs::write(folder.join("config.json"), config.to_string()).unwrap();
        let signer =
            json!({ "id": id, "addresses": secrets["addresses"], "type": "seed", "encryptedSeed": secrets["legacy"] });
        let file = protect(&format!("{id}.json"), signer);
        fs::write(folder.join("signers").join(format!("{id}.json")), file.to_string()).unwrap();
        fs::write(folder.join("signers/.os-signer-protection.json"), "{}").unwrap();
        (folder, id.into(), password.into())
    }

    fn check(old: PathBuf, id: &str, password: &str) {
        let config = fs::read(old.join("config.json")).unwrap();
        let signer = fs::read(old.join("signers").join(format!("{id}.json"))).unwrap();
        let import = read(&old).unwrap();
        assert_eq!((import.signer_count(), import.unreadable.len()), (1, 0));
        assert_eq!(import.main.rest["addressBook"], json!({ "a": 1 }));
        assert!(!import.main.rest.contains_key("frames"));
        let new = old.join("new");
        import.write(&new).unwrap();
        assert!(import.write(&new).is_err(), "a second import must not replace a profile in use");
        Signers::open(&new).unwrap().unlock(id, password).unwrap();
        assert_eq!(fs::read(old.join("config.json")).unwrap(), config);
        assert_eq!(fs::read(old.join("signers").join(format!("{id}.json"))).unwrap(), signer);
        fs::remove_dir_all(old).unwrap();
    }

    #[test]
    fn an_imported_signer_unlocks_and_the_old_profile_is_unchanged() {
        let (old, id, password) = old_profile(VERSION, |_, signer| signer);
        check(old, &id, &password);
    }

    #[test]
    #[cfg(windows)]
    fn a_protected_signer_is_imported() {
        let key = [9; 32];
        let (old, id, password) = old_profile(VERSION, |name, signer| wrap(name, &signer, &key));
        let sealed = [b"DPAPI".as_slice(), &os::protect(&key).unwrap().unwrap()].concat();
        let state = json!({ "os_crypt": { "encrypted_key": BASE64_STANDARD.encode(sealed) } });
        fs::write(old.join("Local State"), state.to_string()).unwrap();
        check(old, &id, &password);
    }

    #[test]
    fn keys_that_were_not_copied_are_named_by_their_accounts() {
        let (old, id, _) = old_profile(VERSION, |_, _| json!({ "damaged": true }));
        fs::write(old.join("signers/unknown.json"), "{").unwrap();
        let mut import = read(&old).unwrap();
        import.main.accounts.insert("0xaa".into(), json!({ "name": "Savings", "address": "0xaa", "signer": id }));
        import.main.accounts.insert("0xbb".into(), json!({ "name": "Other", "address": "0xbb", "signer": "x" }));
        let mut lost = import.lost_accounts();
        lost.sort();
        assert_eq!(lost, ["Savings 0xaa", "unknown.json"]);
        fs::remove_dir_all(old).unwrap();
    }

    #[test]
    fn a_protected_signer_is_tied_to_its_name_and_key() {
        let wrapped = wrap("a.json", &json!({ "x": 1 }), &[9; 32]);
        assert_eq!(open_wrapper(&wrapped, "a.json", &[9; 32]).unwrap(), json!({ "x": 1 }));
        assert!(open_wrapper(&wrapped, "b.json", &[9; 32]).is_err());
        assert!(open_wrapper(&wrapped, "a.json", &[8; 32]).is_err());
    }

    #[test]
    fn problems_are_reported_not_hidden() {
        let (old, ..) = old_profile(VERSION, |_, _| json!({ "id": "other" }));
        let import = read(&old).unwrap();
        assert_eq!((import.signer_count(), import.unreadable.len()), (0, 1));
        fs::remove_dir_all(old).unwrap();
        let (old, ..) = old_profile(VERSION + 1, |_, signer| signer);
        assert!(read(&old).is_err());
        fs::remove_dir_all(old).unwrap();
    }
}
