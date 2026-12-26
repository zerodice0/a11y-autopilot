//! Tab and element identities that can survive a browser plan's first run.

use std::sync::Mutex;

use serde_json::{json, Map, Value};

use super::ax::{parse_ref, RefTable, Snapshot};
use super::policy;
use super::protocol::TabInfo;
use crate::engine::ToolError;
use crate::plans::name_elements;

/// Chrome supplies canonical URLs. Keep the scheme, authority and path exactly
/// as reported, but never persist query, fragment or URL credentials.
fn page_key(url: &str) -> Option<&str> {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let page = &url[..end];
    let (scheme, rest) = page.split_once("://")?;
    let authority = rest.split('/').next()?;
    (matches!(scheme, "http" | "https") && !authority.is_empty() && !authority.contains('@'))
        .then_some(page)
}

/// A replay must name one open page, not merely a tab with a similar title.
pub(super) fn resolve_page<'a>(tabs: &'a [TabInfo], page: &str) -> Result<&'a TabInfo, ToolError> {
    if page_key(page) != Some(page) {
        return Err(ToolError::new("plan_storage", "the saved plan has no valid page URL"));
    }
    if let Some(reason) = policy::forbidden_reason(page) {
        return Err(ToolError::new("forbidden_tab", format!("page {page:?}: {reason}")));
    }
    let matching: Vec<_> = tabs.iter().filter(|t| page_key(&t.url) == Some(page)).collect();
    match matching.as_slice() {
        [one] => Ok(one),
        [] => {
            let open = candidates(tabs.iter().filter(|t| policy::forbidden_reason(&t.url).is_none()));
            Err(ToolError::new("no_tab", format!("no tab matches saved page {page:?}; open page candidates: {open}; nothing was done")))
        }
        many => {
            let open = candidates(many.iter().copied());
            Err(ToolError::new("ambiguous_tab", format!("saved page {page:?} matches {} tabs: {open}; leave exactly one open and try again; nothing was done", many.len())))
        }
    }
}

fn candidates<'a>(tabs: impl Iterator<Item = &'a TabInfo>) -> String {
    let mut candidates: Vec<_> = tabs.filter_map(|t| {
        Some(format!("{} ({})", t.tab, page_key(&t.url)?))
    }).take(9).collect();
    if candidates.is_empty() {
        return "none".into();
    }
    if candidates.len() == 9 {
        candidates[8] = "…".into();
    }
    candidates.join(", ")
}

pub(super) fn portable(
    args: &Value,
    tab: &TabInfo,
    refs: &Mutex<RefTable>,
    read_snapshot: impl FnOnce() -> Result<Snapshot, String>,
) -> Result<Map<String, Value>, String> {
    let page = page_key(&tab.url).ok_or("only HTTP(S) pages without URL credentials can be saved")?;
    let mut plan: Map<String, Value> = ["items", "vars", "settleMs", "stopOnMismatch"]
        .into_iter()
        .filter_map(|key| args.get(key).map(|value| (key.to_owned(), value.clone())))
        .collect();
    let mut read_snapshot = Some(read_snapshot);
    let mut snapshot = None;
    name_elements(plan.get_mut("items").expect("parsed items"), &mut |reference| {
        let entry = parse_ref(reference)
            .and_then(|id| refs.lock().unwrap().get(id).cloned())
            .filter(|e| e.tab == tab.tab)
            .ok_or_else(|| format!("{reference} does not name an element in this tab"))?;
        let identity_error = || format!("{reference} has no unique role and name; use a unique CSS selector");
        let name = entry.name.as_deref().filter(|name| !name.trim().is_empty())
            .ok_or_else(identity_error)?;
        let snapshot = match &snapshot {
            Some(snapshot) => snapshot,
            None => {
                let read = read_snapshot.take().expect("snapshot is read once")()?;
                if read.cut {
                    return Err("the accessibility tree was truncated; use CSS selectors instead of refs".into());
                }
                if page_key(&read.url) != Some(page) {
                    return Err("the tab changed pages while reading its elements".into());
                }
                snapshot.insert(read)
            }
        };
        let matches = snapshot.find(Some(&entry.role), Some(name));
        if let [i] = matches.as_slice() {
            if snapshot.nodes[*i].backend == Some(entry.backend) {
                return Ok((entry.role.clone(), name.to_owned()));
            }
        }
        Err(identity_error())
    })?;
    plan.insert("tab".into(), json!(page));
    Ok(plan)
}
