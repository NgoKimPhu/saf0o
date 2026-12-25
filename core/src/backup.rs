//! Backups of the whole profile in one encrypted file, in the format of the Electron app. A backup holds the
//! accounts, their keys and the settings, but no browser pairing: whoever has a copy must not pass for this computer.

use std::{fs, io, path::Path};

use base64::{Engine, prelude::BASE64_STANDARD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    Wallet,
    import::{self, Import},
    iso_time, now_ms,
    rpc::{RpcError, RpcResult},
    signers::MIN_PASSWORD_LENGTH,
    state::Main,
};

const FORMAT: &str = "saf0o-profile-backup";
const CONTEXT: &[u8] = b"saf0o-profile-backup:v1";
pub const MAX_BYTES: u64 = 96 * 1024 * 1024;
const STAGED: &str = "restore";
/// State that is safe and useful in another place. The rest is a record of the past, or a secret of this computer.
const KEPT: [&str; 34] = [
    "accountCloseLock",
    "accounts",
    "accountsMeta",
    "addressBook",
    "ambireKeys",
    "ambireSigningKeys",
    "autohide",
    "blockedApps",
    "colorway",
    "colorwayPrimary",
    "dappGuardrails",
    "etherscanReputation",
    "glideSide",
    "hardwareDerivation",
    "hotSignerAutoLock",
    "interfaceScale",
    "launch",
    "ledger",
    "menubarGasPrice",
    "metasleuthLabels",
    "mute",
    "networks",
    "networksMeta",
    "origins",
    "permissions",
    "rememberRecentRecipients",
    "reveal",
    "shortcuts",
    "showLocalNameWithENS",
    "tokens",
    "transactionNotifications",
    "trezor",
    "updater",
    "windowTransparency",
];

#[derive(Serialize, Deserialize)]
struct Envelope {
    format: String,
    version: u8,
    kdf: Kdf,
    cipher: Cipher,
    ciphertext: String,
}

#[derive(Serialize, Deserialize)]
struct Kdf {
    name: String,
    #[serde(rename = "N")]
    n: u32,
    r: u32,
    p: u32,
    #[serde(rename = "keyLength")]
    key_length: u32,
    salt: String,
}

#[derive(Serialize, Deserialize)]
struct Cipher {
    name: String,
    iv: String,
    tag: String,
}

/// An opened backup.
pub struct Backup {
    pub created: String,
    pub import: Import,
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

fn key(password: &str, salt: &[u8]) -> LessSafeKey {
    let key = crate::keys::derive_key(password, salt);
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &*key).expect("the key has 32 bytes"))
}

fn portable(main: &Main) -> Value {
    let mut state = serde_json::to_value(main).unwrap_or_default();
    let Some(fields) = state.as_object_mut() else { return Value::Null };
    fields.retain(|field, _| KEPT.contains(&field.as_str()));
    // Browser and native apps prove themselves with a pairing, which stays here.
    let paired: Vec<String> = main
        .origins
        .iter()
        .filter(|(_, origin)| origin.session_only || matches!(origin.provenance.as_str(), "companion" | "native"))
        .map(|(id, _)| id.clone())
        .collect();
    let drop = |apps: &mut Map<String, Value>| apps.retain(|id, _| !paired.contains(id));
    fields.get_mut("origins").and_then(Value::as_object_mut).map(drop);
    for field in ["permissions", "blockedApps", "dappGuardrails"] {
        let accounts = fields.get_mut(field).and_then(Value::as_object_mut).into_iter().flat_map(Map::values_mut);
        accounts.filter_map(Value::as_object_mut).for_each(drop);
    }
    state
}

fn seal(main: &Main, signers: Vec<(String, Vec<u8>)>, password: &str) -> RpcResult<Vec<u8>> {
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(failed("The password is too short"));
    }
    let config = json!({ "main": { "__": { import::VERSION.to_string(): { "main": portable(main) } } } });
    let file = |(name, bytes): (String, Vec<u8>)| json!({ "name": name, "bytes": BASE64_STANDARD.encode(bytes) });
    let payload = json!({
        "schemaVersion": 1,
        "createdAt": iso_time(now_ms()),
        "files": {
            "config": BASE64_STANDARD.encode(config.to_string()),
            "signers": signers.into_iter().map(file).collect::<Vec<_>>(),
        },
    });
    let (salt, iv) = (crate::random::<16>(), crate::random::<12>());
    let mut data = payload.to_string().into_bytes();
    let tag = key(password, &salt)
        .seal_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::from(CONTEXT), &mut data)
        .map_err(|_| failed("The profile is too large"))?;
    let encode = |bytes: &[u8]| BASE64_STANDARD.encode(bytes);
    let envelope = Envelope {
        format: FORMAT.into(),
        version: 1,
        kdf: Kdf { name: "scrypt".into(), n: 1 << 15, r: 8, p: 1, key_length: 32, salt: encode(&salt) },
        cipher: Cipher { name: "aes-256-gcm".into(), iv: encode(&iv), tag: encode(tag.as_ref()) },
        ciphertext: encode(&data),
    };
    serde_json::to_vec(&envelope).map_err(|_| failed("Could not write the backup"))
}

/// Opens a backup of this app or the Electron app. Slow: it hashes the password.
pub fn open(bytes: &[u8], password: &str) -> RpcResult<Backup> {
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| failed("This is not a Saf0o backup"))?;
    let Kdf { name, n, r, p, key_length, .. } = &envelope.kdf;
    if (envelope.format.as_str(), envelope.version) != (FORMAT, 1)
        || (name.as_str(), *n, *r, *p, *key_length) != ("scrypt", 1 << 15, 8, 1, 32)
        || envelope.cipher.name != "aes-256-gcm"
    {
        return Err(failed("This is not a Saf0o backup"));
    }
    let damaged = || failed("The password is wrong or the backup is damaged");
    let decode = |text: &str| BASE64_STANDARD.decode(text).map_err(|_| damaged());
    let iv: [u8; 12] = decode(&envelope.cipher.iv)?.try_into().map_err(|_| damaged())?;
    let mut data = decode(&envelope.ciphertext)?;
    data.extend(decode(&envelope.cipher.tag)?);
    let key = key(password, &decode(&envelope.kdf.salt)?);
    let plain = key.open_in_place(Nonce::assume_unique_for_key(iv), Aad::from(CONTEXT), &mut data);
    let payload: Value = serde_json::from_slice(plain.map_err(|_| damaged())?).map_err(|_| damaged())?;
    let text = |value: &Value| value.as_str().map(decode).unwrap_or_else(|| Err(damaged()));
    let config = serde_json::from_slice(&text(&payload["files"]["config"])?).map_err(|_| damaged())?;
    let mut signers = Vec::new();
    for file in payload["files"]["signers"].as_array().ok_or_else(damaged)? {
        // The old app also keeps copies of files it converted. They are not needed.
        if let Some(id) = file["name"].as_str().ok_or_else(damaged)?.strip_suffix(".json") {
            let signer: Value = serde_json::from_slice(&text(&file["bytes"])?).map_err(|_| damaged())?;
            signers.push((id.to_owned(), signer));
        }
    }
    let import =
        import::restored(config, signers).map_err(|error| failed(format!("The backup is damaged: {error}")))?;
    Ok(Backup { created: payload["createdAt"].as_str().unwrap_or_default().into(), import })
}

/// Everything in a profile that matters.
const PARTS: [&str; 3] = ["signers", "services.json", "state.json"];
const BEFORE: &str = "before-restore-";
const RESET: &str = "reset";

/// Puts a backup next to the profile in use. The next start takes it.
pub fn stage(backup: &Backup, profile: &Path) -> io::Result<()> {
    let staged = profile.join(STAGED);
    if staged.exists() {
        // Left over from a restore that did not finish. This app made it, and it holds only a copy.
        fs::remove_dir_all(&staged)?;
    }
    backup.import.write(&staged)
}

/// Takes a staged backup. The profile that was in use moves to a folder of its own, so nothing is lost.
pub fn apply_staged(profile: &Path) -> io::Result<bool> {
    let staged = profile.join(STAGED);
    // The state is written last, so without it the copy is not complete.
    if !staged.join("state.json").exists() {
        return Ok(false);
    }
    let previous = profile.join(format!("{BEFORE}{}", now_ms()));
    fs::create_dir_all(&previous)?;
    for part in PARTS {
        if profile.join(part).exists() {
            fs::rename(profile.join(part), previous.join(part))?;
        }
    }
    for part in PARTS {
        if staged.join(part).exists() {
            fs::rename(staged.join(part), profile.join(part))?;
        }
    }
    fs::remove_dir_all(staged)?;
    Ok(true)
}

/// Marks the profile for deletion. The next start does it, because this one still has the files open and saves them.
pub fn stage_reset(profile: &Path) -> io::Result<()> {
    fs::write(profile.join(RESET), "")
}

pub fn is_reset(profile: &Path) -> bool {
    profile.join(RESET).exists()
}

/// Deletes the accounts, keys and settings, and the older profiles that a restore kept. Only names this app writes,
/// because the folder can be any the user started the app with.
pub(crate) fn apply_reset(profile: &Path) -> io::Result<()> {
    if !is_reset(profile) {
        return Ok(());
    }
    for entry in fs::read_dir(profile)? {
        let (entry, name) = entry.map(|entry| (entry.path(), entry.file_name().to_string_lossy().into_owned()))?;
        if PARTS.contains(&name.as_str())
            || [STAGED, "logos", "state.tmp", "services.tmp"].contains(&name.as_str())
            || name.starts_with(BEFORE)
        {
            if entry.is_dir() { fs::remove_dir_all(entry)? } else { fs::remove_file(entry)? }
        }
    }
    // Last: after a crash in between, the next start goes on.
    fs::remove_file(profile.join(RESET))
}

impl Wallet {
    /// The encrypted backup of this profile. Slow: it hashes the password.
    pub fn backup(&self, password: &str) -> RpcResult<Vec<u8>> {
        seal(&self.read(Main::clone), self.signers.files()?, password)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{keys::Secret, signers::Signers};

    #[test]
    fn a_restored_profile_signs_again_and_the_old_one_is_kept() {
        let folder = std::env::temp_dir().join(format!("saf0o-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&folder).unwrap();
        let signers = Signers::open(&folder).unwrap();
        let signer = signers.add(Secret::Keys(vec![[7; 32]]), "the signer password").unwrap();
        let mut main = Main::default();
        main.rest.insert("autohide".into(), json!(false));
        main.rest.insert("instanceId".into(), json!("this computer"));
        let bytes = seal(&main, signers.files().unwrap(), "backup password").unwrap();
        assert!(open(&bytes, "other password").is_err());

        let backup = open(&bytes, "backup password").unwrap();
        assert_eq!(backup.import.signer_count(), 1);
        assert_eq!(backup.import.main.rest["autohide"], json!(false));
        assert!(!backup.import.main.rest.contains_key("instanceId"));
        assert_ne!(json!(backup.import.main.desktop_auth_identity), json!(main.desktop_auth_identity));

        fs::write(folder.join("state.json"), "old").unwrap();
        stage(&backup, &folder).unwrap();
        assert!(apply_staged(&folder).unwrap());
        assert!(!apply_staged(&folder).unwrap());
        Signers::open(&folder).unwrap().unlock(&signer.id, "the signer password").unwrap();
        let kept = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().path());
        let kept = kept.filter(|path| path.to_string_lossy().contains("before-restore")).collect::<Vec<_>>();
        assert_eq!(fs::read_to_string(kept[0].join("state.json")).unwrap(), "old");
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_backup_of_the_electron_app_opens() {
        let backup = open(include_bytes!("../tests/fixtures/electron.saf0o-backup"), "backup password").unwrap();
        assert_eq!(backup.import.signer_count(), 1);
        assert_eq!(backup.created, "2026-12-24T00:00:00.000Z");
    }

    #[test]
    fn a_reset_leaves_no_key_behind_and_nothing_of_others_is_touched() {
        let folder = std::env::temp_dir().join(format!("saf0o-{}", uuid::Uuid::new_v4()));
        for name in ["signers", "before-restore-5/signers", "logos", "photos"] {
            fs::create_dir_all(folder.join(name)).unwrap();
            fs::write(folder.join(name).join("a.json"), "x").unwrap();
        }
        fs::write(folder.join("state.json"), "x").unwrap();
        fs::write(folder.join("notes.txt"), "x").unwrap();
        // Without the mark every start would delete the accounts.
        apply_reset(&folder).unwrap();
        assert!(folder.join("signers/a.json").exists());

        stage_reset(&folder).unwrap();
        apply_reset(&folder).unwrap();
        let left = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap());
        assert_eq!(left.collect::<std::collections::BTreeSet<_>>(), ["notes.txt", "photos"].map(String::from).into());
        fs::remove_dir_all(folder).unwrap();
    }
}
