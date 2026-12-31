//! Whole releases, end to end: the real `oored` and a real `oore runner` as
//! child processes, driven only through Oore's public HTTP API as the web
//! app and the CLI drive it, with stand-ins (`oore-fakes`) where Google,
//! Apple, GitHub and GitLab would be.
//!
//! Each test has its own daemon in its own folder, so they run side by side.
//! `OORE_WHOLE_RELEASE_KEEP=1` keeps the folders for a look afterwards.

mod android_release;
mod api;
mod build;
mod fixtures;
mod harness;
mod setup;
mod validate;
