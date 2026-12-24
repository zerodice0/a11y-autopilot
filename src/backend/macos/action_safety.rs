use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use core_foundation::base::CFType;

use super::ax::{backend_error, frame_from_attributes, text, AxElement};
use crate::backend::{BackendError, BackendResult, Rect};

fn role(el: &AxElement) -> Option<String> {
    text(&el.attribute("AXRole").ok().flatten())
}

fn parent(el: &AxElement) -> Option<AxElement> {
    el.element_attribute("AXParent").ok().flatten()
}

fn chain_to(start: &AxElement, end: &AxElement) -> bool {
    let mut current = Some(start.clone());
    for _ in 0..64 {
        let Some(node) = current else { return false };
        if &node == end {
            return true;
        }
        if node.pid() != end.pid() {
            return false;
        }
        current = parent(&node);
    }
    false
}

fn has_sheet_child(children: &[AxElement]) -> bool {
    let is_sheet = |child: &AxElement| role(child).as_deref() == Some("AXSheet");
    // macOS normally puts the attached sheet last. Check it before launching
    // concurrent reads for apps which expose the sheet among their children.
    let Some((last, rest)) = children.split_last() else {
        return false;
    };
    if is_sheet(last) {
        return true;
    }
    let workers = (rest.len() / 8).min(6);
    if workers < 2 {
        return rest.iter().rev().any(is_sheet);
    }
    let next = AtomicUsize::new(0);
    let found = AtomicBool::new(false);
    let read = || {
        while !found.load(Ordering::Relaxed) {
            let offset = next.fetch_add(1, Ordering::Relaxed);
            if offset >= rest.len() {
                break;
            }
            let child = &rest[rest.len() - 1 - offset];
            if is_sheet(child) {
                found.store(true, Ordering::Relaxed);
                break;
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..workers {
            scope.spawn(read);
        }
        read();
    });
    found.into_inner()
}

pub(super) fn attributes(el: &AxElement) -> BackendResult<Vec<Option<CFType>>> {
    el.attributes(&[
        "AXRole",
        "AXSubrole",
        "AXEnabled",
        "AXWindow",
        "AXParent",
        "AXPosition",
        "AXSize",
    ])
    .map_err(|e| backend_error(e, "checking action availability"))
}

pub(super) fn preflight(el: &AxElement, action: &str, available: &[String]) -> BackendResult<()> {
    if matches!(action, "AXScrollToVisible" | "AXRaise" | "AXCancel") {
        return Ok(());
    }
    let attrs = attributes(el)?;
    let role = super::verified_nonsecure_role(el, &attrs[0], &attrs[1])?;
    preflight_prepared(el, action, available, &attrs, &role)
}

pub(super) fn preflight_prepared(
    el: &AxElement,
    action: &str,
    available: &[String],
    attrs: &[Option<CFType>],
    role_name: &str,
) -> BackendResult<()> {
    if action == "AXPress" && super::flag(&attrs[2]) == Some(false) {
        return Err(BackendError::failed(
            "the element is disabled; nothing was pressed",
        ));
    }
    if matches!(role_name, "AXMenuItem" | "AXMenuBarItem") {
        return Ok(());
    }
    let Some(pid) = el.pid() else {
        return Err(BackendError::failed("the element has no owning process"));
    };
    if super::background::is_chromium(pid) {
        return Ok(());
    }
    let window = if let Some(window) = attrs[3].as_ref().and_then(AxElement::from_cf) {
        window
    } else {
        let Some(window) = el
            .element_attribute("AXWindow")
            .map_err(|e| backend_error(e, "checking the action's window"))?
        else {
            return Ok(());
        };
        window
    };
    let point = frame_from_attributes(&attrs[5..])
        .map(|(x, y, w, h)| Rect::new(x, y, w, h))
        .filter(Rect::is_usable)
        .map(|frame| frame.center());
    let mut next = (el != &window)
        .then(|| {
            attrs[4]
                .as_ref()
                .and_then(AxElement::from_cf)
                .or_else(|| parent(el))
        })
        .flatten();
    let mut sheet_or_popover = matches!(role_name, "AXSheet" | "AXPopover");
    let mut web = role_name == "AXWebArea";
    let mut clipped = false;
    for _ in 0..64 {
        let Some(node) = next else { break };
        let at_window = node == window;
        let values = node
            .attributes(&["AXRole", "AXParent", "AXPosition", "AXSize"])
            .ok();
        if !at_window {
            match values
                .as_ref()
                .and_then(|v| text(&v[0]))
                .or_else(|| role(&node))
                .as_deref()
            {
                Some("AXSheet" | "AXPopover") => {
                    sheet_or_popover = true;
                    break;
                }
                Some("AXWebArea") => web = true,
                _ => {}
            }
        }
        clipped |= point.is_some_and(|(x, y)| {
            let frame = values
                .as_ref()
                .and_then(|v| frame_from_attributes(&v[2..]))
                .or_else(|| node.frame().ok().flatten());
            frame
                .map(|(x, y, w, h)| Rect::new(x, y, w, h))
                .filter(Rect::is_usable)
                .is_some_and(|bounds| !bounds.contains(x, y))
        });
        if at_window {
            break;
        }
        next = values
            .as_ref()
            .and_then(|v| v[1].as_ref())
            .and_then(AxElement::from_cf)
            .or_else(|| parent(&node));
    }
    let title_button = matches!(
        text(&attrs[1]).as_deref(),
        Some("AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton")
    );
    if !sheet_or_popover && !title_button && el != &window {
        let sheet = window
            .element_list("AXSheets", 1)
            .ok()
            .is_some_and(|(_, total)| total > 0)
            || window
                .element_attribute("AXAttachedSheet")
                .ok()
                .flatten()
                .is_some()
            || window
                .element_list("AXChildren", 128)
                .ok()
                .is_some_and(|(children, _)| has_sheet_child(&children));
        if sheet {
            return Err(BackendError::failed(
                "a sheet covers this control; operate the sheet first",
            ));
        }
    }
    if action == "AXPress"
        && available.iter().any(|name| name == "AXScrollToVisible")
        && is_catalyst(pid)
    {
        let _ = el.perform("AXScrollToVisible");
        return Ok(());
    }
    if web || sheet_or_popover || title_button || clipped {
        return Ok(()); // Off-screen semantic controls do not need a pointer target.
    }
    let Some((x, y)) = point else { return Ok(()) };
    let app = AxElement::application(pid);
    let Some(hit) = app.element_at(x, y).ok().flatten() else {
        return Ok(());
    };
    if hit == *el {
        return Ok(());
    }
    let hit_window = hit.element_attribute("AXWindow").ok().flatten();
    if !hit_window
        .as_ref()
        .is_some_and(|w| super::same_window(&window, w))
        || chain_to(&hit, el)
        || chain_to(el, &hit)
    {
        return Ok(());
    }
    let label = text(&hit.attribute("AXTitle").ok().flatten())
        .or_else(|| role(&hit))
        .unwrap_or_else(|| "another control".into());
    Err(BackendError::failed(format!(
        "{label} covers this control at its center; observe again before acting"
    )))
}

fn is_catalyst(pid: u32) -> bool {
    use std::io::Read;
    let Some(path) = super::apps::executable_path(pid) else {
        return false;
    };
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    // Load commands live near the executable header; do not read the code.
    const UIKIT: &[u8] = b"/System/iOSSupport/System/Library/Frameworks/UIKit";
    let mut header = Vec::new();
    file.take(128 * 1024).read_to_end(&mut header).is_ok()
        && header.windows(UIKIT.len()).any(|bytes| bytes == UIKIT)
}
