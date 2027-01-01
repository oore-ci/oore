//! Whole releases to the App Store: the real `oored` driven through its
//! public HTTP API, with the App Store Connect stand-in (`oore-fakes`) where
//! Apple would be.
//!
//! The upload is tested two ways. In `real_upload` the real runner builds a
//! stand-in IPA and calls `xcrun altool`, which is a script of the test
//! (`xcrun`). Elsewhere a test plays the runner for the build, over the
//! runner's own protocol (`runner`), which is quicker and lets a test stop
//! half way. Everything after the upload is the daemon's: its App Store
//! monitor, which a new upload and every release control wake at once.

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
mod real_upload;
mod runner;
mod screenshots;
mod stage;
mod sweep;
mod upload;
mod xcrun;
