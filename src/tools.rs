//! MCP tool definitions and their dispatch to the engine.

use serde_json::{json, Value};

use crate::engine::ToolError;

mod annotate;
pub(crate) mod args;
mod desktop;
mod gesture;
mod schema;

pub use desktop::call;
pub(crate) use gesture::call_session;
#[cfg(target_os = "linux")]
pub(crate) use desktop::{private_windows_args, validate_private_open};
pub use schema::definitions;

pub enum Content {
    Text(String),
    /// Raw image bytes. They are Base64 encoded only when the reply is written,
    /// straight into the output buffer, so a large screenshot is never held a
    /// second time as a Base64 string.
    Image {
        data: Vec<u8>,
        mime: &'static str,
    },
}

/// Result of a tool call, before it is shaped into an MCP `CallToolResult`.
pub struct ToolOutput {
    pub content: Vec<Content>,
    pub structured: Option<Value>,
    pub is_error: bool,
}

impl ToolOutput {
    fn json(value: Value, is_error: bool) -> Self {
        Self {
            content: vec![Content::Text(value.to_string())],
            structured: Some(value),
            is_error,
        }
    }

    fn text(text: String) -> Self {
        Self {
            content: vec![Content::Text(text)],
            structured: None,
            is_error: false,
        }
    }

    pub fn error(e: &ToolError) -> Self {
        Self::json(e.to_json(), true)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::error(&ToolError::new("invalid_arguments", message))
    }

    /// A size to start the reply buffer with, so that writing it rarely has to grow.
    pub fn size_hint(&self) -> usize {
        let text: usize = self
            .content
            .iter()
            .map(|c| match c {
                Content::Text(t) => t.len() + 32,
                Content::Image { data, mime } => data.len().div_ceil(3) * 4 + mime.len() + 48,
            })
            .sum();
        let structured = match (&self.structured, self.content.first()) {
            // `json` repeats the structured value as the first text.
            (Some(_), Some(Content::Text(t))) => t.len(),
            _ => 0,
        };
        text + structured + 64
    }

    /// Appends the same JSON as [`ToolOutput::to_json`] to `out`, without
    /// building a `Value` tree or copying the image bytes.
    pub fn write_json(&self, out: &mut Vec<u8>) {
        fn string(out: &mut Vec<u8>, s: &str) {
            serde_json::to_writer(out, s).expect("writing a string to a Vec cannot fail");
        }
        out.extend_from_slice(br#"{"content":["#);
        for (i, c) in self.content.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            match c {
                Content::Text(t) => {
                    out.extend_from_slice(br#"{"text":"#);
                    string(out, t);
                    out.extend_from_slice(br#","type":"text"}"#);
                }
                Content::Image { data, mime } => {
                    out.extend_from_slice(br#"{"data":""#);
                    base64_encode_into(data, out);
                    out.extend_from_slice(br#"","mimeType":"#);
                    string(out, mime);
                    out.extend_from_slice(br#","type":"image"}"#);
                }
            }
        }
        out.extend_from_slice(br#"],"isError":"#);
        out.extend_from_slice(if self.is_error { b"true" } else { b"false" });
        if let Some(s) = &self.structured {
            out.extend_from_slice(br#","structuredContent":"#);
            serde_json::to_writer(&mut *out, s).expect("writing a Value to a Vec cannot fail");
        }
        out.push(b'}');
    }

    /// The MCP `CallToolResult` object.
    pub fn to_json(&self) -> Value {
        let content: Vec<Value> = self
            .content
            .iter()
            .map(|c| match c {
                Content::Text(t) => json!({ "type": "text", "text": t }),
                Content::Image { data, mime } => {
                    json!({ "type": "image", "data": base64_encode(data), "mimeType": mime })
                }
            })
            .collect();
        let mut v = json!({ "content": content, "isError": self.is_error });
        if let Some(s) = &self.structured {
            v["structuredContent"] = s.clone();
        }
        v
    }
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    base64_encode_into(bytes, &mut out);
    // The alphabet and the padding are ASCII.
    String::from_utf8(out).expect("Base64 is ASCII")
}

/// Appends the standard Base64 encoding (with padding) of `bytes` to `out`.
pub fn base64_encode_into(bytes: &[u8], out: &mut Vec<u8>) {
    out.reserve(bytes.len().div_ceil(3) * 4);
    let sextet = |n: u32, shift: u32| BASE64[(n >> shift) as usize & 63];
    let mut chunks = bytes.chunks_exact(3);
    for c in &mut chunks {
        let n = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        out.extend_from_slice(&[sextet(n, 18), sextet(n, 12), sextet(n, 6), sextet(n, 0)]);
    }
    match *chunks.remainder() {
        [a] => {
            let n = u32::from(a) << 16;
            out.extend_from_slice(&[sextet(n, 18), sextet(n, 12), b'=', b'=']);
        }
        [a, b] => {
            let n = (u32::from(a) << 16) | (u32::from(b) << 8);
            out.extend_from_slice(&[sextet(n, 18), sextet(n, 12), sextet(n, 6), b'=']);
        }
        _ => {}
    }
}

/// Decodes standard Base64 text; `None` when it is not that.
pub(crate) fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
    let mut bits = 0u32;
    let mut count = 0;
    for c in text {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decoding_reverses_the_encoding() {
        for len in 0..6u8 {
            let bytes: Vec<u8> = (0..len).map(|i| 250 - i * 61).collect();
            assert_eq!(base64_decode(&base64_encode(&bytes)), Some(bytes));
        }
        assert_eq!(base64_decode("Zg-_"), None);
    }

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xff, 0xfe, 0xfd, 0xfc]), "//79/A==");
    }

    #[test]
    fn base64_appends_to_existing_output() {
        let mut out = b"x".to_vec();
        base64_encode_into(b"foobar", &mut out);
        base64_encode_into(b"f", &mut out);
        assert_eq!(out, b"xZm9vYmFyZg==");
    }

    #[test]
    fn the_written_reply_is_the_same_json_as_the_value_tree() {
        // Every length modulo 3, bytes that need all sextets, and text that needs escaping.
        for len in [0usize, 1, 2, 3, 4, 5, 300] {
            let png: Vec<u8> = (0..len).map(|i| (i * 37 + 250) as u8).collect();
            let outputs = [
                ToolOutput {
                    content: vec![
                        Content::Image {
                            data: png.clone(),
                            mime: "image/png",
                        },
                        Content::Text("note \"quoted\"\n\u{1}".to_string()),
                    ],
                    structured: None,
                    is_error: false,
                },
                ToolOutput::json(json!({"error": "stale", "message": "a\tb \u{e9}"}), true),
                ToolOutput::text("tree\nline".to_string()),
            ];
            for output in outputs {
                let mut written = Vec::with_capacity(output.size_hint());
                output.write_json(&mut written);
                assert!(!written.contains(&b'\n'), "one reply stays on one line");
                let parsed: Value = serde_json::from_slice(&written).unwrap();
                assert_eq!(parsed, output.to_json());
            }
        }
    }

    #[test]
    fn a_screenshot_reply_carries_the_png_as_one_base64_string() {
        let png = vec![0x89, b'P', b'N', b'G', 0, 255, 254];
        let output = ToolOutput {
            content: vec![Content::Image {
                data: png.clone(),
                mime: "image/png",
            }],
            structured: None,
            is_error: false,
        };
        let mut written = Vec::new();
        output.write_json(&mut written);
        let parsed: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(parsed["content"][0]["type"], "image");
        assert_eq!(parsed["content"][0]["mimeType"], "image/png");
        assert_eq!(parsed["content"][0]["data"], base64_encode(&png));
        assert_eq!(parsed["isError"], false);
        assert!(parsed.get("structuredContent").is_none());
    }

    #[test]
    fn every_tool_is_defined_with_an_object_schema() {
        let defs = definitions();
        for d in defs.as_array().unwrap() {
            assert_eq!(d["inputSchema"]["type"], "object");
            assert!(d["description"].as_str().unwrap().len() > 40);
        }
    }
}
