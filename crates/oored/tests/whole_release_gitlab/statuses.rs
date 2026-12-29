//! Commit statuses when GitLab does not simply take them.

use serde_json::json;

use crate::lab::{Linked, STATUS_NAME, WEB};

/// "If an update is already in progress for a SHA/ref combination, a 409
/// error is returned. To handle this error, retry the request."
/// (<https://docs.gitlab.com/api/commits/#set-commit-pipeline-status>)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_gitlab_is_too_busy_to_take_is_sent_again() {
    let lab = Linked::start().await;
    lab.gitlab.status_updates_in_progress(1);

    let (sha, build) = lab.build_a_push("Say hello").await;

    assert_eq!(build.status, "succeeded");
    lab.wait_for_status(&sha, "success").await;
    let posts = lab.status_posts();
    assert_eq!(posts[0], 409, "{posts:?}");
    assert_eq!(posts.last(), Some(&201), "{posts:?}");
    assert_eq!(lab.shown(&sha).len(), 1);
}

/// GitLab refuses to move a job to the state it is in already ("Cannot
/// transition status via :enqueue from :pending"). A second build of a
/// commit, queued while the first still waits, runs into that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_build_of_a_commit_ends_with_its_own_result_on_gitlab() {
    let lab = Linked::start().await;
    let run_build = || async {
        let path = format!("/v1/projects/{}/builds", lab.app.id);
        let started = lab
            .owner
            .post(&path, json!({ "pipeline_id": lab.pipeline_id }))
            .await;
        started["build"]["id"].as_str().unwrap().to_string()
    };

    let first = run_build().await;
    let pending = lab.wait_for_status(&lab.first, "pending").await;
    assert_eq!(pending.target_url, Some(format!("{WEB}/builds/{first}")));
    let second = run_build().await;
    // GitLab refuses the second "pending", and Oore does not take that for
    // a failure to try again and again.
    crate::harness::wait_for("the refused status", || async {
        lab.status_posts().contains(&400).then_some(())
    })
    .await;

    lab.oore.start_runner(&lab.owner, "builder-1").await;
    lab.owner.wait_for_build_to_end(&first).await;
    lab.owner.wait_for_build_to_succeed(&second).await;
    let done = crate::harness::wait_for("the second build's result on GitLab", || async {
        let status = lab.shown(&lab.first).into_iter().next()?;
        (status.state == "success" && status.target_url == Some(format!("{WEB}/builds/{second}")))
            .then_some(status)
    })
    .await;
    assert_eq!(done.description.as_deref(), Some("Build #2 succeeded"));
    let shown = lab.shown(&lab.first);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(lab.status_posts().iter().filter(|s| **s == 400).count(), 1);
}

/// GitLab takes a `ref` and a `target_url` of up to 255 characters and
/// refuses the whole status for a longer one
/// (<https://docs.gitlab.com/api/commits/#set-commit-pipeline-status>).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_name_and_a_link_too_long_for_gitlab_do_not_cost_the_status() {
    let lab = Linked::start().await;
    // A web address so long that the link to a build passes 255 characters.
    let label = "a".repeat(60);
    let web = format!("https://{label}.{label}.{label}.{label}.example.test");
    lab.owner
        .put(
            "/v1/settings/external-access/network",
            json!({ "allowed_origins": [web] }),
        )
        .await;
    let branch = format!("feature/{}", "x".repeat(250));
    lab.oore.start_runner(&lab.owner, "builder-1").await;

    let (sha, push) = lab.push(&branch, "On a long branch");
    lab.deliver(&push).await;
    let build = lab.wait_for_build_of(&sha).await;
    assert_eq!(build["branch"], branch.as_str());
    let build_id = build["id"].as_str().unwrap();
    lab.owner.wait_for_build_to_succeed(build_id).await;

    let status = lab.wait_for_status(&sha, "success").await;
    assert_eq!(status.name, STATUS_NAME);
    assert_eq!(status.target_url, None, "a link cannot be cut short");
    assert_eq!(status.git_ref, branch, "GitLab found the branch itself");
    let posts = lab.status_posts();
    assert!(posts.iter().all(|status| *status == 201), "{posts:?}");
}
