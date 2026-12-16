//! Screenshots through the xdg-desktop-portal Screenshot interface.
//!
//! The request is non-interactive: the desktop must already allow this
//! process to take screenshots. When the portal refuses (or asks a question
//! nobody answers), the failure is reported with its reason instead of waiting.
//!
//! The portal keys that permission by application id. A process that does not
//! say who it is counts as an unidentified program, and the desktop then asks
//! the user for every request, which nobody can answer while an MCP client
//! drives the server. So the server first registers [`APP_ID`] with the portal;
//! `a11y-autopilot install` sets up the desktop entry and the stored permission
//! that go with that id.

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

use async_io::Timer;
use futures_lite::future::{block_on, or, zip};
use futures_lite::StreamExt;
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

use super::permission_store::{self, Access};
use super::APP_ID;
use crate::backend::{BackendError, ErrorKind};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const REGISTRY_IFACE: &str = "org.freedesktop.host.portal.Registry";

fn failed(message: impl Into<String>) -> BackendError {
    BackendError::failed(message)
}

/// How the portal knows this process after [`register_app_id`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Registration {
    /// The portal knows this process as [`APP_ID`].
    Registered,
    /// The portal has no `Registry` interface (an older xdg-desktop-portal) or is
    /// not running. There is nothing to register with; the request goes out the
    /// way it did before registration existed.
    Unavailable,
    /// The portal turned the registration down and keeps treating this process as
    /// an unidentified program. Holds the portal's reason, for example that no
    /// desktop entry for [`APP_ID`] exists.
    Refused(String),
}

/// Errors that mean the portal does not offer the `Registry` interface.
fn registry_missing(error_name: &str) -> bool {
    matches!(
        error_name,
        "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.ServiceUnknown"
    )
}

/// Tells the portal that this process is [`APP_ID`]. The portal accepts the id
/// once per connection, and only as the first portal call on it.
pub async fn register_app_id(conn: &Connection) -> zbus::Result<Registration> {
    let options: HashMap<&str, Value<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            Some(REGISTRY_IFACE),
            "Register",
            &(APP_ID, options),
        )
        .await;
    match reply {
        Ok(_) => Ok(Registration::Registered),
        Err(zbus::Error::MethodError(name, _, _)) if registry_missing(name.as_str()) => {
            Ok(Registration::Unavailable)
        }
        Err(zbus::Error::MethodError(name, detail, _)) => Ok(Registration::Refused(
            detail.unwrap_or_else(|| name.to_string()),
        )),
        Err(other) => Err(other),
    }
}

/// What to tell the user when a request ran out of time, given how the
/// registration went and what the permission store holds for [`APP_ID`]
/// (`None` when that could not be read). Returns `None` when missing setup
/// does not explain the delay.
fn setup_advice(registration: &Registration, access: Option<&Access>) -> Option<String> {
    match registration {
        // Without a registry the portal never asks local programs about this.
        Registration::Unavailable => None,
        Registration::Registered if access == Some(&Access::Allowed) => None,
        Registration::Registered => Some(
            "This server has no stored screenshot permission, so the desktop asks for confirmation. \
             Run `a11y-autopilot install` once to allow it, then try again."
                .to_string(),
        ),
        Registration::Refused(reason) => Some(format!(
            "The portal did not accept this server's application id ({reason}), so the desktop treats it as \
             an unidentified program and asks for confirmation. Run `a11y-autopilot install` once to fix that, \
             then try again."
        )),
    }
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

    // This has to be the first portal call on the connection.
    let registration = within(
        left(),
        "the application id registration",
        register_app_id(&conn),
    )
    .await?
    .map_err(|e| failed(format!("the screenshot portal call failed: {e}")))?;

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
        "a11y_autopilot_{}_{}",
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
                // Withdraw the request so a pending permission prompt goes away, and
                // meanwhile find out whether missing setup explains the prompt.
                let withdraw = within(
                    Duration::from_secs(2),
                    "the request withdrawal",
                    conn.call_method(
                        Some(PORTAL_BUS),
                        handle.as_str(),
                        Some(REQUEST_IFACE),
                        "Close",
                        &(),
                    ),
                );
                let stored = async {
                    within(
                        Duration::from_secs(2),
                        "the permission lookup",
                        permission_store::access(&conn, APP_ID),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                };
                let (_, access) = zip(withdraw, stored).await;
                let mut message = format!(
                    "the screenshot portal did not answer within {} s (a permission prompt may be waiting on the desktop); \
                     the request was cancelled",
                    wait.as_secs()
                );
                if let Some(advice) = setup_advice(&registration, access.as_ref()) {
                    message.push_str(". ");
                    message.push_str(&advice);
                }
                return Err(failed(message));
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
    use std::sync::{Arc, Mutex};

    use super::super::test_peer::{run, serving};
    use super::*;

    /// The portal's `Registry` interface, recording the registrations it receives.
    struct Registry {
        seen: Arc<Mutex<Vec<(String, usize)>>>,
        refusal: Option<&'static str>,
    }

    #[zbus::interface(name = "org.freedesktop.host.portal.Registry")]
    impl Registry {
        fn register(
            &self,
            app_id: String,
            options: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<()> {
            self.seen.lock().unwrap().push((app_id, options.len()));
            match self.refusal {
                Some(reason) => Err(zbus::fdo::Error::Failed(reason.to_string())),
                None => Ok(()),
            }
        }
    }

    /// An object at the portal's path that is not the registry, like a portal
    /// that predates `Registry`.
    struct Settings;

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl Settings {
        fn read_all(&self) {}
    }

    #[test]
    fn registration_sends_the_fixed_application_id() {
        run(async {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let registry = Registry {
                seen: Arc::clone(&seen),
                refusal: None,
            };
            let (_server, client) = serving(|b| b.serve_at(PORTAL_PATH, registry)).await;

            assert_eq!(
                register_app_id(&client).await.unwrap(),
                Registration::Registered
            );
            assert_eq!(
                *seen.lock().unwrap(),
                [("io.github.zerodice0.A11yAutopilot".to_string(), 0)]
            );
        });
    }

    #[test]
    fn a_portal_without_a_registry_is_skipped_without_an_error() {
        run(async {
            // The portal object exists but offers no Registry interface.
            let (_server, client) = serving(|b| b.serve_at(PORTAL_PATH, Settings)).await;
            assert_eq!(
                register_app_id(&client).await.unwrap(),
                Registration::Unavailable
            );

            // Nothing at the portal's path at all.
            let (_server, client) = serving(|b| b.serve_at("/somewhere/else", Settings)).await;
            assert_eq!(
                register_app_id(&client).await.unwrap(),
                Registration::Unavailable
            );
        });
    }

    #[test]
    fn a_refused_registration_keeps_the_portals_reason() {
        run(async {
            let registry = Registry {
                seen: Arc::default(),
                refusal: Some("App info not found for 'io.github.zerodice0.A11yAutopilot'"),
            };
            let (_server, client) = serving(|b| b.serve_at(PORTAL_PATH, registry)).await;

            match register_app_id(&client).await.unwrap() {
                Registration::Refused(reason) => assert!(reason.contains("App info not found")),
                other => panic!("expected a refusal, got {other:?}"),
            }
        });
    }

    #[test]
    fn setup_advice_points_to_install_only_when_setup_explains_the_prompt() {
        // A portal without a registry never asks local programs.
        assert_eq!(setup_advice(&Registration::Unavailable, None), None);
        // Registered and allowed: the delay has another cause.
        assert_eq!(
            setup_advice(&Registration::Registered, Some(&Access::Allowed)),
            None
        );
        // Registered without a stored permission, or one that cannot be read.
        for access in [
            None,
            Some(&Access::Unset),
            Some(&Access::Ask),
            Some(&Access::Denied),
        ] {
            let advice = setup_advice(&Registration::Registered, access).unwrap();
            assert!(advice.contains("a11y-autopilot install"), "{advice}");
        }
        // Not registered: the stored permission does not help, whatever it says.
        let refused = Registration::Refused("App info not found".to_string());
        let advice = setup_advice(&refused, Some(&Access::Allowed)).unwrap();
        assert!(advice.contains("App info not found"), "{advice}");
        assert!(advice.contains("a11y-autopilot install"), "{advice}");
    }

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
