//! The changes since the last build, read from GitHub's comparison of two
//! commits.

use oore_fakes::github::{Commit, GitHub};

use crate::source::Mirror;
use crate::world::{Demo, REPO};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_changes_since_the_last_build_count_every_commit_of_a_long_history() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, "push: { branches: [main] }").await;
    demo.start_runner().await;
    let built = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let build = demo.wait_for_build_of(&built.sha).await;
    demo.owner.wait_for_build_to_succeed(&build.id).await;

    // More commits than GitHub lists in one answer (250). One is by a
    // GitHub account, one has an author GitHub does not tell.
    let commits: Vec<Commit> = (1..=260)
        .map(|number| {
            let commit = Commit::new(&format!("change {number}"))
                .write("lib.dart", number.to_string())
                .author("Ada Lovelace", "ada@example.com");
            match number {
                1 => commit.login("octocat"),
                3 => commit.without_git_author(),
                _ => commit,
            }
        })
        .collect();
    let head = github.push_commits(REPO, "main", commits);

    let preview = demo
        .owner
        .get(&format!(
            "/v1/projects/{}/builds/changelog-preview?pipeline_id={}",
            demo.app.id, demo.pipeline.id
        ))
        .await;

    assert_eq!(preview["base_commit"], built.sha.as_str(), "{preview}");
    assert_eq!(preview["target_commit"], head.sha.as_str(), "{preview}");
    let markdown = preview["markdown"].as_str().unwrap();
    let lines: Vec<&str> = markdown.lines().collect();
    assert_eq!(lines[0], "- change 1 — octocat", "{markdown}");
    assert_eq!(lines[1], "- change 2 — Ada Lovelace", "{markdown}");
    assert_eq!(lines[2], "- change 3 — unknown", "{markdown}");
    // The list is cut to fit, and says how many it left out.
    let (listed, rest) = lines.split_at(lines.len() - 1);
    let left_out: usize = rest[0]
        .strip_prefix("- …and ")
        .and_then(|rest| rest.strip_suffix(" more changes"))
        .unwrap_or_else(|| panic!("the last line counts the rest: {markdown}"))
        .parse()
        .unwrap();
    assert_eq!(listed.len() + left_out, 260, "{markdown}");
}
