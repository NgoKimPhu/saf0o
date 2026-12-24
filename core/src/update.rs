//! New versions of this app, from the releases of the owner's repository. A release counts only with a signature of
//! the owner's key, so neither GitHub nor somebody with access to the repository can send another program.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{Engine, prelude::BASE64_STANDARD};
use reqwest::StatusCode;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Wallet,
    rpc::{RpcError, RpcResult},
    state::write_private,
    wallet::Event,
    web::{Ask, Problem},
};

const RELEASES: &str = "https://github.com/NgoKimPhu/saf0o/releases";
const MAX_PROGRAM: u64 = 128 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    file: String,
    size: u64,
    sha256: String,
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

/// The owner's Ed25519 key, set when the app is built (`scripts/release.sh`). Other builds never look for updates.
fn owner_key() -> Option<Vec<u8>> {
    #[cfg(debug_assertions)]
    let key = std::env::var("SAF0O_UPDATE_KEY").ok();
    #[cfg(not(debug_assertions))]
    let key = option_env!("SAF0O_UPDATE_KEY");
    BASE64_STANDARD.decode(key?).ok().filter(|key| key.len() == 32)
}

/// Three plain numbers. Nothing else is a release.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let parts: Vec<_> = version.split('.').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    let numbers: [u64; 3] = parts.try_into().ok()?;
    (numbers.map(|number| number.to_string()).join(".") == version).then_some(numbers)
}

/// The update in a signed list, if it is newer than this version. An older one is never offered: somebody could
/// use the owner's old signature to bring back a known hole.
fn read(list: &[u8], signature: &[u8], key: &[u8], current: &str, system: &str) -> Option<Update> {
    UnparsedPublicKey::new(&ED25519, key).verify(list, signature).ok()?;
    let list: Value = serde_json::from_slice(list).ok()?;
    let version = list["version"].as_str().filter(|_| list["app"] == "saf0o")?;
    if numbers(version)? <= numbers(current)? {
        return None;
    }
    let entry = &list["files"][system];
    let file = entry["name"].as_str()?;
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"._-".contains(&byte);
    let update = Update {
        version: version.into(),
        file: file.into(),
        size: entry["size"].as_u64()?,
        sha256: entry["sha256"].as_str()?.into(),
    };
    (file.bytes().all(is_plain) && update.size <= MAX_PROGRAM).then_some(update)
}

/// GitHub sends downloads through several addresses. Each has to be a listed host.
async fn download(url: String, limit: usize, timeout: Duration) -> Result<Vec<u8>, Problem> {
    let mut url = url;
    for _ in 0..4 {
        let mut ask = Ask::get(&url)?.limit(limit);
        ask.timeout = timeout;
        let answer = ask.follow().await?;
        match answer {
            (StatusCode::OK, _, bytes) => return Ok(bytes),
            (_, Some(next), _) => url = next,
            (status, ..) => return Err(Problem::Status(status)),
        }
    }
    Err(Problem::Failed)
}

fn beside(program: &Path, ending: &str) -> PathBuf {
    let mut path = program.as_os_str().to_owned();
    path.push(ending);
    path.into()
}

/// Puts the new program in the place of the running one, which Windows allows only by renaming.
fn replace(program: &Path, bytes: &[u8]) -> io::Result<()> {
    let (new, old) = (beside(program, ".new"), beside(program, ".old"));
    write_private(&new, bytes)?;
    #[cfg(unix)]
    fs::set_permissions(&new, fs::metadata(program)?.permissions())?;
    fs::rename(program, &old)?;
    fs::rename(&new, program).inspect_err(|_| {
        let _ = fs::rename(&old, program);
    })
}

/// Removes the last version, once this one runs.
pub fn clean(program: &Path) {
    let _ = fs::remove_file(beside(program, ".old"));
}

impl Wallet {
    /// Looks for a newer version. `asked`: the user wants to know now, so a skipped version counts too.
    pub async fn check_update(&self, current: &str, asked: bool) -> RpcResult<Option<Update>> {
        let Some(key) = owner_key() else {
            return if asked { Err(failed("This build does not look for updates")) } else { Ok(None) };
        };
        let get =
            |file: &str| download(format!("{RELEASES}/latest/download/{file}"), 64 * 1024, Duration::from_secs(20));
        let answers = tokio::try_join!(get("update.json"), get("update.json.sig"));
        let (list, signature) = answers.map_err(|_| failed("The list of versions could not be read"))?;
        if UnparsedPublicKey::new(&ED25519, &key).verify(&list, &signature).is_err() {
            log::error!("the list of versions has a wrong signature");
            return Err(failed("The list of versions has a wrong signature"));
        }
        let system = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        let update = read(&list, &signature, &key, current, &system);
        let update = update.filter(|update| asked || !self.skipped_versions().contains(&update.version));
        self.set_offered(update.clone());
        Ok(update)
    }

    fn set_offered(&self, update: Option<Update>) {
        *self.offered.lock().unwrap() = update;
        self.emit(Event::Changed);
    }

    /// For pictures of the screen.
    #[cfg(debug_assertions)]
    pub fn pretend_update(&self, version: &str) {
        let update = Update { version: version.into(), file: String::new(), size: 0, sha256: String::new() };
        self.set_offered(Some(update));
    }

    pub fn offered_update(&self) -> Option<Update> {
        self.offered.lock().unwrap().clone()
    }

    fn skipped_versions(&self) -> Vec<String> {
        let skipped = self.read(|main| main.rest.get("updater").map(|updater| updater["dontRemind"].clone()));
        skipped.and_then(|skipped| serde_json::from_value(skipped).ok()).unwrap_or_default()
    }

    /// Never offers this version again.
    pub fn skip_update(&self) {
        let Some(update) = self.offered_update() else { return };
        let mut skipped = self.skipped_versions();
        skipped.push(update.version);
        self.update(|main| main.rest.insert("updater".into(), json!({ "dontRemind": skipped })));
        self.set_offered(None);
    }

    /// Downloads the offered version and puts it in the place of `program`. The caller starts it.
    pub async fn install_update(&self, program: PathBuf) -> RpcResult<()> {
        let update = self.offered_update().ok_or_else(|| failed("There is no update"))?;
        let url = format!("{RELEASES}/download/v{}/{}", update.version, update.file);
        let size = usize::try_from(update.size).map_err(|_| failed("The update is too large"))?;
        let bytes = download(url, size, Duration::from_secs(600)).await;
        let bytes = bytes.map_err(|_| failed("The update could not be downloaded. Try again"))?;
        if bytes.len() != size || hex(&bytes) != update.sha256 {
            return Err(failed("The downloaded file is not the signed one. Nothing was installed"));
        }
        let replaced = tokio::task::spawn_blocking(move || replace(&program, &bytes)).await;
        let replaced = replaced.map_err(|error| failed(error.to_string()))?;
        replaced.map_err(|error| failed(format!("The update could not be installed: {error}")))
    }
}

fn hex(bytes: &[u8]) -> String {
    alloy_primitives::hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn only_a_newer_version_with_the_owners_signature_counts() {
        let owner = Ed25519KeyPair::from_seed_unchecked(&[1; 32]).unwrap();
        let other = Ed25519KeyPair::from_seed_unchecked(&[2; 32]).unwrap();
        let list = |version: &str, name: &str| {
            json!({ "app": "saf0o", "version": version, "files": { "x": { "name": name, "size": 3, "sha256": "" } } })
                .to_string()
                .into_bytes()
        };
        let read = |list: &[u8], signer: &Ed25519KeyPair| {
            read(list, signer.sign(list).as_ref(), owner.public_key().as_ref(), "1.9.0", "x")
        };
        assert_eq!(read(&list("1.10.0", "a.exe"), &owner).unwrap().version, "1.10.0");
        assert_eq!(read(&list("1.10.0", "a.exe"), &other), None);
        for version in ["1.9.0", "1.8.9", "0.99.0", "2", "2.0.0-beta", "02.0.0", "+2.0.0"] {
            assert_eq!(read(&list(version, "a.exe"), &owner), None, "{version}");
        }
        assert_eq!(read(&list("2.0.0", "../evil/a.exe"), &owner), None);
    }
}
