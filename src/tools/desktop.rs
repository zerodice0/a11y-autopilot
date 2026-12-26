//! Desktop tool dispatch and result formatting.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::args::{invalid, Args};
use super::{Content, ToolOutput};
use crate::backend::{wait_for_window_change, Backend, WindowInfo, WindowWatch};
use crate::cancel::CancelToken;
use crate::engine::find::{ElementSearch, WindowFilter};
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
        "desktop_screenshot" => screenshot,
        "desktop_record" => record::call,
        "desktop_annotate" => super::annotate::annotate,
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

/// Rescan when the compositor reports a change. Keep a bounded rescan for
/// changes only AT-SPI sees, such as an accessible title differing from the WM title.
fn poll<T>(
    wait: Duration,
    mut watch: Option<Box<dyn WindowWatch>>,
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
        let next = deadline.min(Instant::now() + Duration::from_millis(100));
        wait_for_window_change(&mut watch, next, || check_cancelled(cancel))?;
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
    if engine.takeover_policy() != crate::policy::Takeover::Explicit {
        value["takeoverPolicy"] = json!(engine.takeover_policy().name());
    }
    if engine.policy.allow_secure_input {
        value["capabilities"]["secureFieldInput"] = json!(true);
    }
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
    match crate::plans::Store::new(&engine.cfg.plans_dir).names() {
        Ok(names) if names.is_empty() => {}
        Ok(names) => value["plans"] = json!(names),
        Err(e) => warnings.push(e.message),
    }
    if !warnings.is_empty() {
        value["warnings"] = json!(warnings);
    }
    Ok(ToolOutput::json(value, false))
}

fn windows_args(args: &Args<'_>) -> Result<(WindowFilter, Duration), ToolError> {
    args.only(&["app", "title", "titlePattern", "waitMs"])?;
    let title = args.text("title")?;
    let title_pattern = WindowFilter::parse_title_pattern(title, args.text("titlePattern")?)
        .map_err(|e| invalid(format!("titlePattern: {e}")))?;
    let filter = WindowFilter {
        app: args.nonempty("app")?.map(str::to_owned),
        title: title.map(str::to_owned),
        title_pattern,
    };
    let wait = Duration::from_millis(args.uint("waitMs", 0, 10_000)?.unwrap_or(0));
    Ok((filter, wait))
}

fn windows<B: Backend>(engine: &Engine<B>, args: &Args<'_>, cancel: &CancelToken) -> ToolResult {
    let (filter, wait) = windows_args(args)?;
    let watch = (!wait.is_zero()).then(|| engine.backend().watch_windows()).flatten();
    let report = poll(wait, watch, cancel, |expired| {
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
        match engine.capture_window(wid, &win, None, DEFAULT_IMAGE_SIZE, true) {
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
        "window", "app", "display", "role", "name", "value", "limit", "at", "focused",
    ])?;
    let display = args.nonempty("display")?;
    let window_selected = args.nonempty("window")?.is_some() || args.nonempty("app")?.is_some();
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
    let stopped = || cancel.is_cancelled();
    if !window_selected {
        let point = match (display, &search) {
            (Some(display), ElementSearch::At(point)) => Some((display, *point)),
            (None, ElementSearch::Focused) => None,
            _ => return Err(invalid("give window or app, display with at, or focused: true")),
        };
        return Ok(ToolOutput::json(engine.find_on_screen(point, &stopped)?, false));
    }
    if display.is_some() {
        return Err(invalid("display cannot be combined with window or app"));
    }
    let (wid, win) = Target::parse(args, false)?.resolve_window(engine)?;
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
    let _releases = crate::release_guard::install(lock.raw_fd());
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
    let (plan, draft) = crate::plans::prepare(engine, args)?;
    let report = engine.run(&plan, cancel)?;
    Ok(super::gesture::run_output(report, draft))
}

fn screenshot<B: Backend>(engine: &Engine<B>, args: &Args<'_>, cancel: &CancelToken) -> ToolResult {
    args.only(&[
        "window",
        "app",
        "display",
        "region",
        "maxWidth",
        "maxHeight",
        "saveTo",
        "image",
    ])?;
    let target = Target::parse(args, true)?;
    let image = args.boolean("image")?.unwrap_or(true);
    let save = args.nonempty("saveTo")?.map(record::absolute).transpose()?;
    if let Some(path) = save {
        if path.extension().and_then(|e| e.to_str()) != Some("png") {
            return Err(invalid("saveTo must name a new .png file"));
        }
        crate::engine::record::require_new(path)?;
    }
    let region = args.get("region").map(Args::region).transpose()?;
    let max_size = (
        args.uint("maxWidth", 1, 3840)?
            .unwrap_or(u64::from(DEFAULT_IMAGE_SIZE.0)) as u32,
        args.uint("maxHeight", 1, 2400)?
            .unwrap_or(u64::from(DEFAULT_IMAGE_SIZE.1)) as u32,
    );
    engine.settle_read(&|| cancel.is_cancelled());
    check_cancelled(cancel)?;
    let encode = image || save.is_some();
    let shot = match target {
        Target::Display(display) => engine.capture_display(display, region, max_size, encode)?,
        target => {
            let (wid, win) = target.resolve_window(engine)?;
            engine.capture_window(wid, &win, region, max_size, encode)?
        }
    };
    let structured = if !image || save.is_some() {
        Some(json!({
            "frame": shot.frame, "width": shot.width, "height": shot.height,
            "target": shot.target, "note": shot.note, "path": save,
        }))
    } else {
        None
    };
    if let Some(path) = save {
        crate::engine::record::save_png(path, &shot.png, cancel)?;
    }
    let mut content = Vec::with_capacity(3);
    if image {
        add_screenshot(&mut content, shot);
    } else if let Some(value) = &structured {
        content.push(Content::Text(value.to_string()));
    }
    Ok(ToolOutput {
        content,
        structured,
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
    fn tools_parity_selects_screens_and_windows_and_restores_clipboard() {
        use crate::backend::{DisplayInfo, Rect, WindowState};
        use crate::image::Pixels;

        let fake = FakeBackend::new();
        let window = fake.add_app_window("Editor", None, "editor", "Draft 12 — Editor");
        let left = Rect::new(-6., -4., 4., 4.);
        let right = Rect::new(0., 0., 4., 4.);
        let editor = Rect::new(-5., -3., 2., 2.);
        fake.with(|s| {
            let entry = s.add_node(Some(window), "textfield", Some("Notes"));
            s.nodes[entry].frame = Some(editor);
            s.nodes[entry].focused = true;
            s.window_states.insert(window, WindowState { frame: Some(left), focused: true, minimized: false });
            for (id, bounds, scale, size, color) in [
                ("left", left, 1., 4, [255, 0, 0, 255]),
                ("right", right, 2., 8, [0, 0, 255, 255]),
            ] {
                s.displays.push(DisplayInfo { id: id.into(), name: id.into(), bounds, scale, primary: id == "right" });
                s.display_pixels.insert(id.into(), Pixels::new(size, size, color.repeat((size * size) as usize)).unwrap());
            }
            s.takeover.screens = vec![left, right];
            s.clipboard = (Some("before".into()), Some("<b>before</b>".into()));
        });
        let directory = std::env::temp_dir().join(format!("a11y-parity-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let e = Engine::new(fake, EngineConfig {
            lock_path: directory.join("input.lock"), ..EngineConfig::default()
        });
        let cancel = CancelToken::new();
        let call = |name, args| super::call(&e, name, &args, &cancel).unwrap();
        let windows = call("desktop_windows", json!({"titlePattern":r"Draft \d+"}));
        let windows = windows.structured.unwrap();
        let w = windows["windows"][0]["id"].as_str().unwrap();
        let hit = call("desktop_find", json!({"focused":true})).structured.unwrap();
        assert_eq!(hit["window"]["id"], w);
        assert!(hit["element"].as_str().unwrap().contains("Notes"));

        let path = directory.join("new.png");
        let args = json!({"display":"all", "image":false, "saveTo":path});
        let shot = call("desktop_screenshot", args.clone());
        assert!(!shot.is_error);
        assert!(shot.content.iter().all(|c| !matches!(c, Content::Image { .. })));
        let frame = shot.structured.unwrap()["frame"].as_str().unwrap().to_owned();
        let png = std::fs::read(&path).unwrap();
        let pixels = Pixels::from_png(&png).unwrap();
        assert_eq!((pixels.width, pixels.height), (20, 16));
        let pixel = |x: usize, y: usize| &pixels.rgba[(y * 20 + x) * 4..(y * 20 + x + 1) * 4];
        assert_eq!(pixel(0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(19, 15), [0, 0, 255, 255]);
        assert_eq!(pixel(10, 5), [0, 0, 0, 0]);
        assert_eq!(call("desktop_screenshot", args).structured.unwrap()["error"], "file_exists");
        assert_eq!(std::fs::read(&path).unwrap(), png);

        let lookup = call("desktop_find", json!({"display":"all","at":{"x":3,"y":3,"frame":frame}}))
            .structured.unwrap();
        assert_eq!(lookup["window"]["id"], w);
        assert_eq!(lookup["ref"], hit["ref"]);
        let native_hit = call("desktop_find", json!({"display":"all","at":{"x":-4,"y":-2}}))
            .structured.unwrap();
        assert_eq!(native_hit["ref"], hit["ref"]);
        let clicks = call("desktop_run", json!({"display":"all","items":[
            {"steps":[{"op":"click","at":{"x":10,"y":5},"takeover":true}]},
            {"steps":[{"op":"click","at":{"x":17,"y":11},"takeover":true}]},
        ]})).structured.unwrap();
        assert_eq!(clicks["failures"][0]["reason"], "offscreen");
        assert_eq!(clicks["done"], 1);
        assert!(e.backend().inputs()[0].starts_with("click:2.75,1.75"));

        let paste = |content, format| call("desktop_run", json!({"window":w,"items":[
            {"steps":[{"op":"window","titlePattern":r"Draft \d+"},
                {"op":"paste","target":{"name":"Notes"},"format":format,"content":content,"takeover":true}],
             "expect":{"window":{"titlePattern":"Editor$"},"state":"exists"}}
        ]})).structured.unwrap();
        assert_eq!(paste("a **bold** word", "markdown")["done"], 1);
        e.backend().with(|s| {
            assert_eq!(s.pasted[0].1.as_deref(), Some("<p>a <strong>bold</strong> word</p>\n"));
            assert_eq!(s.clipboard.0.as_deref(), Some("before"));
            assert_eq!(s.clipboard.1.as_deref(), Some("<b>before</b>"));
            s.clipboard_during_paste = Some((Some("user's own copy".into()), None));
        });
        let changed = paste("other", "text");
        assert_eq!(changed["done"], 1);
        assert!(changed["warnings"][0].as_str().unwrap().contains("newer selection"));
        e.backend().with(|s| {
            assert_eq!(s.pasted[1].0.as_deref(), Some("other"));
            assert_eq!(s.clipboard.0.as_deref(), Some("user's own copy"));
        });
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn invalid_arguments_fail_before_resolving_the_target_or_touching_the_desktop() {
        let engine = Engine::new(FakeBackend::new(), EngineConfig::default());
        for (name, arguments, message) in [
            ("desktop_windows", json!({"waitMs": 10_001}), "waitMs"),
            ("desktop_windows", json!({"titlePattern": "["}), "titlePattern"),
            ("desktop_windows", json!({"title":"Notes", "titlePattern":"."}), "cannot be combined"),
            ("desktop_screenshot", json!({"display":"all", "saveTo":"relative.png"}), "absolute"),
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
