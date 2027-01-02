//! Trouble at GitHub while Oore reports a build: an expired token, a
//! suspended installation, rate limits, a missing permission, a lost or slow
//! answer. Each test says what a person sees and what must not happen twice.

use std::time::Duration;

use oore_fakes::Fault;
use oore_fakes::github::{GitHub, PullRequest};
use serde_json::Value;

use crate::harness::wait_for;
use crate::source::Mirror;
use crate::world::{Demo, GitHubSources, REPO};

const ON: &str = "push: { branches: [main] }\npull_request: true";
const CHECK_RUNS: &str = "/repos/acme/app/check-runs*";

/// The statuses GitHub answered to requests that make or change a check run.
fn check_run_writes(github: &GitHub) -> Vec<u16> {
    let asked = github.served.shared.requests.all();
    asked
        .iter()
        .filter(|asked| asked.method != "GET" && asked.path.contains("/check-runs"))
        .map(|asked| asked.status)
        .collect()
}

/// The answers among them that were not a success.
fn refusals(github: &GitHub) -> Vec<u16> {
    let mut writes = check_run_writes(github);
    writes.retain(|status| !(200..300).contains(status));
    writes
}

/// A demo whose first pushed commit is being built, held at the gate: the
/// commit's check run says so. Returns the commit and the build's id.
async fn demo_with_a_running_build<'a>(
    github: &'a GitHub,
    mirror: &'a Mirror,
) -> (Demo<'a>, String, String) {
    let demo = Demo::start_gated(github, mirror, ON).await;
    demo.start_runner().await;
    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let build = demo.wait_for_build_of(&pushed.sha).await;
    demo.wait_for_check(&pushed.sha, |run| run["status"] == "in_progress")
        .await;
    (demo, pushed.sha, build.id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installation_token_that_expired_is_replaced_and_the_report_lands() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let (demo, sha, build_id) = demo_with_a_running_build(&github, &mirror).await;
    let tokens_before = github
        .served
        .shared
        .requests
        .count("POST", "/app/installations/*/access_tokens");

    // GitHub's tokens live an hour. Oore still holds the one it reported
    // "running" with.
    github
        .served
        .shared
        .clock
        .advance(Duration::from_secs(2 * 60 * 60));
    demo.gate.open(&sha);
    demo.owner.wait_for_build_to_succeed(&build_id).await;

    demo.wait_for_conclusion(&sha, "success").await;
    let requests = &github.served.shared.requests;
    assert!(
        requests
            .matching("PATCH", CHECK_RUNS)
            .iter()
            .any(|asked| asked.status == 401),
        "GitHub turned the old token down"
    );
    assert!(requests.count("POST", "/app/installations/*/access_tokens") > tokens_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_suspended_installation_holds_the_report_until_it_is_back() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let (demo, sha, build_id) = demo_with_a_running_build(&github, &mirror).await;

    let suspended = github.suspend(demo.installed.id);
    demo.deliver(&suspended).await;
    demo.gate.open(&sha);

    // The build ends in Oore whatever GitHub says.
    demo.owner.wait_for_build_to_succeed(&build_id).await;
    wait_for(
        "GitHub to refuse a token for the suspended installation",
        || async {
            let asked = github
                .served
                .shared
                .requests
                .matching("POST", "/app/installations/*/access_tokens");
            asked.iter().any(|asked| asked.status == 403).then_some(())
        },
    )
    .await;
    assert_eq!(demo.check_runs(&sha)[0]["status"], "in_progress");

    let back = github.unsuspend(demo.installed.id);
    demo.deliver(&back).await;
    demo.wait_for_conclusion(&sha, "success").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exhausted_rate_limit_delays_the_report_and_does_not_lose_it() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let (demo, sha, build_id) = demo_with_a_running_build(&github, &mirror).await;

    github.exhaust_rate_limit_from_first_refusal(demo.installed.id, Duration::from_secs(3));
    demo.gate.open(&sha);
    demo.owner.wait_for_build_to_succeed(&build_id).await;

    demo.wait_for_conclusion(&sha, "success").await;
    // Refused once: Oore waited for the reset GitHub named instead of
    // asking again and again.
    assert_eq!(refusals(&github), [403]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secondary_rate_limit_is_waited_out_for_as_long_as_github_says() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let (demo, sha, build_id) = demo_with_a_running_build(&github, &mirror).await;

    github.answer_rate_limits_with_429(true);
    github.trip_secondary_limit_from_first_refusal(Duration::from_secs(3));
    demo.gate.open(&sha);
    demo.owner.wait_for_build_to_succeed(&build_id).await;

    demo.wait_for_conclusion(&sha, "success").await;
    assert_eq!(refusals(&github), [429]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_answer_to_a_new_check_run_does_not_make_a_second_one() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;
    // GitHub makes the check run, and Oore never hears its id.
    github
        .served
        .shared
        .faults
        .plant(Fault::on("POST", CHECK_RUNS).lose_reply().once());

    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let build = demo.wait_for_build_of(&pushed.sha).await;
    demo.owner.wait_for_build_to_succeed(&build.id).await;

    // Oore tries again, finds the run GitHub made, and writes to it.
    let requests = &github.served.shared.requests;
    wait_for("Oore to write its check run again", || async {
        (requests.count("PATCH", CHECK_RUNS) + requests.count("POST", CHECK_RUNS) >= 2)
            .then_some(())
    })
    .await;
    let done = demo.wait_for_conclusion(&pushed.sha, "success").await;
    assert_eq!(done["external_id"], build.id.as_str());
    assert_eq!(requests.count("POST", CHECK_RUNS), 1, "made once");
    assert!(requests.count("GET", &format!("/repos/{REPO}/commits/*/check-runs")) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_answer_to_a_new_comment_on_a_busy_pull_request_does_not_make_a_second_one() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;
    let branch = demo.push("feature", "work", &[("lib.dart", b"1")]).await;
    let opened = github.open_pull(REPO, PullRequest::new("Add work", "feature", "main"));
    // More comments than GitHub lists on one page.
    for number in 1..=130 {
        github.comment_as(REPO, opened.number, "octocat", &format!("comment {number}"));
    }
    let comments = format!("/repos/{REPO}/issues/{}/comments", opened.number);
    github
        .served
        .shared
        .faults
        .plant(Fault::on("POST", &comments).lose_reply().once());

    demo.deliver(&opened.webhooks).await;
    let build = demo.wait_for_build_of(&branch.sha).await;
    demo.owner.wait_for_build_to_succeed(&build.id).await;

    // Oore tries again, finds the comment GitHub made, and writes to it.
    let requests = &github.served.shared.requests;
    let changed = format!("/repos/{REPO}/issues/comments/*");
    wait_for("Oore to write its comment again", || async {
        (requests.count("PATCH", &changed) + requests.count("POST", &comments) >= 2).then_some(())
    })
    .await;
    let ours: Vec<Value> = github
        .comments(REPO, opened.number)
        .into_iter()
        .filter(|comment| comment["user"]["type"] == "Bot")
        .collect();
    assert_eq!(ours.len(), 1, "{ours:#?}");
    assert_eq!(requests.count("POST", &comments), 1, "made once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_404_that_passes_delays_the_comment_and_does_not_lose_it() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;
    let branch = demo.push("feature", "work", &[("lib.dart", b"1")]).await;
    let opened = github.open_pull(REPO, PullRequest::new("Add work", "feature", "main"));
    let comments = format!("/repos/{REPO}/issues/{}/comments", opened.number);
    github.served.shared.faults.plant(
        Fault::on("POST", &comments)
            .reply(404, r#"{"message":"Not Found"}"#)
            .once(),
    );

    demo.deliver(&opened.webhooks).await;
    let build = demo.wait_for_build_of(&branch.sha).await;
    demo.owner.wait_for_build_to_succeed(&build.id).await;

    wait_for("the comment", || async {
        (!github.comments(REPO, opened.number).is_empty()).then_some(())
    })
    .await;
    assert_eq!(github.comments(REPO, opened.number).len(), 1);
    assert_eq!(github.served.shared.requests.count("POST", &comments), 2);
    demo.wait_for_conclusion(&branch.sha, "success").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_github_delays_the_check_and_not_the_build() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;
    github
        .served
        .shared
        .faults
        .plant(Fault::on("*", CHECK_RUNS).delay(Duration::from_secs(3)));

    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let build = demo.wait_for_build_of(&pushed.sha).await;
    demo.owner.wait_for_build_to_succeed(&build.id).await;
    demo.wait_for_conclusion(&pushed.sha, "success").await;
    assert_eq!(github.served.shared.requests.count("POST", CHECK_RUNS), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installation_without_the_checks_permission_costs_the_check_and_not_the_build() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;
    demo.start_runner().await;
    // The account's owner has not accepted that the app writes checks.
    let narrowed = github.set_installation_permissions(
        demo.installed.id,
        &[("contents", "read"), ("metadata", "read")],
    );
    demo.deliver(&narrowed).await;

    let pushed = demo.push("main", "a change", &[("README.md", b"1")]).await;
    let build = demo.wait_for_build_of(&pushed.sha).await;
    demo.owner.wait_for_build_to_succeed(&build.id).await;
    // GitHub refuses the check run for the token Oore read the pipeline
    // file with, and again for a new one. Then Oore gives the report up.
    // A slow machine reports the running build too, so wait until it is done
    // with this one: the owner's yes must not find a report still to send.
    demo.wait_until_done_reporting(&build.id).await;
    let refused = refusals(&github);
    assert!(
        refused.len() >= 2 && refused.iter().all(|status| *status == 403),
        "{refused:?}"
    );

    // The owner accepts, and the next build's check lands.
    let accepted = github.set_installation_permissions(
        demo.installed.id,
        &[
            ("contents", "read"),
            ("metadata", "read"),
            ("checks", "write"),
            ("pull_requests", "write"),
        ],
    );
    demo.deliver(&accepted).await;
    let next = demo.push("main", "another", &[("README.md", b"2")]).await;
    let next_build = demo.wait_for_build_of(&next.sha).await;
    demo.owner.wait_for_build_to_succeed(&next_build.id).await;
    demo.wait_for_conclusion(&next.sha, "success").await;
    assert!(demo.check_runs(&pushed.sha).is_empty());
    assert_eq!(refusals(&github), refused, "Oore did not ask again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uninstalled_app_leaves_its_apps_without_a_source() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let demo = Demo::start(&github, &mirror, ON).await;

    let gone = github.uninstall(demo.installed.id);
    demo.deliver(&gone).await;

    // GitHub's webhook is enough: nobody presses "Sync".
    wait_for("Oore to forget the installation", || async {
        let integration = &demo.connected.integration_id;
        let installations = demo.owner.installations(integration).await;
        installations.is_empty().then_some(())
    })
    .await;
    let project = demo.owner.app(&demo.app).await;
    assert!(project["repository_id"].is_null(), "{project}");
    let (status, refused) = demo
        .owner
        .send(
            reqwest::Method::POST,
            &format!("/v1/projects/{}/builds", demo.app.id),
            Some(&serde_json::json!({ "pipeline_id": demo.pipeline.id })),
        )
        .await;
    assert!(status.is_client_error(), "{status} {refused}");
}
