//! Whole releases from GitLab: the real `oored` and a real `oore runner`
//! against the GitLab stand-in of `oore-fakes`, driven through Oore's
//! public HTTP API and through the webhooks GitLab sends.
//!
//! Each test has its own GitLab and its own daemon. The runner checks the
//! code out with the real `git`, through Oore, from the stand-in.

#[path = "../whole_release/api.rs"]
#[allow(dead_code, reason = "shared with the other whole-release targets")]
mod api;
#[path = "../whole_release/fixtures.rs"]
#[allow(dead_code, reason = "shared with the other whole-release targets")]
mod fixtures;
#[path = "../whole_release/harness.rs"]
#[allow(dead_code, reason = "shared with the other whole-release targets")]
mod harness;

mod connect;
mod lab;
mod oauth;
mod statuses;
mod trouble;
mod webhooks;
