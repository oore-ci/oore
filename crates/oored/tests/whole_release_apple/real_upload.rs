//! How far the runner's own upload gets in a test today, with the real
//! runner and the stand-in `xcrun` in place. Linux only: on a Mac the same
//! runner goes on to build.

use reqwest::Method;
use serde_json::json;

use crate::asc::AppStoreApi;
use crate::stage::Stage;
use crate::xcrun::write_fake_xcrun;

/// A Linux runner can be given the `macos` label through the API, so the
/// scheduler hands it the iOS build. The runner itself then stops before
/// any step (`oore-runner/src/lib.rs` `require_host_can_build`): the first
/// of the gates between a test and the real `xcrun altool` call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_linux_runner_given_the_ios_build_refuses_it_before_any_step() {
    let stage = Stage::start("{ app_store: { submit_for_review: true } }").await;
    let runner = stage.oore.start_runner(&stage.owner, "linux-as-mac").await;
    write_fake_xcrun(&runner.tools_dir, &stage.apple);
    let (status, answer) = stage
        .owner
        .send(
            Method::PATCH,
            &format!("/v1/runners/{}", runner.id),
            Some(&json!({ "custom_labels": ["macos"] })),
        )
        .await;
    assert!(status.is_success(), "{status}: {answer}");

    let build = stage.owner.start_build(&stage.app, &stage.pipeline).await;
    let ended = stage.owner.wait_for_build_to_end(&build.id).await;
    assert_eq!(ended.status, "failed");
    assert_eq!(
        ended.steps(),
        [("checkout".to_string(), "succeeded".to_string())],
        "no step after the checkout ran"
    );
    // The runner's reason ("This runner runs linux, and iOS builds need a
    // Mac…") goes to the runner's own log only: neither the build nor its
    // log carries it, so it is not asserted here.
    // Nothing was uploaded and no release exists.
    assert!(stage.apple.resources("builds").is_empty());
    assert!(stage.owner.releases(&stage.app).await.is_empty());
}
