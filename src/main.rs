use std::io::{self, BufReader};
use std::process::ExitCode;
use std::sync::Arc;

use a11y_autopilot::backend::PlatformBackend;
use a11y_autopilot::banner;
use a11y_autopilot::browser;
use a11y_autopilot::engine::{Engine, EngineConfig};
use a11y_autopilot::mcp;
use a11y_autopilot::setup::{self, Command};

const USAGE: &str =
    "a11y-autopilot: MCP server (stdio) that drives desktop apps through accessibility APIs.

Usage: a11y-autopilot [install [--allow-input | --java [--all-apps]] | uninstall [--java] | status [--java] | native-host | run <plan> [variable=value ...] | plans [delete <plan>] | banner | --help | --version]

Without arguments the server speaks MCP (JSON-RPC 2.0, one message per line) on
stdin/stdout. Register it in an MCP client as a stdio server; see README.md.

Commands:
  run         Run a plan that desktop_run saved with saveAs, without a model. variable=value
              replaces a default of the plan. Prints the result as JSON; exits with status 0
              only when every item passed.
  plans       List the saved plans and their variables, or delete one.
  install     Linux: let the desktop portal recognize this server and allow it to take
              screenshots without a confirmation prompt (a desktop entry and a stored
              permission). macOS: show which permissions this process inherited and where
              to grant the missing ones.
              --allow-input (Linux/KDE): also authorize keyboard and pointer takeover
              without a portal prompt. By default install does not authorize input;
              choose whether to allow it in the desktop prompt on first use.
              --java (Linux): install only the optional Swing/AWT accessibility bridge;
              desktop_open enables it for Java apps. --all-apps enables it for all JVMs
              at the next login (JVMs will print Picked up JAVA_TOOL_OPTIONS).
  uninstall   Linux: remove what install created. --java removes only the Java bridge.
              macOS: nothing to remove.
  status      Show what install sets up and whether it is in place. On Linux, also check
              the accessibility bus. Exit with status 1 when required desktop setup is
              missing or the accessibility bus is unavailable.
              --java reports only on the Java bridge.
  native-host The browser relay: the process Chrome starts for the a11y-autopilot extension.
              Chrome runs it; there is no need to run it by hand. install and uninstall also
              register and remove it with Chrome (the native messaging host manifest).
  banner      Internal: the server starts this to show the takeover banner on every screen
              while a plan sends real keyboard and pointer input. It runs until its stdin
              closes. Not meant to be started by hand.

Environment:
  A11Y_AUTOPILOT_ALLOW_AUDIO          set to 1 to enable system playback recording (default off)
  A11Y_AUTOPILOT_ALLOW_SECURE_INPUT   set to 1 to allow writes to explicit password fields (never reads)
                                      and input during macOS Secure Event Input (Esc is not observable)
  A11Y_AUTOPILOT_TAKEOVER             refuse, fallback, foreground, or always (default: explicit per step)
  A11Y_AUTOPILOT_LOCK_FILE            input lock path (default ~/.cache/a11y-autopilot/input.lock)
  A11Y_AUTOPILOT_RELAY_SOCKET         browser relay socket (default ~/.cache/a11y-autopilot/relay.sock)
  A11Y_AUTOPILOT_NATIVE_HOSTS_DIR     where install writes the native messaging host manifest
                                      (default: the Chrome profile directory of the user)";

#[cfg(target_os = "linux")]
fn private_generation(value: Option<String>) -> Option<u64> {
    value?
        .parse::<std::num::NonZeroU64>()
        .ok()
        .map(std::num::NonZeroU64::get)
}

/// Only for the commands that drive the user's desktop. The internal ones are
/// started by a server and work with the environment it gives them.
fn adopt_desktop_session() {
    #[cfg(target_os = "linux")]
    a11y_autopilot::backend::linux::session_env::adopt();
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let command = match args.next().as_deref() {
        None => {
            adopt_desktop_session();
            None
        }
        Some("--version" | "-V") => {
            println!("{} {}", mcp::SERVER_NAME, mcp::SERVER_VERSION);
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some("native-host") => {
            let origin = args.next();
            return browser::host::run(origin.as_deref());
        }
        // Chrome starts a native host with the origin of the extension as its argument.
        Some(origin) if origin.starts_with("chrome-extension://") => {
            return browser::host::run(Some(origin));
        }
        Some("run") => {
            adopt_desktop_session();
            return a11y_autopilot::cli::run(args);
        }
        Some("plans") => return a11y_autopilot::cli::plans(args),
        Some("install") => Some(Command::Install),
        Some("uninstall") => Some(Command::Uninstall),
        Some("status") => Some(Command::Status),
        Some(banner::SUBCOMMAND) => {
            return banner::run_child(args.next().as_deref() == Some("--worker"));
        }
        Some(a11y_autopilot::release_guard::SUBCOMMAND) => {
            return a11y_autopilot::release_guard::run_child();
        }
        Some(a11y_autopilot::overlay::SUBCOMMAND) => return a11y_autopilot::overlay::run_child(),
        #[cfg(target_os = "linux")]
        Some(a11y_autopilot::backend::CLIPBOARD_PROVIDER) => {
            return a11y_autopilot::backend::linux::run_clipboard_provider();
        }
        #[cfg(target_os = "macos")]
        Some(a11y_autopilot::backend::CLIPBOARD_PROVIDER) => {
            return a11y_autopilot::backend::macos::run_clipboard_provider();
        }
        #[cfg(target_os = "linux")]
        Some(a11y_autopilot::backend::linux::X11_BACKGROUND_GUARD) => {
            return a11y_autopilot::backend::linux::run_x11_background_guard();
        }
        #[cfg(target_os = "linux")]
        Some(a11y_autopilot::backend::linux::X11_KEYMAP_GUARD) => {
            return a11y_autopilot::backend::linux::run_x11_keymap_guard();
        }
        #[cfg(target_os = "linux")]
        Some(a11y_autopilot::backend::linux::HELD_INPUT_WORKER) => {
            return a11y_autopilot::backend::linux::run_held_input_worker(args.next().as_deref());
        }
        #[cfg(target_os = "linux")]
        Some(a11y_autopilot::private::GUARDIAN) => {
            return private_generation(args.next())
                .map_or(ExitCode::FAILURE, a11y_autopilot::private::guard_session);
        }
        #[cfg(target_os = "linux")]
        Some(a11y_autopilot::private::SUPERVISOR) => {
            let (Some(generation), Some(runtime)) = (private_generation(args.next()), args.next())
            else {
                return ExitCode::FAILURE;
            };
            return a11y_autopilot::private::supervise(generation, std::path::Path::new(&runtime));
        }
        #[cfg(target_os = "linux")]
        Some(a11y_autopilot::private::WORKER) => {
            let Some(generation) = private_generation(args.next()) else {
                return ExitCode::FAILURE;
            };
            a11y_autopilot::private::enter_worker(generation);
            None
        }
        Some(other) => {
            eprintln!("unknown argument '{other}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Some(command) = command {
        let mut extra = args.next();
        #[cfg(target_os = "linux")]
        if extra.as_deref() == Some("--java") {
            extra = args.next();
            let all_apps = command == Command::Install && extra.as_deref() == Some("--all-apps");
            if all_apps {
                extra = args.next();
            }
            if let Some(extra) = extra {
                eprintln!("unexpected argument '{extra}'\n\n{USAGE}");
                return ExitCode::from(2);
            }
            return setup::run_java(command, all_apps);
        }
        let allow_input = cfg!(target_os = "linux")
            && command == Command::Install
            && extra.as_deref() == Some("--allow-input");
        if allow_input {
            extra = args.next();
        }
        if let Some(extra) = extra {
            eprintln!("unexpected argument '{extra}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
        return setup::run(command, allow_input);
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
