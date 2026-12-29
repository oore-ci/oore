//! Whole releases to the App Store: the real `oored` driven through its
//! public HTTP API, with the App Store Connect stand-in (`oore-fakes`) where
//! Apple would be.
//!
//! The runner's upload itself (`xcrun altool`) cannot run here yet: a
//! runner only uploads an IPA it signed, and it only signs on a Mac. So a
//! test plays the runner for that one build, over the runner's own protocol
//! (`runner`), and plays `altool` against the stand-in's upload route.
//! Everything after the upload is the daemon's, and is what these tests are
//! about.
//!
//! Ignored tests are of two kinds, told apart by their reason:
//! - "slow: waits for the App Store monitor": right, and one to three
//!   minutes long, because the daemon reads App Store Connect on a 60-second
//!   timer that nothing in its API can hurry. They pass, side by side, with
//!   `cargo test -p oored --test whole_release_apple monitor:: -- --ignored`.
//! - "Oore bug, not fixed" / "Oore does not survive this": they fail until
//!   the bug named in the reason is fixed.

#[allow(dead_code, reason = "shared with the whole_release target")]
#[path = "../whole_release/api.rs"]
mod api;
#[allow(dead_code, reason = "shared with the whole_release target")]
#[path = "../whole_release/fixtures.rs"]
mod fixtures;
#[allow(dead_code, reason = "shared with the whole_release target")]
#[path = "../whole_release/harness.rs"]
mod harness;

mod adopt;
mod asc;
mod console;
mod keys;
mod monitor;
#[cfg(target_os = "linux")]
mod real_upload;
mod runner;
mod stage;
mod upload;
mod xcrun;
