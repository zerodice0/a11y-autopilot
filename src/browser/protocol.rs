//! Wire format shared by the relay host, its clients and the extension.
//!
//! Every message is a JSON object. A request has an `id`, a `method` and
//! `params`; its answer has the same `id` and either a `result` or an `error`
//! (`{code, message, detail?}`). The extension also sends events, which have an
//! `event` name and no `id`: `hello` once when it connects, and `detached`
//! when Chrome takes the debugger off a tab.
//!
//! Clients and the host talk over the relay socket with the same framing and
//! the same envelope. The host answers `hello` and `lock` itself and forwards
//! the other methods (`tabs`, `attach`, `release`, `snapshot`, `read`, `query`,
//! `act`) to the extension. A method that names a `tab` is only forwarded while
//! the client holds that tab's lease; a lease ends when its client disconnects.

use serde_json::{json, Value};

/// Name of the native messaging host, as written in its manifest and as the
/// extension connects to it.
pub const HOST_NAME: &str = "io.github.zerodice0.a11y_autopilot";

/// Id of the extension. It is fixed by the `key` in `extension/manifest.json`,
/// which is the only extension the host manifest lets Chrome start the host for.
pub const EXTENSION_ID: &str = "djdflgmklcdpbbdgelhnkmjdncnpkfcb";

/// Version of this protocol. The host, its clients and the extension must agree.
pub const PROTOCOL_VERSION: u32 = 1;

/// The origin Chrome passes to a native host as its first argument.
pub fn extension_origin() -> String {
    format!("chrome-extension://{EXTENSION_ID}/")
}

/// Error codes the host itself produces.
pub mod code {
    /// The extension is not connected (or went away).
    pub const EXTENSION_DISCONNECTED: &str = "extension_disconnected";
    /// A tab method was called without holding the tab's lease.
    pub const LOCK_REQUIRED: &str = "lock_required";
    /// Another client holds the tab's lease.
    pub const TAB_BUSY: &str = "tab_busy";
    pub const BAD_REQUEST: &str = "bad_request";
    pub const REQUEST_TOO_LARGE: &str = "request_too_large";
    /// The extension did not report in.
    pub const EXTENSION_NOT_READY: &str = "extension_not_ready";
    /// The extension speaks another protocol version.
    pub const EXTENSION_OUTDATED: &str = "extension_outdated";
}

/// An error that came from the host or the extension.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteError {
    pub code: String,
    pub message: String,
    pub detail: Option<Value>,
}

impl RemoteError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            detail: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({ "code": self.code, "message": self.message });
        if let Some(detail) = &self.detail {
            v["detail"] = detail.clone();
        }
        v
    }

    pub fn from_json(v: &Value) -> Self {
        let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
        Self {
            code: text("code").unwrap_or_else(|| "error".to_string()),
            message: text("message").unwrap_or_default(),
            detail: v.get("detail").cloned(),
        }
    }
}

/// The reply to the request `id`.
pub fn reply(id: &Value, result: Result<Value, RemoteError>) -> Value {
    match result {
        Ok(result) => json!({ "id": id, "result": result }),
        Err(e) => json!({ "id": id, "error": e.to_json() }),
    }
}

/// A tab as the extension lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabInfo {
    pub tab: i64,
    pub window: i64,
    pub title: String,
    pub url: String,
    pub active: bool,
}

impl TabInfo {
    pub fn from_json(v: &Value) -> Option<Self> {
        Some(TabInfo {
            tab: v.get("tab")?.as_i64()?,
            window: v.get("window").and_then(Value::as_i64).unwrap_or(-1),
            title: v.get("title").and_then(Value::as_str)?.to_string(),
            url: v.get("url").and_then(Value::as_str)?.to_string(),
            active: v.get("active").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "tab": self.tab,
            "title": self.title,
            "url": self.url,
            "active": self.active,
            "window": self.window,
        })
    }

    /// `12 "Title" (https://example.com/)`, as candidates are listed in messages.
    pub fn describe(&self) -> String {
        format!("{} {:?} ({})", self.tab, self.title, self.url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_and_replies_round_trip() {
        let mut e = RemoteError::new("stale_ref", "gone");
        e.detail = Some(json!({"role": "button"}));
        assert_eq!(RemoteError::from_json(&e.to_json()), e);
        assert_eq!(
            reply(&json!(3), Ok(json!({"ok": true}))),
            json!({"id": 3, "result": {"ok": true}})
        );
        let failed = reply(&json!("a"), Err(RemoteError::new("x", "y")));
        assert_eq!(failed["error"]["code"], "x");
        assert!(failed.get("result").is_none());
    }

    #[test]
    fn tabs_parse_and_describe_themselves() {
        let tab = TabInfo::from_json(
            &json!({"tab": 7, "window": 2, "title": "Docs", "url": "https://a/", "active": true}),
        )
        .unwrap();
        assert_eq!(tab.describe(), "7 \"Docs\" (https://a/)");
        assert_eq!(TabInfo::from_json(&tab.to_json()), Some(tab));
        assert!(TabInfo::from_json(&json!({"tab": 7})).is_none());
    }

    #[test]
    fn the_origin_names_the_fixed_extension() {
        assert_eq!(
            extension_origin(),
            "chrome-extension://djdflgmklcdpbbdgelhnkmjdncnpkfcb/"
        );
    }

    /// SHA-256 (FIPS 180-4), only for the test below.
    fn sha256(data: &[u8]) -> [u8; 32] {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let mut message = data.to_vec();
        message.push(0x80);
        while message.len() % 64 != 56 {
            message.push(0);
        }
        message.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
        for block in message.chunks(64) {
            let mut w = [0u32; 64];
            for (i, word) in block.chunks(4).enumerate() {
                w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let mut v = h;
            for i in 0..64 {
                let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
                let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
                let t1 = v[7]
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
                let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
                let t2 = s0.wrapping_add(maj);
                v = [
                    t1.wrapping_add(t2),
                    v[0],
                    v[1],
                    v[2],
                    v[3].wrapping_add(t1),
                    v[4],
                    v[5],
                    v[6],
                ];
            }
            for (a, b) in h.iter_mut().zip(v) {
                *a = a.wrapping_add(b);
            }
        }
        let mut out = [0u8; 32];
        for (chunk, word) in out.chunks_mut(4).zip(h) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn base64_decode(text: &str) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let mut bits = 0u32;
        let mut count = 0;
        for c in text.bytes().filter(|c| *c != b'=') {
            let value = ALPHABET.iter().position(|a| *a == c).expect("base64 text") as u32;
            bits = (bits << 6) | value;
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
                bits &= (1 << count) - 1;
            }
        }
        out
    }

    #[test]
    fn the_test_helpers_match_known_answers() {
        let hex = |bytes: [u8; 32]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(base64_decode("Zm9vYmE="), b"fooba");
    }

    #[test]
    fn the_extension_id_is_the_one_chrome_derives_from_the_manifest_key() {
        // Chrome takes the first 16 bytes of the SHA-256 of the public key and writes
        // every hex digit as a letter from a to p.
        let manifest: Value =
            serde_json::from_str(include_str!("../../extension/manifest.json")).unwrap();
        let key = base64_decode(manifest["key"].as_str().expect("the manifest has a key"));
        let id: String = sha256(&key)[..16]
            .iter()
            .flat_map(|b| [b >> 4, b & 0xf])
            .map(|digit| char::from(b'a' + digit))
            .collect();
        assert_eq!(
            id, EXTENSION_ID,
            "EXTENSION_ID and the key in extension/manifest.json must agree"
        );
        assert_eq!(manifest["background"]["service_worker"], "background.js");
        let permissions: Vec<&str> = manifest["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            permissions,
            ["debugger", "tabs", "nativeMessaging", "alarms"]
        );
    }
}
