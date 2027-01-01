//! Repositories that exist twice: as real git repositories on this machine,
//! which a runner can check out, and at the GitHub stand-in, with the same
//! commits under the same names.
//!
//! Oore tells a runner to clone a GitHub repository from
//! `https://github.com/<owner>/<name>.git`, and no setting points that
//! elsewhere. The runner's git does have one: a `url.<base>.insteadOf` rule,
//! as a mirror behind a firewall uses. The tests give the runner a git
//! config that sends `https://github.com/` to a folder of this machine.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::atomic::{AtomicUsize, Ordering};

use oore_fakes::github::{Commit, GitHub, Pushed};

use crate::world::Gate;

/// The folder that stands where `https://github.com/` is for a runner's git.
pub struct Mirror {
    dir: tempfile::TempDir,
}

impl Mirror {
    pub fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("wr-gh-")
            .tempdir()
            .expect("create the mirror's folder");
        let root = fs::canonicalize(dir.path()).expect("resolve the mirror's folder");
        // A runner fetches one commit by its name, which git serves from a
        // folder only when told to.
        let config = format!(
            "[url \"file://{}/\"]\n\tinsteadOf = https://github.com/\n[uploadpack]\n\tallowAnySHA1InWant = true\n",
            root.display()
        );
        fs::write(root.join("gitconfig"), config).expect("write the git config");
        Self { dir }
    }

    fn root(&self) -> PathBuf {
        fs::canonicalize(self.dir.path()).expect("resolve the mirror's folder")
    }

    /// The variable that makes a child's git use the mirror.
    pub fn env(&self) -> (&'static str, String) {
        (
            "GIT_CONFIG_GLOBAL",
            self.root().join("gitconfig").display().to_string(),
        )
    }

    /// A new gate for a build script, closed.
    pub fn gate(&self) -> Gate {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Gate {
            path: self
                .root()
                .join(format!("gate-{}", NEXT.fetch_add(1, Ordering::Relaxed))),
        }
    }

    /// A new repository, `owner/name`, here and at `github`, with no commit.
    pub fn create_repo<'a>(
        &self,
        github: &'a GitHub,
        full_name: &str,
        private: bool,
    ) -> Source<'a> {
        let path = self.root().join(format!("{full_name}.git"));
        fs::create_dir_all(&path).expect("create the repository folder");
        let source = Source {
            github,
            full_name: full_name.to_string(),
            path,
        };
        source.git(&["init", "--quiet", "--initial-branch", "main"]);
        github.create_repo(full_name, private);
        source
    }
}

/// One repository, on this machine and at the stand-in.
pub struct Source<'a> {
    github: &'a GitHub,
    pub full_name: String,
    path: PathBuf,
}

impl Source<'_> {
    /// Commits `files` (a path and its content each) to `branch` and pushes
    /// the commit to GitHub. A new branch starts from `main`.
    pub fn push(&self, branch: &str, message: &str, files: &[(&str, &[u8])]) -> Pushed {
        self.push_as(branch, Commit::new(message), message, files)
    }

    /// The same, with `commit` carrying what GitHub knows of the author.
    pub fn push_as(
        &self,
        branch: &str,
        mut commit: Commit,
        message: &str,
        files: &[(&str, &[u8])],
    ) -> Pushed {
        let exists = |name: &str| {
            self.try_git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ])
            .is_some()
        };
        if exists(branch) {
            self.git(&["checkout", "--quiet", branch]);
        } else if exists("main") {
            self.git(&["checkout", "--quiet", "-b", branch, "main"]);
        } else {
            self.git(&["checkout", "--quiet", "--orphan", branch]);
        }
        for (name, content) in files {
            let file = self.path.join(name);
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent).expect("create a folder in the repository");
            }
            fs::write(&file, content).expect("write a file in the repository");
            commit = commit.write(name, content);
        }
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--allow-empty", "--message", message]);
        let sha = self.git(&["rev-parse", "HEAD"]);
        self.github.push(&self.full_name, branch, commit.sha(&sha))
    }

    /// Tags the commit `at` (a branch or a commit) here and at GitHub.
    pub fn push_tag(&self, tag: &str, at: &str) -> Pushed {
        self.git(&["tag", tag, at]);
        self.github.push_tag(&self.full_name, tag, at)
    }

    /// Deletes the branch here and at GitHub.
    pub fn delete_branch(&self, branch: &str) -> Pushed {
        self.git(&["checkout", "--quiet", "main"]);
        self.git(&["branch", "--quiet", "-D", branch]);
        self.github.delete_branch(&self.full_name, branch)
    }

    fn try_git(&self, args: &[&str]) -> Option<String> {
        let output = git_command(&self.path)
            .args(args)
            .output()
            .expect("run git");
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn git(&self, args: &[&str]) -> String {
        let output = git_command(&self.path)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}

/// Git in `repo`, with no setting of the developer's.
fn git_command(repo: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=Mona Lisa",
            "-c",
            "user.email=mona@example.com",
        ])
        .args(["-c", "commit.gpgsign=false"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}
