//! Names the user gives to addresses.

use alloy_primitives::Address;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Wallet,
    abi::is_visible,
    accounts::parse_address,
    iso_time, now_ms,
    rpc::{RpcError, RpcResult},
    state::Main,
};

const FIELD: &str = "addressBook";
const FORMAT: &str = "frame-address-book";
const MAX_CONTACTS: usize = 1000;
const MAX_NAME: usize = 80;
const MAX_NOTE: usize = 280;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case", rename_all_fields = "camelCase")]
pub enum Provenance {
    Saved,
    /// The user compared the address with another source.
    VerifiedOutOfBand {
        verified_at: u64,
        note: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    /// With checksum, unlike the key in the profile.
    pub address: String,
    pub name: String,
    pub note: String,
    pub provenance: Provenance,
    pub created_at: u64,
    pub updated_at: u64,
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

fn id(address: Address) -> String {
    format!("{address:?}").to_lowercase()
}

/// One line without hidden characters, which could make one name look like another.
fn clean(text: &str, what: &str, limit: usize) -> RpcResult<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > limit {
        return Err(failed(format!("The {what} can have at most {limit} characters")));
    }
    if !text.chars().all(is_visible) {
        return Err(failed(format!("The {what} has characters that cannot be shown")));
    }
    Ok(text)
}

impl Main {
    fn contacts(&self) -> impl Iterator<Item = Contact> {
        let all = self.rest.get(FIELD).and_then(Value::as_object).into_iter().flatten();
        all.filter_map(|(_, entry)| serde_json::from_value(entry.clone()).ok())
    }

    fn save_contact(
        &mut self,
        address: Address,
        name: &str,
        note: &str,
        checked: Option<&str>,
        now: u64,
    ) -> RpcResult<()> {
        let (name, note) = (clean(name, "name", MAX_NAME)?, clean(note, "note", MAX_NOTE)?);
        if name.is_empty() {
            return Err(failed("Enter a name"));
        }
        let how = clean(checked.unwrap_or_default(), "note about the check", MAX_NOTE)?;
        let text = address.to_string();
        // Two contacts with one name would make it unclear where a payment goes.
        let same = |contact: &Contact| contact.address != text && contact.name.to_lowercase() == name.to_lowercase();
        if self.contacts().any(|contact| same(&contact)) {
            return Err(failed("Another contact has this name"));
        }
        let old = self.contacts().find(|contact| contact.address == text);
        if old.is_none() && self.contacts().count() >= MAX_CONTACTS {
            return Err(failed(format!("There can be at most {MAX_CONTACTS} contacts")));
        }
        let created_at = old.as_ref().map_or(now, |old| old.created_at);
        let provenance = match old.map(|old| old.provenance) {
            _ if checked.is_none() => Provenance::Saved,
            // The time of the check stays when only the words about it change.
            Some(Provenance::VerifiedOutOfBand { verified_at, .. }) => {
                Provenance::VerifiedOutOfBand { verified_at, note: how }
            }
            _ => Provenance::VerifiedOutOfBand { verified_at: now, note: how },
        };
        let contact = Contact { address: text, name, note, provenance, created_at, updated_at: now.max(created_at) };
        let all = self.rest.entry(FIELD).or_insert_with(|| json!({}));
        if !all.is_object() {
            *all = json!({});
        }
        all[id(address)] = json!(contact);
        Ok(())
    }
}

impl Wallet {
    /// All contacts as a file of the Electron app.
    pub fn export_contacts(&self) -> String {
        let file =
            json!({ "format": FORMAT, "version": 2, "exportedAt": iso_time(now_ms()), "entries": self.contacts() });
        format!("{file:#}\n")
    }

    /// Adds the contacts of a file. Returns how many are new and how many were left out, because the address or
    /// the name is taken.
    pub fn import_contacts(&self, file: &str) -> RpcResult<(usize, usize)> {
        let file: Value = serde_json::from_str(file).map_err(|_| failed("This is not a contacts file"))?;
        let entries = file["entries"].as_array().filter(|_| file["format"] == FORMAT);
        let entries = entries.ok_or_else(|| failed("This is not a contacts file"))?;
        let parse = |entry: &Value| {
            let text = |field: &str| entry[field].as_str().unwrap_or_default().to_owned();
            // Version 1 had no notes about how an address was checked.
            let checked = file["version"] == 2 && entry["provenance"]["status"] == "verified-out-of-band";
            let checked = checked.then(|| entry["provenance"]["note"].as_str().unwrap_or_default().to_owned());
            Ok((parse_address(&text("address"))?, text("name"), text("note"), checked))
        };
        let entries = entries.iter().map(parse).collect::<Result<Vec<_>, RpcError>>()?;
        let now = now_ms();
        Ok(self.update(|main| {
            let mut added = 0;
            for (address, name, note, checked) in &entries {
                let known = main.contacts().any(|contact| contact.address == address.to_string());
                added +=
                    usize::from(!known && main.save_contact(*address, name, note, checked.as_deref(), now).is_ok());
            }
            (added, entries.len() - added)
        }))
    }

    /// All contacts by name.
    pub fn contacts(&self) -> Vec<Contact> {
        let mut all: Vec<Contact> = self.read(|main| main.contacts().collect());
        all.sort_by_cached_key(|contact| contact.name.to_lowercase());
        all
    }

    /// Adds a contact, or changes the one with this address when `edit` is set. `checked`: how the user compared the
    /// address with another source, if they did. It can be empty.
    pub fn save_contact(
        &self,
        address: &str,
        name: &str,
        note: &str,
        checked: Option<&str>,
        edit: bool,
    ) -> RpcResult<()> {
        let address = parse_address(address)?;
        self.update(|main| {
            let known = main.rest.get(FIELD).is_some_and(|all| all.get(id(address)).is_some());
            if known && !edit {
                return Err(failed("This address is already a contact"));
            }
            main.save_contact(address, name, note, checked, now_ms())
        })
    }

    pub fn remove_contact(&self, address: Address) {
        self.update(|main| {
            if let Some(all) = main.rest.get_mut(FIELD).and_then(Value::as_object_mut) {
                all.shift_remove(&id(address));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_contact_name_is_unique_and_shows_what_it_is() {
        let [a, b] = [0xaa, 0xbb].map(Address::repeat_byte);
        let mut main = Main::default();
        main.save_contact(a, "  My \n bank ", "", None, 5).unwrap();
        assert_eq!(main.name_of(a), Some("My bank"));
        assert!(main.save_contact(b, "my BANK", "", None, 5).is_err(), "a payment could go to the wrong one");
        assert!(main.save_contact(b, "My\u{202e} bank", "", None, 5).is_err());
        assert!(main.save_contact(b, "My bank\u{2060}", "", None, 5).is_err());
        assert!(main.save_contact(b, " ", "", None, 5).is_err());
        assert!(main.save_contact(b, &"x".repeat(81), "", None, 5).is_err());
        assert_eq!(main.contacts().count(), 1);
    }

    #[test]
    fn contacts_keep_the_electron_format_and_the_time_of_the_check() {
        let a = Address::repeat_byte(0xaa);
        let mut main = Main::default();
        main.save_contact(a, "Bank", "", Some(""), 5).unwrap();
        main.save_contact(a, "Savings", "old one", Some("by phone"), 9).unwrap();
        let expected = json!({ "address": a.to_string(), "name": "Savings", "note": "old one", "createdAt": 5, "updatedAt": 9,
                               "provenance": { "status": "verified-out-of-band", "verifiedAt": 5, "note": "by phone" } });
        assert_eq!(main.rest[FIELD], json!({ id(a): expected }));
        main.save_contact(a, "Savings", "", None, 10).unwrap();
        assert_eq!(main.rest[FIELD][id(a)]["provenance"], json!({ "status": "saved" }));
    }
}
