//! `run` and `plans`: saved plans from a shell, a key binding or a timer,
//! with no model and no MCP client involved.

use std::process::ExitCode;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::backend::PlatformBackend;
use crate::cancel::CancelToken;
use crate::engine::{Engine, EngineConfig, ToolError};
use crate::plans::Store;
use crate::tools;

const USAGE: u8 = 2;

fn usage(message: &str) -> ExitCode {
    eprintln!("{message}\n\nUsage: a11y-autopilot run <plan> [variable=value ...]\n       a11y-autopilot plans [delete <plan>]");
    ExitCode::from(USAGE)
}

fn failed(error: &ToolError) -> ExitCode {
    eprintln!("{}: {}", error.code, error.message);
    ExitCode::FAILURE
}

/// `run <plan> [variable=value ...]`: prints the result of the run as JSON and
/// succeeds only when every item passed.
pub fn run(mut args: impl Iterator<Item = String>) -> ExitCode {
    let Some(plan) = args.next() else {
        return usage("run: name a saved plan");
    };
    let mut vars = Map::new();
    for arg in args {
        let Some((name, value)) = arg.split_once('=') else {
            return usage(&format!("run: expected variable=value, got '{arg}'"));
        };
        vars.insert(name.into(), json!(value));
    }
    let engine = Arc::new(Engine::new(PlatformBackend::new(), EngineConfig::default()));
    let call = json!({ "plan": plan, "vars": vars });
    let result = tools::call_session(&engine, "desktop_run", &call, &CancelToken::new())
        .and_then(|output| output.structured)
        .expect("desktop_run returns a structured result");
    engine.held.shutdown();
    println!("{result}");
    if result["total"].is_u64() && result["done"] == result["total"] && result.get("stopped").is_none() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// `plans` lists the saved plans with the default values of their variables;
/// `plans delete <plan>` removes one.
pub fn plans(args: impl Iterator<Item = String>) -> ExitCode {
    let store = Store::new(EngineConfig::default().plans_dir);
    let args: Vec<String> = args.collect();
    let done = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => list(&store),
        ["delete", name] => store.delete(name),
        _ => return usage("plans: unexpected arguments"),
    };
    done.map_or_else(|e| failed(&e), |()| ExitCode::SUCCESS)
}

fn list(store: &Store) -> Result<(), ToolError> {
    for name in store.names()? {
        let vars = match store.load(&name) {
            Ok(plan) => plan.get("vars").and_then(Value::as_object).map(|vars| {
                vars.iter().map(|(name, value)| format!("  {name}={value}")).collect()
            }),
            Err(e) => Some(format!("  ({})", e.message)),
        };
        println!("{name}{}", vars.unwrap_or_default());
    }
    Ok(())
}
