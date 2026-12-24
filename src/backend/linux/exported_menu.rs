//! Native exported menus when a window has no AT-SPI menubar.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use zbus::blocking::{connection::Builder, Connection};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Signature, Value};

use super::atspi::{AtspiRef, Bus};
use super::{wayland, x11};
use crate::backend::x11_logic::{session_kind, SessionKind};
use crate::backend::{BackendError, BackendResult, MenuCommand, WindowInfo};

const DBUS: &str = "org.freedesktop.DBus";
const REGISTRAR: &str = "com.canonical.AppMenu.Registrar";
const MENU: &str = "com.canonical.dbusmenu";
const GTK_MENUS: &str = "org.gtk.Menus";
const GTK_ACTIONS: &str = "org.gtk.Actions";
const LIMIT: usize = 150;

type Properties = HashMap<String, OwnedValue>;
type Layout = (i32, Properties, Vec<OwnedValue>);
type MenuGroup = (u32, u32, Vec<Properties>);

struct Item {
    label: String,
    enabled: bool,
    checked: Option<bool>,
    action: Option<Action>,
    submenu: bool,
    children: Vec<Item>,
}

enum Action {
    DbusMenu(i32),
    Gtk(String, Option<OwnedValue>),
}

fn error(e: impl std::fmt::Display) -> BackendError {
    BackendError::failed(format!("exported menu: {e}"))
}

fn label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch != '_' {
            out.push(ch);
        } else if chars.clone().next() == Some('_') {
            chars.next();
            out.push('_');
        }
    }
    out
}

fn prop_str<'a>(p: &'a Properties, key: &str) -> Option<&'a str> {
    p.get(key).and_then(|v| <&str>::try_from(v).ok())
}

fn dbus_items(children: Vec<OwnedValue>, budget: &mut usize) -> BackendResult<Vec<Item>> {
    let mut out = Vec::new();
    for value in children {
        if *budget == 0 {
            return Err(error("the menu exceeds the inspection limit"));
        }
        *budget -= 1;
        let (id, props, children) = Layout::try_from(value).map_err(error)?;
        let enabled = props
            .get("enabled")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(true);
        let visible = props
            .get("visible")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(true);
        let Some(title) = prop_str(&props, "label").filter(|s| !s.is_empty() && visible) else {
            continue;
        };
        let checked = props
            .get("toggle-state")
            .and_then(|v| i32::try_from(v).ok())
            .map(|n| n == 1);
        let submenu =
            !children.is_empty() || prop_str(&props, "children-display") == Some("submenu");
        out.push(Item {
            label: label(title),
            enabled,
            checked,
            action: Some(Action::DbusMenu(id)),
            submenu,
            children: dbus_items(children, budget)?,
        });
    }
    Ok(out)
}

struct Export {
    conn: Connection,
    owner: String,
    menu: String,
    app_actions: Option<String>,
    window_actions: Option<String>,
}

impl Export {
    fn method<B: serde::Serialize + zbus::zvariant::DynamicType>(
        &self,
        path: &str,
        interface: &str,
        method: &str,
        args: &B,
    ) -> BackendResult<zbus::Message> {
        self.conn
            .call_method(
                Some(self.owner.as_str()),
                path,
                Some(interface),
                method,
                args,
            )
            .map_err(error)
    }

    fn action_path<'a, 'b>(&'a self, action: &'b str) -> Option<(&'a str, &'b str)> {
        if let Some(name) = action.strip_prefix("app.") {
            Some((self.app_actions.as_deref()?, name))
        } else {
            Some((
                self.window_actions.as_deref()?,
                action.strip_prefix("win.")?,
            ))
        }
    }

    fn describe(&self, action: &str) -> BackendResult<(bool, Signature, Vec<OwnedValue>)> {
        let (path, name) = self
            .action_path(action)
            .ok_or_else(|| error("no action group for this command"))?;
        self.method(path, GTK_ACTIONS, "Describe", &(name,))?
            .body()
            .deserialize()
            .map_err(error)
    }

    fn invoke(&self, action: Action) -> BackendResult<()> {
        match action {
            Action::DbusMenu(id) => {
                self.method(
                    &self.menu,
                    MENU,
                    "Event",
                    &(id, "clicked", Value::I32(0), 0u32),
                )?;
            }
            Action::Gtk(action, target) => {
                let (path, name) = self
                    .action_path(&action)
                    .ok_or_else(|| error("no action group for this command"))?;
                let (enabled, _, _) = self.describe(&action)?;
                if !enabled {
                    return Err(error("the GTK command is no longer enabled"));
                }
                let parameter: Vec<_> = target.into_iter().collect();
                self.method(
                    path,
                    GTK_ACTIONS,
                    "Activate",
                    &(name, parameter, HashMap::<String, OwnedValue>::new()),
                )?;
            }
        }
        Ok(())
    }

    fn gtk_items(
        &self,
        group: u32,
        menu: u32,
        seen: &mut HashSet<(u32, u32)>,
        budget: &mut usize,
    ) -> BackendResult<Vec<Item>> {
        if *budget == 0 {
            return Err(error("the menu exceeds the inspection limit"));
        }
        if !seen.insert((group, menu)) {
            return Err(error("the menu links form a cycle"));
        }
        let groups = &[group][..];
        let menus: Vec<MenuGroup> = self
            .method(&self.menu, GTK_MENUS, "Start", &(groups,))?
            .body()
            .deserialize()
            .map_err(error)?;
        // End the subscription before processing the local copy.
        self.method(&self.menu, GTK_MENUS, "End", &(groups,))?;
        let Some((_, _, raw)) = menus
            .into_iter()
            .find(|(g, m, _)| *g == group && *m == menu)
        else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for mut raw in raw {
            if *budget == 0 {
                return Err(error("the menu exceeds the inspection limit"));
            }
            *budget -= 1;
            if let Some((group, menu)) = raw
                .remove(":section")
                .and_then(|v| <(u32, u32)>::try_from(v).ok())
            {
                out.extend(self.gtk_items(group, menu, seen, budget)?);
                continue;
            }
            let Some(title) = prop_str(&raw, "label").map(label) else {
                continue;
            };
            if let Some((group, menu)) = raw
                .remove(":submenu")
                .and_then(|v| <(u32, u32)>::try_from(v).ok())
            {
                out.push(Item {
                    label: title,
                    enabled: true,
                    checked: None,
                    action: None,
                    submenu: true,
                    children: self.gtk_items(group, menu, seen, budget)?,
                });
            } else if let Some(action) = prop_str(&raw, "action").map(str::to_owned) {
                let target = raw.remove("target");
                let (enabled, checked) =
                    self.describe(&action)
                        .ok()
                        .map_or((false, None), |(enabled, _, state)| {
                            let checked = state.first().and_then(|value| {
                                target
                                    .as_ref()
                                    .map(|target| value == target)
                                    .or_else(|| bool::try_from(value).ok())
                            });
                            (enabled, checked)
                        });
                out.push(Item {
                    label: title,
                    enabled,
                    checked,
                    action: Some(Action::Gtk(action, target)),
                    submenu: false,
                    children: Vec::new(),
                });
            }
        }
        seen.remove(&(group, menu));
        Ok(out)
    }

    fn items(&self) -> BackendResult<Vec<Item>> {
        let mut budget = LIMIT * 4;
        if self.app_actions.is_some() {
            self.gtk_items(0, 0, &mut HashSet::new(), &mut budget)
        } else {
            let (_, (_, _, children)): (u32, Layout) = self
                .method(
                    &self.menu,
                    MENU,
                    "GetLayout",
                    &(
                        0i32,
                        12i32,
                        &[
                            "label",
                            "enabled",
                            "visible",
                            "toggle-state",
                            "children-display",
                        ][..],
                    ),
                )?
                .body()
                .deserialize()
                .map_err(error)?;
            dbus_items(children, &mut budget)
        }
    }
}

fn bus_call<B: serde::Serialize + zbus::zvariant::DynamicType>(
    conn: &Connection,
    method: &str,
    args: &B,
) -> zbus::Result<zbus::Message> {
    conn.call_method(
        Some(DBUS),
        "/org/freedesktop/DBus",
        Some(DBUS),
        method,
        args,
    )
}

fn owner_for(conn: &Connection, name: &str, pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let owner: String = bus_call(conn, "GetNameOwner", &(name,))
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    let actual: u32 = bus_call(conn, "GetConnectionUnixProcessID", &(owner.as_str(),))
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    (actual == pid).then_some(owner)
}

fn introspect(conn: &Connection, owner: &str, path: &str) -> Option<String> {
    conn.call_method(
        Some(owner),
        path,
        Some("org.freedesktop.DBus.Introspectable"),
        "Introspect",
        &(),
    )
    .ok()?
    .body()
    .deserialize()
    .ok()
}

fn qt_menu(conn: &Connection, owner: &str) -> Option<String> {
    let xml = introspect(conn, owner, "/MenuBar")?;
    let mut paths = xml.split("<node name=\"").skip(1).filter_map(|rest| {
        let (id, _) = rest.split_once('"')?;
        id.parse::<u32>().ok()?;
        let path = format!("/MenuBar/{id}");
        introspect(conn, owner, &path)
            .is_some_and(|xml| xml.contains(MENU))
            .then_some(path)
    });
    let path = paths.next()?;
    paths.next().is_none().then_some(path)
}

fn exported(bus: Option<&Bus>, window: &WindowInfo<AtspiRef>) -> Option<Export> {
    let conn = Builder::session()
        .ok()?
        .method_timeout(Duration::from_millis(500))
        .build()
        .ok()?;
    let pid = window.app.pid;
    let x11 = if session_kind() == SessionKind::X11 {
        x11::menu_properties(bus, window)
    } else {
        None
    };
    let global = if let Some((xid, props)) = &x11 {
        let advertised = props
            .get("_KDE_NET_WM_APPMENU_SERVICE_NAME")
            .zip(props.get("_KDE_NET_WM_APPMENU_OBJECT_PATH"));
        advertised
            .map(|(name, path)| (name.clone(), path.clone()))
            .or_else(|| {
                // Do not activate a registrar merely to read a menu.
                let _: String = bus_call(&conn, "GetNameOwner", &(REGISTRAR,))
                    .ok()?
                    .body()
                    .deserialize()
                    .ok()?;
                let (owner, path): (String, OwnedObjectPath) = conn
                    .call_method(
                        Some(REGISTRAR),
                        "/com/canonical/AppMenu/Registrar",
                        Some(REGISTRAR),
                        "GetMenuForWindow",
                        &(*xid,),
                    )
                    .ok()?
                    .body()
                    .deserialize()
                    .ok()?;
                Some((owner, path.to_string()))
            })
    } else {
        None
    };
    if let Some((owner, menu)) = global {
        if let Some(owner) = owner_for(&conn, &owner, pid) {
            return Some(Export {
                conn,
                owner,
                menu,
                app_actions: None,
                window_actions: None,
            });
        }
    }
    if let Some((_, props)) = &x11 {
        if let (Some(name), Some(path), Some(menu)) = (
            props.get("_GTK_UNIQUE_BUS_NAME"),
            props.get("_GTK_APPLICATION_OBJECT_PATH"),
            props
                .get("_GTK_MENUBAR_OBJECT_PATH")
                .or_else(|| props.get("_GTK_APP_MENU_OBJECT_PATH")),
        ) {
            if let Some(owner) = owner_for(&conn, name, pid) {
                return Some(Export {
                    conn,
                    owner,
                    menu: menu.clone(),
                    app_actions: Some(path.clone()),
                    window_actions: props.get("_GTK_WINDOW_OBJECT_PATH").cloned(),
                });
            }
        }
    }
    // A GTK application can publish its menubar even if its surface gives no
    // X11 metadata. Match the exported GApplication to this exact process.
    let names: Vec<String> = bus_call(&conn, "ListNames", &())
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    for name in names
        .iter()
        .filter(|s| !s.starts_with(':') && s.contains('.') && !s.starts_with("org.freedesktop."))
        .take(150)
    {
        let Some(owner) = owner_for(&conn, name, pid) else {
            continue;
        };
        let path = format!("/{}", name.replace('.', "/").replace('-', "_"));
        let menu = format!("{path}/menus/menubar");
        let found = introspect(&conn, &owner, &menu).is_some_and(|xml| xml.contains(GTK_MENUS));
        if found {
            return Some(Export {
                conn,
                owner,
                menu,
                app_actions: Some(path),
                window_actions: None,
            });
        }
    }
    // Native Wayland hides the compositor's window-to-menu address. Only
    // infer it if both a single top level and a single export are provable.
    if session_kind() == SessionKind::Wayland && wayland::sole_app_window(window) {
        let mut matching = names
            .iter()
            .filter(|s| s.starts_with(':'))
            .take(150)
            .filter_map(|name| {
                let owner = owner_for(&conn, name, pid)?;
                Some((qt_menu(&conn, &owner)?, owner))
            });
        if let Some((menu, owner)) = matching.next() {
            if matching.next().is_none() {
                return Some(Export {
                    conn,
                    owner,
                    menu,
                    app_actions: None,
                    window_actions: None,
                });
            }
        }
    }
    None
}

fn choose<'a>(
    mut level: &'a mut [Item],
    path: &[String],
    actual: &mut Vec<String>,
) -> BackendResult<&'a mut Item> {
    let Some((head, tail)) = path.split_first() else {
        return Err(error("path is empty"));
    };
    let candidates: Vec<_> = level.iter().map(|item| item.label.as_str()).collect();
    let index = crate::engine::menu::match_menu_label(&candidates, head)
        .map_err(|why| error(format!("{head:?}: {why}; items: {candidates:?}")))?;
    let item = &mut level[index];
    if !item.enabled {
        return Err(error(format!("menu item {head:?} is disabled")));
    }
    actual.push(item.label.clone());
    if tail.is_empty() {
        return Ok(item);
    }
    level = &mut item.children;
    choose(level, tail, actual)
}

fn rows(items: &[Item], path: &mut Vec<String>, deep: bool, out: &mut Vec<MenuCommand>) {
    let root = !deep;
    for item in items {
        if !root && out.len() >= LIMIT {
            break;
        }
        path.push(item.label.clone());
        out.push(MenuCommand {
            path: path.clone(),
            enabled: item.enabled,
            checked: item.checked,
            submenu: item.submenu,
        });
        if deep && item.enabled {
            rows(&item.children, path, true, out);
        }
        path.pop();
    }
}

pub(super) fn access(
    bus: Option<&Bus>,
    window: &WindowInfo<AtspiRef>,
    path: &[String],
    invoke: bool,
) -> BackendResult<Option<Vec<MenuCommand>>> {
    let Some(export) = exported(bus, window) else {
        return Ok(None);
    };
    let mut items = export.items()?;
    let mut prefix = Vec::new();
    if invoke {
        let item = choose(&mut items, path, &mut prefix)?;
        let action = item
            .action
            .take()
            .filter(|_| !item.submenu)
            .ok_or_else(|| error("the selected item is a submenu, not a command"))?;
        export.invoke(action)?;
        return Ok(Some(Vec::new()));
    }
    let items = if path.is_empty() {
        &items
    } else {
        &choose(&mut items, path, &mut prefix)?.children
    };
    let mut out = Vec::new();
    rows(items, &mut prefix, !path.is_empty(), &mut out);
    Ok(Some(out))
}
