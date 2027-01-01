//! GitLab in trouble, or the source's access to it: what the user sees, and
//! what must not happen twice.

use std::time::Duration;

use oore_fakes::Fault;
use oore_fakes::gitlab::{Commit, GitLab, Namespace, Role};
use reqwest::Method;
use serde_json::json;

use crate::harness::wait_for;
use crate::lab::{GitLabCalls, Linked, STATUS_POSTS, pipeline_file, start_oore};

/// A day `days` from now, like `2027-01-31`.
fn day_in(days: u64) -> String {
    (chrono::Utc::now() + chrono::Days::new(days))
        .format("%Y-%m-%d")
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_that_expires_while_a_build_waits_fails_the_build_and_asks_for_a_new_token() {
    let gitlab = GitLab::start().await;
    let lab = Linked::start_on(gitlab, false, &["api"], Some(&day_in(2))).await;
    let (sha, push) = lab.push("main", "Say hello");
    lab.deliver(&push).await;
    let build = lab.wait_for_build_of(&sha).await;
    let build_id = build["id"].as_str().unwrap();
    lab.wait_for_status(&sha, "pending").await;

    // Three days pass at GitLab: the token is over.
    lab.gitlab
        .served
        .shared
        .clock
        .advance(Duration::from_secs(3 * 24 * 3600));
    lab.oore.start_runner(&lab.owner, "builder-1").await;

    // The build cannot get the code. It fails instead of waiting.
    let build = lab.owner.wait_for_build_to_end(build_id).await;
    assert_eq!(build.status, "failed", "{}", build.json);
    assert_eq!(lab.owner.artifacts(build_id).await.len(), 0);
    // Oore shows the source as broken and says what to do about it.
    let source = wait_for("the source to show the refusal", || async {
        let source = lab.owner.source(&lab.source).await;
        (source["status"] == "error").then_some(source)
    })
    .await;
    assert!(
        matches!(
            source["status_reason"].as_str(),
            Some("expired" | "rejected")
        ),
        "{source}"
    );
    let incidents = lab.owner.incidents().await;
    assert_eq!(incidents.len(), 1, "{incidents:?}");
    assert_eq!(incidents[0]["resource_id"], lab.source.id.as_str());
    assert_eq!(incidents[0]["repair_action"], "Replace access token");
    assert_eq!(incidents[0]["severity"], "critical");
    // GitLab could not be told: the commit still reads as waiting.
    assert_eq!(lab.shown(&sha)[0].state, "pending");

    // A new token repairs the source, and GitLab then learns the result.
    let fresh = lab.gitlab.personal_token(lab.ada, &["api"], None);
    let path = format!("/v1/integrations/{}/gitlab-token", lab.source.id);
    lab.owner.put(&path, json!({ "access_token": fresh })).await;
    assert_eq!(lab.owner.source(&lab.source).await["status"], "active");
    assert!(lab.owner.incidents().await.is_empty());
    let failed = lab.wait_for_status(&sha, "failed").await;
    assert_eq!(failed.description.as_deref(), Some("Build #1 failed"));
    // And the next push builds as before.
    let (next, build) = lab.build_a_push("After the repair").await;
    assert_eq!(build.status, "succeeded");
    lab.wait_for_status(&next, "success").await;
}

/// GitLab answers 401 for more than a dead token, and a proxy in front of
/// it may too. Oore asks `GET /user` with the same token, as GitLab says
/// (<https://docs.gitlab.com/api/rest/troubleshooting/#status-code-401>),
/// and only a 401 there too breaks the source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_401_from_gitlab_does_not_cut_the_source_off() {
    let lab = Linked::start().await;
    let shared = &lab.gitlab.served.shared;
    shared.faults.plant(
        Fault::on("GET", "/api/v4/projects")
            .reply(401, r#"{"message":"401 Unauthorized"}"#)
            .once(),
    );
    lab.owner.sync(&lab.source).await;

    // The token is as good as before.
    let (sha, push) = lab.push("main", "Say hello");
    let delivered = lab.gitlab.deliver(&push).await;
    assert_eq!(delivered[0].status, 200, "{}", delivered[0].body);
    lab.wait_for_build_of(&sha).await;
    assert_eq!(lab.owner.source(&lab.source).await["status"], "active");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limit_makes_the_status_wait_as_long_as_gitlab_asks() {
    let lab = Linked::start().await;
    let limit = Fault::on("POST", STATUS_POSTS)
        .reply(429, "Retry later\n")
        .header("Retry-After", "1")
        .once();
    lab.gitlab.served.shared.faults.plant(limit);

    let (sha, build) = lab.build_a_push("Say hello").await;

    assert_eq!(
        build.status, "succeeded",
        "the build does not wait for GitLab"
    );
    lab.wait_for_status(&sha, "success").await;
    let posts = lab.status_posts();
    assert_eq!(posts[0], 429, "{posts:?}");
    assert!(posts[1..].iter().all(|status| *status == 201), "{posts:?}");
    assert_eq!(lab.shown(&sha).len(), 1);
    assert_eq!(lab.owner.source(&lab.source).await["status"], "active");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_whose_answer_is_lost_is_not_shown_twice() {
    let lab = Linked::start().await;
    let lost = Fault::on("POST", STATUS_POSTS).lose_reply().once();
    lab.gitlab.served.shared.faults.plant(lost);

    let (sha, build) = lab.build_a_push("Say hello").await;

    assert_eq!(build.status, "succeeded");
    // GitLab had the status from the first post. Oore, without an answer,
    // posts it again.
    wait_for("Oore to post the status again", || async {
        let posts = lab.status_posts();
        (posts.len() >= 2 && posts.last() == Some(&201)).then_some(())
    })
    .await;
    lab.wait_for_status(&sha, "success").await;
    let shown = lab.shown(&sha);
    assert_eq!(shown.len(), 1, "GitLab shows one status: {shown:?}");
    assert_eq!(shown[0].state, "success");
    assert_eq!(lab.gitlab.pipelines(lab.project).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_gitlab_slows_the_build_down_and_loses_nothing() {
    let lab = Linked::start().await;
    let slow = Duration::from_millis(700);
    let faults = &lab.gitlab.served.shared.faults;
    faults.plant(Fault::on("*", "/ada/app.git/*").delay(slow));
    faults.plant(Fault::on("POST", STATUS_POSTS).delay(slow));
    faults.plant(Fault::on("GET", "/api/v4/projects/*/repository/*").delay(slow));

    let (sha, build) = lab.build_a_push("Say hello").await;

    assert_eq!(build.status, "succeeded");
    assert_eq!(lab.owner.artifacts(&build.id).await.len(), 1);
    lab.wait_for_status(&sha, "success").await;
    assert_eq!(lab.shown(&sha).len(), 1);
}

/// "Create commit status" needs the Developer role
/// (<https://docs.gitlab.com/user/permissions/>). A Reporter reads the code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_of_a_reporter_builds_and_is_refused_the_status_once() {
    let gitlab = GitLab::start().await;
    let (oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    let rita = gitlab.user("rita");
    let project = gitlab.project(Namespace::User(ada), "app");
    gitlab.add_member(project, rita, Role::Reporter);
    let file = Commit::new("Add the pipeline").put(".oore.yaml", pipeline_file(None));
    let first = gitlab.push(project, "main", file).sha;
    let token = gitlab.personal_token(rita, &["api"], None);
    let source = owner.connect_token(gitlab.url(), &token).await;
    let lab = Linked::link(gitlab, oore, owner, source, token, ada, project, first).await;

    let (first_sha, build) = lab.build_a_push("One").await;
    assert_eq!(build.status, "succeeded");
    let (second_sha, build) = lab.build_a_push("Two").await;
    assert_eq!(build.status, "succeeded");

    // Once Oore has been refused the second commit's status, it has long
    // stopped asking about the first: no status, and no try after try.
    let requests = &lab.gitlab.served.shared.requests;
    let posts_for = |sha: &str| requests.matching("POST", &format!("*/statuses/{sha}"));
    // Reports are sent beside the build, so neither commit's comes first.
    wait_for("the refusals for both commits", || async {
        (!posts_for(&second_sha).is_empty() && !posts_for(&first_sha).is_empty()).then_some(())
    })
    .await;
    let first_posts = posts_for(&first_sha);
    assert!((1..=3).contains(&first_posts.len()), "{first_posts:?}");
    assert!(first_posts.iter().all(|asked| asked.status == 403));
    assert!(lab.shown(&first_sha).is_empty());
    // The token itself is fine, and Oore does not say otherwise.
    assert_eq!(lab.owner.source(&lab.source).await["status"], "active");
    // Oore stores what an answer means after GitLab has sent it.
    let incidents = wait_for("the warning", || async {
        let incidents = lab.owner.incidents().await;
        (!incidents.is_empty()).then_some(incidents)
    })
    .await;
    assert_eq!(incidents.len(), 1, "{incidents:?}");
    assert_eq!(incidents[0]["reason"], "commit_status_refused");
    assert_eq!(incidents[0]["severity"], "warning");
    assert!(
        incidents[0]["repair_action"]
            .as_str()
            .unwrap()
            .contains("Developer role"),
        "{incidents:?}"
    );
    // The daemon's log names the role: the token has the `api` scope.
    // Oore writes that line after it has stored the warning.
    wait_for("the log line that names the role", || async {
        let log = std::fs::read_to_string(lab.oore.root().join("oored.log")).unwrap();
        log.contains("needs at least the Developer role")
            .then_some(())
    })
    .await;

    // Someone gives Rita the role: the next status is taken and it clears.
    lab.gitlab.add_member(lab.project, rita, Role::Developer);
    let (sha, _) = lab.build_a_push("Three").await;
    lab.wait_for_status(&sha, "success").await;
    wait_for("the warning to clear", || async {
        lab.owner.incidents().await.is_empty().then_some(())
    })
    .await;
}

/// A read-only token is refused for its scope, and the log says that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_token_builds_and_the_log_says_which_scope_a_status_needs() {
    let lab = Linked::start_with(false, &["read_api", "read_repository"]).await;

    let (sha, build) = lab.build_a_push("One").await;

    assert_eq!(build.status, "succeeded");
    wait_for("the refusal of the status", || async {
        lab.status_posts().contains(&403).then_some(())
    })
    .await;
    assert!(lab.shown(&sha).is_empty());
    let log = wait_for("the log line about the refusal", || async {
        let log = std::fs::read_to_string(lab.oore.root().join("oored.log")).unwrap();
        log.contains("GitLab refused the commit status")
            .then_some(log)
    })
    .await;
    assert!(log.contains("needs the api scope"), "{log}");
    assert!(!log.contains("Developer role"), "{log}");
    assert_eq!(lab.owner.source(&lab.source).await["status"], "active");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renamed_project_builds_from_its_new_address_after_a_sync() {
    let lab = Linked::start().await;
    lab.gitlab.rename_project(lab.project, "mobile-app");

    let (status, answer) = lab.owner.sync(&lab.source).await;

    assert_eq!(status, 200, "{answer}");
    let repository = lab.owner.repository(&lab.source, "ada/mobile-app").await;
    assert_eq!(
        repository["id"],
        lab.repository_id.as_str(),
        "the same repository"
    );
    assert_eq!(lab.owner.repositories(&lab.source).await.len(), 1);
    let (sha, build) = lab.build_a_push("After the rename").await;
    assert_eq!(build.status, "succeeded", "{}", build.json);
    assert_eq!(
        build.json["config_snapshot"]["repo_url"],
        format!("{}/ada/mobile-app.git", lab.gitlab.url())
    );
    lab.wait_for_status(&sha, "success").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_project_leaves_the_list_and_its_webhook_is_refused() {
    let lab = Linked::start().await;
    let (_, push) = lab.push("main", "The last push");
    lab.gitlab.delete_project(lab.project);

    let (status, answer) = lab.owner.sync(&lab.source).await;

    assert_eq!(status, 200, "{answer}");
    assert!(lab.owner.repositories(&lab.source).await.is_empty());
    // A delivery that was still on its way finds no repository to belong to.
    let late = lab
        .gitlab
        .send(&lab.hook_url, Some(&lab.hook_secret), &push)
        .await;
    assert_eq!(late.status, 401, "{}", late.body);
    // The app is still there, and "Run build" says why it cannot.
    let (status, answer) = lab
        .owner
        .send(
            Method::POST,
            &format!("/v1/projects/{}/builds", lab.app.id),
            Some(&json!({ "pipeline_id": lab.pipeline_id })),
        )
        .await;
    assert!(status.is_client_error(), "{status} {answer}");
    assert!(lab.owner.builds(&lab.app).await.is_empty());
}
