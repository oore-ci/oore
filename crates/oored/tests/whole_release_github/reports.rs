//! What Oore reports on the commit at GitHub while a build is queued, runs
//! and ends: one check run per pipeline and platform, and on a pull request
//! one comment.

use oore_fakes::github::{GitHub, PullRequest};
use serde_json::{Value, json};

use crate::fixtures::android_pipeline;
use crate::harness::wait_for;
use crate::source::Mirror;
use crate::world::{Demo, REPO};

const ON: &str = "push: { branches: [main] }\npull_request: true";

/// The requests that made or changed a check run, as `(method, status)`.
fn check_run_writes(github: &GitHub) -> Vec<(String, u16)> {
    let asked = github.served.shared.requests.all();
    asked
        .iter()
        .filter(|asked| asked.method != "GET" && asked.path.contains("/check-runs"))
        .map(|asked| (asked.method.clone(), asked.status))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_run_follows_the_build_from_queued_to_success() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start_gated(&github, &mirror, ON).await;
    demo.start_runner().await;

    // The runner takes the first build and is busy with it, so the second
    // one waits.
    let first = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let first_build = demo.wait_for_build_of(&first.sha).await;
    let running = demo
        .wait_for_check(&first.sha, |run| run["status"] == "in_progress")
        .await;
    assert_eq!(running["name"], "Default (Android)", "{running}");
    assert_eq!(running["external_id"], first_build.id.as_str());
    assert_eq!(running["head_sha"], first.sha.as_str());
    assert_eq!(running["app"]["id"], demo.connected.app.id);
    assert_eq!(running["output"]["title"], "Build #1 is running");
    assert!(!running["started_at"].is_null(), "{running}");
    assert!(running["conclusion"].is_null(), "{running}");

    let second = demo.push("main", "another", &[("README.md", b"2")]).await;
    let second_build = demo.wait_for_build_of(&second.sha).await;
    let queued = demo
        .wait_for_check(&second.sha, |run| run["status"] == "queued")
        .await;
    assert_eq!(queued["external_id"], second_build.id.as_str());
    assert_eq!(queued["output"]["title"], "Build #2 is queued");

    demo.gate.open(&first.sha);
    demo.owner.wait_for_build_to_succeed(&first_build.id).await;
    let done = demo.wait_for_conclusion(&first.sha, "success").await;
    assert_eq!(done["id"], running["id"], "the same check run moves on");
    assert_eq!(done["output"]["title"], "Build #1 succeeded");
    let summary = done["output"]["summary"].as_str().unwrap();
    assert!(summary.contains("app-release.aab"), "{summary}");
    assert!(summary.contains("| Build Android | Passed |"), "{summary}");
    assert!(!done["completed_at"].is_null(), "{done}");

    let moved = demo
        .wait_for_check(&second.sha, |run| run["status"] == "in_progress")
        .await;
    assert_eq!(moved["id"], queued["id"]);
    demo.gate.open(&second.sha);
    let done = demo.wait_for_conclusion(&second.sha, "success").await;
    assert_eq!(done["id"], queued["id"]);

    // Oore reports with check runs, and leaves commit statuses alone.
    assert!(github.statuses(REPO, &first.sha).is_empty());
    let writes = check_run_writes(&github);
    assert_eq!(
        writes.iter().filter(|(method, _)| method == "POST").count(),
        2,
        "one check run made per build: {writes:?}"
    );
    assert!(
        writes.iter().all(|(_, status)| (200..300).contains(status)),
        "{writes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_whose_script_fails_reports_failure_at_that_step() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start_with_script(&github, &mirror, "echo broken\nexit 3", ON).await;
    demo.start_runner().await;

    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let build = demo.wait_for_build_of(&pushed.sha).await;
    let build = demo.owner.wait_for_build_to_end(&build.id).await;

    assert_eq!(build.status, "failed");
    assert_eq!(build.step("Build Android").as_deref(), Some("failed"));
    let done = demo.wait_for_conclusion(&pushed.sha, "failure").await;
    assert_eq!(done["output"]["title"], "Build #1 failed at Build Android");
    let summary = done["output"]["summary"].as_str().unwrap();
    assert!(summary.contains("**Failed**"), "{summary}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_with_more_to_say_than_a_check_run_holds_still_reports_its_result() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    // Each stored file is a line of the summary: 300 names of about
    // 240 characters are more than the 65535 characters GitHub takes.
    let script = "mkdir -p out\n\
                  name=$(printf 'a%.0s' $(seq 1 235))\n\
                  for i in $(seq 1 300); do echo $i > \"out/$name-$i.txt\"; done";
    let file = format!(
        "{}on:\n  push: {{ branches: [main] }}\n",
        android_pipeline(script, "out/*.txt", "")
    );
    let demo = Demo::start_with_file(&github, &mirror, &file).await;
    demo.start_runner().await;

    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let build = demo.wait_for_build_of(&pushed.sha).await;
    demo.owner.wait_for_build_to_succeed(&build.id).await;
    assert_eq!(demo.owner.artifacts(&build.id).await.len(), 300);

    let done = demo.wait_for_conclusion(&pushed.sha, "success").await;
    let summary = done["output"]["summary"].as_str().unwrap();
    assert!(summary.chars().count() <= 65_535, "{}", summary.len());
    assert!(summary.contains("This report was cut short"), "{summary}");
    assert!(summary.starts_with("**Build \\#1 succeeded**"), "{summary}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_the_runner_cannot_fetch_fails_at_checkout_and_reports_failure() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;

    // GitHub has this commit and tells Oore of it, but where the runner
    // clones from does not: as when the runner's machine may not read the
    // repository.
    let pushed = github.push(
        REPO,
        "main",
        oore_fakes::github::Commit::new("only at GitHub").write("README.md", "1"),
    );
    demo.deliver(&pushed.webhooks).await;
    let build = demo.wait_for_build_of(&pushed.sha).await;
    let build = demo.owner.wait_for_build_to_end(&build.id).await;

    assert_eq!(build.status, "failed", "{}", build.json);
    assert_eq!(build.step("checkout").as_deref(), Some("failed"));
    assert_eq!(build.step("Build Android"), None);
    let done = demo.wait_for_conclusion(&pushed.sha, "failure").await;
    assert_eq!(done["external_id"], build.id.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_canceled_build_reports_cancelled() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;

    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let build = demo.wait_for_build_of(&pushed.sha).await;
    demo.wait_for_check(&pushed.sha, |run| run["status"] == "queued")
        .await;
    demo.owner
        .post(&format!("/v1/builds/{}/cancel", build.id), json!({}))
        .await;

    let done = demo.wait_for_conclusion(&pushed.sha, "cancelled").await;
    assert_eq!(done["output"]["title"], "Build #1 was canceled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rerun_takes_over_the_commits_check() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;
    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let first = demo.wait_for_build_of(&pushed.sha).await;
    demo.owner.wait_for_build_to_succeed(&first.id).await;
    let done = demo.wait_for_conclusion(&pushed.sha, "success").await;

    let rerun = demo
        .owner
        .post(&format!("/v1/builds/{}/rerun", first.id), json!({}))
        .await;
    let second = rerun["build"]["id"].as_str().expect("the rerun's id");
    demo.owner.wait_for_build_to_succeed(second).await;

    // The commit keeps one check for the pipeline, now the rerun's.
    let taken_over = demo
        .wait_for_check(&pushed.sha, |run| {
            run["output"]["title"] == "Build #2 succeeded" && run["conclusion"] == "success"
        })
        .await;
    assert_eq!(taken_over["id"], done["id"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pull_request_gets_one_comment_that_each_build_updates() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;
    let branch = demo.push("feature", "work", &[("lib.dart", b"1")]).await;
    let opened = github.open_pull(REPO, PullRequest::new("Add work", "feature", "main"));
    github.comment_as(REPO, opened.number, "octocat", "Looks good to me");

    demo.deliver(&opened.webhooks).await;
    let first = demo.wait_for_build_of(&branch.sha).await;
    demo.owner.wait_for_build_to_succeed(&first.id).await;
    demo.wait_for_conclusion(&branch.sha, "success").await;
    let ours = |comments: Vec<Value>| -> Vec<Value> {
        comments
            .into_iter()
            .filter(|comment| comment["user"]["type"] == "Bot")
            .collect()
    };
    let comment = wait_for("Oore's comment", || async {
        ours(github.comments(REPO, opened.number)).first().cloned()
    })
    .await;
    let body = comment["body"].as_str().unwrap();
    assert!(body.contains("build #1 succeeded"), "{body}");
    assert!(body.contains(&branch.sha[..7]), "{body}");

    let more = demo
        .push("feature", "more work", &[("lib.dart", b"2")])
        .await;
    let second = demo.wait_for_build_of(&more.sha).await;
    demo.owner.wait_for_build_to_succeed(&second.id).await;
    let updated = wait_for("the comment to name the second build", || async {
        let comments = ours(github.comments(REPO, opened.number));
        assert_eq!(comments.len(), 1, "{comments:#?}");
        comments[0]["body"]
            .as_str()
            .is_some_and(|body| body.contains("build #2 succeeded"))
            .then(|| comments[0].clone())
    })
    .await;
    assert_eq!(updated["id"], comment["id"]);
    assert!(updated["body"].as_str().unwrap().contains(&more.sha[..7]));
    // The person's comment is as it was.
    let all = github.comments(REPO, opened.number);
    assert_eq!(all.len(), 2, "{all:#?}");
    assert_eq!(all[0]["body"], "Looks good to me");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rerunning_the_check_on_github_starts_a_new_build() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;
    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let first = demo.wait_for_build_of(&pushed.sha).await;
    demo.owner.wait_for_build_to_succeed(&first.id).await;
    let done = demo.wait_for_conclusion(&pushed.sha, "success").await;
    demo.wait_until_done_reporting(&first.id).await;

    let rerequested = github.rerequest_check_run(REPO, done["id"].as_u64().unwrap());
    assert!(!rerequested.is_empty());
    demo.deliver(&rerequested).await;

    demo.wait_until_webhooks_are_processed().await;
    let builds = demo.builds().await;
    let of_commit = builds
        .iter()
        .filter(|build| build.json["commit_sha"] == pushed.sha.as_str())
        .count();
    assert_eq!(of_commit, 2, "the re-run built the commit again");
    let again = builds
        .iter()
        .find(|build| build.json["source_build_id"] == first.id.as_str())
        .expect("a build made from the first one");
    assert_eq!(again.json["trigger_type"], "webhook", "{:#}", again.json);
    assert_eq!(again.json["trigger_event"], "rerun");
    assert_eq!(
        again.json["trigger_actor"],
        rerequested[0].payload["sender"]["login"]
    );
    demo.owner.wait_for_build_to_succeed(&again.id).await;
}
