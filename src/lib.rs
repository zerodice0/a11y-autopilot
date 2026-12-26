//! `a11y-autopilot`: an MCP server that operates desktop applications through
//! accessibility APIs (macOS AX, Linux AT-SPI2).
//!
//! The crate is split into a platform independent engine (plan execution,
//! condition waits, safety policy, input lock, reference management) and a
//! platform backend behind the [`backend::Backend`] trait. Operations go
//! through an accessibility action, value or text interface. Only a step that
//! asks for it (`click`, `key`, `type` with `takeover: true`) sends real
//! keyboard or pointer events, as a takeover session that shows a banner while
//! it lasts (see [`backend::takeover`]).

pub mod backend;
pub mod banner;
pub mod browser;
pub mod cancel;
pub mod cli;
pub mod engine;
pub mod image;
pub mod keys;
pub mod lock;
pub mod mcp;
#[doc(hidden)]
pub mod overlay;
mod plans;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod private;
mod policy;
#[doc(hidden)]
pub mod release_guard;
pub mod roles;
pub mod safety;
pub mod setup;
pub mod tools;
