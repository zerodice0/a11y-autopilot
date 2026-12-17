//! `a11y-autopilot`: an MCP server that operates desktop applications through
//! accessibility APIs only (macOS AX, Linux AT-SPI2).
//!
//! The crate is split into a platform independent engine (plan execution,
//! condition waits, safety policy, input lock, reference management) and a
//! platform backend behind the [`backend::Backend`] trait. Nothing here
//! synthesizes keyboard or pointer events: every operation goes through an
//! accessibility action, value or text interface.

pub mod backend;
pub mod browser;
pub mod cancel;
pub mod engine;
pub mod lock;
pub mod mcp;
pub mod roles;
pub mod safety;
pub mod setup;
pub mod tools;
