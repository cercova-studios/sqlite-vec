//! Client-side accounting for one logical windows request. The caller supplies
//! verified windows in answer order. This does not verify evidence or change
//! the MCP payload. Count transport framing and discovery separately.
use crate::encoding::hash;
use serde::Serialize;
use serde_json::Value;

/// Read the JSON-RPC `result` of a named `trace_window` call. Return the
/// structured packet and its serialized size for [Window::packet_bytes].
/// The caller still checks the request ID, snapshot and cited evidence.
pub fn named_window(result: &Value) -> crate::Result<(&Value, u64)> {
    let invalid = || crate::Error::invalid("Expected a successful named trace_window result");
    if result.get("isError").is_some_and(|flag| flag != false) {
        return Err(invalid());
    }
    let [item] = result["content"].as_array().ok_or_else(invalid)?.as_slice() else {
        return Err(invalid());
    };
    let packet = &result["structuredContent"];
    if item["type"] != "text"
        || packet["version"] != crate::agent::VERSION
        || packet.get("error").is_some()
        || !packet["members"].is_array()
    {
        return Err(invalid());
    }
    let text = item["text"].as_str().ok_or_else(invalid)?;
    let bytes = serde_json::to_vec(packet).map_err(|_| invalid())?;
    // The server normally sends exactly these bytes. Allow equivalent JSON
    // formatting only after checking the text for ambiguous keys.
    if text.as_bytes() != bytes && crate::parse_json(text.as_bytes())? != *packet {
        return Err(crate::Error::invalid(
            "Window text and structured content disagree",
        ));
    }
    Ok((packet, bytes.len() as u64))
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Coverage {
    Complete,
    Missing,
    Truncated,
}

/// One projected window. Count each source record once in `range_bytes`
/// even when several observations cite it. Use the decoded packet size
/// for `packet_bytes`, including when the transport uses compact encoding.
pub struct Window<'a> {
    pub id: u64,
    pub snapshot: &'a str,
    pub budget: u64,
    pub coverage: Coverage,
    pub packet_bytes: u64,
    pub range_bytes: u64,
    /// True only for a verified successful correction. False counts no
    /// verified recovery and leaves unknown outcomes unresolved.
    pub recovered: bool,
    /// Ordered (observation ID, source line, record SHA-256) triples.
    pub citations: &'a [(u64, u64, &'a str)],
}

pub struct Answer {
    pub body: Vec<u8>,
    pub receipt: Option<Vec<u8>>,
}

/// Serialize already verified windows with a deterministic, in-memory receipt.
/// Pass the exact logical request bytes, excluding transport framing.
pub fn encode_with_receipt(request: &[u8], windows: &[Window<'_>]) -> serde_json::Result<Answer> {
    serialize(request, windows, true)
}

/// Produce the same answer without accounting or hashing.
pub fn encode_without_receipt(windows: &[Window<'_>]) -> serde_json::Result<Answer> {
    serialize(&[], windows, false)
}

fn serialize(
    request: &[u8],
    windows: &[Window<'_>],
    instrument: bool,
) -> serde_json::Result<Answer> {
    let mut body = vec![b'['];
    let (mut rows, mut truncated, mut missing, mut recovered) = (0usize, 0usize, 0usize, 0usize);
    let (mut ranges, mut packets) = (0u128, 0u128);
    for (index, w) in windows.iter().enumerate() {
        if index != 0 {
            body.push(b',');
        }
        serde_json::to_writer(
            &mut body,
            &(
                w.id,
                w.snapshot,
                w.budget,
                w.coverage,
                w.packet_bytes,
                w.range_bytes,
                u8::from(w.recovered),
                w.citations,
            ),
        )?;
        if instrument {
            rows += w.citations.len();
            truncated += usize::from(matches!(w.coverage, Coverage::Truncated));
            missing += usize::from(matches!(w.coverage, Coverage::Missing));
            ranges += u128::from(w.range_bytes);
            packets += u128::from(w.packet_bytes);
            recovered += usize::from(w.recovered);
        }
    }
    body.push(b']');
    // Only integer counters and the locally computed hex digest enter this template.
    let receipt = instrument.then(|| {
        format!(
            concat!(
                "{{\"name\":\"windows\",\"request_bytes\":{},\"rows\":{},\"returned\":{},",
                "\"response_bytes\":{},\"sha256\":\"{}\",\"requests\":1,\"cache_hits\":null,",
                "\"model_calls\":0,\"inference_tokens\":0,\"truncated\":{},\"missing\":{},",
                "\"range_bytes\":{},\"packet_bytes\":{},\"recovered\":{}}}"
            ),
            request.len(),
            rows,
            windows.len(),
            body.len(),
            hash(&body),
            truncated,
            missing,
            ranges,
            packets,
            recovered
        )
        .into_bytes()
    });
    Ok(Answer { body, receipt })
}

/// Keep volatile measurements separate from the reproducible answer digest.
/// Sample the client high water mark in bytes after encoding the receipt.
pub fn observation(elapsed_ns: u128, peak_rss: u64) -> Vec<u8> {
    format!("{{\"query\":\"windows\",\"elapsed_ns\":{elapsed_ns},\"peak_rss\":{peak_rss}}}")
        .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn named_packet_parity_and_size() {
        let packet = json!({"version":"agent-traces/v4","members":[]});
        let mut result = json!({"structuredContent":packet,"isError":false,
            "content":[{"type":"text","text":packet.to_string()}]});
        let expected = (&packet, packet.to_string().len() as u64);
        assert_eq!(named_window(&result).unwrap(), expected);
        result["content"][0]["text"] = json!(r#"{ "members": [], "version": "agent-traces/v4" }"#);
        assert_eq!(named_window(&result).unwrap(), expected);
        result["isError"] = json!(true);
        assert!(named_window(&result).is_err());
        result["isError"] = json!(false);
        for bad in [
            "{",
            r#"{"version":"agent-traces/v4","members":[1]}"#,
            r#"{"version":"agent-traces/v4","members":[1],"members":[]}"#,
        ] {
            result["content"][0]["text"] = json!(bad);
            assert!(named_window(&result).is_err());
        }
        assert!(named_window(&json!({"content":[],"structuredContent":{"v1":[]}})).is_err());
    }

    #[test]
    fn empty_answer_has_a_stable_receipt_and_no_request_content() {
        let plain = encode_without_receipt(&[]).unwrap();
        let first = encode_with_receipt(b"secret", &[]).unwrap();
        let second = encode_with_receipt(b"public", &[]).unwrap();
        assert_eq!(plain.body, b"[]");
        assert_eq!(first.body, plain.body);
        assert_eq!(first.receipt, second.receipt);
        let bytes = first.receipt.unwrap();
        let receipt: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(receipt["request_bytes"], 6);
        assert_eq!(receipt["response_bytes"], 2);
        assert_eq!(
            receipt["sha256"],
            "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
        );
        assert_eq!(receipt["returned"], 0);
        assert_eq!(receipt["recovered"], 0);
        assert!(encode_without_receipt(&[]).unwrap().receipt.is_none());
    }

    #[test]
    fn shared_record_and_omissions() {
        let citations = [(1, 3, "a"), (2, 3, "a")];
        let window = Window {
            id: 0,
            snapshot: "α\"",
            budget: 1024,
            coverage: Coverage::Missing,
            packet_bytes: 42,
            range_bytes: 8,
            recovered: false,
            citations: &citations,
        };
        let windows = [
            Window {
                id: 1,
                coverage: Coverage::Truncated,
                citations: &[],
                range_bytes: 0,
                ..window
            },
            window,
        ];
        let a = encode_with_receipt("α".as_bytes(), &windows).unwrap();
        let b = encode_without_receipt(&windows).unwrap();
        assert_eq!(a.body, b.body);
        assert!(b.receipt.is_none());
        let expected = json!([
            [1, "α\"", 1024, "truncated", 42, 0, 0, []],
            [0, "α\"", 1024, "missing", 42, 8, 0, citations]
        ]);
        assert_eq!(a.body, serde_json::to_vec(&expected).unwrap());
        let r = json!({"name":"windows","request_bytes":2,"rows":2,"returned":2,
            "response_bytes":a.body.len(),"sha256":hash(&a.body),"requests":1,"cache_hits":null,
            "model_calls":0,"inference_tokens":0,"truncated":1,"missing":1,
            "range_bytes":8,"packet_bytes":84,"recovered":0});
        assert_eq!(a.receipt.unwrap(), serde_json::to_vec(&r).unwrap());
        assert_eq!(
            observation(7, 42),
            br#"{"query":"windows","elapsed_ns":7,"peak_rss":42}"#
        );
    }
}
