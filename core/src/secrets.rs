//! API keys of outside services. They are no account keys, but they are the user's: Windows encrypts them for the
//! current user, and elsewhere only the user can read the file. They never enter the state file or the log.

use std::{collections::BTreeMap, fs, io, path::PathBuf, sync::Mutex};

use base64::{Engine, prelude::BASE64_STANDARD};
use serde::{Deserialize, Serialize};

use crate::{signers::os, state::write_private};

pub const ETHERSCAN: &str = "etherscan";
pub const ALCHEMY: &str = "alchemy";
/// Several keys, separated by commas.
pub const DRPC: &str = "drpc";

#[derive(Clone, Serialize, Deserialize)]
struct Sealed {
    protected: bool,
    value: String,
}

pub struct Secrets {
    path: PathBuf,
    sealed: Mutex<BTreeMap<String, Sealed>>,
}

pub fn is_key(text: &str) -> bool {
    (16..=128).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Secrets {
    pub fn open(directory: &std::path::Path) -> Self {
        let path = directory.join("services.json");
        let read = fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok());
        Self { path, sealed: Mutex::new(read.unwrap_or_default()) }
    }

    pub fn get(&self, name: &str) -> Option<String> {
        let sealed = self.sealed.lock().unwrap().get(name)?.clone();
        let bytes = BASE64_STANDARD.decode(sealed.value).ok()?;
        String::from_utf8(if sealed.protected { os::unprotect(&bytes).ok()? } else { bytes }).ok()
    }

    pub fn has(&self, name: &str) -> bool {
        self.sealed.lock().unwrap().contains_key(name)
    }

    /// Stores a key, or removes it when `value` is empty.
    pub fn set(&self, name: &str, value: &str) -> io::Result<()> {
        let mut sealed = self.sealed.lock().unwrap();
        let mut next = sealed.clone();
        if value.is_empty() {
            next.remove(name);
        } else {
            if !value.split(',').all(is_key) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "This is not an API key"));
            }
            let (protected, bytes) = match os::protect(value.as_bytes())? {
                Some(bytes) => (true, bytes),
                None => (false, value.into()),
            };
            next.insert(name.into(), Sealed { protected, value: BASE64_STANDARD.encode(bytes) });
        }
        write_private(&self.path, &serde_json::to_vec(&next)?)?;
        *sealed = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_survive_a_restart_and_can_be_removed() {
        let folder = std::env::temp_dir().join(format!("saf0o-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&folder).unwrap();
        let secrets = Secrets::open(&folder);
        assert!(secrets.set(ETHERSCAN, "with space, and more").is_err());
        secrets.set(ETHERSCAN, "ABCDEFGHIJKLMNOP1234").unwrap();
        assert_eq!(Secrets::open(&folder).get(ETHERSCAN).as_deref(), Some("ABCDEFGHIJKLMNOP1234"));
        #[cfg(windows)]
        assert!(
            !fs::read_to_string(folder.join("services.json")).unwrap().contains(&BASE64_STANDARD.encode("ABCDEFGHI"))
        );
        secrets.set(ETHERSCAN, "").unwrap();
        assert!(!Secrets::open(&folder).has(ETHERSCAN));
        fs::remove_dir_all(folder).unwrap();
    }
}
