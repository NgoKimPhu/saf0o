//! Signature requests: plain messages and typed data, with what the user should know before signing.

use std::{sync::Arc, time::Duration};

use alloy_primitives::{Address, B256, U256, eip191_hash_message, hex};
use serde_json::Value;

use crate::{
    Wallet, abi,
    gas::parse_quantity,
    guard,
    keys::Signature,
    now_ms,
    operation::{Token, short},
    provider::Call,
    requests::Kind,
    rpc::{RpcError, RpcResult},
    typed_data::{TypedData, Version},
    wallet::Event,
};

/// A slow node must not hold the question back.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(3);
const SIGN_IN: &str = " wants you to sign in with your Ethereum account:";
const INCOMPLETE: &str = "The sign-in message is incomplete or not in the usual form";

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub bytes: Vec<u8>,
    /// Readable text. `None` for a hash or other binary data.
    pub text: Option<String>,
    /// The method is part of the permission check when the user approves.
    method: String,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypedRequest {
    pub typed: TypedData,
    method: String,
    pub warnings: Vec<String>,
    /// The token of a permit, when its contract answered.
    pub token: Option<Token>,
}

impl TypedRequest {
    /// The token contract and amount of an EIP-2612 permit for this network, which the user may lower.
    pub fn permit(&self, chain: u64) -> Option<(Address, U256)> {
        let (domain, message) = (&self.typed.data["domain"], &self.typed.data["message"]);
        let right = self.typed.data["primaryType"] == "Permit"
            && !message["spender"].is_null()
            && number(&domain["chainId"]) == Some(U256::from(chain));
        let token = domain["verifyingContract"].as_str().filter(|_| right)?.parse().ok()?;
        Some((token, number(&message["value"])?))
    }

    /// The same permit for another amount.
    fn with_amount(&self, amount: U256, chain: u64) -> RpcResult<Self> {
        self.permit(chain).ok_or_else(|| RpcError::new(-32603, "This amount cannot be changed"))?;
        let mut data = self.typed.data.clone();
        data["message"]["value"] = amount.to_string().into();
        let typed = TypedData::parse(data, Some(self.typed.version))?;
        let warnings = authority_warnings(&typed, chain);
        Ok(Self { typed, warnings, method: self.method.clone(), token: self.token.clone() })
    }

    /// Who gets a permission or tokens, and then the token contracts. Empty when the data is for another network.
    pub(crate) fn parties(&self, chain: u64) -> Vec<Address> {
        let (domain, message) = (&self.typed.data["domain"], &self.typed.data["message"]);
        let id = number(&domain["chainId"]);
        let kind = self.typed.data["primaryType"].as_str().unwrap_or_default();
        if id != Some(U256::from(chain)) || !(kind.starts_with("Permit") || kind.ends_with("WithAuthorization")) {
            return vec![];
        }
        let mut found = vec![&message["spender"], &message["to"]];
        for list in [&message["details"], &message["permitted"]] {
            match list {
                Value::Array(items) => found.extend(items.iter().map(|item| &item["token"])),
                item => found.push(&item["token"]),
            }
        }
        found.push(&domain["verifyingContract"]);
        let address = |value: &Value| value.as_str().and_then(|text| text.parse().ok());
        found.into_iter().filter_map(address).filter(|address| *address != abi::PERMIT2).collect()
    }

    #[cfg(test)]
    pub(crate) fn for_test(typed: TypedData) -> Self {
        Self { typed, method: String::new(), warnings: vec![], token: None }
    }
}

/// An amount in typed data: hex, decimal text or a number.
pub(crate) fn number(value: &Value) -> Option<U256> {
    parse_quantity(value).or_else(|| value.as_str()?.parse().ok()).or(value.as_u64().map(U256::from))
}

fn is_account(value: &Value, account: Address) -> bool {
    value.as_str().is_some_and(|text| text.starts_with("0x") && text.parse() == Ok(account))
}

/// `personal_sign` is `[message, address]` and `eth_sign` is `[address, message]`. Apps mix up the first one.
fn parse_message(method: &str, params: &Value, account: Address) -> RpcResult<Vec<u8>> {
    let params =
        params.as_array().ok_or_else(|| RpcError::invalid_params("message signing params must be an array"))?;
    let message = match (method, params.as_slice()) {
        ("eth_sign", [address, message]) if is_account(address, account) => message,
        ("personal_sign", [message, address] | [message, address, _]) if is_account(address, account) => message,
        ("personal_sign", [address, message] | [address, message, _]) if is_account(address, account) => message,
        ("eth_sign", [_, _]) => return Err(RpcError::invalid_params("signing address must be the selected account")),
        ("eth_sign", _) => return Err(RpcError::invalid_params("eth_sign requires [address, message]")),
        (_, [_, _] | [_, _, _]) => {
            return Err(RpcError::invalid_params("personal_sign signing address must be the selected account"));
        }
        _ => return Err(RpcError::invalid_params("personal_sign requires [message, address]")),
    };
    let text = message.as_str().ok_or_else(|| RpcError::invalid_params("message must be a string"))?;
    if text.starts_with("0x") || text.starts_with("0X") {
        return hex::decode(&text[2..])
            .map_err(|_| RpcError::invalid_params("0x-prefixed message must contain complete hexadecimal bytes"));
    }
    Ok(text.as_bytes().to_vec())
}

/// Checks an EIP-4361 sign-in message against who really asks. A phishing site shows the text of another one.
fn sign_in_warnings(text: &str, origin: &str, account: Address, chain: u64, now_ms: u64) -> Vec<String> {
    let Some((domain, rest)) = text.split_once(SIGN_IN) else {
        let similar = text.contains(SIGN_IN.trim_end_matches(':'));
        return if similar { vec![INCOMPLETE.into()] } else { vec![] };
    };
    let mut warnings = Vec::new();
    let domain = domain.rsplit_once("://").map_or(domain, |(_, domain)| domain);
    let host = |url: &str| url::Url::parse(url).ok().map(|url| (url.host_str().map(str::to_owned), url.port()));
    let origin = host(if origin.contains("://") { origin } else { "" });
    if origin.is_none() || origin != host(&format!("https://{domain}")) {
        warnings.push(format!("This signs you in to {domain}, but another app asks for it"));
    }
    // The last one counts: the free text of the app comes before the fields, and can look like one.
    let field = |name: &str| rest.lines().rev().find_map(|line| line.strip_prefix(name)).map(str::trim);
    if rest.lines().nth(1).and_then(|line| line.trim().parse().ok()) != Some(account) {
        warnings.push("The message names a different account".into());
    }
    match field("Chain ID:") {
        Some(id) if id.parse() == Ok(chain) => {}
        Some(id) => warnings.push(format!("The message is for network {id}, not for the current one")),
        None => {}
    }
    let now = i64::try_from(now_ms / 1000).unwrap_or(i64::MAX);
    let [issued, start, end] =
        ["Issued At:", "Not Before:", "Expiration Time:"].map(|name| field(name).map(unix_seconds));
    let is_complete = ["URI:", "Version:", "Chain ID:", "Nonce:"].iter().all(|name| field(name).is_some());
    if !is_complete || issued.is_none() || [issued, start, end].contains(&Some(None)) {
        warnings.push(INCOMPLETE.into());
    }
    if end.flatten().is_some_and(|end| end <= now) {
        warnings.push("This sign-in message has expired".into());
    }
    if start.flatten().is_some_and(|start| start > now) {
        warnings.push("This sign-in message is not valid yet".into());
    }
    if issued.flatten().is_some_and(|issued| issued > now) {
        warnings.push("This sign-in message has a date in the future".into());
    }
    warnings
}

/// Seconds since 1970 of a time such as `2026-12-25T08:30:00.000Z` or `2026-12-25T08:30:00+07:00`.
fn unix_seconds(text: &str) -> Option<i64> {
    let number = |from: usize, to: usize| {
        let digits = text.get(from..to).filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))?;
        digits.parse::<i64>().ok()
    };
    let is_mark = |at: usize, marks: &[u8]| text.as_bytes().get(at).is_some_and(|byte| marks.contains(byte));
    let marks = [(4, &b"-"[..]), (7, b"-"), (10, b"Tt"), (13, b":"), (16, b":")];
    if !marks.iter().all(|(at, marks)| is_mark(*at, marks)) {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !((1..=12).contains(&month) && (1..=31).contains(&day) && hour < 24 && minute < 60 && second <= 60) {
        return None;
    }
    let mut zone = 19;
    if is_mark(zone, b".") {
        zone += 1 + text[20..].bytes().take_while(u8::is_ascii_digit).count();
    }
    let offset = match text.get(zone..)? {
        "Z" | "z" => 0,
        other if other.len() == 6 && is_mark(zone, b"+-") && is_mark(zone + 3, b":") => {
            let minutes = number(zone + 1, zone + 3)? * 60 + number(zone + 4, zone + 6)?;
            if is_mark(zone, b"-") { -minutes } else { minutes }
        }
        _ => return None,
    };
    // Days since 1970, with years that start in March so that the leap day comes last.
    let (year, month) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = year * 365 + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    let days = days + (month * 153 + 2) / 5 + day - 1 - 719_468;
    Some(((days * 24 + hour) * 60 + minute - offset) * 60 + second)
}

/// What a typed message lets someone do with the account's tokens.
fn authority_warnings(typed: &TypedData, chain: u64) -> Vec<String> {
    if typed.version == Version::V1 {
        return vec!["This old signature format does not say which app or network it is for".into()];
    }
    let (domain, message) = (&typed.data["domain"], &typed.data["message"]);
    let mut warnings = Vec::new();
    match domain.get("chainId").map(number) {
        None => warnings.push("The signature is valid on every network".into()),
        Some(id) if id == Some(U256::from(chain)) => {}
        Some(_) => warnings.push("The signature is for a different network than the app uses".into()),
    }
    let address = |value: &Value| value.as_str().and_then(|text| text.parse::<Address>().ok()).map(short);
    let named = |value: &Value| address(value).unwrap_or_else(|| "an unknown address".into());
    let contract = named(&domain["verifyingContract"]);
    let amount = |value: &Value| match number(value) {
        Some(amount) if abi::is_unlimited(amount) => "an unlimited amount".to_owned(),
        Some(amount) => format!("{amount} units"),
        None => "an unknown amount".to_owned(),
    };
    let primary = typed.data["primaryType"].as_str().unwrap_or_default();
    match primary {
        "Permit" if !message["spender"].is_null() => {
            let amount =
                if message["allowed"] == true { "an unlimited amount".into() } else { amount(&message["value"]) };
            warnings.push(format!("{} may take {amount} of the token {contract}", named(&message["spender"])));
        }
        "TransferWithAuthorization" | "ReceiveWithAuthorization" => warnings.push(format!(
            "This sends {} of the token {contract} to {}",
            amount(&message["value"]),
            named(&message["to"])
        )),
        _ if primary.starts_with("Permit") => {
            // Permit2: one permission or a list, under one of two names.
            let list = [&message["details"], &message["permitted"]].into_iter().find(|value| !value.is_null());
            let items = match list {
                Some(Value::Array(items)) => items.iter().collect(),
                Some(item) => vec![item],
                None => vec![],
            };
            let spender = named(&message["spender"]);
            for item in &items {
                warnings.push(format!(
                    "{spender} may take {} of the token {}",
                    amount(&item["amount"]),
                    named(&item["token"])
                ));
            }
            if !items.is_empty() && address(&domain["verifyingContract"]) != Some(short(abi::PERMIT2)) {
                warnings.push("This looks like Permit2 but is for another contract".into());
            }
        }
        _ => {}
    }
    warnings
}

/// `[address, data]`, or swapped when only the second one is an address.
fn parse_typed(method: &str, params: &Value, account: Address) -> RpcResult<TypedData> {
    let invalid = RpcError::invalid_params;
    let params = params.as_array().ok_or_else(|| invalid("expected an array"))?;
    let is_address = |value: Option<&Value>| {
        value.and_then(Value::as_str).is_some_and(|text| text.starts_with("0x") && text.parse::<Address>().is_ok())
    };
    let (address, data) = match (params.first(), params.get(1)) {
        (first, second) if is_address(second) && !is_address(first) => (second, first),
        pair => pair,
    };
    if !is_address(address) {
        return Err(invalid("invalid signing address"));
    }
    if !address.is_some_and(|address| is_account(address, account)) {
        return Err(RpcError::new(-32603, "Sign request is not from currently selected account"));
    }
    let data = match data.ok_or_else(|| invalid("missing typed data"))? {
        Value::String(text) => serde_json::from_str(text).map_err(|_| invalid("malformed typed data JSON"))?,
        data => data.clone(),
    };
    let version = match method.rsplit('_').next() {
        Some("v3") => Some(Version::V3),
        Some("v4") => Some(Version::V4),
        _ => Some(Version::V1),
    };
    // The plain method name means V1 only for V1 data. Apps also use it for the newer formats.
    let version = if method == "eth_signTypedData" { None } else { version };
    let typed = TypedData::parse(data, version)?;
    // A permit for another owner is useless, so an app that asks for one is broken or lies.
    let message = &typed.data["message"];
    let owner = match typed.data["primaryType"].as_str() {
        Some("Permit") => &message["owner"],
        Some("TransferWithAuthorization" | "ReceiveWithAuthorization") => &message["from"],
        _ => &Value::Null,
    };
    if !owner.is_null() && !is_account(owner, account) {
        return Err(invalid("permit owner does not match signing address"));
    }
    Ok(typed)
}

pub(crate) fn typed_request(method: &str, params: &Value, account: Address, chain: u64) -> RpcResult<TypedRequest> {
    let typed = parse_typed(method, params, account)?;
    let warnings = authority_warnings(&typed, chain);
    Ok(TypedRequest { typed, method: method.into(), warnings, token: None })
}

impl Wallet {
    pub(crate) async fn sign_message(self: &Arc<Self>, call: &Call<'_>) -> RpcResult {
        let account = self.signing_account()?;
        let method = call.request.method.clone();
        let bytes = parse_message(&method, &call.request.params, account)?;
        // 32 bytes are almost always a hash, even when they happen to be readable.
        let text = String::from_utf8(bytes.clone()).ok().filter(|_| bytes.len() != 32);
        let origin = self.read(|main| main.origins.get(call.origin_id).map(|origin| origin.name.clone()));
        let mut warnings = match &text {
            Some(text) => sign_in_warnings(text, &origin.unwrap_or_default(), account, call.chain, now_ms()),
            None => vec!["This is not readable text. Sign it only if you know what it is".into()],
        };
        if method == "eth_sign" {
            warnings.push("The app uses an old method that other wallets block".into());
        }
        self.ask(call, Kind::Message(Message { bytes, text, method, warnings })).await
    }

    pub(crate) async fn sign_typed_data(self: &Arc<Self>, call: &Call<'_>) -> RpcResult {
        let method = call.request.method.clone();
        let mut request = typed_request(&method, &call.request.params, self.signing_account()?, call.chain)?;
        if let Some((token, _)) = request.permit(call.chain) {
            let read = tokio::time::timeout(TOKEN_TIMEOUT, self.token(call.chain, token));
            request.token = read.await.ok().flatten();
        }
        self.ask(call, Kind::TypedData(request)).await
    }

    async fn ask(self: &Arc<Self>, call: &Call<'_>, kind: Kind) -> RpcResult {
        let pending = self.pending(call.origin_id, call.chain, kind);
        self.read(|main| guard::check(main, &pending))?;
        self.look_into(&pending);
        let waiter = self.requests.push(pending);
        self.emit(Event::Request);
        waiter.wait().await
    }

    /// Changes how much an open permit allows. The app gets a signature for this amount.
    pub fn limit_permit(&self, id: &str, amount: U256) -> RpcResult<()> {
        let mut result = Err(RpcError::new(-32603, "This request is no longer available"));
        self.requests.modify(|request| {
            if request.id == id
                && let Kind::TypedData(permit) = &mut request.kind
            {
                result = permit.with_amount(amount, request.chain).map(|changed| *permit = changed);
            }
        });
        self.emit(Event::Changed);
        result
    }

    /// Signs a message or typed data the user accepted. After an error they can fix, it stays open.
    pub async fn approve_signature(&self, id: &str, confirmed: bool) -> RpcResult<()> {
        let gone = || RpcError::new(-32603, "This request is no longer available");
        let request = self.requests.approve(id).ok_or_else(gone)?;
        let signature = async {
            let (digest, method, warnings): (B256, _, _) = match &request.kind {
                Kind::Message(message) => (eip191_hash_message(&message.bytes), &message.method, &message.warnings),
                Kind::TypedData(request) => (request.typed.digest, &request.method, &request.warnings),
                _ => return Err(RpcError::new(-32603, "This request is not a signature")),
            };
            let limits = self.read(|main| guard::check(main, &request))?;
            if !(warnings.is_empty() && limits.is_empty()) && !confirmed {
                return Err(RpcError::new(-32603, "Confirm the warnings first"));
            }
            if !self.request_allowed(&request, method, request.chain) {
                return Err(RpcError::new(4100, "The app no longer has access to this account"));
            }
            let account: Address = request.account.parse().map_err(|_| gone())?;
            let signature = match (self.holder(account), &request.kind) {
                (Some(holder), Kind::Message(message)) => self.message_on_device(holder, message.bytes.clone()).await?,
                (Some(holder), Kind::TypedData(request)) => self.typed_on_device(holder, request.typed.clone()).await?,
                _ => self.signers.with_key(account, |key| key.sign(digest))?,
            };
            if signature.recover(digest) != Some(account) {
                return Err(RpcError::new(-32603, "The signature check failed"));
            }
            Ok(signature.to_hex())
        };
        match signature.await {
            Ok(signature) => {
                self.requests.finish(id, Ok(signature.into()));
                self.note_answer(&request, true);
                self.emit(Event::Changed);
                Ok(())
            }
            Err(error) => {
                self.requests.reopen(id);
                Err(error)
            }
        }
    }
}

/// `personal_ecRecover`: the account that signed a message.
pub(crate) fn recover(params: &Value) -> RpcResult {
    let bytes = |index: usize| params[index].as_str().and_then(|text| hex::decode(text.strip_prefix("0x")?).ok());
    let (Some(message), Some(signature)) = (bytes(0), bytes(1)) else {
        return Err(RpcError::new(-32602, "Invalid personal_ecRecover params"));
    };
    let signature = Signature::parse(&signature).and_then(|signature| signature.recover(eip191_hash_message(message)));
    let signer = signature.ok_or_else(|| RpcError::new(-32603, "The signature is invalid"))?;
    Ok(format!("{signer:?}").to_lowercase().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ACCOUNT: Address = Address::repeat_byte(0xaa);

    #[test]
    fn both_parameter_orders_sign_the_same_message() {
        let account = json!(ACCOUNT);
        let parse = |method, params| parse_message(method, &params, ACCOUNT).map_err(|error| error.code);
        assert_eq!(parse("personal_sign", json!(["0x6869", account])), Ok(b"hi".to_vec()));
        assert_eq!(parse("personal_sign", json!([account, "hi", "ignored"])), Ok(b"hi".to_vec()));
        assert_eq!(parse("eth_sign", json!([account, "hi"])), Ok(b"hi".to_vec()));
        assert!(parse("eth_sign", json!(["hi", account])).is_err());
        assert!(parse("personal_sign", json!(["hi", Address::ZERO])).is_err());
        assert!(parse("personal_sign", json!(["0x123", account])).is_err());
    }

    /// 2026-12-25T08:30:00Z.
    const NOW: u64 = 1_798_187_400_000;

    fn sign_in(statement: &str, times: &str) -> String {
        let fields = "URI: https://app.example\nVersion: 1\nChain ID: 1\nNonce: 12345678";
        format!("app.example{SIGN_IN}\n{ACCOUNT}\n\n{statement}\n\n{fields}\n{times}")
    }

    #[test]
    fn sign_in_for_another_site_is_flagged() {
        let text = sign_in("Hello", "Issued At: 2026-12-25T08:29:00.000Z");
        let count = |origin, account, chain| sign_in_warnings(&text, origin, account, chain, NOW).len();
        assert_eq!(count("https://app.example", ACCOUNT, 1), 0);
        assert_eq!(count("https://evil.example", ACCOUNT, 1), 1);
        assert_eq!(count("https://app.example:8443", ACCOUNT, 1), 1);
        assert_eq!(count("https://app.example", Address::ZERO, 10), 2);
        assert!(sign_in_warnings("hello", "https://app.example", ACCOUNT, 1, NOW).is_empty());
    }

    #[test]
    fn a_sign_in_that_a_careful_site_would_refuse_is_flagged() {
        let warnings = |text: &str| sign_in_warnings(text, "https://app.example", ACCOUNT, 1, NOW).join("; ");
        let times = |times: &str| warnings(&sign_in("Hello", times));
        let issued = "Issued At: 2026-12-25T08:29:00Z";
        assert_eq!(times(&format!("{issued}\nExpiration Time: 2026-12-25T15:31:00+07:00")), "");
        // Somebody kept an old message, or prepares one for later.
        assert!(times(&format!("{issued}\nExpiration Time: 2026-12-25T15:30:00+07:00")).contains("expired"));
        assert!(times(&format!("{issued}\nNot Before: 2026-12-26T00:00:00Z")).contains("not valid yet"));
        assert!(times("Issued At: 2027-01-01T00:00:00Z").contains("in the future"));
        assert_eq!(times("Issued At: yesterday"), INCOMPLETE);
        assert_eq!(times(""), INCOMPLETE);
        assert_eq!(warnings(&sign_in("Hello", issued).replace("account:", "account")), INCOMPLETE);
        // The free text must not hide what the real field says.
        let other = sign_in("Chain ID: 1", issued).replace("Version: 1\nChain ID: 1", "Version: 1\nChain ID: 10");
        assert!(warnings(&other).contains("network 10"));
    }

    #[test]
    fn times_are_read_across_leap_days_and_zones() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_seconds("2000-02-29T12:00:00.123Z"), Some(951_825_600));
        assert_eq!(unix_seconds("2026-12-25T08:30:00Z"), Some(1_798_187_400));
        assert_eq!(unix_seconds("2026-12-25T01:30:00-07:00"), Some(1_798_187_400));
        for bad in [
            "",
            "2026-12-25",
            "2026-13-25T08:30:00Z",
            "2026-12-25T08:30:00",
            "2026-12-25T08:30:00.é",
            "+026-12-25T08:30:00Z",
        ] {
            assert_eq!(unix_seconds(bad), None, "{bad}");
        }
    }

    #[test]
    fn typed_permissions_are_spelled_out() {
        let field = |name: &str, kind: &str| json!({ "name": name, "type": kind });
        let permit = |owner: Address, value: &str| {
            json!({
                "types": {
                    "EIP712Domain": [field("chainId", "uint256"), field("verifyingContract", "address")],
                    "Permit": [field("owner", "address"), field("spender", "address"), field("value", "uint256")],
                },
                "primaryType": "Permit",
                "domain": { "chainId": 1, "verifyingContract": Address::repeat_byte(1) },
                "message": { "owner": owner, "spender": Address::repeat_byte(2), "value": value },
            })
        };
        let parse = |data: Value| parse_typed("eth_signTypedData_v4", &json!([ACCOUNT, data.to_string()]), ACCOUNT);
        let typed = parse(permit(ACCOUNT, &U256::MAX.to_string())).unwrap();
        let warnings = authority_warnings(&typed, 1);
        assert!(warnings[0].contains("unlimited"), "{warnings:?}");
        assert_eq!(authority_warnings(&typed, 10).len(), 2);
        assert!(parse(permit(Address::ZERO, "1")).is_err());
    }

    #[test]
    fn recovery_finds_the_signer() {
        let key = crate::keys::Key::new([7; 32]).unwrap();
        let signature = key.sign_message(b"hi").to_hex();
        assert_eq!(recover(&json!(["0x6869", signature])).unwrap(), format!("{:?}", key.address()).to_lowercase());
        assert!(recover(&json!(["0x6869", "0x00"])).is_err());
    }

    #[test]
    fn a_lower_permit_signs_the_lower_amount() {
        let data = |value: &str| {
            let field = |name: &str, kind: &str| json!({ "name": name, "type": kind });
            json!({
                "types": {
                    "EIP712Domain": [field("chainId", "uint256"), field("verifyingContract", "address")],
                    "Permit": [field("owner", "address"), field("spender", "address"), field("value", "uint256")],
                },
                "primaryType": "Permit",
                "domain": { "chainId": 1, "verifyingContract": Address::repeat_byte(1) },
                "message": { "owner": ACCOUNT, "spender": Address::repeat_byte(2), "value": value },
            })
        };
        let request =
            |value| typed_request("eth_signTypedData_v4", &json!([ACCOUNT, data(value)]), ACCOUNT, 1).unwrap();
        let wide = request("0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
        assert!(wide.warnings[0].contains("unlimited"));
        let changed = wide.with_amount(U256::from(50), 1).unwrap();
        // The digest is what the key signs. The text alone would not protect anybody.
        assert_eq!(changed.typed.digest, request("50").typed.digest);
        assert_ne!(changed.typed.digest, wide.typed.digest);
        assert!(changed.warnings[0].contains("50 units"));
        assert!(wide.with_amount(U256::from(50), 10).is_err(), "the token of another network");
    }
}
