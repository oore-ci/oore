//! Whole releases against the Google stand-in: what happens after an upload
//! (staged rollouts, Play Console changes, vitals) and what Firebase and
//! Crashlytics show, driven through Oore's public HTTP API only.
//!
//! The harness is the one of `tests/whole_release`.

// Not every helper of the shared harness is used here.
#[allow(dead_code)]
#[path = "../whole_release/api.rs"]
mod api;
#[allow(dead_code)]
#[path = "../whole_release/fixtures.rs"]
mod fixtures;
#[allow(dead_code)]
#[path = "../whole_release/harness.rs"]
mod harness;

mod common;
mod connect;
mod crashlytics;
mod installs;
mod pictures;
mod queue;
mod rollout;
mod sweep;
mod vitals;
