//! Contract calls from a JSON ABI or a signature: read them for a review, build them for the tools.

use alloy_primitives::{Address, B256, I256, U256, hex, keccak256};
use serde_json::Value as Json;

use crate::abi::is_visible;

const MAX_DEPTH: usize = 8;
const MAX_ITEMS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    Uint(usize),
    Int(usize),
    Address,
    Bool,
    Fixed(usize),
    Bytes,
    String,
    Array(Box<Type>, Option<usize>),
    Tuple(Vec<Param>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub kind: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// Any type of one word: numbers, addresses, booleans and fixed bytes.
    Word(B256),
    Bytes(Vec<u8>),
    List(Vec<Value>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub inputs: Vec<Param>,
}

/// Splits at commas that are not inside parentheses.
fn split(text: &str) -> Vec<&str> {
    let (mut depth, mut start, mut parts) = (0, 0, vec![]);
    for (at, byte) in text.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b',' if depth == 0 => {
                parts.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    if !text.is_empty() {
        parts.push(&text[start..]);
    }
    parts
}

impl Type {
    /// `components` are the members when the type is a tuple of a JSON ABI.
    fn parse(text: &str, components: &Json, depth: usize) -> Option<Self> {
        if depth > MAX_DEPTH {
            return None;
        }
        if let Some(rest) = text.strip_suffix(']') {
            let (inner, length) = rest.rsplit_once('[')?;
            let length = if length.is_empty() { None } else { Some(length.parse().ok().filter(|n| *n <= MAX_ITEMS)?) };
            return Some(Self::Array(Box::new(Self::parse(inner, components, depth + 1)?), length));
        }
        if let Some(members) = text.strip_prefix('(').and_then(|text| text.strip_suffix(')')) {
            let member = |text: &&str| {
                Some(Param { name: String::new(), kind: Self::parse(text.trim(), &Json::Null, depth + 1)? })
            };
            return split(members).iter().map(member).collect::<Option<_>>().map(Self::Tuple);
        }
        let bits = |digits: &str| match digits {
            "" => Some(256),
            digits => digits.parse().ok().filter(|bits| (8..=256).contains(bits) && bits % 8 == 0),
        };
        Some(match text {
            "address" => Self::Address,
            "bool" => Self::Bool,
            "bytes" => Self::Bytes,
            "string" => Self::String,
            "tuple" => Self::Tuple(params(components, depth + 1)?),
            // An address and a selector in one word.
            "function" => Self::Fixed(24),
            _ => {
                if let Some(digits) = text.strip_prefix("uint") {
                    Self::Uint(bits(digits)?)
                } else if let Some(digits) = text.strip_prefix("int") {
                    Self::Int(bits(digits)?)
                } else {
                    Self::Fixed(text.strip_prefix("bytes")?.parse().ok().filter(|size| (1..=32).contains(size))?)
                }
            }
        })
    }

    fn is_dynamic(&self) -> bool {
        match self {
            Self::Bytes | Self::String | Self::Array(_, None) => true,
            Self::Array(inner, Some(length)) => *length > 0 && inner.is_dynamic(),
            Self::Tuple(members) => members.iter().any(|member| member.kind.is_dynamic()),
            _ => false,
        }
    }

    /// Bytes this takes in place.
    fn head(&self) -> usize {
        match self {
            _ if self.is_dynamic() => 32,
            Self::Array(inner, Some(length)) => inner.head().saturating_mul(*length),
            Self::Tuple(members) => members.iter().map(|member| member.kind.head()).sum(),
            _ => 32,
        }
    }

    /// The name used in a signature.
    pub fn canonical(&self) -> String {
        match self {
            Self::Uint(bits) => format!("uint{bits}"),
            Self::Int(bits) => format!("int{bits}"),
            Self::Address => "address".into(),
            Self::Bool => "bool".into(),
            Self::Fixed(size) => format!("bytes{size}"),
            Self::Bytes => "bytes".into(),
            Self::String => "string".into(),
            Self::Array(inner, length) => {
                format!("{}[{}]", inner.canonical(), length.map(|length| length.to_string()).unwrap_or_default())
            }
            Self::Tuple(members) => format!("({})", names(members)),
        }
    }

    /// Whether a word is a possible value. A dirty word would be shown as something it is not.
    fn accepts(&self, word: &B256) -> bool {
        let number = U256::from_be_bytes(word.0);
        match self {
            Self::Uint(256) | Self::Int(256) => true,
            Self::Uint(bits) => number >> *bits == U256::ZERO,
            Self::Int(bits) => {
                let high = I256::from_raw(number).asr(bits - 1);
                high.is_zero() || high == I256::MINUS_ONE
            }
            Self::Address => word[..12] == [0; 12],
            Self::Bool => number <= U256::from(1),
            Self::Fixed(size) => word[*size..].iter().all(|byte| *byte == 0),
            _ => false,
        }
    }

    /// Reads one value of this type that the user typed, or a JSON tool wrote.
    pub fn read(&self, json: &Json) -> Result<Value, String> {
        let wrong = || format!("{} is not a value of the type {}", short(json), self.canonical());
        let text = match json {
            Json::String(text) => text.trim().to_owned(),
            Json::Number(number) => number.to_string(),
            Json::Bool(value) => value.to_string(),
            _ => String::new(),
        };
        let bytes = || text.strip_prefix("0x").and_then(|digits| hex::decode(digits).ok()).ok_or_else(wrong);
        let word = match self {
            Self::Array(inner, length) => {
                let items = json.as_array().filter(|items| length.is_none_or(|length| length == items.len()));
                return items
                    .ok_or_else(wrong)?
                    .iter()
                    .map(|item| inner.read(item))
                    .collect::<Result<_, _>>()
                    .map(Value::List);
            }
            Self::Tuple(members) => {
                let items: Vec<&Json> = match json {
                    Json::Array(items) => items.iter().collect(),
                    Json::Object(fields) => members.iter().filter_map(|member| fields.get(&member.name)).collect(),
                    _ => vec![],
                };
                if items.len() != members.len() {
                    return Err(wrong());
                }
                let values = members.iter().zip(items).map(|(member, item)| member.kind.read(item));
                return values.collect::<Result<_, _>>().map(Value::List);
            }
            Self::Bytes => return bytes().map(Value::Bytes),
            Self::String => return json.as_str().map(|text| Value::Bytes(text.into())).ok_or_else(wrong),
            Self::Uint(_) => text.parse::<U256>().ok().filter(|_| !text.is_empty()).map(B256::from),
            Self::Int(_) => text.parse::<I256>().ok().filter(|_| !text.is_empty()).map(|n| B256::from(n.into_raw())),
            Self::Address => crate::accounts::parse_address(&text).ok().map(|address| address.into_word()),
            Self::Bool => ["false", "true"].iter().position(|name| *name == text).map(|n| B256::from(U256::from(n))),
            Self::Fixed(size) => {
                Some(bytes()?).filter(|bytes| bytes.len() == *size).map(|b| B256::right_padding_from(&b))
            }
        };
        word.filter(|word| self.accepts(word)).map(Value::Word).ok_or_else(wrong)
    }

    /// Text for the screen.
    pub fn show(&self, value: &Value) -> String {
        match (self, value) {
            (Self::Uint(_), Value::Word(word)) => U256::from_be_bytes(word.0).to_string(),
            (Self::Int(_), Value::Word(word)) => I256::from_raw(U256::from_be_bytes(word.0)).to_string(),
            (Self::Address, Value::Word(word)) => Address::from_word(*word).to_string(),
            (Self::Bool, Value::Word(word)) => (!word.is_zero()).to_string(),
            (Self::Fixed(size), Value::Word(word)) => hex::encode_prefixed(&word[..*size]),
            (Self::String, Value::Bytes(bytes)) => match std::str::from_utf8(bytes) {
                Ok(text) if text.chars().all(|c| is_visible(c) || c == '\n') => format!("\"{text}\""),
                _ => hex::encode_prefixed(bytes),
            },
            (_, Value::Bytes(bytes)) => hex::encode_prefixed(bytes),
            (Self::Array(inner, _), Value::List(items)) => {
                format!("[{}]", items.iter().map(|item| inner.show(item)).collect::<Vec<_>>().join(", "))
            }
            (Self::Tuple(members), Value::List(items)) => {
                let member = |(member, item): (&Param, &Value)| match member.name.as_str() {
                    "" => member.kind.show(item),
                    name => format!("{name}: {}", member.kind.show(item)),
                };
                format!("({})", members.iter().zip(items).map(member).collect::<Vec<_>>().join(", "))
            }
            _ => String::new(),
        }
    }
}

fn short(json: &Json) -> String {
    json.to_string().chars().take(40).collect()
}

fn names(params: &[Param]) -> String {
    params.iter().map(|param| param.kind.canonical()).collect::<Vec<_>>().join(",")
}

/// Parameters of a JSON ABI entry.
pub fn params(json: &Json, depth: usize) -> Option<Vec<Param>> {
    let param = |entry: &Json| {
        let name = entry["name"].as_str().unwrap_or_default();
        Some(Param {
            name: name.chars().filter(|c| is_visible(*c)).take(64).collect(),
            kind: Type::parse(entry["type"].as_str()?, &entry["components"], depth)?,
        })
    };
    json.as_array()?.iter().map(param).collect()
}

impl Function {
    /// From text such as `transfer(address,uint256)`.
    pub fn parse(signature: &str) -> Option<Self> {
        let open = signature.find('(')?;
        let Type::Tuple(inputs) = Type::parse(&signature[open..], &Json::Null, 0)? else { return None };
        Some(Self { name: signature[..open].trim().into(), inputs })
    }

    pub fn signature(&self) -> String {
        format!("{}({})", self.name, names(&self.inputs))
    }

    pub fn selector(&self) -> [u8; 4] {
        let hash = keccak256(self.signature());
        [hash[0], hash[1], hash[2], hash[3]]
    }

    /// The arguments in the data of a call, when the data is exactly such a call.
    pub fn decode(&self, data: &[u8]) -> Option<Vec<Value>> {
        let body = data.strip_prefix(&self.selector())?;
        decode(&self.inputs, body)
    }
}

/// The functions of a JSON ABI. Entries with unknown types are left out.
pub fn functions(abi: &Json) -> Vec<Function> {
    let function = |entry: &Json| {
        (entry["type"] == "function").then_some(())?;
        Some(Function { name: entry["name"].as_str()?.into(), inputs: params(&entry["inputs"], 0)? })
    };
    abi.as_array().into_iter().flatten().filter_map(function).collect()
}

struct Reader<'a> {
    data: &'a [u8],
    left: usize,
}

impl Reader<'_> {
    fn word(&self, at: usize) -> Option<B256> {
        self.data.get(at..at.checked_add(32)?).map(B256::from_slice)
    }

    fn number(&self, at: usize) -> Option<usize> {
        U256::from_be_bytes(self.word(at)?.0).try_into().ok()
    }

    fn list<'t>(&mut self, kinds: impl Iterator<Item = &'t Type>, base: usize) -> Option<Vec<Value>> {
        let (mut head, mut values) = (base, vec![]);
        for kind in kinds {
            let at = if kind.is_dynamic() { base.checked_add(self.number(head)?)? } else { head };
            values.push(self.value(kind, at)?);
            head = head.checked_add(kind.head())?;
        }
        Some(values)
    }

    fn value(&mut self, kind: &Type, at: usize) -> Option<Value> {
        // Offsets can point to the same data again and again, so the size of the input is no limit.
        self.left = self.left.checked_sub(1)?;
        Some(match kind {
            Type::Bytes | Type::String => {
                let start = at.checked_add(32)?;
                let bytes = self.data.get(start..start.checked_add(self.number(at)?)?)?;
                self.left = self.left.checked_sub(bytes.len() / 32)?;
                Value::Bytes(bytes.to_vec())
            }
            Type::Array(inner, length) => {
                let (count, base) = match length {
                    Some(length) => (*length, at),
                    None => (self.number(at)?, at.checked_add(32)?),
                };
                if count > self.left {
                    return None;
                }
                Value::List(self.list(std::iter::repeat_n(&**inner, count), base)?)
            }
            Type::Tuple(members) => Value::List(self.list(members.iter().map(|member| &member.kind), at)?),
            _ => Value::Word(self.word(at).filter(|word| kind.accepts(word))?),
        })
    }
}

pub fn decode(params: &[Param], data: &[u8]) -> Option<Vec<Value>> {
    let values = Reader { data, left: 4 * MAX_ITEMS }.list(params.iter().map(|param| &param.kind), 0)?;
    // The data must be all there is to say: unexplained bytes would stay unseen.
    (encode(params, &values) == data).then_some(values)
}

pub fn encode(params: &[Param], values: &[Value]) -> Vec<u8> {
    encode_list(params.iter().map(|param| &param.kind), values)
}

fn encode_list<'t>(kinds: impl Iterator<Item = &'t Type> + Clone, values: &[Value]) -> Vec<u8> {
    let size: usize = kinds.clone().map(Type::head).sum();
    let (mut head, mut tail) = (Vec::new(), Vec::new());
    for (kind, value) in kinds.zip(values) {
        let bytes = encode_value(kind, value);
        if kind.is_dynamic() {
            head.extend(B256::from(U256::from(size + tail.len())));
            tail.extend(bytes);
        } else {
            head.extend(bytes);
        }
    }
    head.extend(tail);
    head
}

fn encode_value(kind: &Type, value: &Value) -> Vec<u8> {
    let length = |count: usize| B256::from(U256::from(count)).to_vec();
    match (kind, value) {
        (_, Value::Word(word)) => word.to_vec(),
        (_, Value::Bytes(bytes)) => {
            let mut out = length(bytes.len());
            out.extend(bytes);
            out.resize(out.len().next_multiple_of(32), 0);
            out
        }
        (Type::Array(inner, fixed), Value::List(items)) => {
            let mut out = if fixed.is_none() { length(items.len()) } else { vec![] };
            out.extend(encode_list(std::iter::repeat_n(&**inner, items.len()), items));
            out
        }
        (Type::Tuple(members), Value::List(items)) => encode_list(members.iter().map(|member| &member.kind), items),
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_encode_and_decode_like_ethers() {
        let cases: Json = serde_json::from_str(include_str!("../tests/fixtures/codec.json")).unwrap();
        for case in cases.as_array().unwrap() {
            let [function] = &functions(&case["abi"])[..] else { panic!("one function") };
            let data = hex::decode(case["data"].as_str().unwrap()).unwrap();
            let values = function.decode(&data).unwrap_or_else(|| panic!("{}", function.signature()));
            let read = function.inputs.iter().zip(case["values"].as_array().unwrap());
            let read: Vec<Value> = read.map(|(param, json)| param.kind.read(json).unwrap()).collect();
            assert_eq!(read, values);
            assert_eq!([&function.selector()[..], &encode(&function.inputs, &read)].concat(), data);
            assert_eq!(function.signature(), case["signature"]);
            assert_eq!(Function::parse(&function.signature()).unwrap().selector(), function.selector());
        }
    }

    #[test]
    fn data_that_says_more_than_shown_is_not_explained() {
        let function = Function::parse("transfer(address,uint256)").unwrap();
        let mut data = [&function.selector()[..], &[0; 64]].concat();
        assert!(function.decode(&data).is_some());
        data.push(0);
        assert!(function.decode(&data).is_none(), "extra bytes");
        data.pop();
        data[4] = 1;
        assert!(function.decode(&data).is_none(), "an address with other bytes in front");
    }

    #[test]
    fn a_small_input_cannot_ask_for_endless_work() {
        // Every element of the outer lists points back to the same inner list.
        let kind = Type::parse("uint256[][][][]", &Json::Null, 0).unwrap();
        let params = [Param { name: String::new(), kind }];
        let word = |value: usize| B256::from(U256::from(value)).to_vec();
        let mut data = word(32);
        data.extend(word(60));
        (0..60).for_each(|_| data.extend(word(0)));
        assert!(decode(&params, &data).is_none());
        assert!(Type::parse(&"(".repeat(5000), &Json::Null, 0).is_none());
    }
}
