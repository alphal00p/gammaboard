//! The host half of the protocol: request envelopes, reply parsing and the
//! `initialize` handshake. Process management, deadlines and logging stay with
//! the caller; [`crate::wire`] carries the frames.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};

use crate::wire::{JSON_RPC_VERSION, PROTOCOL};
use crate::{ensure, Domain, Error, Result};

/// The JSON of one request.
pub fn request(id: u64, method: &str, params: &impl Serialize) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Request<'a, P> {
        jsonrpc: &'static str,
        id: u64,
        method: &'a str,
        params: &'a P,
    }
    Ok(serde_json::to_vec(&Request {
        jsonrpc: JSON_RPC_VERSION,
        id,
        method,
        params,
    })?)
}

/// What one frame from a worker means for the outstanding request.
#[derive(Debug)]
pub enum Reply<'a> {
    /// A progress notification; the response is still to come.
    Progress(String),
    /// The result, still serialized, so the caller decodes it once into its type.
    Result(&'a RawValue),
    /// The worker's error, formatted with its traceback when it sent one.
    Error(String),
}

/// Parse and check one frame's JSON against the request `expected_id`.
pub fn parse_reply(json: &[u8], expected_id: u64) -> Result<Reply<'_>> {
    // A map keeps `"result": null` distinct from an absent result.
    let raw: BTreeMap<String, &RawValue> = serde_json::from_slice(json)
        .map_err(|error| Error::msg(format!("response frame is not a JSON object: {error}")))?;
    let field = |key: &str| -> Result<Option<Value>> {
        raw.get(key)
            .map(|value| serde_json::from_str(value.get()))
            .transpose()
            .map_err(|error| Error::msg(format!("invalid response {key}: {error}")))
    };
    let id = field("id")?;
    if id.is_none() && field("method")?.as_ref().and_then(Value::as_str) == Some("progress") {
        let activity = field("params")?
            .as_ref()
            .and_then(|params| params.get("activity"))
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| Error::msg("progress notification requires params.activity"))?;
        return Ok(Reply::Progress(activity));
    }
    let jsonrpc = field("jsonrpc")?;
    let jsonrpc = jsonrpc
        .as_ref()
        .and_then(Value::as_str)
        .ok_or_else(|| Error::msg("response missing string 'jsonrpc'"))?;
    ensure!(
        jsonrpc == JSON_RPC_VERSION,
        "response uses unsupported jsonrpc version: expected {JSON_RPC_VERSION:?}, got {jsonrpc:?}"
    );
    let actual_id = id
        .as_ref()
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::msg("response missing numeric 'id'"))?;
    ensure!(
        actual_id == expected_id,
        "worker returned mismatched response id: expected {expected_id}, got {actual_id}"
    );
    match (raw.get("result"), field("error")?) {
        (Some(result), None) => Ok(Reply::Result(result)),
        (None, Some(error)) => Ok(Reply::Error(error_message(&error))),
        _ => Err(Error::msg(
            "response must contain exactly one of 'result' or 'error'",
        )),
    }
}

/// A JSON-RPC error object as one message, with the worker's traceback if any.
pub fn error_message(error: &Value) -> String {
    let Some(message) = error.get("message").and_then(Value::as_str) else {
        return format!("process worker error: {error}");
    };
    match error
        .get("data")
        .and_then(|data| data.get("traceback"))
        .and_then(Value::as_str)
    {
        Some(traceback) if !traceback.is_empty() => {
            format!("process worker error: {message}\n{traceback}")
        }
        _ => format!("process worker error: {message}"),
    }
}

/// The `initialize` parameters every role shares. Roles add their own fields.
pub fn initialize(role: &str, domain: Option<&Domain>, args: &Value) -> Map<String, Value> {
    let Value::Object(params) = json!({
        "protocol": PROTOCOL,
        "role": role,
        "domain": domain,
        "args": args,
    }) else {
        unreachable!("an object literal")
    };
    params
}

/// Check the `ok: true` acknowledgement of `initialize` and of notifications.
pub fn expect_ack(result: &Value) -> Result<()> {
    ensure!(
        result.get("ok").and_then(Value::as_bool) == Some(true),
        "result missing ok=true"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_are_classified_and_checked_against_the_request() {
        let json = request(7, "evaluate", &json!({"nr_samples": 1})).unwrap();
        let sent: Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            sent,
            json!({"jsonrpc": "2.0", "id": 7, "method": "evaluate", "params": {"nr_samples": 1}})
        );

        let reply = |text: &'static str| parse_reply(text.as_bytes(), 7);
        match reply(r#"{"jsonrpc":"2.0","id":7,"result":null}"#).unwrap() {
            Reply::Result(result) => assert_eq!(result.get(), "null"),
            other => panic!("{other:?}"),
        }
        match reply(r#"{"jsonrpc":"2.0","method":"progress","params":{"activity":"loading"}}"#)
            .unwrap()
        {
            Reply::Progress(activity) => assert_eq!(activity, "loading"),
            other => panic!("{other:?}"),
        }
        match reply(
            r#"{"jsonrpc":"2.0","id":7,"error":{"message":"bad","data":{"traceback":"tb"}}}"#,
        )
        .unwrap()
        {
            Reply::Error(message) => assert_eq!(message, "process worker error: bad\ntb"),
            other => panic!("{other:?}"),
        }
        for (bad, expected) in [
            (r#"[]"#, "not a JSON object"),
            (r#"{"id":7,"result":1}"#, "missing string 'jsonrpc'"),
            (
                r#"{"jsonrpc":"1.0","id":7,"result":1}"#,
                "unsupported jsonrpc",
            ),
            (r#"{"jsonrpc":"2.0","result":1}"#, "missing numeric 'id'"),
            (
                r#"{"jsonrpc":"2.0","id":8,"result":1}"#,
                "mismatched response id",
            ),
            (r#"{"jsonrpc":"2.0","id":7}"#, "exactly one of"),
            (
                r#"{"jsonrpc":"2.0","id":7,"result":1,"error":{}}"#,
                "exactly one of",
            ),
            (
                r#"{"jsonrpc":"2.0","method":"progress","params":{}}"#,
                "params.activity",
            ),
        ] {
            let error = reply(bad).unwrap_err().to_string();
            assert!(error.contains(expected), "{bad}: {error}");
        }
    }

    #[test]
    fn initialize_and_acknowledgement() {
        let params = initialize("sampler", Some(&Domain::continuous(2)), &json!({"a": 1}));
        assert_eq!(params["protocol"], PROTOCOL);
        assert_eq!(params["role"], "sampler");
        assert_eq!(params["args"], json!({"a": 1}));
        assert!(params["domain"].is_object());
        assert!(initialize("evaluator", None, &json!({}))["domain"].is_null());
        expect_ack(&json!({"ok": true})).unwrap();
        assert!(expect_ack(&json!({"ok": false})).is_err());
        assert!(expect_ack(&json!({})).is_err());
    }
}
