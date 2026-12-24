//! Tools for developers: create a contract, and look at a request without being asked to sign it.

use std::sync::Arc;

use alloy_primitives::{Address, Bytes, U256, hex};
use serde_json::{Map, Value, json};

use crate::{
    Wallet,
    message::typed_request,
    operation::{Call, Operation, Wishes, parse_transaction},
    origin::Invoker,
    requests::{Kind, Pending},
    rpc::{RpcError, RpcResult, parse_chain_id},
};

/// The network refuses longer creation code (EIP-3860).
const MAX_CREATION_CODE: usize = 49_152;
const MAX_INPUT: usize = 256 * 1024;

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(-32000, message)
}

fn bytes(text: &str, what: &str) -> RpcResult<Vec<u8>> {
    let digits: String = text.split_whitespace().collect();
    // An unlinked library leaves a name such as `__$1a2b$__` between the digits.
    if digits.contains("__") {
        return Err(failed(format!("{what} needs a library address that is still missing. Link the library first")));
    }
    hex::decode(digits).map_err(|_| failed(format!("{what} must have pairs of the digits 0-9 and a-f")))
}

/// The creation code in a file: plain digits, or the output of a compiler.
pub fn creation_code(file: &str) -> RpcResult<String> {
    let code = match serde_json::from_str::<Value>(file) {
        Ok(json @ Value::Object(_)) => {
            let places = [&json["bytecode"]["object"], &json["bytecode"], &json["evm"]["bytecode"]["object"]];
            let found = places.into_iter().find_map(Value::as_str);
            found.ok_or_else(|| failed("This file has no field \"bytecode\""))?.to_owned()
        }
        _ => file.to_owned(),
    };
    bytes(&code, "The code").and_then(|code| {
        if code.is_empty() { Err(failed("This contract has no code: it is abstract or an interface")) } else { Ok(()) }
    })?;
    Ok(code)
}

impl Wallet {
    /// Queues a transaction that creates a contract. `arguments` are the encoded constructor arguments.
    pub async fn deploy(self: &Arc<Self>, chain: u64, code: &str, arguments: &str, value: U256) -> RpcResult<String> {
        let mut data = bytes(&creation_code(code)?, "The code")?;
        data.extend(bytes(arguments, "The arguments")?);
        if data.len() > MAX_CREATION_CODE {
            return Err(failed(format!("The code has {} bytes. The most is {MAX_CREATION_CODE}", data.len())));
        }
        let account = self.signing_account()?;
        self.propose(Operation::new(chain, account, vec![Call { to: None, value, data: data.into() }])).await
    }

    /// Reads what someone pasted: a transaction, a JSON-RPC request, typed data or bare call data. Keeps the result
    /// for `inspected`. It never enters the queue, so nothing can approve it.
    pub async fn inspect(self: &Arc<Self>, text: &str, chain: u64, to: Option<Address>) -> RpcResult<()> {
        *self.inspected.lock().unwrap() = None;
        let request = self.read_request(text.trim(), chain, to).await?;
        self.look_into(&request);
        *self.inspected.lock().unwrap() = Some(request);
        Ok(())
    }

    pub fn inspected(&self) -> Option<Pending> {
        self.inspected.lock().unwrap().clone()
    }

    async fn read_request(self: &Arc<Self>, text: &str, chain: u64, to: Option<Address>) -> RpcResult<Pending> {
        if text.len() > MAX_INPUT {
            return Err(failed("The text is too long"));
        }
        if !text.starts_with('{') {
            let data = Bytes::from(bytes(text, "Call data")?);
            if data.is_empty() {
                return Err(failed("Paste a transaction, a request, typed data or call data"));
            }
            let to = to.ok_or_else(|| failed("Enter the contract that gets this call data"))?;
            return self.read_transaction(&json!({ "to": to, "data": data }), chain, None).await;
        }
        let json: Value = serde_json::from_str(text).map_err(|_| failed("This is not valid JSON"))?;
        if !json["primaryType"].is_null() {
            // A permit names its owner. Other typed data does not say who signs.
            let owner = ["owner", "from"].iter().find_map(|field| json["message"][field].as_str()?.parse().ok());
            let signer: Address = owner.or_else(|| self.signing_account().ok()).unwrap_or_default();
            return self.read_typed("eth_signTypedData_v4", &json!([signer, json]), chain);
        }
        let Some(method) = json["method"].as_str() else { return self.read_transaction(&json, chain, None).await };
        match method {
            "eth_sendTransaction" | "eth_signTransaction" => {
                self.read_transaction(&json["params"][0], chain, None).await
            }
            "eth_call" | "eth_estimateGas" => {
                let block = json["params"][1].as_str().filter(|block| *block != "latest");
                self.read_transaction(&json["params"][0], chain, block).await
            }
            "eth_signTypedData_v3" | "eth_signTypedData_v4" => self.read_typed(method, &json["params"], chain),
            _ => Err(failed(format!("Cannot show the method {}", crate::operation::plain(method)))),
        }
    }

    fn read_typed(&self, method: &str, params: &Value, chain: u64) -> RpcResult<Pending> {
        let mut addresses = params.as_array().into_iter().flatten().filter_map(|value| value.as_str()?.parse().ok());
        let signer: Address = addresses.next().ok_or_else(|| failed("The signer is missing"))?;
        let typed = typed_request(method, params, signer, chain)?;
        Ok(self.shown(chain, signer, Kind::TypedData(typed)))
    }

    async fn read_transaction(self: &Arc<Self>, tx: &Value, chain: u64, block: Option<&str>) -> RpcResult<Pending> {
        let mut tx: Map<String, Value> = tx.as_object().cloned().ok_or_else(|| failed("This is not a transaction"))?;
        // Nodes call the data `input`, and explorers copy it like that.
        if let Some(input) = tx.remove("input") {
            tx.entry("data").or_insert(input);
        }
        let chain = tx.get("chainId").filter(|id| !id.is_null()).map_or(Ok(chain), parse_chain_id)?;
        let from = tx.get("from").and_then(Value::as_str).map(str::parse).transpose();
        let from = from.map_err(|_| failed("The sender is not an address"))?;
        let from: Address = from.or_else(|| self.signing_account().ok()).unwrap_or_default();
        let (mut operation, wishes): (Operation, Wishes) = parse_transaction(Some(&Value::Object(tx)), chain, from)?;
        if let Err(error) = self.prepare(&mut operation, &wishes).await {
            operation.notes.push(format!("Not simulated: {}", crate::operation::plain(&error.message)));
        } else if let Some(block) = block {
            let block = crate::operation::plain(block);
            operation.notes.push(format!("The request is for block {block}. This is the result for the newest one"));
        }
        Ok(self.shown(chain, from, Kind::Operation(Box::new(operation))))
    }

    fn shown(&self, chain: u64, account: Address, kind: Kind) -> Pending {
        let origin_id = Invoker::Internal.origin_id("saf0o-internal");
        Pending {
            account: format!("{account:?}").to_lowercase(),
            origin: "Only to look at".into(),
            ..self.pending(&origin_id, chain, kind)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_code_comes_from_digits_or_compiler_output() {
        for file in [
            "0x6001",
            "60 01\n",
            r#"{ "abi": [], "bytecode": "0x6001" }"#,
            r#"{ "bytecode": { "object": "0x6001", "linkReferences": {} } }"#,
            r#"{ "evm": { "bytecode": { "object": "6001" } } }"#,
        ] {
            assert_eq!(bytes(&creation_code(file).unwrap(), "").unwrap(), [0x60, 1], "{file}");
        }
        // Deploying any of these would burn the fee on a contract that cannot work.
        for file in ["0x600", r#"{ "bytecode": "0x" }"#, r#"{ "abi": [] }"#, "0x73__$1a2b3c$__6001"] {
            assert!(creation_code(file).is_err(), "{file}");
        }
    }
}
