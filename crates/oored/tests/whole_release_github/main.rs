//! Whole releases against the GitHub stand-in: connecting GitHub with the
//! app-manifest flow, builds started by its webhooks, and what Oore reports
//! back on the commit, driven through Oore's public HTTP API only.
//!
//! The harness is the one of `tests/whole_release`.

#[path = "../whole_release/api.rs"]
#[allow(dead_code, reason = "shared with the other whole-release targets")]
mod api;
#[path = "../whole_release/fixtures.rs"]
#[allow(dead_code, reason = "shared with the other whole-release targets")]
mod fixtures;
#[path = "../whole_release/harness.rs"]
#[allow(dead_code, reason = "shared with the other whole-release targets")]
mod harness;

mod changes;
mod connect;
mod reports;
mod source;
mod triggers;
mod trouble;
mod world;
