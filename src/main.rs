use std::io::{self, BufReader};
use std::process::ExitCode;
use std::sync::Arc;

use a11y_autopilot::backend::PlatformBackend;
use a11y_autopilot::banner;
use a11y_autopilot::engine::{Engine, EngineConfig};
use a11y_autopilot::mcp;
use a11y_autopilot::setup::{self, Command};

const USAGE: &str =
    "a11y-autopilot: MCP server (stdio) that drives desktop apps through accessibility APIs.

Usage: a11y-autopilot [install | uninstall | status | banner | --help | --version]

Without arguments the server speaks MCP (JSON-RPC 2.0, one message per line) on
stdin/stdout. Register it in an MCP client as a stdio server; see README.md.

Commands:
  install     Linux: let the desktop portal recognize this server and allow it to take
              screenshots without a confirmation prompt (a desktop entry and a stored
              permission). macOS: show which permissions this process inherited and where
              to grant the missing ones.
  uninstall   Linux: remove what install created. macOS: nothing to remove.
  status      Show what install sets up and whether it is in place. Exits with status 1 when
              something is missing.
  banner      Internal: the server starts this to show the takeover banner on every screen
              while a plan sends real keyboard and pointer input. It runs until its stdin
              closes. Not meant to be started by hand.

Environment:
  A11Y_AUTOPILOT_LOCK_FILE   input lock path (default ~/.cache/a11y-autopilot/input.lock)";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let command = match args.next().as_deref() {
        None => None,
        Some("--version" | "-V") => {
            println!("{} {}", mcp::SERVER_NAME, mcp::SERVER_VERSION);
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some("install") => Some(Command::Install),
        Some("uninstall") => Some(Command::Uninstall),
        Some("status") => Some(Command::Status),
        Some(banner::SUBCOMMAND) => return banner::run_child(),
        Some(other) => {
            eprintln!("unknown argument '{other}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Some(command) = command {
        if let Some(extra) = args.next() {
            eprintln!("unexpected argument '{extra}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
        return setup::run(command);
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
