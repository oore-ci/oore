//! Builds: start them, follow them, and find out why they failed.

mod diagnose;
mod files;
pub(crate) mod find;
mod list;
mod log;
mod show;
mod start;
mod view;
mod wait;

use oore_contract::{Build, BuildApprovalState, BuildStatus};

pub use diagnose::DiagnoseBuild;
pub use files::{GetInstallLinks, ListArtifacts};
pub use find::resolve_to_end;
pub(crate) use find::{calls_to_find_a_build, resolve};
pub use list::ListBuilds;
pub use log::ReadBuildLog;
pub use show::ShowBuild;
pub use start::{CancelBuild, RerunBuild, RetryStep, RunBuild, SendBuild, platform};
pub use wait::{WaitForBuild, Waited};

/// Whether the build has ended, however it did.
pub fn is_finished(status: &str) -> bool {
    status
        .parse::<BuildStatus>()
        .is_ok_and(BuildStatus::is_terminal)
}

/// Whether there is a failure to explain.
fn is_failure(status: &str) -> bool {
    matches!(status, "failed" | "timed_out")
}

/// Whether no runner takes the build until someone approves it.
pub fn is_held(build: &Build) -> bool {
    !is_finished(&build.status)
        && build
            .approval
            .as_ref()
            .is_some_and(|approval| approval.state == BuildApprovalState::Pending)
}

/// How to let a held build go, or nothing when it is not held.
fn held_line(build: &Build) -> Option<String> {
    is_held(build).then(|| {
        format!(
            "It waits for approval. Answer with `oore build approve {id}` or `oore build reject {id}`.\n",
            id = build.id
        )
    })
}

/// One line for where a build stands, such as "Build #12 succeeded, in
/// store review".
pub fn headline(build: &Build) -> String {
    let mut line = format!(
        "Build #{} {}",
        build.build_number,
        build.status.replace('_', " ")
    );
    if is_held(build) {
        line.push_str(", waiting for approval");
    }
    if let Some(outcome) = build.release_outcome {
        line.push_str(&format!(", {}", outcome.phrase()));
    }
    line
}
