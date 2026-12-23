//! Length-prefixed JSON frames.
//!
//! Chrome's native messaging protocol and the relay socket share one framing:
//! a 32-bit length in the machine's byte order, then that many bytes of UTF-8
//! JSON. Chrome refuses messages from a native host that are longer than
//! [`MAX_NATIVE_FRAME`], so the host never writes more than that to the browser,
//! and it never reads more than that from it either: an oversized length is a
//! sign that the stream is out of sync, and no later frame could be trusted.

use std::io::{self, Read, Write};

use serde_json::Value;

/// Longest message on the native messaging pipes, in either direction.
pub const MAX_NATIVE_FRAME: usize = 1024 * 1024;

/// Longest frame on the relay socket. A message that crossed the native
/// pipe gains a few bytes of envelope on its way to a client.
pub const MAX_SOCKET_FRAME: usize = 2 * 1024 * 1024;

/// Writes one frame. The header and the payload go out in a single write, so a
/// peer that reads from a socket sees whole frames.
pub fn write_frame(out: &mut impl Write, payload: &[u8], max: usize) -> io::Result<()> {
    if payload.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "a message of {} bytes exceeds the limit of {max} bytes",
                payload.len()
            ),
        ));
    }
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "message too long"))?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&length.to_ne_bytes());
    frame.extend_from_slice(payload);
    out.write_all(&frame)?;
    out.flush()
}

/// Reads one frame. Returns `None` when the stream ended cleanly, before the
/// first byte of a frame.
pub fn read_frame(input: &mut impl Read, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    let mut filled = 0;
    while filled < header.len() {
        match input.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the stream ended inside a frame header",
                ))
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let length = u32::from_ne_bytes(header) as usize;
    if length > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a frame announces {length} bytes, more than the limit of {max} bytes"),
        ));
    }
    let mut payload = vec![0u8; length];
    input.read_exact(&mut payload).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("the stream ended inside a frame of {length} bytes"),
            )
        } else {
            e
        }
    })?;
    Ok(Some(payload))
}

pub fn write_json(out: &mut impl Write, message: &Value, max: usize) -> io::Result<()> {
    write_frame(out, message.to_string().as_bytes(), max)
}

/// Reads one frame and parses it as JSON.
pub fn read_json(input: &mut impl Read, max: usize) -> io::Result<Option<Value>> {
    let Some(payload) = read_frame(input, max)? else {
        return Ok(None);
    };
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {e}")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_frame_is_a_native_endian_length_followed_by_the_payload() {
        let mut wire = Vec::new();
        write_frame(&mut wire, b"{\"a\":1}", MAX_NATIVE_FRAME).unwrap();
        assert_eq!(&wire[..4], &7u32.to_ne_bytes());
        assert_eq!(&wire[4..], b"{\"a\":1}");
    }

    #[test]
    fn frames_round_trip_including_multibyte_text() {
        let message = json!({"name": "이미지·영상 열기", "n": [1, 2, 3]});
        let mut wire = Vec::new();
        write_json(&mut wire, &message, MAX_NATIVE_FRAME).unwrap();
        write_json(&mut wire, &json!({"second": true}), MAX_NATIVE_FRAME).unwrap();
        let mut reader = wire.as_slice();
        assert_eq!(
            read_json(&mut reader, MAX_NATIVE_FRAME).unwrap(),
            Some(message)
        );
        assert_eq!(
            read_json(&mut reader, MAX_NATIVE_FRAME).unwrap(),
            Some(json!({"second": true}))
        );
        assert_eq!(read_json(&mut reader, MAX_NATIVE_FRAME).unwrap(), None);
    }

    #[test]
    fn a_message_at_the_limit_passes_and_one_byte_more_is_refused_before_writing() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &vec![b' '; MAX_NATIVE_FRAME], MAX_NATIVE_FRAME).unwrap();
        assert_eq!(wire.len(), 4 + MAX_NATIVE_FRAME);

        let mut wire = Vec::new();
        let err = write_frame(
            &mut wire,
            &vec![b' '; MAX_NATIVE_FRAME + 1],
            MAX_NATIVE_FRAME,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(wire.is_empty(), "nothing may reach the pipe");
    }

    #[test]
    fn an_oversized_length_is_refused_without_reading_the_payload() {
        // The announced length is far beyond the limit while only a few bytes follow:
        // the reader must fail on the header, not try to allocate or wait for the rest.
        let mut wire = Vec::new();
        wire.extend_from_slice(&(MAX_NATIVE_FRAME as u32 + 1).to_ne_bytes());
        wire.extend_from_slice(b"junk");
        let err = read_frame(&mut wire.as_slice(), MAX_NATIVE_FRAME).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("more than the limit"), "{err}");

        // Text on a pipe that should carry frames reads as a huge length.
        let err = read_frame(&mut &b"hello world"[..], MAX_NATIVE_FRAME).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_truncated_frame_is_an_error_but_an_empty_stream_is_a_clean_end() {
        assert_eq!(read_frame(&mut &b""[..], MAX_NATIVE_FRAME).unwrap(), None);

        let mut cut_header = &[1u8, 0][..];
        let err = read_frame(&mut cut_header, MAX_NATIVE_FRAME).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let mut wire = Vec::new();
        wire.extend_from_slice(&10u32.to_ne_bytes());
        wire.extend_from_slice(b"short");
        let err = read_frame(&mut wire.as_slice(), MAX_NATIVE_FRAME).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(err.to_string().contains("10 bytes"), "{err}");
    }

    #[test]
    fn a_frame_that_is_not_json_is_invalid_data() {
        let mut wire = Vec::new();
        write_frame(&mut wire, b"not json", MAX_NATIVE_FRAME).unwrap();
        let err = read_json(&mut wire.as_slice(), MAX_NATIVE_FRAME).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// A reader that hands out one byte per call, like a slow pipe.
    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let Some((&first, rest)) = self.0.split_first() else {
                return Ok(0);
            };
            out[0] = first;
            self.0 = rest;
            Ok(1)
        }
    }

    #[test]
    fn frames_arriving_byte_by_byte_are_reassembled() {
        let mut wire = Vec::new();
        write_json(&mut wire, &json!({"ok": true}), MAX_NATIVE_FRAME).unwrap();
        let message = read_json(&mut Trickle(&wire), MAX_NATIVE_FRAME).unwrap();
        assert_eq!(message, Some(json!({"ok": true})));
    }
}
