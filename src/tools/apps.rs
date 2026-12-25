//! Discovering and opening applications.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use super::{check_cancelled, input_lock, poll, Args, ToolResult};
use crate::backend::{AppInfo, Backend, InstalledApp, OpenRequest, Opened};
use crate::cancel::CancelToken;
use crate::engine::find::WindowFilter;
use crate::engine::{Engine, ToolError, WindowRow};
use crate::safety;
use crate::tools::args::invalid;
use crate::tools::ToolOutput;

pub(super) fn apps<B: Backend>(engine: &Engine<B>, args: &Args<'_>) -> ToolResult {
    args.only(&["query", "runningOnly", "limit"])?;
    let query = args.text("query")?.map(|q| q.trim().to_lowercase());
    let running_only = args.boolean("runningOnly")?.unwrap_or(false);
    let limit = args.uint("limit", 1, usize::MAX as u64)?.unwrap_or(50) as usize;
    let apps: Vec<_> = engine
        .backend()
        .installed_apps()?
        .iter()
        .filter(|a| !running_only || a.pid.is_some())
        .filter(|a| {
            query
                .as_ref()
                .is_none_or(|q| app_names(a).any(|s| s.to_lowercase().contains(q)))
        })
        .filter(|a| forbidden(a).is_none())
        .take(limit)
        .map(installed_row)
        .collect();
    Ok(ToolOutput::json(json!({ "apps": apps }), false))
}

#[cfg(target_os = "linux")]
pub(crate) fn validate_private_open(value: &Value) -> Result<(), ToolError> {
    let args = Args::parse(value, "arguments")?;
    args.only(&["app", "item", "reveal", "activate", "waitMs", "private"])?;
    if args.nonempty("app")?.is_none() || args.boolean("reveal")?.unwrap_or(false) {
        return Err(invalid(
            "private: true requires an explicit app and does not support reveal",
        ));
    }
    if let Some(item) = args.nonempty("item")? {
        let home = std::env::var("HOME").ok();
        open_item(item, home.as_deref())?;
    }
    refuse_activation(crate::policy::Policy::server().takeover, args.boolean("activate")?.unwrap_or(false))?;
    args.uint("waitMs", 0, 10_000)?;
    Ok(())
}

fn refuse_activation(takeover: crate::policy::Takeover, activates: bool) -> Result<(), ToolError> {
    if activates && takeover == crate::policy::Takeover::Refuse {
        return Err(ToolError::new("takeover_refused", crate::policy::TAKEOVER_REFUSAL));
    }
    Ok(())
}

pub(super) fn open<B: Backend>(
    engine: &Engine<B>,
    args: &Args<'_>,
    cancel: &CancelToken,
) -> ToolResult {
    args.only(&["app", "item", "reveal", "activate", "waitMs", "private"])?;
    if args.boolean("private")?.unwrap_or(false) {
        return Err(ToolError::new(
            "private_session_unavailable",
            "private desktops require the Linux MCP server",
        ));
    }
    let app = args.nonempty("app")?;
    let raw_item = args.nonempty("item")?;
    let activate = args.boolean("activate")?.unwrap_or(false);
    let reveal = args.boolean("reveal")?.unwrap_or(false);
    refuse_activation(engine.takeover_policy(), activate || reveal)?;
    let wait = args.uint("waitMs", 0, 10_000)?.unwrap_or(3_000);
    if app.is_none() && raw_item.is_none() {
        return Err(invalid("give app, item, or both"));
    }
    let home = std::env::var_os("HOME");
    let home = home.as_deref().and_then(|s| s.to_str());
    let item = raw_item.map(|item| open_item(item, home)).transpose()?;
    if reveal && (app.is_some() || !item.as_deref().is_some_and(|s| Path::new(s).is_absolute())) {
        return Err(invalid(
            "reveal needs a file or folder in item and no app override",
        ));
    }
    let app = app
        .map(|q| {
            let q = expand_home(q, home, "app")?;
            if Path::new(&q).is_absolute() {
                if let Some(app) = engine.backend().installed_app_at_path(&q)? {
                    return if forbidden(&app).is_some() {
                        Err(forbidden_app(&q))
                    } else {
                        Ok(app)
                    };
                }
            }
            choose_app(engine.backend().installed_apps()?, &q)
        })
        .transpose()?;
    let request = match (item, app) {
        (Some(item), with) => OpenRequest::Item {
            item,
            with,
            reveal,
            activate,
        },
        (None, Some(app)) => OpenRequest::App { app, activate },
        (None, None) => unreachable!("app or item was validated"),
    };
    let app = match &request {
        OpenRequest::App { app, .. } => Some(app),
        OpenRequest::Item { with, .. } => with.as_ref(),
    };
    let _lock = input_lock(engine, cancel)?;
    let watch = (wait != 0).then(|| engine.backend().watch_windows()).flatten();
    let before_filter = WindowFilter {
        #[cfg(target_os = "macos")]
        app: app.map(|app| app.id.clone()),
        ..WindowFilter::default()
    };
    let before: HashMap<_, _> = engine
        .find_windows(&before_filter)?
        .into_iter()
        .map(|(id, w)| (id, w.title))
        .collect();
    check_cancelled(cancel)?;
    let Opened {
        app: opened,
        notice,
    } = engine.backend().open(&request)?;
    if let Some(actual) = &opened {
        if let Some(reason) = safety::forbidden_reason(actual) {
            return Err(ToolError::new("forbidden_app", reason));
        }
    }
    let named_id = app.map(|a| a.id.as_str());
    let known_app = opened.is_some() || named_id.is_some();
    let after_filter = WindowFilter {
        #[cfg(target_os = "macos")]
        app: opened
            .as_ref()
            .map(|app| app.app_id().to_owned())
            .or(before_filter.app),
        ..WindowFilter::default()
    };
    let windows = poll(Duration::from_millis(wait), watch, cancel, |expired| {
        let windows = engine.find_windows(&after_filter)?;
        let same_app = |a: &AppInfo| -> bool {
            if let Some(actual) = &opened {
                if actual.pid != 0 {
                    if actual.pid == a.pid {
                        return true;
                    }
                    #[cfg(target_os = "linux")]
                    if crate::backend::linux::shares_java_launch_group(actual.pid, a) {
                        return true;
                    }
                    actual
                        .bundle_id
                        .as_deref()
                        .is_some_and(|id| a.matches_exact(id))
                } else {
                    a.matches_exact(actual.app_id())
                }
            } else if let Some(id) = named_id {
                a.matches_exact(id)
                    || app.is_some_and(|named| {
                        named.pid == Some(a.pid) || a.matches_exact(&named.name)
                    })
            } else {
                true
            }
        };
        let new: Vec<_> = windows
            .iter()
            .filter(|(id, w)| known_app && !before.contains_key(id) && same_app(&w.app))
            .collect();
        if new.is_empty() && !expired && known_app {
            return Ok(None);
        }
        // If the app was reused rather than creating a new window, report its
        // existing windows only after the wait. Never attribute another app's
        // concurrently opened window to this launch when the handler is known.
        let selected: Vec<_> = if !new.is_empty() {
            new
        } else if known_app {
            windows.iter().filter(|(_, w)| same_app(&w.app)).collect()
        } else {
            Vec::new()
        };
        let refs: Vec<_> = selected.iter().map(|(_, w)| w).collect();
        let states = engine.backend().window_states(&refs);
        let rows = selected
            .into_iter()
            .zip(states)
            .map(|((id, w), state)| {
                let mut row = WindowRow::from_info(*id, w, state).to_json();
                row["new"] = json!(!before.contains_key(id));
                if before.get(id).is_some_and(|title| *title != w.title) {
                    row["titleChanged"] = json!(true);
                }
                row
            })
            .collect::<Vec<_>>();
        Ok(Some(rows))
    })?;
    let mut result = json!({ "windows": windows });
    if crate::engine::handles::is_private() {
        result["private"] = json!(true);
    }
    if let Some(notice) = notice {
        result["note"] = json!(notice);
    }
    match (opened, app) {
        (Some(actual), named) => {
            let mut row =
                json!({ "id": actual.app_id(), "name": actual.name, "running": actual.pid != 0 });
            if let Some(app) =
                named.filter(|a| actual.matches_exact(&a.id) || actual.matches_exact(&a.name))
            {
                row["id"] = json!(app.id);
                row["path"] = json!(app.path);
            }
            if actual.pid != 0 {
                row["pid"] = json!(actual.pid);
            }
            result["app"] = row;
        }
        (None, Some(app)) => result["app"] = installed_row(app),
        (None, None) => {}
    }
    Ok(ToolOutput::json(result, false))
}

fn installed_row(a: &InstalledApp) -> Value {
    let mut row = json!({ "id": a.id, "name": a.name, "path": a.path, "running": a.pid.is_some() });
    if let Some(pid) = a.pid {
        row["pid"] = json!(pid);
    }
    row
}

fn app_names(a: &InstalledApp) -> impl Iterator<Item = &str> {
    [a.id.as_str(), &a.name, &a.path]
        .into_iter()
        .chain(a.aliases.iter().map(String::as_str))
}

fn forbidden(a: &InstalledApp) -> Option<&'static str> {
    safety::forbidden_reason(&AppInfo {
        name: a.name.clone(),
        bundle_id: Some(a.id.clone()),
        process: Path::new(&a.path)
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or(&a.id)
            .to_owned(),
        pid: a.pid.unwrap_or(0),
        aliases: a.aliases.clone(),
        handle: String::new(),
    })
}

fn choose_app(mut apps: Vec<InstalledApp>, query: &str) -> Result<InstalledApp, ToolError> {
    let folded = query.to_lowercase();
    let score = |app: &InstalledApp| {
        if app.id.to_lowercase() == folded || app.path.to_lowercase() == folded {
            3
        } else if Path::new(query).is_absolute() {
            0
        } else if app.name.to_lowercase() == folded
            || app.aliases.iter().any(|s| s.to_lowercase() == folded)
        {
            2
        } else if app_names(app).any(|s| s.to_lowercase().contains(&folded)) {
            1
        } else {
            0
        }
    };
    let best = apps.iter().map(score).max().unwrap_or(0);
    if best == 0 {
        return Err(ToolError::new(
            "app_not_found",
            format!("no installed app matches {query:?}; see desktop_apps"),
        ));
    }
    apps.retain(|a| score(a) == best);
    if apps.iter().any(|a| forbidden(a).is_some()) {
        return Err(forbidden_app(query));
    }
    if apps.len() != 1 {
        let labels: Vec<_> = apps
            .iter()
            .map(|a| format!("{} ({}, {})", a.name, a.id, a.path))
            .collect();
        return Err(ToolError::new(
            "ambiguous_app",
            format!(
                "{query:?} matches several apps; use an exact id or path: {}",
                labels.join(", ")
            ),
        ));
    }
    Ok(apps.pop().unwrap())
}

fn forbidden_app(query: &str) -> ToolError {
    ToolError::new(
        "forbidden_app",
        format!("{query:?}: {}", safety::FORBIDDEN_REASON),
    )
}

fn expand_home(input: &str, home: Option<&str>, field: &str) -> Result<String, ToolError> {
    let suffix = if input == "~" {
        Some("")
    } else {
        input.strip_prefix("~/")
    };
    if let Some(suffix) = suffix {
        let home = home.filter(|s| Path::new(s).is_absolute()).ok_or_else(|| {
            invalid(format!(
                "{field}: home directory is unavailable; give an absolute path"
            ))
        })?;
        return Ok(if suffix.is_empty() {
            home.to_owned()
        } else {
            format!("{}/{suffix}", home.trim_end_matches('/'))
        });
    }
    Ok(input.to_owned())
}

fn open_item(input: &str, home: Option<&str>) -> Result<String, ToolError> {
    if input.contains('\0') {
        return Err(invalid("item: NUL is not valid in a path or URL"));
    }
    if Path::new(input).is_absolute() || input == "~" || input.starts_with("~/") {
        return expand_home(input, home, "item");
    }
    let (scheme, address) = input.split_once(':').filter(|(scheme, _)| {
        let mut bytes = scheme.bytes();
        bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    }).ok_or_else(|| invalid("item: use an absolute path, ~/path, or a URL with a scheme; relative paths are not supported"))?;
    if !scheme.eq_ignore_ascii_case("file") {
        if input.chars().any(char::is_control) {
            return Err(invalid("item: URL must not contain control characters"));
        }
        return Ok(input.to_owned());
    }
    let path = if let Some(address) = address.strip_prefix("//") {
        let (host, path) = address.split_at(address.find('/').unwrap_or(address.len()));
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return Err(invalid(
                "item: file URL must refer to this computer (no remote host)",
            ));
        }
        path
    } else {
        address
    };
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return Err(invalid("item: file URL needs an absolute path and no query or fragment; percent-encode ? and # in the filename"));
    }
    let hex = |b: u8| (b as char).to_digit(16).map(|n| n as u8);
    let mut bytes = path.bytes();
    let mut decoded = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let high = bytes.next().and_then(hex);
            let low = bytes.next().and_then(hex);
            high.zip(low)
                .map(|(hi, lo)| (hi << 4) | lo)
                .ok_or_else(|| invalid("item: invalid percent escape in file URL"))?
        } else {
            byte
        };
        if byte == 0 {
            return Err(invalid("item: NUL is not valid in a file URL"));
        }
        decoded.push(byte);
    }
    String::from_utf8(decoded).map_err(|_| invalid("item: file URL path must decode to UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_absolute_paths_home_paths_and_non_hierarchical_urls() {
        let parse = |s| open_item(s, Some("/home/someone")).unwrap();
        assert_eq!(parse("/a:b"), "/a:b");
        assert_eq!(parse("~/child"), "/home/someone/child");
        assert_eq!(parse("~//child"), "/home/someone//child");
        assert_eq!(parse("mailto:user@example.org"), "mailto:user@example.org");
        assert_eq!(parse("FILE://localhost/with%20space/%23"), "/with space/#");
    }

    #[test]
    fn rejects_paths_and_file_urls_that_cannot_name_a_local_file() {
        for input in [
            "relative/name",
            "./a:b",
            "file:relative",
            "file://host/abc",
            "file:///a%00",
            "file:///abc#def",
            "file:///%FF",
            "file:///%2",
        ] {
            let error = open_item(input, Some("/home/someone")).unwrap_err();
            assert_eq!(error.code, "invalid_arguments", "{input}");
        }
    }
}
