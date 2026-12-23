//! Builds: show one, wait for it, and find out why it failed.

mod diagnose;
mod show;
mod view;
mod wait;

use oore_contract::{Build, BuildStatus};

pub use diagnose::{DiagnoseBuild, Diagnosis};
pub use show::ShowBuild;
pub use wait::{WaitForBuild, Waited};

fn is_finished(status: &str) -> bool {
    status
        .parse::<BuildStatus>()
        .is_ok_and(BuildStatus::is_terminal)
}

/// Whether there is a failure to explain.
fn is_failure(status: &str) -> bool {
    matches!(status, "failed" | "timed_out")
}

/// One line for where a build stands, such as "Build #12 succeeded, in
/// store review".
pub fn headline(build: &Build) -> String {
    let mut line = format!(
        "Build #{} {}",
        build.build_number,
        build.status.replace('_', " ")
    );
    if let Some(outcome) = build.release_outcome {
        line.push_str(&format!(", {}", outcome.phrase()));
    }
    line
}
