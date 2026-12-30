//! What GitLab's webhooks start: a push, a tag, a merge request, and the
//! deliveries that must start nothing.

use oore_fakes::gitlab::Commit;
use reqwest::Method;

use crate::lab::{GitLabCalls, Linked, STATUS_NAME, WEB, accepted};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_is_built_from_gitlab_and_the_commit_shows_each_step_of_the_build() {
    let lab = Linked::start_with(true, &["api"]).await;
    let (sha, push) = lab.push("main", "Say hello");

    // No runner yet: the build waits, and GitLab shows it waiting.
    let answer = lab.deliver(&push).await;
    assert_eq!(answer["ok"], true);
    let build = lab.wait_for_build_of(&sha).await;
    let build_id = build["id"].as_str().unwrap();
    assert_eq!(build["trigger_type"], "webhook");
    assert_eq!(build["trigger_actor"], "ada");
    assert_eq!(build["branch"], "main");
    let pending = lab.wait_for_status(&sha, "pending").await;
    assert_eq!(pending.git_ref, "main");
    assert_eq!(pending.description.as_deref(), Some("Build #1 is queued"));
    assert_eq!(
        pending.target_url,
        Some(format!("{WEB}/builds/{build_id}")),
        "the status links to the build in Oore"
    );

    // A runner takes it, checks the commit out through Oore and builds.
    lab.oore.start_runner(&lab.owner, "builder-1").await;
    let running = lab.wait_for_status(&sha, "running").await;
    assert_eq!(running.description.as_deref(), Some("Build #1 is running"));
    assert_eq!(running.id, pending.id, "the same job on GitLab moved on");
    lab.open_gate();
    let build = lab.owner.wait_for_build_to_succeed(build_id).await;
    assert_eq!(
        build.steps(),
        [
            ("checkout".to_string(), "succeeded".to_string()),
            ("Build Android".to_string(), "succeeded".to_string()),
            ("artifacts".to_string(), "succeeded".to_string()),
        ]
    );
    let done = lab.wait_for_status(&sha, "success").await;
    assert_eq!(done.description.as_deref(), Some("Build #1 succeeded"));

    // GitLab ends with one status of the commit, in one pipeline.
    let shown = lab.shown(&sha);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(shown[0].name, STATUS_NAME);
    assert_eq!(lab.gitlab.pipelines(lab.project).len(), 1);
    // The artifact came out of the code GitLab holds.
    let artifacts = lab.owner.artifacts(build_id).await;
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].name, "app.txt");
    assert_eq!(
        lab.owner.download(&artifacts[0]).await,
        b"built from GitLab"
    );
    // The token never reached the runner: Git went through Oore.
    let log = lab.owner.build_log(build_id).await.join("\n");
    assert!(!log.contains(&lab.token), "the build log holds the token");
    assert!(log.contains("/gitlab/ada/app"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivery_with_a_wrong_secret_is_refused_and_starts_nothing() {
    let lab = Linked::start().await;
    let (sha, push) = lab.push("main", "Say hello");

    let wrong = lab
        .gitlab
        .send(&lab.hook_url, Some("not-the-secret"), &push);
    let wrong = wrong.await;
    assert_eq!(wrong.status, 401, "{}", wrong.body);
    assert!(wrong.body.contains("invalid_token"), "{}", wrong.body);
    let none = lab.gitlab.send(&lab.hook_url, None, &push).await;
    assert_eq!(none.status, 401, "{}", none.body);
    assert!(none.body.contains("missing_token"), "{}", none.body);
    // The right secret of this repository, for an event of another project.
    let mut other = push.clone();
    other.payload["project"]["id"] = (lab.project + 1000).into();
    let other = lab
        .gitlab
        .send(&lab.hook_url, Some(&lab.hook_secret), &other)
        .await;
    assert_eq!(other.status, 401, "{}", other.body);

    // The refused deliveries left nothing behind: the real one is the first
    // build, and the only one.
    lab.deliver(&push).await;
    let build = lab.wait_for_build_of(&sha).await;
    assert_eq!(build["build_number"], 1);
    assert_eq!(lab.owner.builds(&lab.app).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivery_sent_again_starts_no_second_build() {
    let lab = Linked::start().await;
    let (first_sha, first) = lab.push("main", "One");

    assert_eq!(
        lab.deliver(&first).await["duplicate"],
        serde_json::Value::Null
    );
    lab.wait_for_build_of(&first_sha).await;
    // "Resend Request" sends the same data with the same `Idempotency-Key`.
    assert_eq!(lab.deliver(&first).await["duplicate"], true);

    // Deliveries of one repository are worked on in order, so once the next
    // push has its build the repeat has had its turn.
    let (second_sha, second) = lab.push("main", "Two");
    lab.deliver(&second).await;
    lab.wait_for_build_of(&second_sha).await;
    let builds = lab.owner.builds(&lab.app).await;
    assert_eq!(builds.len(), 2, "{builds:?}");
}

/// GitLab gives every event a recursive webhook sets off the same
/// `X-Gitlab-Event-UUID`, and promises only of `Idempotency-Key` that it is
/// "consistent across webhook retries"
/// (<https://docs.gitlab.com/user/project/integrations/webhooks/#delivery-headers>).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_events_that_share_an_event_uuid_are_both_built() {
    let lab = Linked::start().await;
    let (first_sha, first) = lab.push("main", "One");
    let (second_sha, mut second) = lab.push("main", "Two");
    second.event_uuid = first.event_uuid.clone();

    assert_eq!(
        lab.deliver(&first).await["duplicate"],
        serde_json::Value::Null
    );
    assert_eq!(
        lab.deliver(&second).await["duplicate"],
        serde_json::Value::Null
    );

    lab.wait_for_build_of(&first_sha).await;
    lab.wait_for_build_of(&second_sha).await;
    // And each of them, sent again, is known.
    assert_eq!(lab.deliver(&first).await["duplicate"], true);
    assert_eq!(lab.deliver(&second).await["duplicate"], true);
    assert_eq!(lab.owner.builds(&lab.app).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_gitlab_without_idempotency_keys_is_told_apart_by_event_uuid() {
    let lab = Linked::start().await;
    // `Idempotency-Key` came with GitLab 17.4.
    lab.gitlab.set_version("17.3.2-ee");
    let (first_sha, first) = lab.push("main", "One");
    let (second_sha, second) = lab.push("main", "Two");

    assert_eq!(
        lab.deliver(&first).await["duplicate"],
        serde_json::Value::Null
    );
    assert_eq!(lab.deliver(&first).await["duplicate"], true);
    assert_eq!(
        lab.deliver(&second).await["duplicate"],
        serde_json::Value::Null
    );

    lab.wait_for_build_of(&first_sha).await;
    lab.wait_for_build_of(&second_sha).await;
    assert_eq!(lab.owner.builds(&lab.app).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tag_push_builds_the_tagged_commit() {
    let lab = Linked::start().await;
    let tagged = lab.gitlab.tag(lab.project, "v1.2.0", "main");

    lab.deliver(&tagged).await;

    let build = lab.wait_for_build_of(&lab.first).await;
    assert_eq!(build["trigger_event"], "tag_push");
    assert_eq!(build["trigger_ref"], "v1.2.0");
    lab.oore.start_runner(&lab.owner, "builder-1").await;
    let build_id = build["id"].as_str().unwrap();
    lab.owner.wait_for_build_to_succeed(build_id).await;
    // GitLab shows the result on the tagged commit.
    let status = lab.wait_for_status(&lab.first, "success").await;
    assert_eq!(status.sha, lab.first);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_request_is_built_at_the_head_of_its_source_branch() {
    let lab = Linked::start().await;
    let feature = Commit::new("Add login").put("lib/login.dart", "// login\n");
    let head = lab.gitlab.push(lab.project, "feature/login", feature).sha;
    let (iid, opened) =
        lab.gitlab
            .open_merge_request(lab.project, "feature/login", "main", lab.ada, "Add login");

    lab.deliver(&opened).await;

    let build = lab.wait_for_build_of(&head).await;
    assert_eq!(build["trigger_event"], "Merge Request Hook");
    assert_eq!(build["branch"], "feature/login");
    lab.oore.start_runner(&lab.owner, "builder-1").await;
    let build_id = build["id"].as_str().unwrap();
    lab.owner.wait_for_build_to_succeed(build_id).await;
    let status = lab.wait_for_status(&head, "success").await;
    assert_eq!(status.git_ref, "feature/login");
    // Oore tells GitLab through the commit status only: it writes no
    // comment on the merge request.
    assert!(lab.gitlab.notes(lab.project, iid).is_empty());

    // A new commit on the branch updates the merge request, and is built.
    let more = Commit::new("Fix login").put("lib/login.dart", "// fixed\n");
    let pushed = lab.gitlab.push(lab.project, "feature/login", more);
    let update = &pushed.events[1];
    assert_eq!(update.payload["object_attributes"]["action"], "update");
    lab.deliver(update).await;
    lab.wait_for_build_of(&pushed.sha).await;
    // Closing it brings no new revision, so nothing is built. The push that
    // follows is, and by then the close has had its turn.
    let closed = lab.gitlab.close_merge_request(lab.project, iid);
    lab.deliver(&closed).await;
    let (sha, push) = lab.push("main", "After the close");
    lab.deliver(&push).await;
    lab.wait_for_build_of(&sha).await;
    assert_eq!(lab.owner.builds(&lab.app).await.len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_request_from_a_fork_is_not_built() {
    let lab = Linked::start().await;
    let mallory = lab.gitlab.user("mallory");
    let fork = lab.gitlab.fork(lab.project, mallory);
    let change = Commit::new("Read the secrets").put(".oore.yaml", "version: 2\n");
    lab.gitlab.push_as(fork, "main", mallory, vec![change]);
    let (_, opened) = lab.gitlab.open_merge_request_from(
        lab.project,
        fork,
        "main",
        "main",
        mallory,
        "A helpful change",
    );

    lab.deliver(&opened).await;

    let (sha, push) = lab.push("main", "After the fork");
    lab.deliver(&push).await;
    lab.wait_for_build_of(&sha).await;
    let builds = lab.owner.builds(&lab.app).await;
    assert_eq!(builds.len(), 1, "only the push is built: {builds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_branch_or_a_tag_starts_no_build() {
    let lab = Linked::start().await;
    lab.push("old", "A branch to delete");
    lab.gitlab.tag(lab.project, "v0.1.0", "main");
    let branch_gone = lab.gitlab.delete_branch(lab.project, "old");
    let tag_gone = lab.gitlab.delete_tag(lab.project, "v0.1.0");
    assert_eq!(
        branch_gone.payload["after"],
        oore_fakes::gitlab::GitLab::ZEROS
    );

    lab.deliver(&branch_gone).await;
    lab.deliver(&tag_gone).await;

    let (sha, push) = lab.push("main", "After the deletions");
    lab.deliver(&push).await;
    lab.wait_for_build_of(&sha).await;
    let builds = lab.owner.builds(&lab.app).await;
    assert_eq!(builds.len(), 1, "only the push is built: {builds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_for_an_unknown_address_or_method_is_not_taken() {
    let lab = Linked::start().await;
    let (status, _) = lab
        .oore
        .api()
        .send(Method::GET, "/v1/webhooks/gitlab", None)
        .await;
    assert_eq!(status, 405);
    let (_, push) = lab.push("main", "Say hello");
    let sent = lab
        .gitlab
        .send(&format!("{}x", lab.hook_url), Some(&lab.hook_secret), &push)
        .await;
    assert_ne!(sent.status, 200);
    assert!(accepted(&lab.gitlab.deliver(&push).await[0])["ok"] == true);
}
