//! Select children whose toolkit exposes Selection on the parent, not Action on the child.

use futures_lite::future::{block_on, zip};
use zbus::zvariant::OwnedObjectPath;

use super::{
    backend_error, value_string, AtspiRef, Bus, IFACE_ACCESSIBLE, IFACE_APPLICATION, ROOT_PATH,
};
use crate::backend::{BackendError, BackendResult, ErrorKind};

const SELECTION: &str = "org.a11y.atspi.Selection";

impl Bus {
    pub(crate) fn select_child(&self, el: &AtspiRef) -> BackendResult<bool> {
        let unsupported = || BackendError::unsupported("the element is not a selectable child");
        let parent = self
            .parent(el)?
            .filter(|parent| parent.bus == el.bus)
            .ok_or_else(unsupported)?;
        let context = |e| backend_error(&e, "selecting an accessible child");
        let index = self.child_index(el).map_err(context)?;
        if index < 0 {
            return Err(unsupported());
        }
        let (bus, path) = self
            .call(&parent, IFACE_ACCESSIBLE, "GetChildAtIndex", &(index,))
            .and_then(|r| r.body().deserialize::<(String, OwnedObjectPath)>())
            .map_err(context)?;
        let child = AtspiRef::new(&bus, path.as_str()).on_bus(self.epoch);
        if child != *el && (child.bus != el.bus || !self.same_swing_child(el, &child, index)) {
            return Err(BackendError::new(
                ErrorKind::Stale,
                "the child changed before selection",
            ));
        }
        let selected = |method| {
            self.call(&parent, SELECTION, method, &(index,))
                .and_then(|r| r.body().deserialize::<bool>())
                .map_err(context)
        };
        if selected("IsChildSelected")? {
            return Ok(true);
        }
        Ok(selected("SelectChild")? && selected("IsChildSelected")?)
    }

    fn child_index(&self, child: &AtspiRef) -> zbus::Result<i32> {
        self.call(child, IFACE_ACCESSIBLE, "GetIndexInParent", &())?
            .body()
            .deserialize()
    }

    fn same_swing_child(&self, original: &AtspiRef, current: &AtspiRef, index: i32) -> bool {
        // JTable and JTree create a fresh AT-SPI object each time a child is read.
        // Only accept a replacement inside the same app and parent slot and with
        // the same name and native role; do not weaken reference checks elsewhere.
        let root = AtspiRef::new(&original.bus, ROOT_PATH).on_bus(self.epoch);
        let toolkit = self.get_property(&root, IFACE_APPLICATION, "ToolkitName");
        if toolkit
            .ok()
            .and_then(|value| value_string(&value))
            .as_deref()
            != Some("J2SE-access-bridge")
            || self.child_index(current).ok() != Some(index)
        {
            return false;
        }
        let ((old, new), (old_role, new_role)) = block_on(zip(
            zip(self.name_async(original), self.name_async(current)),
            zip(
                self.role_name_async(original),
                self.role_name_async(current),
            ),
        ));
        matches!((old, new), (Ok(Some(old)), Ok(Some(new))) if !old.is_empty() && old == new)
            && matches!((old_role, new_role), (Ok(old), Ok(new)) if old == new)
    }
}
