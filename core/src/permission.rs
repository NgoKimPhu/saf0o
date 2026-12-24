//! Account permissions: which origin may call which methods, for one account, on which chains, until when.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rpc::{RpcError, RpcResult, quantity};

pub const LIFETIME_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const CAVEAT: &str = "saf0o:permissionScope";

/// Methods an approved origin gets. Kept sorted: the list is stored and shown as is.
const GRANTED_METHODS: [&str; 20] = [
    "eth_accounts",
    "eth_coinbase",
    "eth_sendRawTransaction",
    "eth_sendTransaction",
    "eth_sign",
    "eth_signTypedData",
    "eth_signTypedData_v1",
    "eth_signTypedData_v3",
    "eth_signTypedData_v4",
    "personal_ecRecover",
    "personal_sign",
    "wallet_addEthereumChain",
    "wallet_getAssets",
    "wallet_getCallsStatus",
    "wallet_getCapabilities",
    "wallet_getEthereumChains",
    "wallet_sendCalls",
    "wallet_showCallsStatus",
    "wallet_switchEthereumChain",
    "wallet_watchAsset",
];

/// These answer unapproved origins themselves: with an empty result, or by asking for consent.
const SELF_CHECKED: [&str; 5] =
    ["eth_accounts", "eth_coinbase", "wallet_getAssets", "wallet_getCapabilities", "wallet_switchEthereumChain"];

pub fn requires_standing_permission(method: &str) -> bool {
    GRANTED_METHODS.contains(&method) && !SELF_CHECKED.contains(&method)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Scope {
    account: String,
    methods: Vec<String>,
    chains: Vec<String>,
    expires_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Caveat {
    r#type: String,
    value: Scope,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Permission {
    version: u64,
    pub origin: String,
    provider: bool,
    pub handler_id: String,
    parent_capability: String,
    caveats: [Caveat; 1],
    granted_at: u64,
}

impl Permission {
    pub fn new(account: &str, mut chains: Vec<u64>, origin_id: &str, origin: &str, now: u64) -> Self {
        chains.sort_unstable();
        chains.dedup();
        Self {
            version: 1,
            origin: origin.into(),
            provider: true,
            handler_id: origin_id.into(),
            parent_capability: "eth_accounts".into(),
            caveats: [Caveat {
                r#type: CAVEAT.into(),
                value: Scope {
                    account: account.to_lowercase(),
                    methods: GRANTED_METHODS.map(String::from).into(),
                    chains: chains.into_iter().map(quantity).collect(),
                    expires_at: now + LIFETIME_MS,
                },
            }],
            granted_at: now,
        }
    }

    pub fn expires_at(&self) -> u64 {
        self.caveats[0].value.expires_at
    }

    pub fn chains(&self) -> impl Iterator<Item = u64> {
        let parse = |chain: &String| u64::from_str_radix(chain.trim_start_matches("0x"), 16).ok();
        self.caveats[0].value.chains.iter().filter_map(parse)
    }

    pub fn covers(&self, account: &str, origin_id: &str, method: &str, chain: Option<u64>, now: u64) -> bool {
        let [Caveat { r#type, value: scope }] = &self.caveats;
        self.version == 1
            && self.provider
            && self.parent_capability == "eth_accounts"
            && r#type == CAVEAT
            && self.handler_id == origin_id
            && scope.account == account.to_lowercase()
            && now < scope.expires_at
            && scope.methods.iter().any(|granted| granted == method)
            && chain.is_none_or(|id| scope.chains.contains(&quantity(id)))
    }

    /// EIP-2255 view of the grant.
    pub fn to_eip2255(&self) -> Value {
        json!({ "invoker": self.origin, "parentCapability": self.parent_capability, "caveats": self.caveats })
    }
}

/// `wallet_requestPermissions` parameters: only `eth_accounts`, optionally with the methods the app needs.
pub fn parse_request(params: &Value) -> RpcResult<Vec<String>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        eth_accounts: Accounts,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Accounts {
        #[serde(default)]
        required_methods: Vec<String>,
    }
    let ([request],): ([Request; 1],) = (serde_json::from_value(params.clone()).map_err(RpcError::invalid_params)?,);
    let methods = request.eth_accounts.required_methods;
    if methods.len() > 32 || methods.iter().any(|m| m.is_empty() || m.len() > 128) {
        return Err(RpcError::invalid_params("invalid permission request"));
    }
    Ok(methods)
}

/// Whether the kind of signer behind an account can serve a method at all.
pub fn signer_supports(signer_type: &str, method: &str) -> bool {
    let software = matches!(signer_type, "ring" | "seed");
    let hardware = matches!(signer_type, "ledger" | "trezor");
    match method.strip_prefix("eth_").unwrap_or(method) {
        "personal_sign" | "sign" | "sendTransaction" | "wallet_sendCalls" => software || hardware,
        "signTypedData_v4" => software || hardware,
        "signTypedData" | "signTypedData_v1" | "signTypedData_v3" => software,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "0xAAaAaAaaAaAaAaaAaAAAAAAAAaaaAaAaAaaAaaAa";

    #[test]
    fn a_grant_is_bound_to_account_origin_chain_method_and_time() {
        let grant = Permission::new(ACCOUNT, vec![10, 1, 10], "origin", "https://a", 1000);
        assert!(grant.covers(ACCOUNT, "origin", "eth_sendTransaction", Some(10), 1000));
        assert!(!grant.covers("0xb", "origin", "eth_accounts", None, 1000));
        assert!(!grant.covers(ACCOUNT, "other", "eth_accounts", None, 1000));
        assert!(!grant.covers(ACCOUNT, "origin", "eth_accounts", Some(137), 1000));
        assert!(!grant.covers(ACCOUNT, "origin", "eth_requestAccounts", None, 1000));
        assert!(!grant.covers(ACCOUNT, "origin", "eth_accounts", None, 1000 + LIFETIME_MS));
    }

    #[test]
    fn unknown_permission_fields_are_refused() {
        let mut stored = serde_json::to_value(Permission::new(ACCOUNT, vec![1], "origin", "https://a", 1)).unwrap();
        assert!(serde_json::from_value::<Permission>(stored.clone()).is_ok());
        stored["caveats"][0]["value"]["extra"] = json!(true);
        assert!(serde_json::from_value::<Permission>(stored).is_err());
    }
}
