//! What the user changes in the wallet itself: accounts, their keys, networks and tokens.

use std::{collections::HashSet, sync::Arc};

use alloy_primitives::Address;
use serde_json::{Value, json};

use crate::{
    Wallet, chains, hardware,
    keys::Secret,
    now_ms,
    rpc::{RpcError, RpcResult},
    signers::Kind,
    state::{Endpoint, Main},
    wallet::Event,
};

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

fn id(address: Address) -> String {
    format!("{address:?}").to_lowercase()
}

impl Main {
    /// The name the user gave an address, as an own account or a contact.
    pub fn name_of(&self, address: Address) -> Option<&str> {
        let id = id(address);
        let account = self.accounts.get(&id).and_then(|account| account["name"].as_str());
        let contact = || self.rest.get("addressBook")?.get(&id)?["name"].as_str();
        account.or_else(contact).filter(|name| !name.is_empty())
    }
}

impl Wallet {
    /// Imports a recovery phrase or a private key and selects its first account. Slow: it hashes the password.
    pub fn import_secret(self: &Arc<Self>, secret: Secret, password: &str, name: &str) -> RpcResult<()> {
        let signer = self.signers.add(secret, password)?;
        let first = signer.addresses[0].parse().map_err(|_| failed("Invalid key"))?;
        self.insert_account(first, name, signer.kind, &signer.id);
        self.select_account(&id(first));
        Ok(())
    }

    /// Adds the account the user picked from those of a recovery phrase, and selects it.
    pub fn add_phrase_account(self: &Arc<Self>, signer_id: &str, address: Address) -> RpcResult<()> {
        let signer = self.signers.list().into_iter().find(|signer| signer.id == signer_id);
        let signer = signer.ok_or_else(|| failed("Unknown signer"))?;
        if !signer.addresses.iter().any(|text| text.parse() == Ok(address)) {
            return Err(failed("This address does not belong to the phrase"));
        }
        self.insert_account(address, "", signer.kind, &signer.id);
        self.select_account(&id(address));
        Ok(())
    }

    /// Lists the accounts of stored keys that no account uses. The Electron app could leave such a key behind, and then
    /// the user neither sees it nor can import it again. A key with one listed account is left as the user arranged it.
    pub(crate) fn list_lost_keys(self: &Arc<Self>) {
        for signer in self.signers.list() {
            let listed = |text: &String| self.read(|main| main.accounts.contains_key(&text.to_lowercase()));
            if signer.addresses.iter().any(listed) {
                continue;
            }
            // The user picks the others of a phrase.
            let count = if signer.kind == Kind::Seed { 1 } else { signer.addresses.len() };
            for address in signer.addresses.iter().take(count).filter_map(|text| text.parse().ok()) {
                self.insert_account(address, "", signer.kind, &signer.id);
            }
        }
        if self.read(Main::current_account).is_none()
            && let Some(first) = self.read(|main| main.accounts.keys().next().cloned())
        {
            self.select_account(&first);
        }
    }

    pub fn watch_account(self: &Arc<Self>, address: &str, name: &str) -> RpcResult<()> {
        let address = parse_address(address)?;
        if self.read(|main| main.accounts.contains_key(&id(address))) {
            return Err(failed("This account already exists"));
        }
        self.update(|main| main.accounts.insert(id(address), account(address, name, "address", None)));
        self.select_account(&id(address));
        Ok(())
    }

    /// Adds an account whose key is on a Ledger or Trezor, and selects it.
    pub fn add_hardware_account(self: &Arc<Self>, kind: hardware::Kind, path: &str, address: Address) {
        self.update(|main| {
            let new = || account(address, kind.name(), kind.id(), None);
            hardware::mark(main.accounts.entry(id(address)).or_insert_with(new), kind, path);
        });
        self.select_account(&id(address));
    }

    fn insert_account(&self, address: Address, name: &str, kind: Kind, signer: &str) {
        let kind = match kind {
            Kind::Seed => "seed",
            Kind::Ring => "ring",
        };
        self.update(|main| {
            // An account that was only watched keeps its name and app permissions.
            let entry = main.accounts.entry(id(address)).or_insert_with(|| account(address, name, kind, None));
            entry["lastSignerType"] = kind.into();
            entry["signer"] = signer.into();
        });
    }

    pub fn rename_account(&self, address: &str, name: &str) {
        let name = name.trim();
        self.update(|main| {
            if let Some(account) = main.accounts.get_mut(&address.to_lowercase()).filter(|_| !name.is_empty()) {
                account["name"] = name.into();
            }
        });
    }

    /// Whether removing this account also deletes its key: no other account uses the same signer.
    pub fn is_last_of_signer(&self, address: &str) -> Option<String> {
        let address: Address = address.parse().ok()?;
        let holds = |addresses: &[String]| addresses.iter().any(|text| text.parse() == Ok(address));
        let signer = self.signers.list().into_iter().find(|signer| holds(&signer.addresses))?;
        let used = |text: &String| {
            text.parse().is_ok_and(|other: Address| {
                other != address && self.read(|main| main.accounts.contains_key(&id(other)))
            })
        };
        (!signer.addresses.iter().any(used)).then_some(signer.id)
    }

    pub fn remove_account(self: &Arc<Self>, address: &str) -> RpcResult<()> {
        let address = address.to_lowercase();
        if let Some(signer) = self.is_last_of_signer(&address) {
            self.signers.remove(&signer).map_err(|error| failed(format!("Could not delete the key: {error}")))?;
        }
        let next = self.update(|main| {
            let removed = main.accounts.remove(&address);
            main.permissions.remove(&address);
            main.blocked_apps.remove(&address);
            main.holdings.remove(&address);
            main.accounts.keys().next().cloned().filter(|_| removed.is_some_and(|account| account["active"] == true))
        });
        self.requests.reject_unapproved(&RpcError::new(4100, "The account was removed"), |request| {
            request.account.eq_ignore_ascii_case(&address)
        });
        match next {
            Some(next) => self.select_account(&next),
            None => self.emit(Event::Accounts(None)),
        }
        Ok(())
    }

    /// Adds an RPC URL after it proved that it serves this chain. It is used first from now on.
    pub async fn add_endpoint(self: &Arc<Self>, chain: u64, url: &str) -> RpcResult<()> {
        let url = url.trim().to_owned();
        if !chains::is_node_address(&url) {
            return Err(failed("Enter an https:// or wss:// address"));
        }
        if url.starts_with("http") {
            chains::verify_rpc(std::slice::from_ref(&url), chain).await.map_err(failed)?;
        }
        self.change_chains(|main| {
            if let Some(chain) = main.networks.ethereum.get_mut(&chain.to_string()) {
                let endpoints = &mut chain.connection.endpoints;
                let taken: HashSet<_> = endpoints.iter().map(|endpoint| endpoint.id.clone()).collect();
                let free = (1..).find(|id| !taken.contains(&format!("rpc-{id}"))).unwrap_or_default();
                endpoints.insert(0, Endpoint::custom(free, &url));
            }
        });
        Ok(())
    }

    pub fn change_endpoint(self: &Arc<Self>, chain: u64, endpoint: &str, on: Option<bool>) {
        self.change_chains(|main| {
            if let Some(chain) = main.networks.ethereum.get_mut(&chain.to_string()) {
                match on {
                    None => chain.connection.endpoints.retain(|entry| entry.id != endpoint),
                    Some(on) => {
                        chain
                            .connection
                            .endpoints
                            .iter_mut()
                            .filter(|entry| entry.id == endpoint)
                            .for_each(|e| e.on = on);
                    }
                }
            }
        });
    }

    /// Moves an RPC address one place up or down. The first one that works is used.
    pub fn move_endpoint(self: &Arc<Self>, chain: u64, endpoint: &str, up: bool) {
        self.change_chains(|main| {
            if let Some(chain) = main.networks.ethereum.get_mut(&chain.to_string()) {
                move_entry(&mut chain.connection.endpoints, endpoint, up);
            }
        });
    }

    /// Shows a token from now on, also while its balance is zero elsewhere.
    pub async fn add_token(&self, chain: u64, address: &str) -> RpcResult<()> {
        self.add_tokens(&[(chain, parse_address(address)?)]).await
    }

    /// Shows tokens from now on. Their names come from the contracts.
    pub async fn add_tokens(&self, tokens: &[(u64, Address)]) -> RpcResult<()> {
        let read = tokens.iter().map(async |(chain, token)| Some((*chain, *token, self.token(*chain, *token).await?)));
        let found = futures_util::future::join_all(read).await;
        let found: Option<Vec<_>> = found.into_iter().collect();
        let found = found.ok_or_else(|| failed("This address is not a token here"))?;
        self.update(|main| {
            for (chain, token, info) in found {
                let tokens = main.rest.entry("tokens").or_insert_with(|| json!({ "custom": [], "known": {} }));
                let entry = json!({ "chainId": chain, "address": id(token), "name": info.symbol, "symbol": info.symbol,
                                "decimals": info.decimals, "logoURI": "" });
                if let Some(list) = tokens["custom"].as_array_mut()
                    && !list.iter().any(|known| known["chainId"] == chain && known["address"] == entry["address"])
                {
                    list.push(entry);
                }
            }
        });
        self.refresh_balances(false).await;
        Ok(())
    }

    /// Tokens the user added: network, contract and name.
    pub fn custom_tokens(&self) -> Vec<(u64, Address, String)> {
        let parse = |token: &Value| {
            let name = token["symbol"].as_str().unwrap_or_default().to_owned();
            Some((token["chainId"].as_u64()?, token["address"].as_str()?.parse().ok()?, name))
        };
        self.read(|main| {
            let list = main.rest.get("tokens").and_then(|tokens| tokens["custom"].as_array());
            list.into_iter().flatten().filter_map(parse).collect()
        })
    }

    pub fn remove_token(&self, chain: u64, token: Address) {
        let same = |entry: &Value| {
            entry["chainId"] == chain && entry["address"].as_str().and_then(|text| text.parse().ok()) == Some(token)
        };
        self.update(|main| {
            let tokens = main.rest.get_mut("tokens").and_then(Value::as_object_mut);
            for (_, list) in tokens.into_iter().flatten() {
                let lists: Vec<&mut Vec<Value>> = match list {
                    Value::Array(list) => vec![list],
                    Value::Object(accounts) => accounts.values_mut().filter_map(Value::as_array_mut).collect(),
                    _ => vec![],
                };
                lists.into_iter().for_each(|list| list.retain(|entry| !same(entry)));
            }
            let held = |holding: &crate::assets::Holding| (holding.chain, holding.token) == (chain, Some(token));
            main.holdings.values_mut().for_each(|list| list.retain(|holding| !held(holding)));
        });
        self.emit(crate::wallet::Event::Changed);
    }

    /// Enabled chains on which the account runs smart account code.
    pub async fn upgraded_chains(&self, account: Address) -> Vec<u64> {
        let chains: Vec<u64> = self.read(|main| main.enabled_chains().iter().map(|chain| chain.id).collect());
        let check = async |chain: u64| {
            let code = self.code(chain, account).await.ok()?;
            crate::operation::delegate_of(&code).map(|_| chain)
        };
        futures_util::future::join_all(chains.into_iter().map(check)).await.into_iter().flatten().collect()
    }

    pub fn set_setting(&self, name: &str, value: Value) {
        self.update(|main| main.rest.insert(name.into(), value));
    }
}

fn move_entry(endpoints: &mut [Endpoint], id: &str, up: bool) {
    let Some(at) = endpoints.iter().position(|entry| entry.id == id) else { return };
    let other = if up { at.checked_sub(1) } else { Some(at + 1) };
    if let Some(other) = other.filter(|other| *other < endpoints.len()) {
        endpoints.swap(at, other);
    }
}

fn account(address: Address, name: &str, kind: &str, signer: Option<&str>) -> Value {
    let name = if name.trim().is_empty() { "Account" } else { name.trim() };
    json!({ "id": id(address), "address": id(address), "name": name, "lastSignerType": kind,
            "signer": signer.unwrap_or_default(), "active": false, "status": "ok", "created": format!("new:{}", now_ms()) })
}

/// Accepts lower case, or a correct checksum. A wrong checksum is a typing error.
pub fn parse_address(text: &str) -> RpcResult<Address> {
    let text = text.trim();
    let address: Address =
        text.parse().ok().filter(|_| text.starts_with("0x")).ok_or_else(|| failed("This is not an address"))?;
    let digits = &text[2..];
    let plain = digits.to_lowercase() == digits || digits.to_uppercase() == digits;
    if plain || address.to_string() == text { Ok(address) } else { Err(failed("The address has a typing error")) }
}

/// The account this wallet can sign for, if any.
pub fn can_sign(wallet: &Wallet, address: &str) -> bool {
    address.parse().is_ok_and(|address| wallet.can_sign_for(address))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx;

    #[test]
    fn a_mistyped_address_is_refused() {
        let good = tx::AMBIRE.to_string();
        assert_eq!(parse_address(&format!(" {good} ")).unwrap(), tx::AMBIRE);
        assert!(parse_address(&good.to_lowercase()).is_ok());
        let swapped = good.replacen("7F", "7f", 1).replacen("FC", "Fc", 1);
        assert_ne!(swapped, good);
        assert!(parse_address(&swapped).is_err());
        assert!(parse_address(&good[2..]).is_err());
    }

    #[tokio::test]
    async fn the_key_goes_only_with_its_last_account() {
        let folder = std::env::temp_dir().join(format!("saf0o-{}", uuid::Uuid::new_v4()));
        let wallet = Wallet::open(&folder).unwrap();
        let phrase = Secret::new_phrase();
        assert_eq!(phrase.split(' ').count(), 12);
        wallet.import_secret(Secret::from_phrase(&phrase).unwrap(), "correct horse", "First").unwrap();
        let signer = wallet.signers.list()[0].clone();
        // Not the next one: money can be on any account of a phrase, so the user picks.
        wallet.add_phrase_account(&signer.id, signer.addresses[7].parse().unwrap()).unwrap();
        assert_eq!(wallet.read(Main::current_account).unwrap(), signer.addresses[7].to_lowercase());
        // An account the phrase cannot sign for must not look like one of its accounts.
        assert!(wallet.add_phrase_account(&signer.id, tx::AMBIRE).is_err());
        assert_eq!(wallet.read(|main| main.accounts.len()), 2);

        wallet.remove_account(&signer.addresses[7]).unwrap();
        assert_eq!(wallet.signers.list().len(), 1);
        assert_eq!(wallet.read(Main::current_account).unwrap(), signer.addresses[0].to_lowercase());
        assert_eq!(wallet.is_last_of_signer(&signer.addresses[0]), Some(signer.id));
        wallet.remove_account(&signer.addresses[0]).unwrap();
        assert!(wallet.signers.list().is_empty());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn a_stored_key_is_always_listed() {
        let folder = std::env::temp_dir().join(format!("saf0o-{}", uuid::Uuid::new_v4()));
        let wallet = Wallet::open(&folder).unwrap();
        let key = || Secret::from_private_key(&"11".repeat(32)).unwrap();
        wallet.import_secret(key(), "correct horse", "Lost").unwrap();
        let phrase = Secret::from_phrase(&Secret::new_phrase()).unwrap();
        wallet.import_secret(phrase, "correct horse", "").unwrap();
        let signers = wallet.signers.list();
        let first = |kind| signers.iter().find(|it| it.kind == kind).unwrap().addresses[0].to_lowercase();
        // As the Electron app left it: the key file is there, the account is not.
        wallet.update(|main| main.accounts.clear());
        wallet.save().unwrap();
        drop(wallet);

        let wallet = Wallet::open(&folder).unwrap();
        let mut expected = vec![first(Kind::Ring), first(Kind::Seed)];
        expected.sort();
        assert_eq!(wallet.read(|main| main.accounts.keys().cloned().collect::<Vec<_>>()), expected);
        assert!(wallet.read(Main::current_account).is_some());
        // The import still refuses the key, so the user must be able to see and remove it.
        assert!(wallet.import_secret(key(), "correct horse", "").is_err());
        wallet.remove_account(&first(Kind::Ring)).unwrap();
        wallet.import_secret(key(), "correct horse", "").unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_first_node_is_the_one_the_user_moved_there() {
        let mut nodes = [1, 2, 3].map(|id| Endpoint::custom(id, "https://node.example"));
        let order = |nodes: &[Endpoint]| nodes.iter().map(|node| node.id.clone()).collect::<Vec<_>>().join(" ");
        move_entry(&mut nodes, "rpc-3", true);
        move_entry(&mut nodes, "rpc-3", true);
        assert_eq!(order(&nodes), "rpc-3 rpc-1 rpc-2");
        // At the ends nothing falls out.
        move_entry(&mut nodes, "rpc-3", true);
        move_entry(&mut nodes, "rpc-2", false);
        assert_eq!(order(&nodes), "rpc-3 rpc-1 rpc-2");
    }
}
