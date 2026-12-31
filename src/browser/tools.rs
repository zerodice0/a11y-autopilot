//! MCP tools of the browser relay: `browser_tabs`, `browser_observe`,
//! `browser_run` and `browser_screenshot`.
//!
//! Each call opens its own connection to the relay host, so that two calls (or
//! two MCP servers) never share a conversation, and closing the connection is
//! what gives a tab back.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::ax::{render, render_diff, render_matches, Observed, RefTable, Rendered, Snapshot};
use super::client::{Client, Conn, Relay, RelayError, RelayEvent, INSTALL_HINT};
use super::plan::{parse_run_args, RunArgs, parse_tab, RunTab, TabRef, MAX_WAIT_MS};
use super::policy;
use super::protocol::{code, TabInfo};
use super::run::{self, RunConfig};
use super::saved;
use crate::cancel::CancelToken;
use crate::engine::ToolError;
use crate::plans::{self, Kind, Store};
use crate::policy::Policy;
use crate::tools::{Content, ToolOutput};

mod screenshot;

/// Nodes `browser_observe` prints at most.
const OBSERVE_MAX_NODES: usize = 800;
/// Nodes a search for a text lists at most: a few dozen table rows.
const QUERY_MAX_NODES: usize = 300;
/// Nodes the extension reads for `browser_observe`; what it prints is a
/// trimmed view of these.
const OBSERVE_READ_NODES: usize = 10_000;
/// Size at which a page listed along with another answer is shortened. The whole
/// 800 nodes of a long table would cost more than the read they save.
const PAGE_MAX_BYTES: usize = 16 * 1024;
/// Size at which the changes listed after a run are shortened.
const CHANGES_MAX_BYTES: usize = 8 * 1024;
/// How long a call waits for another run to give a tab back.
const LOCK_WAIT: Duration = Duration::from_secs(10);
const SHORT_CALL: Duration = Duration::from_secs(15);
/// How long a page may take to load before the plan starts anyway.
const LOAD_WAIT: Duration = Duration::from_secs(15);

/// Added to the instructions the server gives its clients.
pub const INSTRUCTIONS: &str = "Tabs of the user's own Chrome are reached through the a11y-autopilot Chrome extension: \
browser_tabs lists them, browser_observe reads a tab's accessibility tree with [ref=bN] handles, and browser_run runs a whole plan \
(click, fill, type, key, select, setFiles, wait) in one call. `url` alone opens a tab behind the user's. For several pages in turn, \
pass the returned `tab` with the next `url` and use `close: true` when done. Only tool-opened tabs can be navigated this way or closed. \
browser_screenshot returns a picture of a tab, for what the tree does not say (charts, images, layout). \
Fast path: browser_tabs {\"query\":\"part of the title\"} returns the tab id and, when one tab matches, its page with refs; then act in one call and read \
what changed on the page in its result, with no browser_observe in between (in a long table or list, browser_observe {\"tab\":123,\"query\":\"part of the text\"} finds the row with its refs): \
browser_run {\"tab\":123,\"items\":[{\"id\":\"a\",\"steps\":[{\"op\":\"fill\",\"target\":{\"ref\":\"b11\"},\"value\":\"text\"},\
{\"op\":\"select\",\"target\":{\"ref\":\"b17\"},\"label\":\"Option\"},{\"op\":\"click\",\"target\":{\"ref\":\"b24\"}}]}]}. They send input events to the page itself, not to the operating system, \
and they refuse the web apps of password managers.";

fn target_schema() -> Value {
    json!({
        "type": "object",
        "description": "Element to act on: {ref: \"b12\"} (a reference from browser_observe), {role, name} (exact accessible name; a query that matches several elements is an error) or {selector} (a CSS selector that matches exactly one element).",
        "properties": {
            "ref": { "type": "string", "description": "Reference such as b12." },
            "role": { "type": "string", "description": "Role as browser_observe prints it: button, link, textbox, spinbutton, checkbox, radio, combobox, heading, statictext, ... (textfield, pushbutton and password are accepted too)." },
            "name": { "type": "string", "description": "Accessible name, compared with white space collapsed." },
            "selector": { "type": "string", "description": "CSS selector, e.g. input[type=file]." }
        }
    })
}

fn expect_schema() -> Value {
    json!({
        "type": "object",
        "description": "Condition polled until it holds or settleMs passes. Give exactly one of equals, pattern, contains, state. Text is the value of a field and the name of anything else (a heading, a button, a text).",
        "properties": {
            "target": target_schema(),
            "equals": { "type": ["string", "number", "boolean"], "description": "The element's text must equal this exactly (alias: value)." },
            "pattern": { "type": "string", "description": "Regular expression the element's text must match (unanchored)." },
            "contains": { "type": "string", "description": "The element's text must contain this (alias: text)." },
            "state": {
                "type": "string",
                "enum": ["checked", "unchecked", "mixed", "selected", "unselected", "pressed", "unpressed", "expanded", "collapsed", "enabled", "disabled", "focused", "unfocused", "exists", "gone"]
            }
        },
        "required": ["target"]
    })
}

fn step_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "op": {
                "type": "string",
                "enum": ["activate", "click", "fill", "type", "key", "select", "setFiles", "wait"],
                "description": "activate: bring the tab to the front; click; fill: replace the text of an input, textarea or number field; type: insert text at the end of the target (or into the focused element); key: press a key; select: choose an option of a <select>; setFiles: give files to a file input or to a button that opens a file chooser; wait: pause (ms) or wait for a condition (until)."
            },
            "target": target_schema(),
            "value": { "type": ["string", "number"], "description": "fill: the new text (a number is written as text). select: the option's value, or failing that its label." },
            "label": { "type": "string", "description": "select: the option's visible label." },
            "index": { "type": "integer", "minimum": 0, "description": "select: position of the option, from 0." },
            "text": { "type": "string", "description": "type: the text to insert." },
            "key": { "type": "string", "description": "key: a single character or Enter, Tab, Escape, Backspace, Delete, Space, ArrowUp/Down/Left/Right, Home, End, PageUp, PageDown, Insert, F1-F12, with optional Control+, Shift+, Alt+ or Meta+ in front (Control+a)." },
            "files": { "type": ["string", "array"], "items": { "type": "string" }, "description": "setFiles: absolute paths, or paths starting with ~/." },
            "ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "wait: pause in milliseconds." },
            "until": expect_schema(),
            "timeoutMs": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "wait with until: longest wait (default settleMs)." }
        },
        "required": ["op"]
    })
}

/// The tools of the browser relay, for `tools/list`.
pub fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "browser_tabs",
            "title": "List browser tabs",
            "description": "List the open tabs of the user's Chrome as {tab, title, url, active, window}, through the a11y-autopilot Chrome extension. Tool-opened tabs have openedBy: \"this session\" or \"another session\"; leave tabs of another session alone unless they are yours. Use a tab id as `tab` in browser_observe and browser_run. `query` keeps the tabs whose title or URL contains it (case-insensitive). When it leaves exactly one tab, that tab's tree with refs follows the JSON, as browser_observe prints it (long lists shortened further), so do not call browser_observe after it; Chrome shows its \"debugging this browser\" bar while the tab is read. Tabs of password manager web apps are never listed. Fails with browser_unavailable, and says how to set the relay up, when no extension is connected.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Part of a title or URL." }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "browser_observe",
            "title": "Observe a browser tab",
            "description": "Return a tab's accessibility tree as text, one node per line: `- role \"name\" [ref=bN]: \"value\" (checked) (pressed) (expanded) (selected) (disabled) (focused) (level 2)`. A ref stays the same while the node keeps its role and name. Structural wrappers and text that only repeats a parent's name are left out. diff=true returns only lines added (+), removed (-) or changed (~) since this tab was last read, by browser_observe, by browser_tabs or after a browser_run. At most 800 nodes are listed: on a bigger page, long lists show only their first children and say how many are not shown. query=\"text\" searches the whole page instead and lists only the nodes whose name or value contains the text (case-insensitive), each with the table row, list item or dialog it is in, so the buttons next to it have refs too. Values of password fields are never returned. Chrome shows its \"debugging this browser\" bar while the tab is read. Content of iframes is not included.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": { "type": ["integer", "string"], "description": "Tab id from browser_tabs, or part of the tab's title or URL (it must match exactly one tab)." },
                    "maxDepth": { "type": "integer", "minimum": 0, "description": "Deepest level to list (the page root is level 0). Not used by diff and query." },
                    "query": { "type": "string", "description": "Only list the parts of the page that contain this text, e.g. an order number in a long table. Not together with diff." },
                    "diff": { "type": "boolean", "description": "Only report changes since this tab was last read." }
                },
                "required": ["tab"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "browser_run",
            "title": "Run a plan in a browser tab",
            "description": concat!(
                "Run a whole plan in a tab of the user's Chrome, without a model round trip per step. `tab` is an id from browser_tabs ",
                "or part of its title or URL (must match exactly one tab). `items` is a list of {id, steps, expect}. Steps run in order; ",
                "an item's `expect` is polled until it holds or settleMs passes. Ops: activate, click, fill, type, key, select, setFiles ",
                "(a file input, or a button that opens a file chooser; ~ is expanded), wait. ",
                "`url` alone opens a new tab behind the user's; `openTabs` lists earlier tabs from this session if still open. ",
                "For several pages in turn, reuse the returned `tab` with the next `url` and use `close: true` when done. ",
                "Only tabs opened by the tool can be navigated by address or closed. Leave tabs of another session alone unless they are yours. ",
                "`items` may be empty. `close: true` closes only after success and reports `closed`; if closing fails, `notClosed` gives the reason. ",
                "Input goes to the page through Chrome's debugger, not the operating system. The user pressing Cancel on Chrome's debugging bar stops the run. ",
                "Before every action the target's role and name are checked; a mismatch fails the item as stale_ref and nothing is sent. ",
                "Password fields are never read or written. Returns {tab, done, total, failures:[{id, step, op, reason, expected, actual, detail}], ms}; ",
                "only items that did not pass are listed. After the JSON come page changes with refs, or the full tree for a new page or a call with `url`. ",
                "The page is read before closing and after at most 1 s of settling: for slower changes end the plan with a wait until or an expect. ",
                "`stopped` appears when the run was halted: cancelled, user_abort, tab_closed, debugger_detached, extension_disconnected, forbidden_tab. ",
                "Failure reasons: stale_ref, not_found, ambiguous, unknown_ref, wrong_tab, disabled, secure_field, not_visible, obscured, action_unsupported, ",
                "option_not_found, file_not_found, chooser_timeout, invalid_selector, expect_mismatch, wait_timeout, app_busy, backend_error. Content of iframes is not reachable."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": { "type": ["integer", "string"], "description": "Tab id from browser_tabs, or part of the tab's title or URL (it must match exactly one tab)." },
                    "url": { "type": "string", "description": "HTTP(S) address to open. Pass tab to reuse a tool-opened tab; otherwise opens a new background tab. Taken literally, without ${name}. Not together with saveAs or plan." },
                    "close": { "type": "boolean", "description": "Close the tool-opened tab after success (default false). With tab and empty items, just close it. Not together with saveAs or plan." },
                    "items": {
                        "type": "array",
                        "description": "Independent units of work; each reports pass or fail on its own.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": ["string", "integer"], "description": "Echoed in failures (default: the item's index)." },
                                "steps": { "type": "array", "items": step_schema() },
                                "expect": expect_schema()
                            }
                        }
                    },
                    "settleMs": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "How long an expect may take to become true (default 1000)." },
                    "stopOnMismatch": { "type": "boolean", "description": "Stop at the first item that fails instead of continuing (default false)." },
                    "vars": { "type": "object", "description": "Values for ${name} templates." },
                    "saveAs": { "type": "string", "description": "Save a successful plan by name, or report notSaved." },
                    "plan": { "type": "string", "description": "Run a saved plan on its unique open page, without tab, url, items or close." }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true }
        }),
        json!({
            "name": "browser_screenshot",
            "title": "Take a picture of a browser tab",
            "description": "Return a PNG of a tab of the user's Chrome, also when the tab is behind others: what its window shows, one element (`target`, scrolled into view) or the whole page (`fullPage`). Prefer browser_observe for text and controls; use this for charts, images and layout. The tab does not come to the front and the user's focus stays where it is. fullPage, and a target larger than the window, lay the page out at that size for a moment, and the page gets a resize event. The picture is shrunk to maxWidth x maxHeight. saveTo also writes it to a new file. A tab in a minimized window cannot be drawn (window_minimized).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": { "type": ["integer", "string"], "description": "Tab id from browser_tabs, or part of the tab's title or URL (it must match exactly one tab)." },
                    "target": target_schema(),
                    "fullPage": { "type": "boolean", "description": "The whole page instead of the part in the window. Not together with target." },
                    "maxWidth": { "type": "integer", "minimum": 1, "maximum": screenshot::MAX_WIDTH, "description": "Default 1280." },
                    "maxHeight": { "type": "integer", "minimum": 1, "maximum": screenshot::MAX_HEIGHT, "description": "Default 896, or 2000 with fullPage." },
                    "saveTo": { "type": "string", "description": "Absolute path to a new .png file." },
                    "image": { "type": "boolean", "description": "false: only write the file (default true)." }
                },
                "required": ["tab"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false }
        }),
    ]
}

fn json_output(value: Value, is_error: bool) -> ToolOutput {
    ToolOutput {
        content: vec![Content::Text(value.to_string())],
        structured: Some(value),
        is_error,
    }
}

fn text_output(text: String) -> ToolOutput {
    ToolOutput {
        content: vec![Content::Text(text)],
        structured: None,
        is_error: false,
    }
}

/// Error codes of the host and the extension that are tool error codes as they are.
const PASS_THROUGH: &[&str] = &[
    "tab_busy",
    "restricted_tab",
    "debugger_busy",
    "no_such_tab",
    "attach_failed",
    "extension_disconnected",
    "extension_not_ready",
    "extension_outdated",
    "request_too_large",
    "debugger_detached",
    "not_attached",
    "stale_node",
    "stale_ref",
    "not_visible",
    "window_minimized",
    "capture_failed",
    "not_own_tab",
    "unsaved_changes",
    "unload_check_failed",
    "navigation_failed",
    "navigation_timeout",
    "close_timeout",
];

/// Adds what the page looks like to an answer, as a text of its own after the
/// JSON. The structured result goes: a client that prefers it would not show the
/// page, and one that shows both would show the page twice if it were in there.
fn with_page(mut out: ToolOutput, page: String) -> ToolOutput {
    out.structured = None;
    out.content.push(Content::Text(page));
    out
}

/// The text of an observation, headed by the tab it is of. `limit` is the node
/// limit it was rendered with.
fn page_text(tab: &TabInfo, snapshot: &Snapshot, rendered: &Rendered, limit: usize, note: &str) -> String {
    let title = if snapshot.title.is_empty() { &tab.title } else { &snapshot.title };
    let url = if snapshot.url.is_empty() { &tab.url } else { &snapshot.url };
    let mut out = format!("tab {} {title:?} · url {url} · {} nodes{note}\n", tab.tab, rendered.shown);
    for line in &rendered.lines {
        for _ in 0..line.depth {
            out.push_str("  ");
        }
        out.push_str(&line.text);
        out.push('\n');
    }
    let more = if limit < OBSERVE_MAX_NODES {
        "call browser_observe with query to find a text in it, or without for a longer listing"
    } else {
        "pass query to find a text in it, or a smaller maxDepth for the outline"
    };
    if let Some(fan_out) = rendered.fan_out {
        out.push_str(&format!(
            "… the page has more than {limit} nodes: no node lists more than {fan_out} children (see \"more children not shown\"); \
{more}, or target elements by role and name\n"
        ));
    }
    if rendered.truncated {
        out.push_str(&format!(
            "… truncated at {limit} nodes: the rest of the page is not listed; {more}\n"
        ));
    }
    if snapshot.cut {
        out.push_str(
            "… the page has more nodes than the relay reads; what is listed is the beginning of the page\n",
        );
    }
    out
}

fn tool_error(e: RelayError) -> ToolError {
    match e {
        RelayError::Unavailable(m) => ToolError::new("browser_unavailable", m),
        RelayError::Disconnected(m) => {
            ToolError::new("extension_disconnected", format!("{m}. {INSTALL_HINT}"))
        }
        RelayError::Timeout(m) => ToolError::new("relay_timeout", m),
        RelayError::Cancelled => ToolError::new("cancelled", "the request was cancelled"),
        RelayError::Protocol(m) => ToolError::new("relay_error", m),
        // A host or an extension from before the method existed. Reloading the extension
        // makes Chrome start the installed host as well.
        RelayError::Remote(r)
            if r.code == "unknown_method" || (r.code == code::BAD_REQUEST && r.message.starts_with("unknown method")) =>
        {
            outdated_extension()
        }
        RelayError::Remote(r) => match PASS_THROUGH.iter().find(|c| **c == r.code) {
            Some(code) => ToolError::new(code, r.message),
            None => ToolError::new("relay_error", format!("{}: {}", r.code, r.message)),
        },
    }
}

fn outdated_extension() -> ToolError {
    ToolError::new(
        "extension_outdated",
        "the extension Chrome runs is older than this a11y-autopilot and cannot do this; nothing was done. \
Update the extension's directory, reload the extension at chrome://extensions and call again",
    )
}

fn list_tabs(conn: &mut Conn) -> Result<Vec<TabInfo>, ToolError> {
    tabs_with_ownership(conn).map(|(tabs, _)| tabs)
}

fn tabs_with_ownership(conn: &mut Conn) -> Result<(Vec<TabInfo>, bool), ToolError> {
    let answer = conn
        .call("tabs", json!({}), SHORT_CALL)
        .map_err(tool_error)?;
    let tabs: Vec<_> = answer
        .get("tabs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(TabInfo::from_json).collect())
        .unwrap_or_default();
    let supported = answer["ownership"] == true || tabs.iter().any(|t| t.own.is_some());
    Ok((tabs, supported))
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Finds the tab a call names. A tab of a forbidden web app is never a
/// candidate, and naming one is an error of its own.
pub fn resolve_tab<'a>(tabs: &'a [TabInfo], spec: &TabRef) -> Result<&'a TabInfo, ToolError> {
    let forbidden = |t: &TabInfo| policy::forbidden_reason(&t.url);
    let refuse = |t: &TabInfo, reason: &str| {
        ToolError::new("forbidden_tab", format!("tab {}: {reason}", t.describe()))
    };
    let by_id = |id: i64| tabs.iter().find(|t| t.tab == id);
    if let TabRef::Id(id) = spec {
        return match by_id(*id) {
            Some(t) => match forbidden(t) {
                Some(reason) => Err(refuse(t, reason)),
                None => Ok(t),
            },
            None => Err(ToolError::new(
                "no_tab",
                format!("there is no tab with id {id}; browser_tabs lists the open tabs"),
            )),
        };
    }
    let TabRef::Text(text) = spec else {
        unreachable!("handled above")
    };
    // A string that is a tab id names that tab.
    if let Some(t) = text.trim().parse::<i64>().ok().and_then(by_id) {
        return match forbidden(t) {
            Some(reason) => Err(refuse(t, reason)),
            None => Ok(t),
        };
    }
    let matching: Vec<&TabInfo> = tabs
        .iter()
        .filter(|t| contains_ci(&t.title, text) || contains_ci(&t.url, text))
        .collect();
    let (hidden, visible): (Vec<&TabInfo>, Vec<&TabInfo>) =
        matching.into_iter().partition(|t| forbidden(t).is_some());
    match visible.as_slice() {
        [one] => Ok(one),
        [] => match hidden.first() {
            Some(t) => Err(refuse(t, forbidden(t).unwrap_or_default())),
            None => Err(ToolError::new(
                "no_tab",
                format!(
                    "no tab's title or URL contains '{text}'; browser_tabs lists the open tabs"
                ),
            )),
        },
        many => {
            let shown: Vec<String> = many.iter().take(8).map(|t| t.describe()).collect();
            let more = many.len().saturating_sub(shown.len());
            Err(ToolError::new(
                "ambiguous_tab",
                format!(
                    "'{text}' matches {} tabs: {}{}; nothing was done, call again with the id of one of them",
                    many.len(),
                    shown.join(", "),
                    if more > 0 { format!(" and {more} more") } else { String::new() }
                ),
            ))
        }
    }
}

/// The tab a call names, if Chrome lets an extension work on it.
fn operable_tab<'a>(tabs: &'a [TabInfo], spec: &TabRef) -> Result<&'a TabInfo, ToolError> {
    allowed_tab(resolve_tab(tabs, spec)?)
}

fn allowed_tab(tab: &TabInfo) -> Result<&TabInfo, ToolError> {
    match policy::restricted_reason(&tab.url) {
        Some(reason) => Err(ToolError::new(
            "restricted_tab",
            format!("tab {}: {reason}", tab.describe()),
        )),
        None => Ok(tab),
    }
}

fn require_own(tab: &TabInfo) -> Result<(), ToolError> {
    match tab.own {
        Some(true) => Ok(()),
        Some(false) => Err(ToolError::new(
            "not_own_tab",
            format!("tab {} was not opened by this extension; nothing was done", tab.tab),
        )),
        None => Err(outdated_extension()),
    }
}

fn owned_tab<'a>(tabs: &'a [TabInfo], spec: &TabRef) -> Result<&'a TabInfo, ToolError> {
    // Numeric targets can be checked without inspecting or exposing the page URL.
    let id = match spec {
        TabRef::Id(id) => Some(*id),
        TabRef::Text(text) => text.trim().parse().ok(),
    };
    let tab = match id.and_then(|id| tabs.iter().find(|tab| tab.tab == id)) {
        Some(tab) => tab,
        None => resolve_tab(tabs, spec)?,
    };
    require_own(tab)?;
    if let Some(reason) = policy::forbidden_reason(&tab.url) {
        return Err(ToolError::new("forbidden_tab", format!("tab {}: {reason}", tab.describe())));
    }
    allowed_tab(tab)
}

fn lock_tab(conn: &mut Conn, tab: i64, lock_wait: Duration) -> Result<(), ToolError> {
    conn.call(
        "lock",
        json!({ "tab": tab, "timeoutMs": lock_wait.as_millis() as u64 }),
        lock_wait + SHORT_CALL,
    )
    .map_err(tool_error)?;
    Ok(())
}

/// Takes the tab's lease and puts the debugger on the tab.
fn open_tab(
    conn: &mut Conn,
    tab: &TabInfo,
    lock_wait: Duration,
    page: Option<&str>,
) -> Result<(), ToolError> {
    lock_tab(conn, tab.tab, lock_wait)?;
    if let Some(page) = page {
        // A previous run may have held the lease while tabs changed.
        let tabs = list_tabs(conn)?;
        let current = allowed_tab(saved::resolve_page(&tabs, page)?)?;
        if current.tab != tab.tab {
            return Err(ToolError::new(
                "no_tab",
                format!("tab {} no longer matches saved page {page:?}; tab {} now matches; nothing was done", tab.tab, current.tab),
            ));
        }
    }
    conn.call("attach", json!({ "tab": tab.tab }), SHORT_CALL)
        .map_err(tool_error)?;
    Ok(())
}

/// Opens a checked address behind the user's, or in a tab with a lease.
fn open_address(conn: &mut Conn, tab: Option<i64>, url: &str, deadline: Instant) -> Result<Value, ToolError> {
    let mut url = url.to_string();
    // The extension opens exactly the URL that was checked here. It answers any other
    // spelling with the URL Chrome makes of it, which is checked in turn.
    for _ in 0..2 {
        policy::check_new_page(&url)?;
        let (method, params, timeout) = match tab {
            Some(tab) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                ("navigate", json!({ "tab": tab, "url": url, "timeoutMs": wait.as_millis() }), wait + SHORT_CALL)
            }
            None => ("open", json!({ "url": url }), SHORT_CALL),
        };
        match conn.call(method, params, timeout) {
            Ok(answer) => return Ok(answer),
            Err(RelayError::Remote(e)) if e.code == "not_canonical" => {
                let exact = e.detail.as_ref().and_then(|d| d["url"].as_str());
                url = exact.unwrap_or_default().to_string();
            }
            Err(RelayError::Remote(e)) if e.code == "invalid_url" => {
                return Err(ToolError::new("invalid_arguments", format!("url: {}", e.message)));
            }
            Err(RelayError::Timeout(m)) => {
                let change = if tab.is_some() { "the tab may have navigated" } else { "the tab may have opened" };
                return Err(ToolError::new("relay_timeout", format!("{m}; {change}, look with browser_tabs before trying again")));
            }
            Err(e) => return Err(tool_error(e)),
        }
    }
    Err(ToolError::new("invalid_arguments", format!("url: Chrome does not keep {url:?} as it is")))
}

/// Waits until the tab shows its page, but no longer than the deadline.
fn loaded_tab(conn: &mut Conn, id: i64, deadline: Instant) -> Result<TabInfo, ToolError> {
    loop {
        let tabs = list_tabs(conn)?;
        let tab = operable_tab(&tabs, &TabRef::Id(id))?;
        if !tab.loading || Instant::now() >= deadline {
            return Ok(tab.clone());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Says where the page is that an error left behind.
fn left_open(tab: i64) -> impl Fn(ToolError) -> ToolError {
    move |mut e| {
        e.message.push_str(&format!("; the page was opened in tab {tab}, which stays open"));
        e
    }
}

pub struct Browser {
    client: Client,
    refs: Mutex<RefTable>,
    observed: Mutex<HashMap<i64, Observed>>,
    opened_tabs: Mutex<BTreeSet<i64>>,
    cfg: RunConfig,
    lock_wait: Duration,
    load_wait: Duration,
    plans_dir: PathBuf,
    policy: Policy,
}

impl Browser {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            refs: Mutex::new(RefTable::default()),
            observed: Mutex::new(HashMap::new()),
            opened_tabs: Mutex::new(BTreeSet::new()),
            cfg: RunConfig::default(),
            lock_wait: LOCK_WAIT,
            load_wait: LOAD_WAIT,
            plans_dir: plans::default_dir(),
            policy: Policy::server(),
        }
    }

    /// Executes a tool. Returns `None` for a name that is not a browser tool.
    pub fn call(&self, name: &str, args: &Value, cancel: &CancelToken) -> Option<ToolOutput> {
        let outcome = match name {
            "browser_tabs" => self.tabs(args, cancel),
            "browser_observe" => self.observe(args, cancel),
            "browser_run" => self.run(args, cancel, true),
            "browser_screenshot" => self.screenshot(args, cancel),
            _ => return None,
        };
        Some(outcome.unwrap_or_else(|e| ToolOutput::error(&e)))
    }

    fn tabs(&self, args: &Value, cancel: &CancelToken) -> Result<ToolOutput, ToolError> {
        let query = match args.get("query") {
            None | Some(Value::Null) => None,
            Some(Value::String(q)) => Some(q.as_str()),
            Some(_) => return Ok(ToolOutput::invalid("query: expected a string")),
        };
        let mut conn = self.client.connect(cancel).map_err(tool_error)?;
        let tabs = list_tabs(&mut conn)?;
        let (visible, hidden): (Vec<&TabInfo>, Vec<&TabInfo>) = tabs
            .iter()
            .partition(|t| policy::forbidden_reason(&t.url).is_none());
        let listed: Vec<&TabInfo> = visible
            .into_iter()
            .filter(|t| {
                query.is_none_or(|q| {
                    q.trim().is_empty() || contains_ci(&t.title, q) || contains_ci(&t.url, q)
                })
            })
            .collect();
        let entries: Vec<_> = {
            let opened = self.opened_tabs.lock().unwrap();
            listed.iter().map(|t| {
                let mut entry = t.to_json();
                if t.own == Some(true) {
                    entry["openedBy"] = json!(if opened.contains(&t.tab) { "this session" } else { "another session" });
                }
                entry
            }).collect()
        };
        let mut out = json!({ "tabs": entries });
        if !hidden.is_empty() {
            out["hiddenTabs"] = json!(hidden.len());
        }
        let out = json_output(out, false);
        Ok(match listed[..] {
            [tab] if query.is_some_and(|q| !q.trim().is_empty()) => {
                // The list is the answer; a page that cannot be read does not fail it.
                let page = self
                    .page_of(&mut conn, tab)
                    .unwrap_or_else(|e| format!("page not read: {}: {}\n", e.code, e.message));
                with_page(out, page)
            }
            _ => out,
        })
    }

    /// The tree of a tab, without waiting for a run that is using it.
    fn page_of(&self, conn: &mut Conn, tab: &TabInfo) -> Result<String, ToolError> {
        open_tab(conn, allowed_tab(tab)?, Duration::ZERO, None)?;
        let snapshot = self.read(conn, tab, self.cfg.page_timeout)?;
        let (rendered, _, _) = self.remember(tab.tab, &snapshot);
        Ok(self.short_page(tab, &snapshot, rendered, ""))
    }

    fn read(&self, conn: &mut Conn, tab: &TabInfo, timeout: Duration) -> Result<Snapshot, ToolError> {
        let snapshot = run::read_page(conn, tab.tab, OBSERVE_READ_NODES, timeout).map_err(tool_error)?;
        // The tab may have moved on since it was chosen.
        policy::check_page(&snapshot.url).map_err(|m| ToolError::new("forbidden_tab", m))?;
        Ok(snapshot)
    }

    /// Renders a page in full and keeps it as what this tab was last seen to
    /// show. Returns the rendering, its lines and the previous observation.
    fn remember(&self, tab: i64, snapshot: &Snapshot) -> (Rendered, Observed, Option<Observed>) {
        let mut refs = self.refs.lock().unwrap();
        let rendered = render(snapshot, tab, &mut refs, None, OBSERVE_MAX_NODES);
        let current = Observed::new(snapshot, &rendered, &refs);
        drop(refs);
        let previous = self.observed.lock().unwrap().insert(tab, current.clone());
        (rendered, current, previous)
    }

    /// The text of a page in about `PAGE_MAX_BYTES`, with long lists shortened
    /// until it fits.
    fn short_page(&self, tab: &TabInfo, snapshot: &Snapshot, rendered: Rendered, note: &str) -> String {
        let mut limit = OBSERVE_MAX_NODES;
        let mut text = page_text(tab, snapshot, &rendered, limit, note);
        while text.len() > PAGE_MAX_BYTES && limit > 50 {
            limit /= 2;
            let shorter = render(snapshot, tab.tab, &mut self.refs.lock().unwrap(), None, limit);
            text = page_text(tab, snapshot, &shorter, limit, note);
        }
        text
    }

    /// The whole page, or what changed since it was last read.
    fn page_after_run(&self, conn: &mut Conn, tab: &TabInfo, cancel: &CancelToken, full: bool) -> String {
        let (snapshot, changing) = match run::settled_page(conn, tab.tab, cancel, &self.cfg) {
            Ok(settled) => settled,
            Err(why) => return format!("page not read after the run: {why}\n"),
        };
        let (rendered, current, previous) = self.remember(tab.tab, &snapshot);
        let mut out = match previous.filter(|_| !full) {
            Some(prev) if prev.same_document(&current) => {
                let mut diff = render_diff(tab.tab, &snapshot.title, &prev, &current, CHANGES_MAX_BYTES);
                if prev.url != current.url {
                    diff.push_str(&format!("url is now {}\n", current.url));
                }
                diff
            }
            Some(_) => self.short_page(tab, &snapshot, rendered, " · the tab shows a new page"),
            None => self.short_page(tab, &snapshot, rendered, ""),
        };
        if changing {
            out.push_str("note: the page may still be loading or changing\n");
        }
        out
    }

    fn observe(&self, args: &Value, cancel: &CancelToken) -> Result<ToolOutput, ToolError> {
        let spec = match parse_tab(args) {
            Ok(s) => s,
            Err(m) => return Ok(ToolOutput::invalid(m)),
        };
        let max_depth = match args.get("maxDepth") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) => Some(n as usize),
                None => {
                    return Ok(ToolOutput::invalid(
                        "maxDepth: expected a non-negative integer",
                    ))
                }
            },
        };
        let diff = match args.get("diff") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Ok(ToolOutput::invalid("diff: expected a boolean")),
        };
        let query = match args.get("query") {
            None | Some(Value::Null) => None,
            Some(Value::String(q)) if !q.trim().is_empty() => Some(q.trim()),
            Some(_) => return Ok(ToolOutput::invalid("query: expected a text to look for")),
        };
        if diff && query.is_some() {
            return Ok(ToolOutput::invalid("give query or diff, not both"));
        }

        let mut conn = self.client.connect(cancel).map_err(tool_error)?;
        let tabs = list_tabs(&mut conn)?;
        let tab = operable_tab(&tabs, &spec)?;
        open_tab(&mut conn, tab, self.lock_wait, None)?;
        let snapshot = self.read(&mut conn, tab, self.cfg.call_timeout)?;
        // The debugger goes off the tab as soon as it has been read.
        drop(conn);

        let (mut rendered, current, previous) = self.remember(tab.tab, &snapshot);
        if let Some(query) = query {
            return Ok(text_output(self.matches_text(tab, &snapshot, query)));
        }
        let note = match previous {
            Some(prev) if diff => {
                let title = if snapshot.title.is_empty() { &tab.title } else { &snapshot.title };
                return Ok(text_output(render_diff(tab.tab, title, &prev, &current, usize::MAX)));
            }
            None if diff => " · no previous observation, full tree",
            _ => "",
        };
        if max_depth.is_some() {
            rendered = render(
                &snapshot,
                tab.tab,
                &mut self.refs.lock().unwrap(),
                max_depth,
                OBSERVE_MAX_NODES,
            );
        }
        Ok(text_output(page_text(tab, &snapshot, &rendered, OBSERVE_MAX_NODES, note)))
    }

    /// The parts of a page that contain `query`.
    fn matches_text(&self, tab: &TabInfo, snapshot: &Snapshot, query: &str) -> String {
        let found = render_matches(snapshot, tab.tab, &mut self.refs.lock().unwrap(), query, QUERY_MAX_NODES);
        let plural = if found.matches == 1 { "" } else { "es" };
        let note = format!(" around {} match{plural} for {query:?}", found.matches);
        let mut out = page_text(tab, snapshot, &found.rendered, OBSERVE_MAX_NODES, &note);
        if found.matches == 0 {
            out.push_str("nothing on the page has this text in one element; try a shorter part of it\n");
        }
        if found.unlisted > 0 {
            out.push_str(&format!("… {} more matches not listed; search for a more specific text\n", found.unlisted));
        }
        out
    }

    /// Runs a plan. `show_page` adds what changed on the page, for a model that
    /// is going to act on it.
    fn run(&self, args: &Value, cancel: &CancelToken, show_page: bool) -> Result<ToolOutput, ToolError> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let store = Store::new(&self.plans_dir);
        let replay = store.recall(args, Kind::Browser)?;
        let page = replay.as_ref().map(|args| {
            args["tab"].as_str().ok_or_else(|| {
                ToolError::new("plan_storage", "the saved plan has no valid page URL")
            })
        }).transpose()?;
        let plan = parse_run_args(replay.as_ref().unwrap_or(args), home.as_deref())
            .map_err(|message| ToolError::new("invalid_arguments", message))?;
        let save = store.request_save(args, Kind::Browser)?;
        let spec = match &plan.tab {
            RunTab::New(url) => return self.run_at_address(None, url, &plan, cancel),
            RunTab::Reuse(spec, url) => return self.run_at_address(Some(spec), url, &plan, cancel),
            RunTab::Open(spec) => spec,
        };
        let mut conn = self.client.connect(cancel).map_err(tool_error)?;
        let tabs = list_tabs(&mut conn)?;
        let tab = match page {
            Some(page) => allowed_tab(saved::resolve_page(&tabs, page)?)?,
            None if plan.close => owned_tab(&tabs, spec)?,
            None => operable_tab(&tabs, spec)?,
        };
        if !plan.items.is_empty() {
            open_tab(&mut conn, tab, self.lock_wait, page)?;
        } else if plan.close {
            lock_tab(&mut conn, tab.tab, self.lock_wait)?;
        }
        let draft = save.map(|request| request.draft(self.policy, || {
            saved::portable(args, tab, &self.refs, || {
                run::read_page(&mut conn, tab.tab, self.cfg.snapshot_max_nodes, self.cfg.call_timeout)
                    .map_err(|e| tool_error(e).message)
            })
        }));
        let show_page = show_page && !plan.items.is_empty();
        if show_page && !self.observed.lock().unwrap().contains_key(&tab.tab) {
            // Something to compare with. Without it the whole page is listed.
            if let Ok(before) = self.read(&mut conn, tab, self.cfg.page_timeout) {
                self.remember(tab.tab, &before);
            }
        }
        let report = run::run(&mut conn, &self.refs, tab.tab, &plan, cancel, &self.cfg);
        // A halted run has lost the tab or was told to stop: it does not read on.
        let page = (show_page && report.stopped.is_none())
            .then(|| self.page_after_run(&mut conn, tab, cancel, false));
        let mut result = report.to_json();
        if plan.close {
            self.finish_close(&mut conn, &report, &mut result);
        }
        // Closing the connection gives the tab back and takes the debugger off it.
        drop(conn);
        if let Some(draft) = draft {
            draft.finish_run(report.total, report.done, report.stopped.is_some(), &mut result);
        }
        // A halted run did not do what was asked: flag it as an error result.
        let out = json_output(result, report.stopped.is_some());
        Ok(match page {
            Some(page) => with_page(out, page),
            None => out,
        })
    }

    fn finish_close(&self, conn: &mut Conn, report: &run::RunReport, result: &mut Value) {
        result["closed"] = json!(false);
        if report.stopped.is_some() || report.done != report.total {
            return;
        }
        let id = report.tab;
        let closed = (|| {
            let tabs = list_tabs(conn)?;
            owned_tab(&tabs, &TabRef::Id(id))?;
            while let Some(RelayEvent::Detached { tab, reason }) = conn.poll_event() {
                if tab == id {
                    return Err(ToolError::new(run::StopReason::from_detach(&reason).as_str(), reason));
                }
            }
            conn.call("close", json!({ "tab": id }), SHORT_CALL).map_err(tool_error)?;
            Ok::<(), ToolError>(())
        })();
        match closed {
            Ok(()) => {
                self.opened_tabs.lock().unwrap().remove(&id);
                self.observed.lock().unwrap().remove(&id);
                result["closed"] = json!(true);
            }
            Err(e) => result["notClosed"] = json!(e.code),
        }
    }

    /// Reads a newly addressed page in full, whether the tab is new or reused.
    fn run_at_address(&self, reuse: Option<&TabRef>, url: &str, plan: &RunArgs, cancel: &CancelToken) -> Result<ToolOutput, ToolError> {
        if reuse.is_none() {
            policy::check_new_page(url)?;
        }
        let mut conn = self.client.connect(cancel).map_err(tool_error)?;
        let mut prior = Vec::new();
        let (id, deadline) = if let Some(spec) = reuse {
            let tabs = list_tabs(&mut conn)?;
            let tab = owned_tab(&tabs, spec)?;
            policy::check_new_page(url)?;
            lock_tab(&mut conn, tab.tab, self.lock_wait)?;
            let current = list_tabs(&mut conn)?;
            owned_tab(&current, &TabRef::Id(tab.tab))?;
            let deadline = Instant::now() + self.load_wait;
            if let Err(error) = open_address(&mut conn, Some(tab.tab), url, deadline) {
                if error.code == "navigation_timeout" {
                    // No new document was confirmed. Do not run against the old one.
                    let mut result = error.to_json();
                    result["tab"] = json!(tab.tab);
                    result["loading"] = json!(true);
                    if plan.close {
                        result["closed"] = json!(false);
                    }
                    return Ok(json_output(result, true));
                }
                if matches!(error.code, "navigation_failed" | "debugger_detached" | "restricted_tab" | "relay_error") {
                    let current = list_tabs(&mut conn)?;
                    operable_tab(&current, &TabRef::Id(tab.tab))?;
                }
                return Err(error);
            }
            (tab.tab, deadline)
        } else {
            let earlier: Vec<_> = self.opened_tabs.lock().unwrap().iter().copied().collect();
            if plan.close || !earlier.is_empty() {
                let (tabs, supported) = tabs_with_ownership(&mut conn)?;
                if plan.close && !supported {
                    return Err(outdated_extension());
                }
                let mut opened = self.opened_tabs.lock().unwrap();
                for id in earlier {
                    if tabs.iter().any(|t| t.tab == id && t.own == Some(true)) {
                        prior.push(id);
                    } else {
                        opened.remove(&id);
                    }
                }
            }
            let answer = open_address(&mut conn, None, url, Instant::now())?;
            let id = answer["tab"].as_i64().ok_or_else(|| ToolError::new("relay_error", "the extension opened a tab without naming it"))?;
            self.opened_tabs.lock().unwrap().insert(id);
            lock_tab(&mut conn, id, self.lock_wait).map_err(left_open(id))?;
            (id, Instant::now() + self.load_wait)
        };
        let left_open = |error| {
            if reuse.is_none() { left_open(id)(error) } else { error }
        };
        let tab = loaded_tab(&mut conn, id, deadline).map_err(left_open)?;
        let opened = conn.call("attach", json!({ "tab": id }), SHORT_CALL).map_err(tool_error);
        // Opening the page is all an empty plan asks for; it can be shown or not.
        let unread = match opened {
            Err(e) if plan.items.is_empty() => Some(format!("page not read: {}: {}\n", e.code, e.message)),
            opened => opened.map(|_| None).map_err(left_open)?,
        };
        let report = run::run(&mut conn, &self.refs, id, plan, cancel, &self.cfg);
        let page = report
            .stopped
            .is_none()
            .then(|| unread.unwrap_or_else(|| self.page_after_run(&mut conn, &tab, cancel, true)));
        let mut result = report.to_json();
        if plan.close {
            self.finish_close(&mut conn, &report, &mut result);
        }
        drop(conn);
        result["url"] = json!(tab.url);
        if !prior.is_empty() {
            result["openTabs"] = json!(prior);
        }
        if tab.loading {
            result["loading"] = json!(true);
        }
        let out = json_output(result, report.stopped.is_some());
        Ok(match page {
            Some(page) => with_page(out, page),
            None => out,
        })
    }
}

/// The browser tools of this process, talking to the relay socket of this user.
static BROWSER: LazyLock<Browser> =
    LazyLock::new(|| Browser::new(Client::new(super::socket_path())));

/// Executes a browser tool. Returns `None` for a name that is not one.
pub fn call(name: &str, args: &Value, cancel: &CancelToken) -> Option<ToolOutput> {
    BROWSER.call(name, args, cancel)
}

/// Runs a saved plan for a shell, where nobody reads the page afterwards.
pub fn replay(args: &Value, cancel: &CancelToken) -> ToolOutput {
    BROWSER.run(args, cancel, false).unwrap_or_else(|e| ToolOutput::error(&e))
}

#[cfg(test)]
mod tests;
