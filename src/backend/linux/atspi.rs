//! AT-SPI2 client: plain D-Bus calls on the accessibility bus.
//!
//! Only the handful of methods the engine needs are spoken, with the blocking
//! zbus API. The accessibility bus address comes from the session bus
//! (`org.a11y.Bus.GetAddress`), which works the same on Wayland and X11.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use zbus::blocking::connection::Builder;
use zbus::blocking::Connection;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Value};

use crate::backend::{BackendError, ErrorKind};

pub const REGISTRY_BUS: &str = "org.a11y.atspi.Registry";
pub const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";

pub const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
pub const IFACE_ACTION: &str = "org.a11y.atspi.Action";
pub const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
pub const IFACE_EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
pub const IFACE_TEXT: &str = "org.a11y.atspi.Text";
pub const IFACE_VALUE: &str = "org.a11y.atspi.Value";
const IFACE_PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// How long one D-Bus call may wait for an answer.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// `AtspiStateType` bit numbers (see at-spi2-core `atspi-constants.h`).
pub mod state {
    pub const CHECKED: u32 = 4;
    pub const ENABLED: u32 = 8;
    pub const FOCUSED: u32 = 12;
    pub const MULTI_LINE: u32 = 17;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const INDETERMINATE: u32 = 32;
    pub const CHECKABLE: u32 = 41;

    pub fn has(words: &[u32], bit: u32) -> bool {
        words
            .get((bit / 32) as usize)
            .is_some_and(|w| w & (1 << (bit % 32)) != 0)
    }
}

/// One accessible object: the D-Bus name of its application and its object path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AtspiRef {
    pub bus: Arc<str>,
    pub path: Arc<str>,
}

impl AtspiRef {
    pub fn new(bus: &str, path: &str) -> Self {
        Self {
            bus: bus.into(),
            path: path.into(),
        }
    }
}

/// Maps a zbus error to a backend error.
pub fn backend_error(e: &zbus::Error, context: &str) -> BackendError {
    let (kind, why) = match e {
        zbus::Error::MethodError(name, detail, _) => {
            let n = name.as_str();
            let kind = match n {
                "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.Disconnected" => ErrorKind::Stale,
                "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownProperty"
                | "org.freedesktop.DBus.Error.NotSupported"
                | "org.freedesktop.DBus.Error.InvalidArgs" => ErrorKind::Unsupported,
                "org.freedesktop.DBus.Error.NoReply"
                | "org.freedesktop.DBus.Error.Timeout"
                | "org.freedesktop.DBus.Error.TimedOut" => ErrorKind::Busy,
                "org.freedesktop.DBus.Error.AccessDenied" => ErrorKind::Permission,
                _ => ErrorKind::Failed,
            };
            (
                kind,
                format!(
                    "{n}{}",
                    detail
                        .as_ref()
                        .map(|d| format!(": {d}"))
                        .unwrap_or_default()
                ),
            )
        }
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => (
            ErrorKind::Busy,
            "the app did not answer in time".to_string(),
        ),
        other => (ErrorKind::Failed, other.to_string()),
    };
    BackendError::new(kind, format!("{context}: {why}"))
}

/// A connection to the accessibility bus.
pub struct Bus {
    conn: Connection,
}

pub type BusResult<T> = Result<T, zbus::Error>;

impl Bus {
    /// Connects to the accessibility bus announced on the session bus.
    pub fn connect() -> Result<Bus, BackendError> {
        let session = Connection::session().map_err(|e| {
            BackendError::failed(format!("cannot connect to the D-Bus session bus: {e}"))
        })?;
        let reply = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .map_err(|e| {
                backend_error(
                    &e,
                    "asking the session bus for the accessibility bus address",
                )
            })?;
        let address: String = reply.body().deserialize().map_err(|e| {
            BackendError::failed(format!("unexpected accessibility bus address reply: {e}"))
        })?;
        let conn = Builder::address(address.as_str())
            .and_then(|b| b.method_timeout(CALL_TIMEOUT).build())
            .map_err(|e| {
                BackendError::failed(format!(
                    "cannot connect to the accessibility bus at {address}: {e}"
                ))
            })?;
        Ok(Bus { conn })
    }

    fn call<B>(
        &self,
        target: &AtspiRef,
        iface: &str,
        method: &str,
        body: &B,
    ) -> BusResult<zbus::Message>
    where
        B: serde::Serialize + DynamicType,
    {
        self.conn
            .call_method(Some(&*target.bus), &*target.path, Some(iface), method, body)
    }

    pub fn get_all(
        &self,
        target: &AtspiRef,
        iface: &str,
    ) -> BusResult<HashMap<String, OwnedValue>> {
        let reply = self.call(target, IFACE_PROPERTIES, "GetAll", &(iface,))?;
        reply.body().deserialize::<HashMap<String, OwnedValue>>()
    }

    pub fn get_property(
        &self,
        target: &AtspiRef,
        iface: &str,
        name: &str,
    ) -> BusResult<OwnedValue> {
        let reply = self.call(target, IFACE_PROPERTIES, "Get", &(iface, name))?;
        reply.body().deserialize::<OwnedValue>()
    }

    pub fn set_property(
        &self,
        target: &AtspiRef,
        iface: &str,
        name: &str,
        value: Value<'_>,
    ) -> BusResult<()> {
        self.call(target, IFACE_PROPERTIES, "Set", &(iface, name, value))?;
        Ok(())
    }

    /// Children as (bus name, path) references; null references are dropped.
    pub fn children(&self, target: &AtspiRef) -> BusResult<Vec<AtspiRef>> {
        let reply = self.call(target, IFACE_ACCESSIBLE, "GetChildren", &())?;
        let list: Vec<(String, OwnedObjectPath)> = reply.body().deserialize()?;
        Ok(list
            .into_iter()
            .filter(|(bus, path)| !bus.is_empty() && path.as_str() != "/org/a11y/atspi/null")
            .map(|(bus, path)| AtspiRef::new(&bus, path.as_str()))
            .collect())
    }

    pub fn role_name(&self, target: &AtspiRef) -> BusResult<String> {
        self.call(target, IFACE_ACCESSIBLE, "GetRoleName", &())?
            .body()
            .deserialize()
    }

    pub fn state_words(&self, target: &AtspiRef) -> BusResult<Vec<u32>> {
        self.call(target, IFACE_ACCESSIBLE, "GetState", &())?
            .body()
            .deserialize()
    }

    pub fn interfaces(&self, target: &AtspiRef) -> BusResult<Vec<String>> {
        self.call(target, IFACE_ACCESSIBLE, "GetInterfaces", &())?
            .body()
            .deserialize()
    }

    /// (name, description, key binding) of every action.
    pub fn actions(&self, target: &AtspiRef) -> BusResult<Vec<(String, String, String)>> {
        self.call(target, IFACE_ACTION, "GetActions", &())?
            .body()
            .deserialize()
    }

    /// Non-localized name of an action (`GetActions` returns localized ones).
    pub fn action_name(&self, target: &AtspiRef, index: i32) -> BusResult<String> {
        self.call(target, IFACE_ACTION, "GetName", &(index,))?
            .body()
            .deserialize()
    }

    pub fn do_action(&self, target: &AtspiRef, index: i32) -> BusResult<bool> {
        self.call(target, IFACE_ACTION, "DoAction", &(index,))?
            .body()
            .deserialize()
    }

    pub fn text(&self, target: &AtspiRef, start: i32, end: i32) -> BusResult<String> {
        self.call(target, IFACE_TEXT, "GetText", &(start, end))?
            .body()
            .deserialize()
    }

    pub fn set_text_contents(&self, target: &AtspiRef, text: &str) -> BusResult<bool> {
        self.call(target, IFACE_EDITABLE_TEXT, "SetTextContents", &(text,))?
            .body()
            .deserialize()
    }

    pub fn insert_text(&self, target: &AtspiRef, position: i32, text: &str) -> BusResult<bool> {
        self.call(
            target,
            IFACE_EDITABLE_TEXT,
            "InsertText",
            &(position, text, text.len() as i32),
        )?
        .body()
        .deserialize()
    }

    pub fn grab_focus(&self, target: &AtspiRef) -> BusResult<bool> {
        self.call(target, IFACE_COMPONENT, "GrabFocus", &())?
            .body()
            .deserialize()
    }

    /// Screen coordinates (x, y, width, height).
    pub fn extents(&self, target: &AtspiRef) -> BusResult<(i32, i32, i32, i32)> {
        self.call(target, IFACE_COMPONENT, "GetExtents", &(0u32,))?
            .body()
            .deserialize()
    }

    /// Process id of the owner of a bus name.
    pub fn process_id(&self, bus_name: &str) -> BusResult<u32> {
        self.conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(bus_name,),
            )?
            .body()
            .deserialize()
    }
}

pub fn value_string(v: &OwnedValue) -> Option<String> {
    v.downcast_ref::<&str>().ok().map(str::to_string)
}

pub fn value_i32(v: &OwnedValue) -> Option<i32> {
    v.downcast_ref::<i32>().ok()
}

pub fn value_f64(v: &OwnedValue) -> Option<f64> {
    v.downcast_ref::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::state::*;

    #[test]
    fn state_bits_span_two_words() {
        let words = [1 << ENABLED | 1 << FOCUSED, 1 << (INDETERMINATE - 32)];
        assert!(has(&words, ENABLED));
        assert!(has(&words, FOCUSED));
        assert!(!has(&words, CHECKED));
        assert!(has(&words, INDETERMINATE));
        assert!(!has(&words, CHECKABLE));
        assert!(!has(&[], ENABLED));
    }
}
