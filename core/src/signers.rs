//! Software signers: one file each, in the format of the Electron app. On Windows the file is also encrypted
//! for the current Windows user, so a copied file is useless elsewhere even with the password.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use alloy_primitives::Address;
use base64::{Engine, prelude::BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    keys::{Key, Secret, signer_id},
    rpc::RpcError,
    state::write_private,
};

const WRAPPER: &str = "saf0o-native-dpapi";
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const MIN_PASSWORD_LENGTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Ring,
    Seed,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Stored {
    id: String,
    /// Kept in the letter case they were created with, because the id is a hash of this text.
    addresses: Vec<String>,
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_keys: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_seed: Option<Value>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

impl Stored {
    fn new(secret: &Secret, password: &str) -> Option<Self> {
        let kind = match secret {
            Secret::Seed(_) => Kind::Seed,
            Secret::Keys(_) => Kind::Ring,
        };
        let text = |address: Address| match kind {
            Kind::Seed => address.to_string(),
            Kind::Ring => format!("{address:?}").to_lowercase(),
        };
        let addresses: Vec<String> = secret.addresses()?.into_iter().map(text).collect();
        let mut stored = Self {
            id: signer_id(&addresses),
            addresses,
            kind,
            encrypted_keys: None,
            encrypted_seed: None,
            rest: Map::new(),
        };
        *stored.secret_mut() = Some(json!(secret.encrypt(password)));
        Some(stored)
    }

    fn secret_mut(&mut self) -> &mut Option<Value> {
        match self.kind {
            Kind::Ring => &mut self.encrypted_keys,
            Kind::Seed => &mut self.encrypted_seed,
        }
    }

    /// Reads a file and checks that its name, id and addresses belong together.
    pub(crate) fn parse(bytes: &[u8], name: &str) -> io::Result<Self> {
        let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
        let value: Value = serde_json::from_slice(bytes)?;
        let mut stored: Self = if value["format"] == WRAPPER {
            let sealed = value["ciphertext"].as_str().and_then(|text| BASE64_STANDARD.decode(text).ok());
            let opened = os::unprotect(&sealed.ok_or_else(|| invalid("damaged signer file"))?)?;
            serde_json::from_slice(&opened)?
        } else {
            serde_json::from_value(value)?
        };
        let valid = stored.id == name && stored.id == signer_id(&stored.addresses) && stored.secret_mut().is_some();
        if valid { Ok(stored) } else { Err(invalid("the signer file does not match its name or addresses")) }
    }

    pub(crate) fn save(&self, directory: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self)?;
        let bytes = match os::protect(&bytes)? {
            Some(sealed) => {
                serde_json::to_vec(&json!({ "format": WRAPPER, "ciphertext": BASE64_STANDARD.encode(sealed) }))?
            }
            None => bytes,
        };
        write_private(&directory.join(format!("{}.json", self.id)), &bytes)
    }

    fn index_of(&self, address: Address) -> Option<u32> {
        let index = self.addresses.iter().position(|text| text.parse() == Ok(address))?;
        index.try_into().ok()
    }
}

struct Signer {
    stored: Stored,
    /// Present while unlocked.
    secret: Option<Secret>,
}

/// What screens may show about a signer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub id: String,
    pub kind: Kind,
    pub addresses: Vec<String>,
    pub locked: bool,
}

pub struct Signers {
    directory: PathBuf,
    list: Mutex<Vec<Signer>>,
}

fn failed(message: &str) -> RpcError {
    RpcError::new(-32000, message)
}

/// Whether a password is easy to guess offline. The user can take it anyway, but must say so.
pub fn is_weak(password: &str) -> bool {
    let length = password.chars().count();
    let digits = password.chars().all(|c| c.is_ascii_digit());
    let distinct = password.chars().collect::<std::collections::HashSet<_>>().len();
    length < 12 || digits || distinct < 5
}

impl Signers {
    /// Files that cannot be read are skipped and left alone; the others stay usable.
    pub fn open(profile: &Path) -> io::Result<Self> {
        let directory = profile.join("signers");
        fs::create_dir_all(&directory)?;
        #[cfg(unix)]
        fs::set_permissions(&directory, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let mut list = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            match read(&path) {
                Ok(stored) => list.push(Signer { stored, secret: None }),
                Err(error) => log::error!("could not read a signer file: {error}"),
            }
        }
        Ok(Self { directory, list: Mutex::new(list) })
    }

    pub fn list(&self) -> Vec<Summary> {
        let summary = |signer: &Signer| Summary {
            id: signer.stored.id.clone(),
            kind: signer.stored.kind,
            addresses: signer.stored.addresses.clone(),
            locked: signer.secret.is_none(),
        };
        self.list.lock().unwrap().iter().map(summary).collect()
    }

    /// Stores a new signer and leaves it unlocked. Slow: it hashes the password.
    pub fn add(&self, secret: Secret, password: &str) -> Result<Summary, RpcError> {
        if password.chars().count() < MIN_PASSWORD_LENGTH {
            return Err(failed("The password is too short"));
        }
        let stored = Stored::new(&secret, password).ok_or_else(|| failed("Invalid key"))?;
        let mut list = self.list.lock().unwrap();
        if list.iter().any(|signer| signer.stored.id == stored.id) {
            return Err(failed("This account already exists"));
        }
        stored.save(&self.directory).map_err(|error| failed(&format!("Could not save the signer: {error}")))?;
        list.push(Signer { stored, secret: Some(secret) });
        drop(list);
        self.list().pop().ok_or_else(|| failed("Could not add the signer"))
    }

    /// Name and content of each signer file, for a backup. The user's password still encrypts them, but the
    /// protection of this computer does not.
    pub(crate) fn files(&self) -> Result<Vec<(String, Vec<u8>)>, RpcError> {
        let file =
            |signer: &Signer| Some((format!("{}.json", signer.stored.id), serde_json::to_vec(&signer.stored).ok()?));
        let list = self.list.lock().unwrap();
        list.iter().map(file).collect::<Option<_>>().ok_or_else(|| failed("Could not read the signers"))
    }

    /// Slow: it hashes the password.
    pub fn unlock(&self, id: &str, password: &str) -> Result<(), RpcError> {
        let find = |list: &mut Vec<Signer>| list.iter().position(|signer| signer.stored.id == id);
        let mut stored = {
            let mut list = self.list.lock().unwrap();
            let index = find(&mut list).ok_or_else(|| failed("Unknown signer"))?;
            list[index].stored.clone()
        };
        let wrong = || failed("Invalid password");
        let encrypted = stored.secret_mut().clone().ok_or_else(wrong)?;
        let secret = Secret::decrypt(&encrypted, password).ok_or_else(wrong)?;
        // Nothing may be signed with a key other than the one the screen names.
        let addresses = secret.addresses().ok_or_else(wrong)?;
        if stored.addresses.len() != addresses.len()
            || addresses.iter().zip(&stored.addresses).any(|(address, text)| text.parse() != Ok(*address))
        {
            return Err(wrong());
        }
        // The oldest format has no protection against changes, so it is replaced on first use.
        if encrypted.is_string() {
            *stored.secret_mut() = Some(json!(secret.encrypt(password)));
            stored.save(&self.directory).map_err(|_| failed("Unable to upgrade signer encryption"))?;
        }
        let mut list = self.list.lock().unwrap();
        let index = find(&mut list).ok_or_else(|| failed("Unknown signer"))?;
        list[index] = Signer { stored, secret: Some(secret) };
        Ok(())
    }

    /// Locks one signer, or all of them.
    pub fn lock(&self, id: Option<&str>) {
        for signer in &mut *self.list.lock().unwrap() {
            if id.is_none_or(|id| id == signer.stored.id) {
                signer.secret = None;
            }
        }
    }

    pub fn remove(&self, id: &str) -> io::Result<()> {
        let mut list = self.list.lock().unwrap();
        if let Some(index) = list.iter().position(|signer| signer.stored.id == id) {
            fs::remove_file(self.directory.join(format!("{id}.json")))?;
            list.remove(index);
        }
        Ok(())
    }

    pub fn contains(&self, address: Address) -> bool {
        self.list.lock().unwrap().iter().any(|signer| signer.stored.index_of(address).is_some())
    }

    /// Runs `sign` with the key of an address. Several signers may hold the same address; an unlocked one wins.
    pub fn with_key<T>(&self, address: Address, sign: impl FnOnce(&Key) -> T) -> Result<T, RpcError> {
        let list = self.list.lock().unwrap();
        let mut found = list.iter().filter_map(|signer| Some((signer, signer.stored.index_of(address)?))).peekable();
        if found.peek().is_none() {
            return Err(failed("Watch-only accounts cannot sign"));
        }
        let key = found
            .find_map(|(signer, index)| Some(signer.secret.as_ref()?.key(index)))
            .ok_or_else(|| failed("Signer locked"))?
            .filter(|key| key.address() == address)
            .ok_or_else(|| failed("Unable to verify address"))?;
        Ok(sign(&key))
    }
}

fn read(path: &Path) -> io::Result<Stored> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a regular file of a sensible size"));
    }
    Stored::parse(&fs::read(path)?, path.file_stem().and_then(|name| name.to_str()).unwrap_or_default())
}

#[cfg(windows)]
pub mod os {
    //! Windows data protection (DPAPI), bound to the current Windows user.
    use std::{io, ptr, slice};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData},
    };

    fn run(
        input: &[u8],
        call: impl FnOnce(&CRYPT_INTEGER_BLOB, &mut CRYPT_INTEGER_BLOB) -> i32,
    ) -> io::Result<Vec<u8>> {
        let length = input.len().try_into().map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let input = CRYPT_INTEGER_BLOB { cbData: length, pbData: input.as_ptr().cast_mut() };
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };
        if call(&input, &mut output) == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: on success the API returns a buffer of `cbData` bytes that the caller frees with LocalFree.
        unsafe {
            let bytes = slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            ptr::write_bytes(output.pbData, 0, output.cbData as usize);
            LocalFree(output.pbData.cast());
            Ok(bytes)
        }
    }

    pub fn protect(bytes: &[u8]) -> io::Result<Option<Vec<u8>>> {
        // SAFETY: both blobs are valid for the call, and the optional pointers may be null.
        run(bytes, |input, output| unsafe {
            CryptProtectData(
                input,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                output,
            )
        })
        .map(Some)
    }

    pub fn unprotect(bytes: &[u8]) -> io::Result<Vec<u8>> {
        // SAFETY: as above.
        run(bytes, |input, output| unsafe {
            CryptUnprotectData(
                input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                output,
            )
        })
    }
}

#[cfg(not(windows))]
pub mod os {
    //! No system protection here, like in the Electron app: the password alone encrypts the keys.
    use std::io;

    pub fn protect(_: &[u8]) -> io::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    pub fn unprotect(_: &[u8]) -> io::Result<Vec<u8>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "this signer file belongs to a Windows user"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::tests::vectors;

    fn profile() -> PathBuf {
        std::env::temp_dir().join(format!("saf0o-{}", uuid::Uuid::new_v4()))
    }

    const PASSWORD: &str = "correct horse";

    #[test]
    fn a_locked_signer_never_signs_and_survives_a_restart() {
        let profile = profile();
        let signers = Signers::open(&profile).unwrap();
        let added = signers.add(Secret::Keys(vec![[7; 32]]), PASSWORD).unwrap();
        #[cfg(unix)]
        {
            // Other users of this computer must not even see which keys exist.
            let mode = |path: PathBuf| std::os::unix::fs::MetadataExt::mode(&fs::metadata(path).unwrap()) & 0o777;
            assert_eq!(mode(profile.join("signers")), 0o700);
            assert_eq!(mode(profile.join(format!("signers/{}.json", added.id))), 0o600);
        }
        assert!(signers.add(Secret::Keys(vec![[7; 32]]), PASSWORD).is_err());
        let address = added.addresses[0].parse().unwrap();
        assert_eq!(signers.with_key(address, Key::address).unwrap(), address);

        let signers = Signers::open(&profile).unwrap();
        assert_eq!(signers.with_key(address, |_| ()).unwrap_err().message, "Signer locked");
        assert!(signers.unlock(&added.id, "wrong password").is_err());
        assert!(signers.with_key(address, |_| ()).is_err());
        signers.unlock(&added.id, PASSWORD).unwrap();
        assert!(signers.with_key(address, |_| ()).is_ok());
        assert!(signers.with_key(Address::ZERO, |_| ()).is_err());
        signers.lock(None);
        assert!(signers.with_key(address, |_| ()).is_err());

        signers.remove(&added.id).unwrap();
        assert!(Signers::open(&profile).unwrap().list().is_empty());
        fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn electron_files_open_and_the_old_encryption_is_replaced() {
        let secrets = vectors().0["secrets"].clone();
        let (id, password) = (secrets["id"].as_str().unwrap(), secrets["password"].as_str().unwrap());
        let profile = profile();
        let file = profile.join("signers").join(format!("{id}.json"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut stored = json!({
            "id": id, "addresses": secrets["addresses"], "type": "seed", "network": "1", "encryptedSeed": secrets["legacy"]
        });
        fs::write(&file, stored.to_string()).unwrap();
        let signers = Signers::open(&profile).unwrap();
        signers.unlock(id, password).unwrap();
        let upgraded = read(&file).unwrap();
        assert!(upgraded.encrypted_seed.unwrap().is_object());
        assert_eq!(upgraded.rest["network"], "1");

        // Swapping in another address must not make the wallet sign for it.
        stored["addresses"][3] = json!("0x1111111111111111111111111111111111111111");
        fs::write(&file, stored.to_string()).unwrap();
        assert!(Signers::open(&profile).unwrap().list().is_empty());
        fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn files_are_bound_to_the_windows_user() {
        let sealed = os::protect(b"secret").unwrap().unwrap();
        assert!(!sealed.windows(6).any(|part| part == b"secret"));
        assert_eq!(os::unprotect(&sealed).unwrap(), b"secret");
    }
}
