use std::io::{self, BufReader};
use std::process::ExitCode;
use std::sync::Arc;

use a11y_autopilot::backend::PlatformBackend;
use a11y_autopilot::engine::{Engine, EngineConfig};
use a11y_autopilot::mcp;

const USAGE: &str =
    "a11y-autopilot: MCP server (stdio) that drives desktop apps through accessibility APIs.

Usage: a11y-autopilot [--help | --version]

Without arguments the server speaks MCP (JSON-RPC 2.0, one message per line) on
stdin/stdout. Register it in an MCP client as a stdio server; see README.md.

Environment:
  A11Y_AUTOPILOT_LOCK_FILE   input lock path (default ~/.cache/a11y-autopilot/input.lock)";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => {}
        Some("--version" | "-V") => {
            println!("{} {}", mcp::SERVER_NAME, mcp::SERVER_VERSION);
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            eprintln!("unknown argument '{other}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
    }

    let engine = Arc::new(Engine::new(PlatformBackend::new(), EngineConfig::default()));
    let stdin = BufReader::new(io::stdin());
    match mcp::serve(engine, stdin, io::stdout()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}: {e}", mcp::SERVER_NAME);
            ExitCode::FAILURE
        }
    }
}
