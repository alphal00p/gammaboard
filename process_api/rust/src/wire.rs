//! Framing and JSON-RPC envelopes of `gammaboard-jsonrpc-v10`.
//!
//! One frame is `Content-Length` and optional `Binary-Length` headers, a blank
//! line, then exactly that many JSON and binary bytes. Both the GammaBoard host
//! and workers use this module, so the two sides cannot drift apart.

use std::io::{self, BufRead, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol string every `initialize` request carries.
pub const PROTOCOL: &str = "gammaboard-jsonrpc-v10";
pub const JSON_RPC_VERSION: &str = "2.0";
/// Error code of every worker callback failure.
pub const ERROR_CODE: i64 = -32000;

/// Limits the host applies to frames it receives from a worker.
pub const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
pub const MAX_JSON_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_BINARY_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// Prefix of a structured log line on a worker's stderr:
/// `@gblog\t<level>\t<message>`.
pub const LOG_SENTINEL: &str = "@gblog\t";

/// Write one frame and flush it.
pub fn write_frame(writer: &mut impl Write, json: &[u8], binary: &[u8]) -> io::Result<()> {
    write!(writer, "Content-Length: {}\r\n", json.len())?;
    if !binary.is_empty() {
        write!(writer, "Binary-Length: {}\r\n", binary.len())?;
    }
    writer.write_all(b"\r\n")?;
    writer.write_all(json)?;
    writer.write_all(binary)?;
    writer.flush()
}

/// Read one frame as `(json, binary)`. `None` is a clean end of stream.
pub fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
    let mut content_length = None;
    let mut binary_length = 0;
    let mut started = false;
    loop {
        let mut line = Vec::new();
        let read = reader
            .by_ref()
            .take(MAX_HEADER_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return if started {
                Err(invalid("truncated frame header".into()))
            } else {
                Ok(None)
            };
        }
        if line.len() > MAX_HEADER_LINE_BYTES {
            return Err(invalid("frame header line is too long".into()));
        }
        started = true;
        let line = String::from_utf8_lossy(&line);
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let length = || {
            value
                .trim()
                .parse::<usize>()
                .map_err(|error| invalid(format!("invalid {} header: {error}", name.trim())))
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = Some(length()?);
        } else if name.trim().eq_ignore_ascii_case("binary-length") {
            binary_length = length()?;
        }
    }
    let content_length =
        content_length.ok_or_else(|| invalid("missing Content-Length header".into()))?;
    let mut json = vec![0; content_length];
    reader.read_exact(&mut json)?;
    let mut binary = vec![0; binary_length];
    reader.read_exact(&mut binary)?;
    Ok(Some((json, binary)))
}

/// One request from GammaBoard.
#[derive(Debug, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(skip)]
    pub binary: Vec<u8>,
}

/// Read and parse the next request. `None` is a clean end of stream.
pub fn read_request(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let Some((json, binary)) = read_frame(reader)? else {
        return Ok(None);
    };
    let mut request: Request = serde_json::from_slice(&json)?;
    request.binary = binary;
    Ok(Some(request))
}

fn write_json(writer: &mut impl Write, payload: impl Serialize, binary: &[u8]) -> io::Result<()> {
    write_frame(writer, &serde_json::to_vec(&payload)?, binary)
}

/// Answer a request with a result and an optional binary block.
pub fn send_result(
    writer: &mut impl Write,
    id: &Value,
    result: impl Serialize,
    binary: &[u8],
) -> io::Result<()> {
    #[derive(Serialize)]
    struct Response<'a, T> {
        jsonrpc: &'static str,
        id: &'a Value,
        result: T,
    }
    let json = serde_json::to_vec(&Response {
        jsonrpc: JSON_RPC_VERSION,
        id,
        result,
    })?;
    if json.len() > MAX_JSON_FRAME_BYTES || binary.len() > MAX_BINARY_FRAME_BYTES {
        return send_error(
            writer,
            id,
            &format!(
                "response of {} JSON and {} binary bytes exceeds the host frame limits",
                json.len(),
                binary.len()
            ),
        );
    }
    write_frame(writer, &json, binary)
}

/// Answer a request with an error. The worker stays usable.
pub fn send_error(writer: &mut impl Write, id: &Value, message: &str) -> io::Result<()> {
    write_json(
        writer,
        serde_json::json!({
            "jsonrpc": JSON_RPC_VERSION,
            "id": id,
            "error": {"code": ERROR_CODE, "message": message},
        }),
        &[],
    )
}

/// Emit a progress notification; it does not complete the outstanding request.
pub fn send_progress(writer: &mut impl Write, activity: &str) -> io::Result<()> {
    write_json(
        writer,
        serde_json::json!({
            "jsonrpc": JSON_RPC_VERSION,
            "method": "progress",
            "params": {"activity": activity},
        }),
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_frames_preserve_binary_boundaries_and_eof() {
        let binary = b"\r\n\0Content-Length: 1";
        let mut stream = Vec::new();
        for id in 0..2 {
            let json = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "evaluate"});
            write_frame(&mut stream, &serde_json::to_vec(&json).unwrap(), binary).unwrap();
        }
        let mut input = stream.as_slice();
        for id in 0..2 {
            let request = read_request(&mut input).unwrap().unwrap();
            assert_eq!(request.id, id);
            assert_eq!(request.method, "evaluate");
            assert_eq!(request.binary, binary);
        }
        assert!(read_request(&mut input).unwrap().is_none());

        stream.pop();
        let mut input = stream.as_slice();
        read_request(&mut input).unwrap();
        assert!(read_request(&mut input).is_err());
        assert!(read_request(&mut b"Content-Length: 10\r\n".as_slice()).is_err());
        assert!(read_request(&mut b"\r\n".as_slice()).is_err());
        assert!(read_request(&mut b"Content-Length: x\r\n\r\n".as_slice()).is_err());
    }

    #[test]
    fn headers_are_case_insensitive_and_binary_length_is_optional() {
        let mut input = b"content-length: 2\r\nX-Other: 1\r\n\r\n{}".as_slice();
        assert_eq!(
            read_frame(&mut input).unwrap().unwrap(),
            (b"{}".to_vec(), vec![])
        );
        let mut output = Vec::new();
        write_frame(&mut output, b"{}", &[]).unwrap();
        assert_eq!(output, b"Content-Length: 2\r\n\r\n{}");
    }

    #[test]
    fn results_errors_and_progress_are_json_rpc_envelopes() {
        let mut output = Vec::new();
        send_progress(&mut output, "loading").unwrap();
        send_result(
            &mut output,
            &7.into(),
            serde_json::json!({"ok": true}),
            &[1],
        )
        .unwrap();
        send_error(&mut output, &8.into(), "failed").unwrap();
        let mut input = output.as_slice();
        let mut next = || {
            let (json, binary) = read_frame(&mut input).unwrap().unwrap();
            (serde_json::from_slice::<Value>(&json).unwrap(), binary)
        };
        let (progress, _) = next();
        assert_eq!(progress["method"], "progress");
        assert!(progress.get("id").is_none());
        let (result, binary) = next();
        assert_eq!(result["id"], 7);
        assert_eq!(result["result"]["ok"], true);
        assert_eq!(binary, [1]);
        let (error, _) = next();
        assert_eq!(error["error"]["code"], ERROR_CODE);
        assert_eq!(error["error"]["message"], "failed");
    }
}
