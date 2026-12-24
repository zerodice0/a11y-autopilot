//! Desktop tool dispatch and result formatting.

use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::args::{invalid, Args};
use super::{Content, ToolOutput};
use crate::backend::{Backend, WindowInfo};
use crate::cancel::CancelToken;
use crate::engine::find::{ElementSearch, WindowFilter};
use crate::engine::plan::parse_run_args;
use crate::engine::{
    rect_json, Engine, ObserveOptions, Screenshot, ToolError, WindowRow, DEFAULT_IMAGE_SIZE,
};
use crate::lock::{LockError, LockGuard};

#[path = "apps.rs"]
mod apps;
#[path = "record.rs"]
mod record;

type ToolResult = Result<ToolOutput, ToolError>;

#[cfg(target_os = "linux")]
pub(crate) use apps::validate_private_open;

#[cfg(target_os = "linux")]
pub(crate) fn private_windows_args(value: &Value) -> Result<(Duration, Value), ToolError> {
    let args = Args::parse(value, "arguments")?;
    let (_, wait) = windows_args(&args)?;
    let mut now = value.clone();
    now.as_object_mut().unwrap().remove("waitMs");
    Ok((wait, now))
}

/// Executes a tool. Returns `None` for an unknown tool name.
pub fn call<B: Backend>(
    engine: &Engine<B>,
    name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> Option<ToolOutput> {
    if matches!(name, "browser_tabs" | "browser_observe" | "browser_run") {
        return crate::browser::tools::call(name, args, cancel);
    }
    let handler: fn(&Engine<B>, &Args<'_>, &CancelToken) -> ToolResult = match name {
        "desktop_info" => |engine, args, _| info(engine, args),
        "desktop_windows" => windows,
        "desktop_observe" => observe,
        "desktop_find" => find,
        "desktop_inspect" => |engine, args, _| inspect(engine, args),
        "desktop_menu" => |engine, args, cancel| menu(engine, args, cancel),
        "desktop_run" => return Some(finish(run(engine, args, cancel))),
        "desktop_screenshot" => |engine, args, _| screenshot(engine, args),
        "desktop_record" => record::call,
        "desktop_annotate" => |engine, args, _| super::annotate::annotate(engine, args),
        "desktop_apps" => |engine, args, _| apps::apps(engine, args),
        "desktop_open" => apps::open,
        "desktop_clipboard" => clipboard,
        _ => return None,
    };
    Some(finish(
        Args::parse(args, "arguments")
            .and_then(|args| handler(engine, &args, cancel))
            .map_err(|mut error| {
                let notes = engine.backend().operation_state_notes();
                if !notes.is_empty() {
                    error.message.push_str(&format!(" ({})", notes.join(", ")));
                }
                error
            }),
    ))
}

fn finish(result: ToolResult) -> ToolOutput {
    result.unwrap_or_else(|e| ToolOutput::error(&e))
}

fn check_cancelled(cancel: &CancelToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::new("cancelled", "the request was cancelled"));
    }
    Ok(())
}

fn input_lock<B: Backend>(
    engine: &Engine<B>,
    cancel: &CancelToken,
) -> Result<LockGuard, ToolError> {
    check_cancelled(cancel)?;
    let lock = engine
        .lock
        .acquire(engine.cfg.lock_timeout, || cancel.is_cancelled())
        .map_err(|e| match e {
            LockError::Busy => ToolError::new(
                "input_busy",
                "another desktop action is holding the input lock; wait for it to finish",
            ),
            LockError::Cancelled => ToolError::new(
                "cancelled",
                "the request was cancelled while waiting for the input lock",
            ),
            LockError::Io(e) => ToolError::new(
                "backend_error",
                format!("could not acquire the desktop input lock: {e}"),
            ),
        })?;
    check_cancelled(cancel)?;
    Ok(lock)
}

/// Tries immediately, then at 100 ms intervals. The final scan runs at the deadline.
fn poll<T>(
    wait: Duration,
    cancel: &CancelToken,
    mut read: impl FnMut(bool) -> Result<Option<T>, ToolError>,
) -> Result<T, ToolError> {
    let deadline = Instant::now() + wait;
    loop {
        check_cancelled(cancel)?;
        let expired = Instant::now() >= deadline;
        let result = read(expired)?;
        check_cancelled(cancel)?;
        if let Some(result) = result {
            return Ok(result);
        }
        debug_assert!(!expired, "the final poll must return its result");
        thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100)),
        );
    }
}

pub(super) enum Target<'a> {
    Window(&'a str),
    App(&'a str),
    Display(&'a str),
}

impl<'a> Target<'a> {
    pub(super) fn parse(args: &Args<'a>, allow_display: bool) -> Result<Self, ToolError> {
        let display = if allow_display {
            args.nonempty("display")?
        } else {
            None
        };
        match (args.nonempty("window")?, args.nonempty("app")?, display) {
            (Some(window), None, None) => Ok(Self::Window(window)),
            (None, Some(app), None) => Ok(Self::App(app)),
            (None, None, Some(display)) => Ok(Self::Display(display)),
            _ if allow_display => Err(invalid("give exactly one of window, app, or display")),
            _ => Err(invalid("give exactly one of window or app")),
        }
    }

    pub(super) fn resolve_window<B: Backend>(
        self,
        engine: &Engine<B>,
    ) -> Result<(u32, WindowInfo<B::Element>), ToolError> {
        match self {
            Self::Window(w) => engine.resolve_window(w),
            Self::App(app) => engine.resolve_app_window(app),
            Self::Display(_) => unreachable!("caller did not allow a display"),
        }
    }
}

fn capability(value: Result<(), String>) -> Value {
    match value {
        Ok(()) => json!(true),
        Err(reason) => json!(reason),
    }
}

fn info<B: Backend>(engine: &Engine<B>, args: &Args<'_>) -> ToolResult {
    args.only(&[])?;
    let capabilities = engine.backend().capabilities();
    let mut warnings = Vec::new();
    let displays = engine.backend().displays().map_or_else(
        |e| {
            warnings.push(e.message);
            Vec::new()
        },
        |displays| {
            displays
                .iter()
                .map(|display| {
                    let mut row = rect_json(display.bounds);
                    row["id"] = json!(display.id);
                    row["name"] = json!(display.name);
                    row["scale"] = json!(display.scale);
                    row["primary"] = json!(display.primary);
                    row
                })
                .collect()
        },
    );
    let mut value = json!({
        "platform": capabilities.platform, "displays": displays,
        "capabilities": {
            "capture": capability(capabilities.capture),
            "frames": capability(engine.backend().frames_support()),
            "audio": capability(engine.backend().audio_support().map_err(|e| e.message)),
            "takeover": capability(capabilities.takeover),
            "background": capability(capabilities.background),
            "clipboard": capability(capabilities.clipboard),
            "userInputWatch": capability(capabilities.user_input_watch),
        },
    });
    match engine.find_windows(&WindowFilter::default()) {
        Ok(windows) => {
            let refs: Vec<_> = windows.iter().map(|(_, w)| w).collect();
            let states = engine.backend().window_states(&refs);
            if let Some(((id, win), state)) = windows.iter().zip(states).find(|(_, s)| s.focused) {
                value["focusedWindow"] = WindowRow::from_info(*id, win, state).to_json();
            }
        }
        Err(e) => warnings.push(e.message),
    }
    if let Some(locked) = capabilities.screen_locked {
        value["screenLocked"] = json!(locked);
    }
    if let Some(asleep) = engine.backend().display_asleep() {
        value["displayAsleep"] = json!(asleep);
    }
    if let Some(secure) = capabilities.secure_input {
        value["secureInput"] = json!(secure);
    }
    if !warnings.is_empty() {
        value["warnings"] = json!(warnings);
    }
    Ok(ToolOutput::json(value, false))
}

fn windows_args(args: &Args<'_>) -> Result<(WindowFilter, Duration), ToolError> {
    args.only(&["app", "title", "waitMs"])?;
    let filter = WindowFilter {
        app: args.nonempty("app")?.map(str::to_owned),
        title: args.text("title")?.map(str::to_owned),
    };
    let wait = Duration::from_millis(args.uint("waitMs", 0, 10_000)?.unwrap_or(0));
    Ok((filter, wait))
}

fn windows<B: Backend>(engine: &Engine<B>, args: &Args<'_>, cancel: &CancelToken) -> ToolResult {
    let (filter, wait) = windows_args(args)?;
    let report = poll(wait, cancel, |expired| {
        let report = engine.windows_filtered(&filter)?;
        Ok((expired || !report.windows.is_empty()).then_some(report))
    })?;
    Ok(ToolOutput::json(report.to_json(), false))
}

fn observe<B: Backend>(engine: &Engine<B>, args: &Args<'_>, cancel: &CancelToken) -> ToolResult {
    args.only(&[
        "window",
        "app",
        "ref",
        "maxDepth",
        "maxNodes",
        "diff",
        "screenshot",
    ])?;
    let target = Target::parse(args, false)?;
    let opts = ObserveOptions {
        subtree: args.nonempty("ref")?,
        max_depth: args
            .uint("maxDepth", 0, usize::MAX as u64)?
            .map(|n| n as usize),
        max_nodes: args.uint("maxNodes", 1, 5_000)?.map(|n| n as usize),
        diff: args.boolean("diff")?.unwrap_or(false),
    };
    if opts.diff && opts.subtree.is_some() {
        return Err(invalid(
            "diff compares whole-window observations and cannot be used with ref",
        ));
    }
    let screenshot = args.boolean("screenshot")?.unwrap_or(false);
    let (wid, win) = target.resolve_window(engine)?;
    let text = engine.observe_window(wid, &win, &opts, &|| cancel.is_cancelled())?;
    let mut output = ToolOutput::text(text);
    if screenshot {
        check_cancelled(cancel)?;
        match engine.capture_window(wid, &win, None, DEFAULT_IMAGE_SIZE) {
            Ok(shot) => add_screenshot(&mut output.content, shot),
            Err(error) => {
                let mut failure = ToolOutput::error(&error);
                failure.content.append(&mut output.content);
                return Ok(failure);
            }
        }
    }
    Ok(output)
}

fn find<B: Backend>(engine: &Engine<B>, args: &Args<'_>, cancel: &CancelToken) -> ToolResult {
    args.only(&[
        "window", "app", "role", "name", "value", "limit", "at", "focused",
    ])?;
    let target = Target::parse(args, false)?;
    let at = args.get("at").map(Args::point).transpose()?;
    let focused = args.boolean("focused")?;
    let role = args.text("role")?;
    let name = args.text("name")?;
    let value = args.text("value")?;
    let limit = args.uint("limit", 1, 200)?;
    let query = role.is_some() || name.is_some() || value.is_some() || limit.is_some();
    let search = match (at, focused, query) {
        (Some(p), None, false) => ElementSearch::At(p),
        (None, Some(true), false) => ElementSearch::Focused,
        (None, None, _) => ElementSearch::Query { role, name, value, limit: limit.unwrap_or(20) as usize },
        _ => return Err(invalid("use at, focused: true, or role/name/value filters with an optional limit, not a combination")),
    };
    let (wid, win) = target.resolve_window(engine)?;
    Ok(ToolOutput::text(engine.find_elements(
        wid,
        &win,
        search,
        &|| cancel.is_cancelled(),
    )?))
}

fn inspect<B: Backend>(engine: &Engine<B>, args: &Args<'_>) -> ToolResult {
    args.only(&["ref", "fullText"])?;
    let reference = args
        .nonempty("ref")?
        .ok_or_else(|| invalid("ref: required element reference"))?;
    let full = args.boolean("fullText")?.unwrap_or(false);
    Ok(ToolOutput::json(engine.inspect(reference, full)?, false))
}

fn menu<B: Backend>(engine: &Engine<B>, args: &Args<'_>, cancel: &CancelToken) -> ToolResult {
    args.only(&["window", "app", "path"])?;
    let target = Target::parse(args, false)?;
    let path = args.menu_path()?;
    let (_, win) = target.resolve_window(engine)?;
    engine.backend().prepare_app(&win.app);
    #[cfg(target_os = "macos")]
    let lock = input_lock(engine, cancel)?;
    #[cfg(target_os = "macos")]
    let _releases = crate::backend::macos::release_guard::install(lock.raw_fd());
    #[cfg(not(target_os = "macos"))]
    let _ = cancel;
    engine.backend().with_menu_window(&win, || {
        let row = |path, enabled, checked, submenu, shortcut| {
            let mut row = json!({ "path": path, "enabled": enabled });
            if let Some(checked) = checked { row["checked"] = json!(checked); }
            if submenu { row["submenu"] = json!(true); }
            if let Some(shortcut) = shortcut { row["shortcut"] = json!(shortcut); }
            row
        };
        let rows = if let Some(root) = engine.backend().menu_bar(&win)? {
            match engine.menu_entries(&[root], &path) {
                Ok(items) => items.into_iter().map(|item| row(
                    item.path, item.enabled, item.checkable.then_some(item.checked),
                    item.has_submenu, engine.backend().menu_shortcut(&item.element),
                )).collect::<Vec<_>>(),
                Err((reason, detail)) => return Ok(Err(ToolError::new(reason, detail))),
            }
        } else if let Some(items) = engine.backend().exported_menu(&win, &path, false)? {
            items.into_iter().map(|item| row(item.path, item.enabled, item.checked, item.submenu, None)).collect()
        } else {
            return Ok(Err(ToolError::new(
                "no_menu", "this window has no accessible or exported menu bar; use desktop_observe or desktop_screenshot",
            )));
        };
        Ok(Ok(ToolOutput::json(json!({ "items": rows }), false)))
    })?
}

fn run<B: Backend>(engine: &Engine<B>, args: &Value, cancel: &CancelToken) -> ToolResult {
    let plan = parse_run_args(args).map_err(invalid)?;
    let report = engine.run(&plan, cancel)?;
    Ok(ToolOutput::json(report.to_json(), report.stopped.is_some()))
}

fn screenshot<B: Backend>(engine: &Engine<B>, args: &Args<'_>) -> ToolResult {
    args.only(&[
        "window",
        "app",
        "display",
        "region",
        "maxWidth",
        "maxHeight",
    ])?;
    let target = Target::parse(args, true)?;
    let region = args.get("region").map(Args::region).transpose()?;
    let max_size = (
        args.uint("maxWidth", 1, 3840)?
            .unwrap_or(u64::from(DEFAULT_IMAGE_SIZE.0)) as u32,
        args.uint("maxHeight", 1, 2400)?
            .unwrap_or(u64::from(DEFAULT_IMAGE_SIZE.1)) as u32,
    );
    let shot = match target {
        Target::Display(display) => engine.capture_display(display, region, max_size)?,
        target => {
            let (wid, win) = target.resolve_window(engine)?;
            engine.capture_window(wid, &win, region, max_size)?
        }
    };
    let mut content = Vec::with_capacity(3);
    add_screenshot(&mut content, shot);
    Ok(ToolOutput {
        content,
        structured: None,
        is_error: false,
    })
}

fn add_screenshot(content: &mut Vec<Content>, shot: Screenshot) {
    content.push(Content::Image {
        data: shot.png,
        mime: "image/png",
    });
    content.push(Content::Text(format!(
        "frame {} · {}x{} px · {}",
        shot.frame, shot.width, shot.height, shot.target
    )));
    if let Some(note) = shot.note {
        content.push(Content::Text(note));
    }
}

fn clipboard<B: Backend>(engine: &Engine<B>, args: &Args<'_>, cancel: &CancelToken) -> ToolResult {
    args.only(&["action", "text", "html", "format", "window", "private"])?;
    let window = args.nonempty("window")?;
    if args.boolean("private")?.unwrap_or(false) {
        return Err(ToolError::new(
            "private_session_unavailable",
            "private desktop selection requires the Linux MCP server",
        ));
    }
    if let Some(window) = window {
        engine.resolve_window(window)?;
    }
    let text = args.text("text")?;
    let html = args.text("html")?;
    let format = args.text("format")?;
    let backend = engine.backend();
    match args.text("action")? {
        Some("read") => {
            if text.is_some() || html.is_some() {
                return Err(invalid(
                    "text and html are only permitted when action is write",
                ));
            }
            let value = match format {
                None | Some("text") => json!({ "text": backend.clipboard_read()? }),
                Some("html") => json!({ "html": backend.clipboard_read_html()? }),
                _ => return Err(invalid("format: expected text or html")),
            };
            Ok(ToolOutput::json(value, false))
        }
        Some("write") => {
            let text = text.ok_or_else(|| invalid("text: required when action is write"))?;
            if format.is_some() {
                return Err(invalid("format is only permitted when action is read"));
            }
            let _lock = input_lock(engine, cancel)?;
            match html {
                Some(html) => backend.clipboard_write_rich(text, html)?,
                None => backend.clipboard_write(text)?,
            }
            Ok(ToolOutput::json(json!({ "written": true }), false))
        }
        _ => Err(invalid("action: expected read or write")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::fake::FakeBackend;
    use crate::engine::EngineConfig;

    #[test]
    fn invalid_arguments_fail_before_resolving_the_target_or_touching_the_desktop() {
        let engine = Engine::new(FakeBackend::new(), EngineConfig::default());
        for (name, arguments, message) in [
            ("desktop_windows", json!({"waitMs": 10_001}), "waitMs"),
            (
                "desktop_observe",
                json!({"window":"w1", "app":"Calc"}),
                "exactly one",
            ),
            (
                "desktop_observe",
                json!({"window":"w1", "ref":"e4", "diff":true}),
                "cannot be used with ref",
            ),
            (
                "desktop_observe",
                json!({"window":"w1", "maxNodes":0}),
                "maxNodes",
            ),
            (
                "desktop_find",
                json!({"window":"w1", "focused":true, "at":{"x":1,"y":2}}),
                "not a combination",
            ),
            (
                "desktop_find",
                json!({"window":"w1", "at":{"x":1,"y":2,"frame":"oops"}}),
                "at.frame",
            ),
            (
                "desktop_screenshot",
                json!({"display":"active", "region":{"x":0,"y":0,"width":0,"height":1}}),
                "must be positive",
            ),
            (
                "desktop_menu",
                json!({"window":"w1", "path":["File", 8]}),
                "path[1]",
            ),
            ("desktop_clipboard", json!({"action":"write"}), "text"),
        ] {
            let out = call(&engine, name, &arguments, &CancelToken::new()).unwrap();
            assert!(out.is_error);
            let error = out.structured.unwrap();
            assert_eq!(error["error"], "invalid_arguments", "{name}: {error}");
            assert!(
                error["message"].as_str().unwrap().contains(message),
                "{name}: {error}"
            );
        }
    }
}
