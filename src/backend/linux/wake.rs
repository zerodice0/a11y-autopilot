//! Turns on accessibility for apps that leave it off until a client asks.

use std::time::Duration;

pub(super) use crate::setup::java::Launch as JavaLaunch;

use zbus::blocking::connection::Builder;
use zbus::zvariant::{OwnedValue, Value};

/// Enables AT-SPI on the session bus before reading apps. Running Qt and
/// Firefox react to the change; running Chromium and Electron may need to
/// be relaunched with renderer accessibility enabled.
/// Does not enable screen-reader mode or restore `IsEnabled` on exit: other
/// clients of the same desktop may depend on it.
pub fn enable_desktop() -> Result<(), String> {
    const BUS: &str = "org.a11y.Bus";
    const PATH: &str = "/org/a11y/bus";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const STATUS: &str = "org.a11y.Status";
    const ENABLED: &str = "IsEnabled";

    let session = Builder::session()
        .and_then(|builder| builder.method_timeout(Duration::from_secs(5)).build())
        .map_err(|e| format!("cannot connect to the D-Bus session bus for accessibility: {e}"))?;
    let reply = session
        .call_method(Some(BUS), PATH, Some(PROPERTIES), "Get", &(STATUS, ENABLED))
        .map_err(|e| format!("cannot read {STATUS}.{ENABLED} on the session bus: {e}"))?;
    let value: OwnedValue = reply
        .body()
        .deserialize()
        .map_err(|e| format!("cannot decode {STATUS}.{ENABLED}: {e}"))?;
    let enabled = bool::try_from(value)
        .map_err(|e| format!("{STATUS}.{ENABLED} did not return a boolean: {e}"))?;
    if !enabled {
        session
            .call_method(
                Some(BUS),
                PATH,
                Some(PROPERTIES),
                "Set",
                &(STATUS, ENABLED, Value::from(true)),
            )
            .map_err(|e| format!("cannot enable {STATUS}.{ENABLED} on the session bus: {e}"))?;
    }
    Ok(())
}
