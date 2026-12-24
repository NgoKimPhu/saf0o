//! Private keys: derivation, signatures and the encrypted form they are stored in.

use aes::cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use alloy_primitives::{Address, B256, eip191_hash_message, hex, keccak256};
use ring::{aead, hmac, pbkdf2};
use secp256k1::{
    Message, PublicKey, Scalar, SecretKey,
    ecdsa::{RecoverableSignature, RecoveryId},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub const SEED_ADDRESSES: u32 = 100;
const CONTEXT: &[u8] = b"frame-hot-signer:v2";
const MAX_SECRET_BYTES: usize = 64 * 1024;

pub struct Signature {
    pub r: [u8; 32],
    pub s: [u8; 32],
    pub odd: bool,
}

impl Signature {
    /// r, s and v (27 or 28), as `personal_sign` and `eth_signTypedData` return it.
    pub fn to_hex(&self) -> String {
        crate::hex(&[&self.r[..], &self.s, &[27 + u8::from(self.odd)]].concat())
    }

    pub fn recover(&self, digest: B256) -> Option<Address> {
        let id = if self.odd { RecoveryId::One } else { RecoveryId::Zero };
        let signature = RecoverableSignature::from_compact(&[self.r, self.s].concat(), id).ok()?;
        signature.recover(Message::from_digest(digest.0)).ok().map(|key| address(&key))
    }

    /// Reads a 65-byte signature. v may be 0, 1, 27 or 28.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let (r, rest) = bytes.split_first_chunk::<32>()?;
        let (s, v) = rest.split_first_chunk::<32>()?;
        let odd = match v {
            [0 | 27] => false,
            [1 | 28] => true,
            _ => return None,
        };
        Some(Self { r: *r, s: *s, odd })
    }
}

fn address(key: &PublicKey) -> Address {
    Address::from_raw_public_key(&key.serialize_uncompressed()[1..])
}

pub struct Key(SecretKey);

impl Drop for Key {
    fn drop(&mut self) {
        self.0.non_secure_erase();
    }
}

impl Key {
    pub fn new(mut bytes: [u8; 32]) -> Option<Self> {
        let key = SecretKey::from_secret_bytes(bytes).ok().map(Self);
        bytes.zeroize();
        key
    }

    pub fn address(&self) -> Address {
        address(&PublicKey::from_secret_key(&self.0))
    }

    pub fn sign(&self, digest: B256) -> Signature {
        let signature = RecoverableSignature::sign_ecdsa_recoverable(Message::from_digest(digest.0), &self.0);
        let (id, compact) = signature.serialize_compact();
        let (r, s) = compact.split_at(32);
        let part = |bytes: &[u8]| bytes.try_into().expect("half of 64 bytes");
        Signature { r: part(r), s: part(s), odd: matches!(id, RecoveryId::One | RecoveryId::Three) }
    }

    pub fn sign_message(&self, message: &[u8]) -> Signature {
        self.sign(eip191_hash_message(message))
    }
}

/// BIP-32 private node.
struct Node {
    key: Key,
    chain_code: Zeroizing<[u8; 32]>,
}

impl Node {
    fn split(key: &[u8], parts: &[&[u8]]) -> ([u8; 32], Zeroizing<[u8; 32]>) {
        let mut context = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA512, key));
        parts.iter().for_each(|part| context.update(part));
        let tag = context.sign();
        let half = |range| <[u8; 32]>::try_from(&tag.as_ref()[range]).expect("half of 64 bytes");
        (half(0..32), Zeroizing::new(half(32..64)))
    }

    fn master(seed: &[u8; 64]) -> Option<Self> {
        let (key, chain_code) = Self::split(b"Bitcoin seed", &[seed]);
        Some(Self { key: Key::new(key)?, chain_code })
    }

    fn child(&self, index: u32, hardened: bool) -> Option<Self> {
        let (tweak, chain_code) = if hardened {
            let key = Zeroizing::new(self.key.0.to_secret_bytes());
            Self::split(&*self.chain_code, &[&[0], &*key, &(index | 1 << 31).to_be_bytes()])
        } else {
            let public = PublicKey::from_secret_key(&self.key.0).serialize();
            Self::split(&*self.chain_code, &[&public, &index.to_be_bytes()])
        };
        let key = Key(self.key.0.add_tweak(&Scalar::from_be_bytes(tweak).ok()?).ok()?);
        Some(Self { key, chain_code })
    }
}

/// What one signer holds while it is unlocked. Memory is cleared on drop.
#[derive(Zeroize, ZeroizeOnDrop, PartialEq)]
pub enum Secret {
    Seed([u8; 64]),
    Keys(Vec<[u8; 32]>),
}

impl Secret {
    /// Twelve random words with their checksum, as BIP-39 defines them.
    pub fn new_phrase() -> Zeroizing<String> {
        let words: Vec<&str> = include_str!("../assets/bip39-english.txt").lines().collect();
        let entropy = Zeroizing::new(crate::random::<16>());
        let checksum = <sha2::Sha256 as sha2::Digest>::digest(*entropy)[0] >> 4;
        let bits = entropy.iter().flat_map(|byte| (0..8).rev().map(move |bit| byte >> bit & 1));
        let bits: Zeroizing<Vec<u8>> =
            Zeroizing::new(bits.chain((0..4).rev().map(|bit| checksum >> bit & 1)).collect());
        let word = |bits: &[u8]| words[bits.iter().fold(0, |index, bit| index << 1 | usize::from(*bit))];
        Zeroizing::new(bits.chunks(11).map(word).collect::<Vec<_>>().join(" "))
    }

    pub fn from_phrase(phrase: &str) -> Option<Self> {
        check_phrase(phrase)?;
        let mut seed = [0; 64];
        let rounds = std::num::NonZeroU32::new(2048).expect("not zero");
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA512, rounds, b"mnemonic", phrase.as_bytes(), &mut seed);
        Some(Self::Seed(seed))
    }

    pub fn from_private_key(text: &str) -> Option<Self> {
        let bytes = hex::decode_to_array(text.trim()).ok()?;
        Key::new(bytes)?;
        Some(Self::Keys(vec![bytes]))
    }

    pub fn new_private_key() -> Zeroizing<String> {
        loop {
            let bytes = Zeroizing::new(crate::random::<32>());
            if Key::new(*bytes).is_some() {
                return Zeroizing::new(hex::encode_prefixed(*bytes));
            }
        }
    }

    /// Opens a keystore file, version 3, as Geth and other wallets write it. Slow: it hashes the password.
    pub fn from_keystore(file: &str, password: &str) -> Result<Self, &'static str> {
        const UNKNOWN: &str = "This is not a keystore file this app can read";
        let file: Value = serde_json::from_str(file).map_err(|_| UNKNOWN)?;
        let crypto = if file["crypto"].is_object() { &file["crypto"] } else { &file["Crypto"] };
        if file["version"] != 3 || crypto["cipher"] != "aes-128-ctr" {
            return Err(UNKNOWN);
        }
        let bytes = |value: &Value| value.as_str().and_then(|text| hex::decode(text).ok()).ok_or(UNKNOWN);
        let params = &crypto["kdfparams"];
        let number = |name: &str| params[name].as_u64().and_then(|value| u32::try_from(value).ok()).ok_or(UNKNOWN);
        let salt = bytes(&params["salt"])?;
        let mut key = Zeroizing::new([0; 32]);
        match crypto["kdf"].as_str() {
            Some("scrypt") => {
                let (n, r, p) = (number("n")?, number("r")?, number("p")?);
                // At most 1 GB of memory, or a file could stop the computer.
                if !n.is_power_of_two() || u64::from(n) * u64::from(r) > 1 << 23 || p > 16 {
                    return Err(UNKNOWN);
                }
                let params = scrypt::Params::new(n.ilog2() as u8, r, p).map_err(|_| UNKNOWN)?;
                scrypt::scrypt(password.as_bytes(), &salt, &params, &mut *key).map_err(|_| UNKNOWN)?;
            }
            Some("pbkdf2") if params["prf"] == "hmac-sha256" => {
                let rounds = std::num::NonZeroU32::new(number("c")?.min(10_000_000)).ok_or(UNKNOWN)?;
                pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, rounds, &salt, password.as_bytes(), &mut *key);
            }
            _ => return Err(UNKNOWN),
        }
        let mut data = Zeroizing::new(bytes(&crypto["ciphertext"])?);
        let mac = keccak256([&key[16..], &data[..]].concat());
        if bytes(&crypto["mac"])? != mac[..] {
            return Err("The password of the file is wrong");
        }
        let iv: [u8; 16] = bytes(&crypto["cipherparams"]["iv"])?.try_into().map_err(|_| UNKNOWN)?;
        let aes = aes::Aes128::new(key[..16].try_into().expect("16 bytes"));
        for (index, chunk) in data.chunks_mut(16).enumerate() {
            let counter = u128::from_be_bytes(iv).wrapping_add(index as u128);
            let mut mask = Block::<aes::Aes128>::from(counter.to_be_bytes());
            aes.encrypt_block(&mut mask);
            chunk.iter_mut().zip(mask.iter()).for_each(|(byte, mask)| *byte ^= mask);
        }
        let secret: [u8; 32] = data[..].try_into().map_err(|_| UNKNOWN)?;
        Key::new(secret).ok_or(UNKNOWN)?;
        Ok(Self::Keys(vec![secret]))
    }

    /// Text in the stored format: the seed, or private keys joined with colons, in hex.
    fn parse(text: &str) -> Option<Self> {
        if !text.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b':') {
            return None;
        }
        if text.len() == 128 {
            return hex::decode_to_array(text).ok().map(Self::Seed);
        }
        let keys = text.split(':').map(|part| hex::decode_to_array(part).ok()).collect::<Option<Vec<_>>>()?;
        Some(Self::Keys(keys))
    }

    fn to_text(&self) -> Zeroizing<String> {
        Zeroizing::new(match self {
            Self::Seed(seed) => hex::encode(seed),
            Self::Keys(keys) => keys.iter().map(hex::encode).collect::<Vec<_>>().join(":"),
        })
    }

    pub fn key(&self, index: u32) -> Option<Key> {
        match self {
            Self::Seed(seed) => self::account_node(seed)?.child(index, false).map(|node| node.key),
            Self::Keys(keys) => Key::new(*keys.get(index as usize)?),
        }
    }

    pub fn addresses(&self) -> Option<Vec<Address>> {
        match self {
            Self::Seed(seed) => {
                let account = account_node(seed)?;
                (0..SEED_ADDRESSES).map(|index| Some(account.child(index, false)?.key.address())).collect()
            }
            Self::Keys(keys) => keys.iter().map(|key| Some(Key::new(*key)?.address())).collect(),
        }
    }

    pub fn encrypt(&self, password: &str) -> Envelope {
        let (salt, iv) = (crate::random::<16>(), crate::random::<12>());
        let mut data = self.to_text().as_bytes().to_vec();
        let tag = cipher(password, &salt)
            .expect("the salt has the right size")
            .seal_in_place_separate_tag(aead::Nonce::assume_unique_for_key(iv), aead::Aad::from(CONTEXT), &mut data)
            .expect("the secret is short");
        Envelope {
            version: 2,
            kdf: Kdf { name: "scrypt".into(), n: 1 << 15, r: 8, p: 1, key_length: 32, salt: hex::encode(salt) },
            cipher: Cipher { name: "aes-256-gcm".into(), iv: hex::encode(iv), auth_tag: hex::encode(tag.as_ref()) },
            ciphertext: hex::encode(data),
        }
    }

    /// Decrypts a stored secret: the current envelope, or the older `salt:iv:data` text. A wrong password and
    /// damaged data look the same. Takes a few hundred milliseconds on purpose.
    pub fn decrypt(stored: &Value, password: &str) -> Option<Self> {
        let plain = match stored {
            Value::String(text) => decrypt_legacy(text, password)?,
            _ => Envelope::deserialize(stored).ok()?.open(password)?,
        };
        Self::parse(std::str::from_utf8(&plain).ok()?)
    }
}

fn account_node(seed: &[u8; 64]) -> Option<Node> {
    Node::master(seed)?.child(44, true)?.child(60, true)?.child(0, true)?.child(0, false)
}

/// Checks an English BIP-39 phrase: known words, a valid length and checksum.
fn check_phrase(phrase: &str) -> Option<()> {
    let list: Vec<&str> = include_str!("../assets/bip39-english.txt").lines().collect();
    let words: Vec<&str> = phrase.split(' ').collect();
    if !words.len().is_multiple_of(3) || !(12..=24).contains(&words.len()) {
        return None;
    }
    let mut bits = Zeroizing::new(Vec::with_capacity(words.len() * 11));
    for word in &words {
        let index = list.binary_search(word).ok()?;
        bits.extend((0..11).rev().map(|bit| index >> bit & 1 == 1));
    }
    let bytes = |bits: &[bool]| -> Zeroizing<Vec<u8>> {
        Zeroizing::new(
            bits.chunks(8).map(|chunk| chunk.iter().fold(0, |byte, bit| byte << 1 | u8::from(*bit))).collect(),
        )
    };
    let checksum = words.len() / 3;
    let (entropy, expected) = bits.split_at(bits.len() - checksum);
    let digest = <sha2::Sha256 as sha2::Digest>::digest(&*bytes(entropy));
    let matches = expected.iter().enumerate().all(|(index, bit)| (digest[0] >> (7 - index) & 1 == 1) == *bit);
    matches.then_some(())
}

pub(crate) fn derive_key(password: &str, salt: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0; 32]);
    let params = scrypt::Params::new(15, 8, 1).expect("fixed parameters are valid");
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut *key).expect("32 bytes is a valid length");
    key
}

fn cipher(password: &str, salt: &[u8; 16]) -> Option<aead::LessSafeKey> {
    let key = aead::UnboundKey::new(&aead::AES_256_GCM, &*derive_key(password, salt)).ok()?;
    Some(aead::LessSafeKey::new(key))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    version: u8,
    kdf: Kdf,
    cipher: Cipher,
    ciphertext: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Kdf {
    name: String,
    #[serde(rename = "N")]
    n: u32,
    r: u32,
    p: u32,
    key_length: u32,
    salt: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cipher {
    name: String,
    iv: String,
    auth_tag: String,
}

impl Envelope {
    fn open(&self, password: &str) -> Option<Zeroizing<Vec<u8>>> {
        let Kdf { name, n, r, p, key_length, salt } = &self.kdf;
        // Fixed parameters: a changed file must not make the wallet spend minutes or gigabytes here.
        if self.version != 2
            || (name.as_str(), *n, *r, *p, *key_length) != ("scrypt", 1 << 15, 8, 1, 32)
            || self.cipher.name != "aes-256-gcm"
            || self.ciphertext.len() > MAX_SECRET_BYTES * 2
        {
            return None;
        }
        let (salt, iv) = (hex::decode_to_array(salt).ok()?, hex::decode_to_array(&self.cipher.iv).ok()?);
        let tag: [u8; 16] = hex::decode_to_array(&self.cipher.auth_tag).ok()?;
        let mut data = Zeroizing::new(hex::decode(&self.ciphertext).ok()?);
        data.extend_from_slice(&tag);
        let nonce = aead::Nonce::assume_unique_for_key(iv);
        let length = cipher(password, &salt)?.open_in_place(nonce, aead::Aad::from(CONTEXT), &mut data).ok()?.len();
        data.truncate(length);
        Some(data)
    }
}

/// Version 1: AES-256-CBC without authentication.
fn decrypt_legacy(stored: &str, password: &str) -> Option<Zeroizing<Vec<u8>>> {
    let [salt, iv, data] = stored.split(':').collect::<Vec<_>>().try_into().ok()?;
    let (salt, iv): ([u8; 16], [u8; 16]) = (hex::decode_to_array(salt).ok()?, hex::decode_to_array(iv).ok()?);
    let encrypted = hex::decode(data).ok().filter(|data| data.len() <= MAX_SECRET_BYTES + 16)?;
    let aes = aes::Aes256::new((&*derive_key(password, &salt)).into());
    cbc_decrypt(&aes, iv, &encrypted)
}

fn cbc_decrypt(aes: &aes::Aes256, iv: [u8; 16], encrypted: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let (blocks, []) = encrypted.as_chunks::<16>() else { return None };
    let mut plain = Zeroizing::new(Vec::with_capacity(encrypted.len()));
    let mut previous = iv;
    for block in blocks {
        let mut output = Block::<aes::Aes256>::from(*block);
        aes.decrypt_block(&mut output);
        plain.extend(output.iter().zip(previous).map(|(byte, mask)| byte ^ mask));
        previous = *block;
    }
    let padding = usize::from(*plain.last()?);
    let length = plain.len().checked_sub(padding).filter(|_| (1..=16).contains(&padding))?;
    let valid = plain[length..].iter().all(|byte| usize::from(*byte) == padding);
    plain.truncate(length);
    valid.then_some(plain)
}

/// Id of a signer: derived from its addresses exactly as stored, so files keep their names.
pub fn signer_id(addresses: &[String]) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(addresses.join(","));
    hex::encode(&hex::encode(digest).as_bytes()[..32])
}

/// Hash that identifies deployed code.
pub fn code_hash(code: &[u8]) -> B256 {
    keccak256(code)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn vectors() -> (Value, Key) {
        let vectors: Value = serde_json::from_str(include_str!("../tests/fixtures/signing.json")).unwrap();
        let key = Key::new(hex::decode_to_array(vectors["key"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(key.address().to_string(), vectors["address"].as_str().unwrap());
        (vectors, key)
    }

    #[test]
    fn message_signatures_match_the_electron_app() {
        let (vectors, key) = vectors();
        for case in vectors["messages"].as_array().unwrap() {
            let message = hex::decode(case["message"].as_str().unwrap()).unwrap();
            let signature = key.sign_message(&message);
            assert_eq!(signature.to_hex(), case["result"].as_str().unwrap());
            assert_eq!(signature.recover(eip191_hash_message(&message)), Some(key.address()));
        }
    }

    #[test]
    fn keystore_files_of_other_wallets_open() {
        let file = include_str!("../tests/fixtures/keystore.json");
        assert!(Secret::from_keystore(file, "file password") == Ok(Secret::Keys(vec![[7; 32]])));
        assert!(Secret::from_keystore(file, "other") == Err("The password of the file is wrong"));
        // The PBKDF2 example of the Web3 Secret Storage definition.
        let file = r#"{"crypto":{"cipher":"aes-128-ctr","cipherparams":{"iv":"6087dab2f9fdbbfaddc31a909735c1e6"},
            "ciphertext":"5318b4d5bcd28de64ee5559e671353e16f075ecae9f99c7a79a38af5f869aa46","kdf":"pbkdf2","kdfparams":
            {"c":262144,"dklen":32,"prf":"hmac-sha256","salt":"ae3cd4e7013836a3df6bd7241b12db061dbe2c6785853cce422d148a624ce0bd"},
            "mac":"517ead924a9d0dc3124507e3393d175ce3ff7c1e96529c6c555ce9e51205e9b2"},"version":3}"#;
        let key = hex!("7a28b5ba57c53603b0b07b56bba752f7784bf506fa95edc395f5cf6c7514fe9d");
        assert!(Secret::from_keystore(file, "testpassword") == Ok(Secret::Keys(vec![key])));
        let greedy = file.replace("pbkdf2", "scrypt").replace("\"c\":262144", "\"n\":1073741824,\"r\":8,\"p\":1");
        assert!(Secret::from_keystore(&greedy, "testpassword").is_err(), "it would take a terabyte of memory");
    }

    #[test]
    fn phrases_and_seeds_give_the_same_accounts() {
        let secrets = &vectors().0["secrets"];
        let secret = Secret::from_phrase(secrets["phrase"].as_str().unwrap()).unwrap();
        assert_eq!(*secret.to_text(), secrets["seed"].as_str().unwrap());
        let addresses: Vec<String> = secret.addresses().unwrap().iter().map(Address::to_string).collect();
        assert_eq!(serde_json::json!(addresses), secrets["addresses"]);
        assert_eq!(signer_id(&addresses), secrets["id"].as_str().unwrap());
        assert_eq!(secret.key(7).unwrap().address().to_string(), addresses[7]);
        for case in secrets["validPhrases"].as_array().unwrap() {
            let secret = Secret::from_phrase(case["words"].as_str().unwrap()).unwrap();
            assert_eq!(*secret.to_text(), case["seed"].as_str().unwrap());
        }
        for phrase in secrets["invalidPhrases"].as_array().unwrap() {
            assert!(Secret::from_phrase(phrase.as_str().unwrap()).is_none(), "{phrase}");
        }
    }

    #[test]
    fn stored_secrets_open_only_with_the_right_password() {
        let secrets = &vectors().0["secrets"];
        let password = secrets["password"].as_str().unwrap();
        for stored in [&secrets["envelope"], &secrets["legacy"]] {
            let secret = Secret::decrypt(stored, password).unwrap();
            assert_eq!(*secret.to_text(), secrets["seed"].as_str().unwrap());
            assert!(Secret::decrypt(stored, "wrong").is_none());
        }
        let secret = Secret::Keys(vec![[1; 32], [2; 32]]);
        let mut stored = serde_json::to_value(secret.encrypt(password)).unwrap();
        assert!(Secret::decrypt(&stored, password).unwrap() == secret);
        stored["kdf"]["N"] = serde_json::json!(1 << 20);
        assert!(Secret::decrypt(&stored, password).is_none());
    }

    #[test]
    fn invalid_private_keys_are_refused() {
        assert!(Secret::from_private_key(&"0".repeat(64)).is_none());
        assert!(Secret::from_private_key(&"f".repeat(64)).is_none());
        assert!(Secret::from_private_key("0x01").is_none());
        assert!(Secret::from_private_key(&format!("0x{}1", "0".repeat(63))).is_some());
    }
}
