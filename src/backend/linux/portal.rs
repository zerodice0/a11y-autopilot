//! Screenshots through the xdg-desktop-portal Screenshot interface.
//!
//! The request is non-interactive: the desktop must already allow this
//! process to take screenshots. When the portal refuses (or asks a question
//! nobody answers), the failure is reported with its reason instead of waiting.

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

use async_io::Timer;
use futures_lite::future::{block_on, or};
use futures_lite::StreamExt;
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

use crate::backend::{BackendError, ErrorKind};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

fn failed(message: impl Into<String>) -> BackendError {
    BackendError::failed(message)
}

/// Takes a full-screen screenshot and returns the PNG bytes. `wait` bounds the
/// whole exchange, including a portal that never answers.
pub fn capture_screen(wait: Duration) -> Result<Vec<u8>, BackendError> {
    block_on(capture(wait))
}

/// Runs `fut` for at most `budget`; a portal that is stuck must not hang the server.
async fn within<T>(
    budget: Duration,
    what: &str,
    fut: impl Future<Output = T>,
) -> Result<T, BackendError> {
    or(async { Ok(fut.await) }, async {
        Timer::after(budget).await;
        Err(BackendError::new(
            ErrorKind::Busy,
            format!(
                "the screenshot portal (xdg-desktop-portal) did not answer {what} in time; it may be stuck, for example \
                 a stale portal process after a system update (restarting it with `systemctl --user restart \
                 xdg-desktop-portal` usually fixes that)"
            ),
        ))
    })
    .await
}

async fn capture(wait: Duration) -> Result<Vec<u8>, BackendError> {
    let deadline = Instant::now() + wait;
    let left = || deadline.saturating_duration_since(Instant::now());

    let conn = within(left(), "the bus connection", Connection::session())
        .await?
        .map_err(|e| failed(format!("cannot connect to the D-Bus session bus: {e}")))?;

    // Listen for every Response signal before asking, so a fast answer is not missed.
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface(REQUEST_IFACE)
        .and_then(|b| b.member("Response"))
        .map_err(|e| failed(format!("bad match rule: {e}")))?
        .build();
    let mut responses = within(
        left(),
        "the signal subscription",
        MessageStream::for_match_rule(rule, &conn, None),
    )
    .await?
    .map_err(|e| failed(format!("cannot subscribe to portal responses: {e}")))?;

    let token = format!(
        "desktop_ax_mcp_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("handle_token", Value::from(token.as_str()));
    options.insert("interactive", Value::from(false));

    let reply = within(
        left(),
        "the Screenshot request",
        conn.call_method(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            Some("org.freedesktop.portal.Screenshot"),
            "Screenshot",
            &("", options),
        ),
    )
    .await?
    .map_err(|e| match &e {
        zbus::Error::MethodError(name, _, _)
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.UnknownMethod"
            ) =>
        {
            BackendError::unsupported(
                "xdg-desktop-portal with the Screenshot interface is not available in this session",
            )
        }
        other => failed(format!("the screenshot portal call failed: {other}")),
    })?;
    let handle: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|e| failed(format!("unexpected portal reply: {e}")))?;

    let results = loop {
        let next = or(async { Some(responses.next().await) }, async {
            Timer::after(left()).await;
            None
        })
        .await;
        let message = match next {
            None => {
                // Withdraw the request so a pending permission prompt goes away.
                let _ = within(
                    Duration::from_secs(2),
                    "the request withdrawal",
                    conn.call_method(
                        Some(PORTAL_BUS),
                        handle.as_str(),
                        Some(REQUEST_IFACE),
                        "Close",
                        &(),
                    ),
                )
                .await;
                return Err(failed(format!(
                    "the screenshot portal did not answer within {} s (a permission prompt may be waiting on the desktop); \
                     the request was cancelled",
                    wait.as_secs()
                )));
            }
            Some(None) => {
                return Err(failed(
                    "the D-Bus connection closed while waiting for the portal",
                ))
            }
            Some(Some(Err(e))) => return Err(failed(format!("portal response error: {e}"))),
            Some(Some(Ok(m))) => m,
        };
        if message.header().path().map(|p| p.as_str()) != Some(handle.as_str()) {
            continue;
        }
        let (code, results): (u32, HashMap<String, OwnedValue>) = message
            .body()
            .deserialize()
            .map_err(|e| failed(format!("unexpected portal response: {e}")))?;
        if code != 0 {
            let why = match code {
                1 => "the request was cancelled",
                _ => "the portal ended the request without a screenshot",
            };
            return Err(BackendError::new(
                ErrorKind::Permission,
                format!(
                    "the screenshot portal refused the non-interactive request ({why}, response {code}); \
                     allow screenshots for this app in the desktop's privacy settings"
                ),
            ));
        }
        break results;
    };

    let uri = results
        .get("uri")
        .and_then(|v| v.downcast_ref::<&str>().ok())
        .ok_or_else(|| failed("the portal answered without a screenshot uri"))?;
    let path =
        file_uri_to_path(uri).ok_or_else(|| failed(format!("unsupported screenshot uri {uri}")))?;
    let bytes = std::fs::read(&path)
        .map_err(|e| failed(format!("cannot read the screenshot {path}: {e}")))?;
    // The file was created for this request; do not leave it behind.
    let _ = std::fs::remove_file(&path);
    Ok(bytes)
}

fn file_uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Crops a PNG to the given rectangle (clamped to the image).
pub fn crop_png(
    png_bytes: &[u8],
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<Vec<u8>, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let samples = info.color_type.samples();
    let (img_w, img_h) = (info.width as i32, info.height as i32);

    let left = x.clamp(0, img_w);
    let top = y.clamp(0, img_h);
    let right = (x.saturating_add(width)).clamp(0, img_w);
    let bottom = (y.saturating_add(height)).clamp(0, img_h);
    if right <= left || bottom <= top {
        return Err("the window lies outside the screenshot".to_string());
    }
    let (crop_w, crop_h) = ((right - left) as usize, (bottom - top) as usize);
    let stride = info.line_size;
    let mut out_pixels = Vec::with_capacity(crop_w * crop_h * samples);
    for row in top as usize..bottom as usize {
        let start = row * stride + left as usize * samples;
        out_pixels.extend_from_slice(&buf[start..start + crop_w * samples]);
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, crop_w as u32, crop_h as u32);
        encoder.set_color(info.color_type);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer
            .write_image_data(&out_pixels)
            .map_err(|e| e.to_string())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uris_are_decoded() {
        assert_eq!(
            file_uri_to_path("file:///tmp/a%20b.png").as_deref(),
            Some("/tmp/a b.png")
        );
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/x.png").as_deref(),
            Some("/tmp/x.png")
        );
        assert_eq!(file_uri_to_path("https://example.com/x.png"), None);
    }

    #[test]
    fn crop_returns_the_requested_rectangle() {
        // 4x3 RGB image whose pixel (x, y) is (x*10, y*10, 7).
        let mut raw = Vec::new();
        for y in 0..3u8 {
            for x in 0..4u8 {
                raw.extend_from_slice(&[x * 10, y * 10, 7]);
            }
        }
        let mut source = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut source, 4, 3);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&raw).unwrap();
        }
        let cropped = crop_png(&source, 1, 1, 2, 2).unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(&cropped));
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(&buf[..3], &[10, 10, 7]);
        assert_eq!(&buf[3..6], &[20, 10, 7]);
        assert_eq!(&buf[6..9], &[10, 20, 7]);
        assert!(crop_png(&source, 10, 10, 2, 2).is_err());
    }
}
