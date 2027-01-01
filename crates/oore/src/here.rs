//! The repository a command runs in, so that a person need not name the app
//! they are working on.

use std::process::Command;
use std::sync::OnceLock;

/// The repository of the current folder's `origin`, such as `zerodha/kite`.
pub(crate) fn repository() -> Option<&'static str> {
    static REPOSITORY: OnceLock<Option<String>> = OnceLock::new();
    REPOSITORY
        .get_or_init(|| {
            let origin = Command::new("git")
                .args(["remote", "get-url", "origin"])
                .stderr(std::process::Stdio::null())
                .output()
                .ok()?;
            let origin = String::from_utf8(origin.stdout).ok()?;
            full_name(origin.trim()).map(str::to_string)
        })
        .as_deref()
}

/// Whether the current folder is in a Git repository, known to a host or not.
pub(crate) fn is_repository() -> bool {
    Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The path of a remote on its host, without `.git`: every group of a GitLab
/// project, and both parts of a GitHub one.
fn full_name(remote: &str) -> Option<&str> {
    let path = match remote.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        // `git@github.com:zerodha/kite.git`
        None => remote.split_once('@')?.1.split_once(':')?.1,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    path.contains('/').then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_remote_names_its_repository() {
        for remote in [
            "https://github.com/zerodha/kite",
            "https://user:secret@github.com/zerodha/kite.git",
            "ssh://git@github.com:22/zerodha/kite.git",
            "git@github.com:zerodha/kite.git",
        ] {
            assert_eq!(full_name(remote), Some("zerodha/kite"), "{remote}");
        }
        assert_eq!(
            full_name("git@gitlab.example.com:mobile/apps/kite.git"),
            Some("mobile/apps/kite")
        );
        assert_eq!(full_name("../kite.git"), None);
        assert_eq!(full_name(""), None);
    }
}
