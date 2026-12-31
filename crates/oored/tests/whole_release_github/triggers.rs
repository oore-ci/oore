//! Webhooks from GitHub: which ones start a build.

use oore_fakes::github::{Commit, GitHub, PullRequest};
use reqwest::StatusCode;

use crate::source::Mirror;
use crate::world::{Demo, REPO};

/// Builds on pushes to `main`, on tags that start with `v`, and on pull
/// requests.
const ON: &str = "push: { branches: [main] }\npull_request: true\ntag: v*";

/// The builds as `(what started it, the ref, the commit)`, oldest first.
fn triggers(builds: &[crate::api::Build]) -> Vec<(String, String, String)> {
    let text = |build: &crate::api::Build, key: &str| {
        build.json[key].as_str().unwrap_or_default().to_string()
    };
    builds
        .iter()
        .map(|build| {
            (
                text(build, "trigger_event"),
                text(build, "trigger_ref"),
                text(build, "commit_sha"),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_webhook_starts_a_build_of_the_pushed_commit() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;

    let pushed = demo.repo.push_as(
        "main",
        Commit::new("add a readme").login("octocat"),
        "add a readme",
        &[("README.md", b"hello")],
    );
    demo.deliver(&pushed.webhooks).await;

    let queued = demo.wait_for_build_of(&pushed.sha).await;
    assert_eq!(queued.json["trigger_type"], "webhook", "{}", queued.json);
    assert_eq!(queued.json["trigger_event"], "push");
    assert_eq!(queued.json["branch"], "main");
    assert_eq!(queued.json["pipeline_id"], demo.pipeline.id.as_str());
    let build = demo.owner.wait_for_build_to_succeed(&queued.id).await;
    assert_eq!(
        build.steps(),
        ["checkout", "Build Android", "artifacts"]
            .map(|step| (step.to_string(), "succeeded".to_string()))
    );
    let artifacts = demo.owner.artifacts(&build.id).await;
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].kind, "aab");
    assert_eq!(demo.builds().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_that_github_did_not_sign_is_refused() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    let pushed = demo.repo.push("main", "forged", &[("README.md", b"1")]);
    let push = pushed
        .webhooks
        .iter()
        .find(|webhook| webhook.event == "push")
        .unwrap();

    let wrong_secret = push.signed("not-the-apps-secret");
    let answer = wrong_secret.send(&demo.webhook_url()).await.unwrap();
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
    // A webhook without a secret carries no signature at all.
    let unsigned = push.signed("");
    let answer = unsigned.send(&demo.webhook_url()).await.unwrap();
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);

    let marker = demo.wait_until_webhooks_are_processed().await;
    let builds = demo.builds().await;
    assert_eq!(triggers(&builds).len(), 1, "{:?}", triggers(&builds));
    assert_eq!(builds[0].json["commit_sha"], marker.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redelivered_push_starts_no_second_build() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    let pushed = demo.repo.push("main", "once", &[("README.md", b"1")]);
    let push = pushed
        .webhooks
        .iter()
        .find(|webhook| webhook.event == "push")
        .unwrap();
    let delivery = push.signed(demo.connected.app.webhook_secret.as_deref().unwrap());

    let first = delivery.send(&demo.webhook_url()).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    demo.wait_for_build_of(&pushed.sha).await;
    // GitHub's "Redeliver" sends the same delivery id again.
    let again = delivery.send(&demo.webhook_url()).await.unwrap();
    assert_eq!(again.status(), StatusCode::OK);
    let answer: serde_json::Value = again.json().await.unwrap();
    assert_eq!(answer["duplicate"], true, "{answer}");

    let marker = demo.wait_until_webhooks_are_processed().await;
    let builds = demo.builds().await;
    assert_eq!(
        triggers(&builds),
        [
            ("push".to_string(), "main".to_string(), pushed.sha.clone()),
            ("push".to_string(), "main".to_string(), marker),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pushes_build_only_where_the_pipeline_file_says() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;

    // Another branch: the file builds pushes to main only.
    demo.push("feature", "work", &[("lib.dart", b"1")]).await;
    // A tag the file names, and one it does not.
    let release = demo.repo.push_tag("v1.0.0", "main");
    demo.deliver(&release.webhooks).await;
    let nightly = demo.repo.push_tag("nightly", "main");
    demo.deliver(&nightly.webhooks).await;
    // A deleted branch brings no commit.
    let deleted = demo.repo.delete_branch("feature");
    demo.deliver(&deleted.webhooks).await;

    let marker = demo.wait_until_webhooks_are_processed().await;
    let builds = demo.builds().await;
    assert_eq!(
        triggers(&builds),
        [
            (
                "tag_push".to_string(),
                "v1.0.0".to_string(),
                release.sha.clone()
            ),
            ("push".to_string(), "main".to_string(), marker),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pull_request_builds_its_head_and_a_fork_does_not() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    let fork = mirror.create_repo(&github, "mallory/app", false);
    fork.push("main", "first commit", &[("README.md", b"fork")]);
    fork.push("patch", "a patch", &[("lib.dart", b"evil")]);

    let branch = demo.push("feature", "work", &[("lib.dart", b"1")]).await;
    let opened = github.open_pull(REPO, PullRequest::new("Add work", "feature", "main"));
    demo.deliver(&opened.webhooks).await;
    let first = demo.wait_for_build_of(&branch.sha).await;
    assert_eq!(first.json["trigger_event"], "pull_request");
    assert_eq!(first.json["branch"], "feature");

    // A new commit on the branch builds again.
    let more = demo
        .push("feature", "more work", &[("lib.dart", b"2")])
        .await;
    let second = demo.wait_for_build_of(&more.sha).await;
    assert_eq!(second.json["trigger_event"], "pull_request");

    // Closing it builds nothing, and neither does a pull request from a
    // fork, whose code Oore does not run.
    let closed = github.close_pull(REPO, opened.number);
    demo.deliver(&closed).await;
    let from_fork = github.open_pull(
        REPO,
        PullRequest::new("A patch", "patch", "main").from_fork("mallory/app"),
    );
    demo.deliver(&from_fork.webhooks).await;

    let marker = demo.wait_until_webhooks_are_processed().await;
    let builds = demo.builds().await;
    assert_eq!(
        triggers(&builds),
        [
            (
                "pull_request".to_string(),
                "feature".to_string(),
                branch.sha.clone()
            ),
            (
                "pull_request".to_string(),
                "feature".to_string(),
                more.sha.clone()
            ),
            ("push".to_string(), "main".to_string(), marker),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_to_a_repository_the_app_lost_starts_no_build() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;

    // GitHub still sends what was on its way for a repository Oore never
    // heard of. Its name is not enough to build it.
    let mut stray = demo.repo.push("main", "stray", &[("README.md", b"1")]);
    for webhook in &mut stray.webhooks {
        webhook.payload["repository"]["id"] = 4242.into();
    }
    demo.deliver(&stray.webhooks).await;

    let marker = demo.wait_until_webhooks_are_processed().await;
    let builds = demo.builds().await;
    assert_eq!(triggers(&builds).len(), 1, "{:?}", triggers(&builds));
    assert_eq!(builds[0].json["commit_sha"], marker.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_the_file_excludes_is_not_built_while_github_cannot_serve_the_file() {
    // In an outage, for a commit GitHub does not have yet, and behind a proxy
    // that answers for it.
    let no_commit = r#"{"message":"No commit found for the ref"}"#;
    let page = "<html><body>Down for maintenance</body></html>";
    tokio::join!(
        is_not_built_by_guess(502, "{}", "application/json"),
        is_not_built_by_guess(404, no_commit, "application/json"),
        is_not_built_by_guess(200, page, "text/html"),
    );
}

async fn is_not_built_by_guess(status: u16, answer: &str, kind: &str) {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    let contents = format!("/repos/{REPO}/contents/*");
    github.served.shared.faults.plant(
        oore_fakes::Fault::on("GET", &contents)
            .reply(status, answer)
            .header("content-type", kind),
    );
    // Then it does not have the commit either.
    if status == 404 {
        let commit = format!("/repos/{REPO}/commits/*");
        let fault = oore_fakes::Fault::on("GET", &commit).reply(422, answer);
        github.served.shared.faults.plant(fault);
    }

    let feature = demo.push("feature", "work", &[("lib.dart", b"1")]).await;
    // Oore answers the webhook at once and reads the file afterwards.
    crate::harness::wait_for("Oore to ask GitHub for the file", || async {
        let asked = github.served.shared.requests.matching("GET", &contents);
        asked
            .iter()
            .any(|asked| asked.status == status)
            .then_some(())
    })
    .await;
    github.served.shared.faults.clear();

    let marker = demo.wait_until_webhooks_are_processed().await;
    let builds = demo.builds().await;
    assert!(
        builds
            .iter()
            .all(|build| build.json["commit_sha"] != feature.sha.as_str()),
        "{:?}",
        triggers(&builds)
    );
    assert_eq!(builds.last().unwrap().json["commit_sha"], marker.as_str());
}
