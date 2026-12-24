use futures_lite::future::zip;

use super::{
    join_all, AtspiRef, Bus, BusResult, IFACE_ACCESSIBLE, IFACE_EDITABLE_TEXT, IFACE_TEXT,
};

const PASSWORD_TEXT: u32 = 40;
pub(super) const PASSWORD_ROLE: &str = "password text";
const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 64;

fn text_role(role: &str) -> bool {
    matches!(role, "text" | "text box" | "entry")
}

pub(super) fn gtk_list_item(target: &AtspiRef, role: &str) -> bool {
    role == "list item" && gtk_context(target)
}

fn gtk_context(target: &AtspiRef) -> bool {
    // GTK4 exports accessible contexts under /…/a11y/<uuid>. This narrows
    // wrapper checks; the path itself is not evidence of a secure field.
    !target.path.starts_with("/org/a11y/atspi/") && target.path.contains("/a11y/")
}

impl Bus {
    pub(super) async fn secure_role(&self, target: &AtspiRef, role: &str) -> BusResult<bool> {
        if role == PASSWORD_ROLE {
            return Ok(true);
        }
        if text_role(role) {
            if gtk_context(target) {
                return self.secure_text_context(target).await;
            }
            return Ok(self.role_number(target).await? == PASSWORD_TEXT);
        }
        if gtk_list_item(target, role) {
            let reply = self.interface_reply(target).await?;
            let body = reply.body();
            let interfaces: Vec<&str> = body.deserialize()?;
            if interfaces.contains(&IFACE_TEXT) && interfaces.contains(&IFACE_EDITABLE_TEXT) {
                // Adwaita's editable row proxies its inner GtkText.
                return self.secure_descendant(target).await;
            }
        }
        Ok(false)
    }

    async fn role_number(&self, target: &AtspiRef) -> BusResult<u32> {
        self.call_async(target, IFACE_ACCESSIBLE, "GetRole", &())
            .await?
            .body()
            .deserialize()
    }

    async fn secure_text_context(&self, target: &AtspiRef) -> BusResult<bool> {
        let mut current = std::borrow::Cow::Borrowed(target);
        for _ in 0..MAX_DEPTH {
            let (role, parent) = zip(self.role_number(&current), self.parent_ref(&current)).await;
            // Roles 23 (frame) and 69 (window) cannot be editable wrappers.
            match role? {
                PASSWORD_TEXT => return Ok(true),
                23 | 69 => return Ok(false),
                _ => {}
            }
            let Some(parent) = parent?.filter(gtk_context) else {
                return Ok(false);
            };
            current = std::borrow::Cow::Owned(parent);
        }
        Err(std::io::Error::other("could not verify the editable widget's ancestors").into())
    }

    async fn secure_descendant(&self, target: &AtspiRef) -> BusResult<bool> {
        let mut level = self.children_async(target).await?;
        let mut visited = 0;
        for _ in 0..MAX_DEPTH {
            if level.is_empty() {
                return Ok(false);
            }
            visited += level.len();
            if visited > MAX_NODES {
                break;
            }
            let rows = join_all(
                level
                    .iter()
                    .map(|node| zip(self.role_number(node), self.children_async(node))),
            )
            .await;
            level.clear();
            for (role, children) in rows {
                if role? == PASSWORD_TEXT {
                    return Ok(true);
                }
                level.extend(children?);
            }
        }
        if level.is_empty() {
            return Ok(false);
        }
        Err(std::io::Error::other("could not verify the editable widget's descendants").into())
    }
}
