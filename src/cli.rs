//! `run` and `plans`: saved plans from a shell, a key binding or a timer,
//! with no model and no MCP client involved.

use std::process::ExitCode;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::backend::PlatformBackend;
use crate::cancel::CancelToken;
use crate::engine::{Engine, EngineConfig, ToolError};
use crate::plans::{Kind, Store};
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
    let cfg = EngineConfig::default();
    let store = Store::new(&cfg.plans_dir);
    let saved = match store.load(&plan) {
        Ok(saved) => saved,
        Err(e) => {
            println!("{}", json!({"error": e.code, "message": e.message}));
            return ExitCode::FAILURE;
        }
    };
    let call = json!({ "plan": plan, "vars": vars });
    let cancel = CancelToken::new();
    let tool = saved.kind.tool();
    let output = match saved.kind {
        Kind::Desktop => {
            let engine = Arc::new(Engine::new(PlatformBackend::new(), cfg));
            let output = tools::call_session(&engine, tool, &call, &cancel);
            engine.held.shutdown();
            output
        }
        Kind::Browser => Some(crate::browser::tools::replay(&call, &cancel)),
    };
    let result = output.and_then(|output| output.structured).expect("plan result is structured");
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
            Ok(plan) => plan.args.get("vars").and_then(Value::as_object).map(|vars| {
                vars.iter().map(|(name, value)| format!("  {name}={value}")).collect()
            }),
            Err(e) => Some(format!("  ({})", e.message)),
        };
        println!("{name}{}", vars.unwrap_or_default());
    }
    Ok(())
}
