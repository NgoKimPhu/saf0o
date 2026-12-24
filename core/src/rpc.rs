//! JSON-RPC envelopes for the local API.

use serde_json::{Map, Value, json};

pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

pub type RpcResult<T = Value> = Result<T, RpcError>;

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    pub fn invalid_params(message: impl std::fmt::Display) -> Self {
        Self::new(-32602, format!("Invalid params: {message}"))
    }

    pub fn to_json(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }
}

/// A validated request. `extra` keeps transport fields such as `__frameOrigin`.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub id: Value,
    pub method: String,
    pub params: Value,
    pub chain_id: Option<Value>,
    pub extra: Map<String, Value>,
}

impl Request {
    pub fn parse(text: &str) -> Result<Self, (Value, RpcError)> {
        let invalid = |id: Value| (id, RpcError::new(-32600, "Invalid Request"));
        let parsed: Value =
            serde_json::from_str(text).map_err(|_| (Value::Null, RpcError::new(-32700, "Parse error")))?;
        let Value::Object(mut body) = parsed else { return Err(invalid(Value::Null)) };

        let id = body.remove("id").filter(|id| id.is_string() || id.is_number()).unwrap_or(Value::Null);
        if body.remove("jsonrpc") != Some(json!("2.0")) || id.is_null() {
            return Err(invalid(id));
        }
        let Some(Value::String(method)) = body.remove("method").filter(|m| m.as_str().is_some_and(|m| !m.is_empty()))
        else {
            return Err(invalid(id));
        };
        let params = body.remove("params").unwrap_or_else(|| json!([]));
        if !params.is_array() && !params.is_object() {
            return Err(invalid(id));
        }
        Ok(Self { id, method, params, chain_id: body.remove("chainId"), extra: body })
    }

    pub fn param(&self, index: usize) -> Option<&Value> {
        self.params.as_array()?.get(index)
    }
}

pub fn response(id: &Value, result: RpcResult) -> Value {
    match result {
        Ok(result) => json!({ "id": id, "jsonrpc": "2.0", "result": result }),
        Err(error) => json!({ "id": id, "jsonrpc": "2.0", "error": error.to_json() }),
    }
}

/// A canonical, positive hex quantity that JavaScript can hold exactly.
pub fn parse_chain_id(value: &Value) -> RpcResult<u64> {
    let malformed = || RpcError::invalid_params("must be a canonical hex quantity");
    let digits = value.as_str().and_then(|text| text.strip_prefix("0x")).ok_or_else(malformed)?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(malformed());
    }
    u64::from_str_radix(digits, 16)
        .ok()
        .filter(|id| *id <= MAX_SAFE_INTEGER)
        .ok_or_else(|| RpcError::invalid_params("chainId exceeds the largest safely supported value"))
}

pub fn quantity(value: u64) -> String {
    format!("0x{value:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_envelopes_keep_the_id_a_client_can_match() {
        let code = |text: &str| Request::parse(text).map(|_| ()).map_err(|(id, error)| (id, error.code));
        assert_eq!(code("{"), Err((Value::Null, -32700)));
        assert_eq!(code("[]"), Err((Value::Null, -32600)));
        assert_eq!(code(r#"{"id":7,"method":"a"}"#), Err((json!(7), -32600)));
        assert_eq!(code(r#"{"id":null,"jsonrpc":"2.0","method":"a"}"#), Err((Value::Null, -32600)));
        assert_eq!(code(r#"{"id":7,"jsonrpc":"2.0","method":""}"#), Err((json!(7), -32600)));
        assert_eq!(code(r#"{"id":7,"jsonrpc":"2.0","method":"a","params":1}"#), Err((json!(7), -32600)));
        assert_eq!(code(r#"{"id":"x","jsonrpc":"2.0","method":"a"}"#), Ok(()));
    }

    #[test]
    fn chain_ids_must_be_canonical() {
        assert_eq!(parse_chain_id(&json!("0xa")), Ok(10));
        for bad in [json!("0x0"), json!("0x01"), json!("10"), json!(1), json!("0x"), json!("0x20000000000000")] {
            assert!(parse_chain_id(&bad).is_err(), "{bad}");
        }
    }
}
