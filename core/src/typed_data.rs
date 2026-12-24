//! EIP-712 typed data (V3 and V4) and the older V1 format.
//!
//! Reproduces the hashes of the Electron app's signing library for every value it encodes sensibly. Values it
//! coerces in surprising ways, such as numbers for text or non-hex text for an address, are refused here. So are
//! V1 arrays of `string` and `bytes`.

use std::collections::{BTreeSet, HashSet};

use alloy_primitives::{B256, U256, hex, keccak256};
use serde_json::{Map, Value};

use crate::rpc::RpcError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    V1,
    V3,
    V4,
}

/// Typed data that passed every check, with the digest to sign.
#[derive(Clone, Debug, PartialEq)]
pub struct TypedData {
    pub version: Version,
    pub data: Value,
    pub digest: B256,
}

type Object = Map<String, Value>;
type Encoded<T> = Result<T, String>;

struct Field<'a> {
    name: &'a str,
    kind: &'a str,
}

impl TypedData {
    /// `version` is `None` for methods that do not name one.
    pub fn parse(mut data: Value, version: Option<Version>) -> Result<Self, RpcError> {
        let version = version.unwrap_or_else(|| guess_version(&data));
        let digest = match version {
            Version::V1 => legacy_digest(&data),
            _ => digest(&data, version),
        };
        let digest = digest.map_err(RpcError::invalid_params)?;
        if version != Version::V1 {
            let (types, primary) = (data["types"].take(), data["primaryType"].as_str().unwrap_or_default().to_owned());
            if let Some(types) = types.as_object() {
                keep_signed(types, "EIP712Domain", &mut data["domain"]);
                keep_signed(types, &primary, &mut data["message"]);
            }
            data["types"] = types;
        }
        Ok(Self { version, data, digest })
    }

    /// The type as the signature names it. Empty for V1.
    pub fn type_text(&self) -> String {
        match (self.data["types"].as_object(), self.data["primaryType"].as_str()) {
            (Some(types), Some(primary)) => encode_type(types, primary),
            _ => String::new(),
        }
    }
}

/// What a type is, for devices that show typed data field by field.
pub(crate) enum Shape<'a> {
    /// Unsigned and signed numbers, with their size in bytes.
    Uint(usize),
    Int(usize),
    /// `None` for any length.
    Bytes(Option<usize>),
    Text,
    Bool,
    Address,
    Array(&'a str, Option<usize>),
    /// With the number of its fields.
    Struct(usize),
}

impl TypedData {
    /// The hashes of the domain and of the message. A message that is only its domain has no second one.
    pub(crate) fn hashes(&self) -> Option<(B256, Option<B256>)> {
        let types = self.data["types"].as_object()?;
        let primary = self.data["primaryType"].as_str()?;
        let hash = |kind: &str, field: &str| hash_struct(types, kind, self.data[field].as_object()?, self.version).ok();
        let message = if primary == "EIP712Domain" { None } else { Some(hash(primary, "message")?) };
        Some((hash("EIP712Domain", "domain")?, message))
    }

    /// Names and types of the fields of a struct.
    pub(crate) fn fields(&self, name: &str) -> Vec<(&str, &str)> {
        let fields = self.data["types"].as_object().map(|types| fields(types, name)).unwrap_or_default();
        fields.into_iter().map(|field| (field.name, field.kind)).collect()
    }

    pub(crate) fn shape<'a>(&self, kind: &'a str) -> Option<Shape<'a>> {
        if let Some((element, length)) = array_element(kind) {
            return Some(Shape::Array(element, length));
        }
        Some(match kind {
            "string" => Shape::Text,
            "bytes" => Shape::Bytes(None),
            "bool" => Shape::Bool,
            "address" => Shape::Address,
            _ if self.data["types"].get(kind).is_some() => Shape::Struct(self.fields(kind).len()),
            _ if bytes_type(kind).is_some() => Shape::Bytes(bytes_type(kind)),
            _ => match integer_type(kind)? {
                (true, bits) => Shape::Int(bits / 8),
                (false, bits) => Shape::Uint(bits / 8),
            },
        })
    }

    /// The value at a place: 0 for the domain or 1 for the message, then the position in each struct or array.
    /// An array itself gives its length.
    pub(crate) fn value_at(&self, path: &[u64]) -> Option<Vec<u8>> {
        let (root, steps) = path.split_first()?;
        let (mut kind, mut value) = match root {
            0 => ("EIP712Domain", &self.data["domain"]),
            1 => (self.data["primaryType"].as_str()?, &self.data["message"]),
            _ => return None,
        };
        for step in steps {
            let step = usize::try_from(*step).ok()?;
            (kind, value) = if let Some((element, _)) = array_element(kind) {
                (element, value.get(step)?)
            } else {
                let (name, kind) = *self.fields(kind).get(step)?;
                (kind, value.get(name)?)
            };
        }
        if array_element(kind).is_some() {
            return Some(u16::try_from(value.as_array()?.len()).ok()?.to_be_bytes().to_vec());
        }
        match (kind, value) {
            ("string", Value::String(text)) => Some(text.as_bytes().to_vec()),
            ("bytes", Value::String(text)) => text_or_hex(text).ok(),
            ("address" | "bool", _) => pack(kind, value).ok(),
            _ if bytes_type(kind).is_some() || integer_type(kind).is_some() => pack(kind, value).ok(),
            _ => None,
        }
    }
}

/// Removes the fields that no type names. The signature does not cover them, so an app could use them to show
/// the user something else than what they sign.
fn keep_signed(types: &Object, kind: &str, value: &mut Value) {
    match value {
        Value::Array(items) => {
            let element = array_element(kind).map_or(kind, |(element, _)| element);
            items.iter_mut().for_each(|item| keep_signed(types, element, item));
        }
        Value::Object(object) => {
            let fields = fields(types, kind);
            object.retain(|name, _| fields.iter().any(|field| field.name == name));
            for field in fields {
                if let Some(value) = object.get_mut(field.name) {
                    keep_signed(types, field.kind, value);
                }
            }
        }
        _ => {}
    }
}

fn is_identifier(name: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    name.chars().all(part) && name.starts_with(|c: char| part(c) && !c.is_ascii_digit())
}

/// Hyperliquid signs with type names in this namespace. The name is part of the hash, so it stays as it is.
fn is_namespaced(name: &str) -> bool {
    name.strip_prefix("HyperliquidTransaction:").is_some_and(is_identifier)
}

/// The element type of an array type, and its length if it has a fixed one.
fn array_element(kind: &str) -> Option<(&str, Option<usize>)> {
    let (element, length) = kind.strip_suffix(']')?.rsplit_once('[')?;
    match length {
        "" => Some((element, None)),
        _ if length.starts_with(|c: char| c.is_ascii_digit() && c != '0') => {
            Some((element, Some(length.parse().ok()?)))
        }
        _ => None,
    }
}

fn base_type(mut kind: &str) -> &str {
    while let Some((element, _)) = array_element(kind) {
        kind = element;
    }
    kind
}

/// `(signed, bits)` of an integer type.
fn integer_type(kind: &str) -> Option<(bool, usize)> {
    let (signed, bits) = match kind.strip_prefix("uint") {
        Some(bits) => (false, bits),
        None => (true, kind.strip_prefix("int")?),
    };
    // The short forms only get here from V1 data: EIP-712 type checks refuse them by name.
    let bits = if bits.is_empty() { 256 } else { size(bits)? };
    (bits % 8 == 0 && (8..=256).contains(&bits)).then_some((signed, bits))
}

fn bytes_type(kind: &str) -> Option<usize> {
    size(kind.strip_prefix("bytes")?).filter(|size| (1..=32).contains(size))
}

fn size(digits: &str) -> Option<usize> {
    (digits.len() <= 3 && digits.starts_with(|c: char| c.is_ascii_digit() && c != '0')).then(|| digits.parse().ok())?
}

fn is_atomic(kind: &str) -> bool {
    matches!(kind, "address" | "bool" | "bytes" | "string")
        || integer_type(kind).is_some()
        || bytes_type(kind).is_some()
}

/// Names that look like an atomic type but are not one, such as `uint7`.
fn is_reserved(name: &str) -> bool {
    ["uint", "int", "bytes"].iter().any(|p| name.strip_prefix(p).is_some_and(|r| r.bytes().all(|b| b.is_ascii_digit())))
}

fn fields<'a>(types: &'a Object, name: &str) -> Vec<Field<'a>> {
    types.get(name).and_then(Value::as_array).into_iter().flatten().filter_map(field).collect()
}

fn field(value: &Value) -> Option<Field<'_>> {
    Some(Field { name: value.get("name")?.as_str()?, kind: value.get("type")?.as_str()? })
}

fn check_types(types: &Object) -> Encoded<()> {
    for (name, list) in types {
        if !(is_identifier(name) || is_namespaced(name)) || is_atomic(name) || is_reserved(name) {
            return Err(format!("typed data type name {name} is invalid"));
        }
        let mut names = HashSet::new();
        for value in list.as_array().ok_or_else(|| format!("typed data type {name} must be an array"))? {
            let field = field(value)
                .filter(|field| is_identifier(field.name))
                .ok_or_else(|| format!("typed data type {name} contains an invalid field"))?;
            if !names.insert(field.name) {
                return Err(format!("typed data type {name} contains duplicate field {}", field.name));
            }
            let base = base_type(field.kind);
            if (matches!(base, "uint" | "int")) || !is_atomic(base) && (is_reserved(base) || !types.contains_key(base))
            {
                return Err(format!("typed data field {name}.{} has invalid type {}", field.name, field.kind));
            }
            // The type string of such a nested struct would leave out part of what is signed.
            if is_namespaced(base) || (is_namespaced(name) && !is_atomic(base)) {
                return Err("namespaced typed data types cannot use nested structs".into());
            }
        }
    }
    Ok(())
}

fn is_recursive(types: &Object, name: &str) -> bool {
    fn visit<'a>(types: &'a Object, name: &'a str, open: &mut Vec<&'a str>, seen: &mut HashSet<&'a str>) -> bool {
        if open.contains(&name) {
            return true;
        }
        if !seen.insert(name) {
            return false;
        }
        open.push(name);
        let found = fields(types, name).iter().any(|field| visit(types, base_type(field.kind), open, seen));
        open.pop();
        found
    }
    visit(types, name, &mut Vec::new(), &mut HashSet::new())
}

fn has_arrays(types: &Object) -> bool {
    types.keys().any(|name| fields(types, name).iter().any(|field| array_element(field.kind).is_some()))
}

fn guess_version(data: &Value) -> Version {
    if data.is_array() {
        return Version::V1;
    }
    let (Some(types), Some(message), Some(primary)) =
        (data["types"].as_object(), data["message"].as_object(), data["primaryType"].as_str())
    else {
        return Version::V4;
    };
    let recursive = || is_recursive(types, "EIP712Domain") || is_recursive(types, primary);
    // Only V3 has a meaning for missing fields.
    let incomplete = fields(types, primary).iter().any(|field| !message.contains_key(field.name));
    if !has_arrays(types) && incomplete && !recursive() { Version::V3 } else { Version::V4 }
}

fn digest(data: &Value, version: Version) -> Encoded<B256> {
    let object = |name: &str| data[name].as_object().ok_or_else(|| format!("typed data {name} must be an object"));
    let types = object("types")?;
    check_types(types)?;
    if !types.contains_key("EIP712Domain") {
        return Err("typed data types must define EIP712Domain".into());
    }
    let primary = data["primaryType"].as_str().ok_or("typed data primaryType must be a string")?;
    if !types.contains_key(primary) {
        return Err(format!("typed data primaryType {primary} is not defined"));
    }
    let (domain, message) = (object("domain")?, object("message")?);
    if version == Version::V3 {
        if has_arrays(types) {
            return Err("V3 typed data does not support arrays".into());
        }
        if is_recursive(types, "EIP712Domain") || is_recursive(types, primary) {
            return Err("V3 typed data does not support recursive types".into());
        }
    }
    // The domain is hashed on its own, so it cannot refer to other types.
    if fields(types, "EIP712Domain").iter().any(|field| !is_atomic(base_type(field.kind))) {
        return Err("typed data EIP712Domain cannot use other types".into());
    }
    let mut bytes = vec![0x19, 1];
    bytes.extend(hash_struct(types, "EIP712Domain", domain, version)?);
    if primary != "EIP712Domain" {
        bytes.extend(hash_struct(types, primary, message, version)?);
    }
    Ok(keccak256(bytes))
}

fn hash_struct(types: &Object, name: &str, value: &Object, version: Version) -> Encoded<B256> {
    let mut bytes = keccak256(encode_type(types, name)).to_vec();
    for field in fields(types, name) {
        let word = match value.get(field.name) {
            None if version == Version::V3 => continue,
            None if is_atomic(field.kind) || array_element(field.kind).is_some() => {
                return Err(format!("missing value for field {} of type {}", field.name, field.kind));
            }
            None => B256::ZERO,
            Some(value) => encode_value(types, field.kind, value, version)
                .map_err(|error| format!("field {} of type {}: {error}", field.name, field.kind))?,
        };
        bytes.extend(word);
    }
    Ok(keccak256(bytes))
}

fn encode_type(types: &Object, primary: &str) -> String {
    /// The reference library finds dependencies by the leading word of a type name, so `A$b` looks like `A`.
    fn collect<'a>(types: &'a Object, kind: &'a str, found: &mut BTreeSet<&'a str>) {
        let end = kind.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(kind.len());
        let name = &kind[..end];
        if types.contains_key(name) && found.insert(name) {
            fields(types, name).iter().for_each(|field| collect(types, field.kind, found));
        }
    }
    let mut found = BTreeSet::new();
    collect(types, primary, &mut found);
    found.remove(primary);
    let mut text = String::new();
    for name in std::iter::once(primary).chain(found) {
        let list: Vec<_> = fields(types, name).iter().map(|field| format!("{} {}", field.kind, field.name)).collect();
        text += &format!("{name}({})", list.join(","));
    }
    text
}

fn encode_value(types: &Object, kind: &str, value: &Value, version: Version) -> Encoded<B256> {
    if types.contains_key(kind) {
        return match value {
            Value::Object(value) => hash_struct(types, kind, value, version),
            Value::Null if version == Version::V4 => Ok(B256::ZERO),
            _ => Err("expected an object".into()),
        };
    }
    if let Some((element, _)) = array_element(kind) {
        let mut bytes = Vec::new();
        for item in value.as_array().ok_or("expected an array")? {
            bytes.extend(encode_value(types, element, item, version)?);
        }
        return Ok(keccak256(bytes));
    }
    match (kind, value) {
        ("string", Value::String(text)) => Ok(keccak256(text)),
        ("string", Value::Null) => Ok(keccak256("")),
        ("bytes", Value::String(text)) => Ok(keccak256(text_or_hex(text)?)),
        _ => atomic_word(kind, value),
    }
}

/// Encodes an address, bool, bytesN or integer as one 32-byte word.
fn atomic_word(kind: &str, value: &Value) -> Encoded<B256> {
    let wrong = || format!("invalid value {value}");
    if kind == "bool" {
        return boolean(value).map(|value| B256::with_last_byte(value.into())).ok_or_else(wrong);
    }
    if kind == "address" {
        let bytes = value.as_str().and_then(strict_hex).filter(|bytes| bytes.len() <= 20);
        return bytes.map(|bytes| B256::left_padding_from(&bytes)).ok_or_else(wrong);
    }
    if let Some(size) = bytes_type(kind) {
        let text = value.as_str().ok_or_else(wrong)?;
        let bytes = if text == "0x" { Vec::new() } else { strict_hex(text).ok_or_else(wrong)? };
        return if bytes.len() <= size { Ok(B256::right_padding_from(&bytes)) } else { Err(wrong()) };
    }
    let (signed, bits) = integer_type(kind).ok_or_else(|| format!("{value} is not a valid {kind}"))?;
    let (negative, magnitude) = integer(value).ok_or_else(wrong)?;
    let limit = if signed { bits - 1 } else { bits };
    let fits = match negative {
        true => signed && magnitude <= U256::from(1) << limit,
        false => limit == 256 || magnitude < U256::from(1) << limit,
    };
    let word = if negative { magnitude.wrapping_neg() } else { magnitude };
    if fits { Ok(word.into()) } else { Err(format!("{value} is out of range")) }
}

fn boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// At least one hex digit after 0x. An odd number of digits gets a leading zero.
fn strict_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("0x").filter(|digits| !digits.is_empty())?;
    if digits.len() % 2 == 1 { hex::decode(format!("0{digits}")).ok() } else { hex::decode(digits).ok() }
}

/// `bytes` values are hex, or plain text when they do not look like hex.
fn text_or_hex(text: &str) -> Encoded<Vec<u8>> {
    if text == "0x" {
        return Ok(Vec::new());
    }
    match strict_hex(text) {
        Some(bytes) => Ok(bytes),
        None if text.starts_with("0x") => Err("invalid hex".into()),
        None => Ok(text.as_bytes().to_vec()),
    }
}

/// `(negative, magnitude)` of a whole number written as a JSON number, a decimal or a hex string.
fn integer(value: &Value) -> Option<(bool, U256)> {
    let text = match value {
        Value::String(text) => text.clone(),
        // JavaScript apps, and the Electron app, hold these as doubles. Large ones must round the same way.
        Value::Number(number) => {
            let number = number.as_f64().filter(|number| number.fract() == 0.0)?;
            format!("{number:.0}")
        }
        _ => return None,
    };
    if let Some(digits) = text.strip_prefix("0x") {
        return Some((false, U256::from_str_radix(digits, 16).ok().filter(|_| !digits.is_empty())?));
    }
    let (negative, digits) = text.strip_prefix('-').map_or((false, &*text), |digits| (true, digits));
    let valid = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    let magnitude = U256::from_str_radix(digits, 10).ok().filter(|_| valid)?;
    Some((negative && !magnitude.is_zero(), magnitude))
}

/// V1: a flat list of named values, hashed in packed form. Weak, but some old apps still ask for it.
fn legacy_digest(data: &Value) -> Encoded<B256> {
    let list = data.as_array().filter(|list| !list.is_empty()).ok_or("V1 typed data must be a non-empty array")?;
    let (mut schema, mut values) = (Vec::new(), Vec::new());
    for entry in list {
        let field =
            field(entry).filter(|field| !field.name.trim().is_empty()).ok_or("V1 typed data has an invalid field")?;
        let value =
            entry.get("value").ok_or_else(|| format!("V1 typed data field {} is missing a value", field.name))?;
        schema.extend_from_slice(format!("{} {}", field.kind, field.name).as_bytes());
        let packed = pack(field.kind, value).map_err(|error| format!("V1 field {}: {error}", field.name))?;
        values.extend(packed);
    }
    Ok(keccak256([keccak256(schema), keccak256(values)].concat()))
}

fn pack(kind: &str, value: &Value) -> Encoded<Vec<u8>> {
    if let Some((element, length)) = array_element(kind) {
        let items = value.as_array().ok_or("expected an array")?;
        if length.is_some_and(|length| length != items.len()) {
            return Err(format!("expected {} items", length.unwrap_or_default()));
        }
        // Array items take a whole word each, except that the reference library packs bytesN items.
        let size = bytes_type(element).unwrap_or(32);
        let words = items.iter().map(|item| atomic_word(element, item).map(|word| word[..size].to_vec()));
        return words.collect::<Encoded<Vec<_>>>().map(|words| words.concat());
    }
    match (kind, value) {
        ("string", Value::String(text)) => return Ok(text.as_bytes().to_vec()),
        ("bytes", Value::String(text)) => return text_or_hex(text),
        _ => {}
    }
    let word = atomic_word(kind, value)?;
    Ok(match kind {
        "bool" => word[31..].to_vec(),
        "address" => word[12..].to_vec(),
        _ => match bytes_type(kind) {
            Some(size) => word[..size].to_vec(),
            None => word[32 - integer_type(kind).map_or(256, |(_, bits)| bits) / 8..].to_vec(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::tests::vectors;

    fn version(name: &Value) -> Version {
        match name.as_str() {
            Some("V1") => Version::V1,
            Some("V3") => Version::V3,
            _ => Version::V4,
        }
    }

    #[test]
    fn fields_outside_the_signature_are_not_shown() {
        let field = |name: &str, kind: &str| serde_json::json!({ "name": name, "type": kind });
        let mut data = serde_json::json!({
            "types": {
                "EIP712Domain": [field("name", "string")],
                "Order": [field("items", "Item[]")],
                "Item": [field("amount", "uint256")],
            },
            "primaryType": "Order",
            "domain": { "name": "Shop" },
            "message": { "items": [{ "amount": 5 }] },
        });
        let clean = TypedData::parse(data.clone(), None).unwrap();
        data["domain"]["chainId"] = 1.into();
        data["message"]["details"] = "harmless".into();
        data["message"]["items"][0]["price"] = 0.into();
        assert_eq!(TypedData::parse(data, None).unwrap(), clean);
    }

    #[test]
    fn typed_data_signatures_match_the_electron_app() {
        let (vectors, key) = vectors();
        let (mut same, mut stricter) = (0, Vec::new());
        for case in vectors["typed"].as_array().unwrap() {
            let text = case["data"].as_str().unwrap();
            let parsed = TypedData::parse(serde_json::from_str(text).unwrap(), Some(version(&case["version"])));
            match (parsed, case["result"].as_str()) {
                (Ok(typed), Some(expected)) => {
                    assert_eq!(key.sign(typed.digest).to_hex(), expected, "{} {text}", case["version"]);
                    same += 1;
                }
                (Ok(_), None) => panic!("the Electron app refuses this: {} {text}", case["error"]),
                (Err(error), Some(_)) => stricter.push(error.message),
                (Err(_), None) => {}
            }
        }
        // Only malformed values, see the module comment. A higher count means a valid message is refused now.
        assert_eq!((same, stricter.len()), (891, 155), "{stricter:#?}");
    }
}
