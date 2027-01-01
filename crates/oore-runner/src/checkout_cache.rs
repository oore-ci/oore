//! Fetches a build's commit through a bare clone the runner keeps.
//!
//! The clone holds the last few commits built for one project, each without
//! history, so the server only sends what changed since. The workspace then
//! fetches its one commit from the clone, over Git's own protocol: it shares no
//! files with the clone, Git checks every object on the way, and the resulting
//! `.git` is the one a direct fetch leaves.
//!
//! The clone is only ever an optimization. Any failure deletes it and the
//! caller downloads the source the direct way.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::caches::remove_path;
use crate::{BuildAuthorityState, BuildLogCursor, RunnerJob, spawn_step_command};

/// How long a build waits for another build of the project to finish fetching.
/// Longer than most downloads, which it then does not have to repeat.
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(100);

/// Fetches `$OORE_SHA` of `$OORE_REPO` into the clone at `$OORE_SOURCE_CACHE`,
/// and from there into the current directory.
///
/// - The clone's settings live in its config because the `upload-pack` that
///   serves the workspace ignores `git -c`. They are written anew each time, so
///   nothing an earlier build put there is followed. The version comes last, so
///   a clone without it was cut off while being created.
/// - Lock and temporary files are leftovers of a canceled or killed build: only
///   one build at a time gets here.
/// - `FETCH_HEAD` moves to the workspace: it names the repository the way a
///   direct fetch does, and the clone must not keep the address.
/// - Four commits are kept. Every kept commit adds about 100 bytes to the next
///   request, and Git compresses requests over 1,024 bytes, which daemons'
///   GitLab checkout proxy does not pass on. `git prune` also drops the
///   forgotten commits from the `shallow` file, which is part of the request.
/// - `git gc` rewrites the clone, so it waits until the newer packs outweigh
///   the biggest one or there are many.
const FETCH_SCRIPT: &str = r#"set -eu
cache=$OORE_SOURCE_CACHE
if [ "$(git --git-dir="$cache" config --get oore.version 2>/dev/null)" != 1 ]; then
  rm -rf "$cache"
  git init --quiet --bare --template= "$cache"
fi
rm -f "$cache/config"
cat > "$cache/config" <<'EOF'
[core]
	repositoryformatversion = 0
	bare = true
	logAllRefUpdates = false
	hooksPath = /dev/null
[fetch]
	unpackLimit = 1
[gc]
	auto = 0
[maintenance]
	auto = false
[pack]
	window = 0
[oore]
	version = 1
EOF
find "$cache" -type f \( -name '*.lock' -o -name 'tmp_*' \) -exec rm -f {} +
git --git-dir="$cache" fetch --no-tags --no-prune --no-recurse-submodules --depth 1 \
  -- "$OORE_REPO" "+$OORE_SHA:refs/oore/$(date +%s)-$OORE_SHA"
git init
git fetch --quiet --no-tags --depth 1 -- "$cache" "$OORE_SHA"
mv -f "$cache/FETCH_HEAD" .git/FETCH_HEAD
tidy() {
  git --git-dir="$cache" for-each-ref --sort=-refname --format='%(refname)' refs/oore/ |
    awk -F- 'seen[$2]++ || ++kept > 4 { print "delete " $0 }' |
    git --git-dir="$cache" update-ref --stdin &&
  if du -k "$cache"/objects/pack/*.pack |
    awk '{ n++; all += $1; if ($1 > top) top = $1 }
      END { rest = all - top; exit !(n > 50 || (rest > top && rest > 16384)) }'
  then git --git-dir="$cache" gc --quiet --prune=now
  else git --git-dir="$cache" prune --expire=now
  fi
}
tidy || rm -rf "$cache"
"#;

pub(crate) enum Fetch {
    /// The workspace has the commit and `FETCH_HEAD`, but no working tree yet.
    Fetched,
    /// The workspace is as it was. Download the source the direct way.
    NotUsed,
    Terminated,
}

/// Whether the clone helps: the commit is exact, so it can be named in the
/// clone, and the repository is not already on this host's disk.
pub(crate) fn can_cache(repo_url: &str, sha: &str) -> bool {
    matches!(sha.len(), 40 | 64)
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && !repo_url.starts_with(['/', '.', '~'])
        && !repo_url.starts_with("file:")
}

/// Waits up to `wait` for the clone in `dir`. The lock ends with the file, so a
/// killed runner leaves none behind.
async fn lock(dir: &Path, wait: Duration) -> std::io::Result<Option<fs::File>> {
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("lock"))?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) if started.elapsed() < wait => {
                tokio::time::sleep(LOCK_POLL).await;
            }
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// Fetches the commit named in `env` into the empty `workspace` through the
/// clone in `dir`.
pub(crate) async fn fetch(
    rjob: RunnerJob<'_>,
    log_seq: &mut BuildLogCursor,
    dir: &Path,
    workspace: &Path,
    env: &[(String, String)],
    authority: &Arc<BuildAuthorityState>,
) -> Fetch {
    let locked = tokio::select! {
        locked = lock(dir, LOCK_WAIT) => locked,
        _ = rjob.poll_cancellation(authority.clone()) => return Fetch::Terminated,
    };
    let _lock = match locked {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            rjob.stdout(
                log_seq,
                "[oore-checkout] another build is using the source cache; downloading the full source",
            )
            .await;
            return Fetch::NotUsed;
        }
        Err(_) => return Fetch::NotUsed,
    };

    let clone = dir.join("repo.git");
    let mut env = env.to_vec();
    env.push((
        "OORE_SOURCE_CACHE".to_string(),
        clone.to_string_lossy().into_owned(),
    ));
    let fetched = match spawn_step_command(None, FETCH_SCRIPT, workspace, &env).await {
        Ok(child) => match rjob.run_streamed(child, log_seq, authority).await {
            Some(status) => status.success(),
            None => return Fetch::Terminated,
        },
        Err(_) => false,
    };
    if fetched {
        return Fetch::Fetched;
    }
    for path in [&clone, &workspace.join(".git")] {
        if let Err(error) = remove_path(path) {
            eprintln!("Warning: could not remove {}: {error}", path.display());
        }
    }
    rjob.stdout(
        log_seq,
        "[oore-checkout] could not fetch through the source cache, so it was cleared; downloading the full source without it",
    )
    .await;
    Fetch::NotUsed
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::test_support::{TempDir, claimed_job, mock_http, runner_config};

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// A repository, and a directory for the clone and the workspaces.
    struct Fixture {
        dir: TempDir,
        url: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = TempDir::new("oore-checkout-cache");
            for name in ["origin", "cache"] {
                fs::create_dir(dir.join(name)).unwrap();
            }
            let origin = dir.join("origin");
            git(&origin, &["init", "-q"]);
            git(
                &origin,
                &["config", "uploadpack.allowAnySHA1InWant", "true"],
            );
            let url = format!("file://{}", origin.display());
            Self { dir, url }
        }

        fn commit(&self, content: &str) -> String {
            self.dir.write("origin/lib/main.dart", content);
            self.dir.write("origin/README.md", "same in every commit");
            let origin = self.dir.join("origin");
            git(&origin, &["add", "-A"]);
            git(&origin, &["commit", "-qm", content]);
            git(&origin, &["rev-parse", "HEAD"])
        }

        async fn fetch(&self, workspace: &str, sha: &str) -> Fetch {
            let workspace = self.dir.join(workspace);
            fs::create_dir(&workspace).unwrap();
            let (url, server) = mock_http(|_, _| Some((200, "{}".to_string()))).await;
            let config = runner_config(&url);
            let client = reqwest::Client::new();
            let job = claimed_job("b1", serde_json::json!({}), None);
            let fetched = fetch(
                RunnerJob::for_job(&client, &url, &config, &job),
                &mut BuildLogCursor::default(),
                &self.dir.join("cache"),
                &workspace,
                &[
                    ("OORE_REPO".to_string(), self.url.clone()),
                    ("OORE_SHA".to_string(), sha.to_string()),
                ],
                &Arc::new(BuildAuthorityState::default()),
            )
            .await;
            server.await;
            fetched
        }

        fn clone_git(&self, args: &[&str]) -> String {
            git(&self.dir.join("cache/repo.git"), args)
        }
    }

    /// What build steps can read from a workspace's `.git`.
    fn git_state(workspace: &Path) -> Vec<String> {
        git(workspace, &["checkout", "-q", "FETCH_HEAD"]);
        let read = |name: &str| fs::read_to_string(workspace.join(".git").join(name));
        vec![
            read("HEAD").unwrap(),
            read("FETCH_HEAD").unwrap(),
            read("config").unwrap(),
            read("shallow").unwrap_or_default(),
            git(workspace, &["for-each-ref"]),
            git(workspace, &["describe", "--always"]),
            git(workspace, &["status", "--porcelain"]),
            git(
                workspace,
                &["cat-file", "--batch-all-objects", "--batch-check"],
            ),
        ]
    }

    #[tokio::test]
    async fn the_workspace_equals_a_direct_fetch_and_the_clone_stays_small() {
        let fixture = Fixture::new();
        git(&fixture.dir.join("origin"), &["config", "gc.auto", "0"]);
        for build in 0..7 {
            let sha = fixture.commit(&format!("commit {build}"));
            git(&fixture.dir.join("origin"), &["tag", &format!("v{build}")]);
            let name = format!("cached{build}");
            assert!(matches!(fixture.fetch(&name, &sha).await, Fetch::Fetched));

            let direct = fixture.dir.join(format!("direct{build}"));
            fs::create_dir(&direct).unwrap();
            git(&direct, &["init", "-q"]);
            git(
                &direct,
                &["fetch", "-q", "--depth", "1", &fixture.url, &sha],
            );
            assert_eq!(git_state(&fixture.dir.join(&name)), git_state(&direct));
        }
        // The clone forgets old commits, and their part of the next request.
        assert_eq!(fixture.clone_git(&["for-each-ref"]).lines().count(), 4);
        let clone = fixture.dir.join("cache/repo.git");
        let shallow = fs::read_to_string(clone.join("shallow")).unwrap();
        assert_eq!(shallow.lines().count(), 4);
        // It does not know where the source came from.
        assert!(!clone.join("FETCH_HEAD").exists());
        assert!(!clone.join("logs").exists());
        assert!(
            !fixture
                .clone_git(&["config", "--list", "--local"])
                .contains("origin")
        );
    }

    #[tokio::test]
    async fn the_workspace_outlives_the_clone() {
        let fixture = Fixture::new();
        let sha = fixture.commit("one");
        assert!(matches!(fixture.fetch("w", &sha).await, Fetch::Fetched));
        fs::remove_dir_all(fixture.dir.join("cache")).unwrap();
        let workspace = fixture.dir.join("w");
        git(&workspace, &["checkout", "-q", "FETCH_HEAD"]);
        git(&workspace, &["fsck", "--full"]);
        assert!(!workspace.join(".git/objects/info/alternates").exists());
    }

    #[tokio::test]
    async fn a_clone_that_cannot_be_used_is_deleted() {
        let fixture = Fixture::new();
        let first = fixture.commit("one");
        assert!(matches!(fixture.fetch("w1", &first).await, Fetch::Fetched));
        let packs = fixture.dir.join("cache/repo.git/objects/pack");
        fs::remove_dir_all(&packs).unwrap();
        fs::write(&packs, b"not a directory").unwrap();
        let second = fixture.commit("two");
        assert!(matches!(fixture.fetch("w2", &second).await, Fetch::NotUsed));
        assert!(!fixture.dir.join("cache/repo.git").exists());
        assert!(!fixture.dir.join("w2/.git").exists());
        // The next build starts a new one.
        assert!(matches!(fixture.fetch("w3", &second).await, Fetch::Fetched));
    }

    #[tokio::test]
    async fn damaged_objects_never_reach_a_workspace() {
        let fixture = Fixture::new();
        let first = fixture.commit("one");
        assert!(matches!(fixture.fetch("w1", &first).await, Fetch::Fetched));
        for entry in fs::read_dir(fixture.dir.join("cache/repo.git/objects/pack")).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "pack")
            {
                fs::remove_file(&path).unwrap();
                fs::write(&path, b"not a pack").unwrap();
            }
        }
        // Git may download what it cannot read again; otherwise it gives up.
        let second = fixture.commit("two");
        if let Fetch::Fetched = fixture.fetch("w2", &second).await {
            let workspace = fixture.dir.join("w2");
            git(&workspace, &["checkout", "-q", "FETCH_HEAD"]);
            git(&workspace, &["fsck", "--full"]);
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), second);
        }
        assert!(matches!(fixture.fetch("w3", &second).await, Fetch::Fetched));
    }

    #[tokio::test]
    async fn leftovers_of_a_killed_fetch_do_not_cost_the_clone() {
        let fixture = Fixture::new();
        let first = fixture.commit("one");
        assert!(matches!(fixture.fetch("w1", &first).await, Fetch::Fetched));
        fixture.dir.write("cache/repo.git/shallow.lock", "");
        let partial = fixture
            .dir
            .write("cache/repo.git/objects/pack/tmp_pack_x", "PACK");
        let second = fixture.commit("two");
        assert!(matches!(fixture.fetch("w2", &second).await, Fetch::Fetched));
        assert!(!partial.exists());
        assert_eq!(fixture.clone_git(&["for-each-ref"]).lines().count(), 2);
    }

    #[tokio::test]
    async fn settings_an_earlier_build_left_in_the_clone_are_dropped() {
        let fixture = Fixture::new();
        let first = fixture.commit("one");
        assert!(matches!(fixture.fetch("w1", &first).await, Fetch::Fetched));
        let elsewhere = format!("url.file:///nowhere.insteadOf={}", fixture.url);
        let (key, value) = elsewhere.rsplit_once('=').unwrap();
        fixture.clone_git(&["config", key, value]);
        // An annotated tag's object works like a commit.
        fixture.commit("two");
        let origin = fixture.dir.join("origin");
        git(&origin, &["tag", "-am", "v2", "v2"]);
        let tag = git(&origin, &["rev-parse", "v2"]);
        assert!(matches!(fixture.fetch("w2", &tag).await, Fetch::Fetched));
        let workspace = fixture.dir.join("w2");
        assert_eq!(git(&workspace, &["rev-parse", "FETCH_HEAD"]), tag);
        // The clone was kept, not made again.
        assert_eq!(fixture.clone_git(&["for-each-ref"]).lines().count(), 2);
    }

    #[tokio::test]
    async fn a_busy_clone_is_given_up_after_the_wait() {
        let dir = TempDir::new("oore-checkout-lock");
        let held = lock(dir.path(), Duration::ZERO).await.unwrap();
        assert!(held.is_some());
        assert!(lock(dir.path(), Duration::ZERO).await.unwrap().is_none());
        drop(held);
        // A process another test is starting can hold a copy of the lock
        // file for a moment, from fork until exec.
        let again = lock(dir.path(), Duration::from_secs(10)).await.unwrap();
        assert!(again.is_some());
    }

    #[test]
    fn only_exact_commits_of_remote_repositories_are_cached() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert!(can_cache("https://github.com/acme/app.git", sha));
        assert!(can_cache("git@github.com:acme/app.git", sha));
        assert!(!can_cache("https://github.com/acme/app.git", "main"));
        assert!(!can_cache("https://github.com/acme/app.git", &sha[..12]));
        assert!(!can_cache("/Users/me/app", sha));
        assert!(!can_cache("file:///Users/me/app", sha));
    }
}
