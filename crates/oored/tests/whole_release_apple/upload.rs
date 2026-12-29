//! The upload, with the test as the Mac runner (see `runner`), up to the
//! release Oore records for it.

use reqwest::Method;
use serde_json::json;

use crate::asc::AppStoreApi;
use crate::runner::{Ipa, altool};
use crate::stage::{BUNDLE_ID, ISSUER_ID, KEY_ID, Stage};

const PUBLISH: &str = "{ app_store: { submit_for_review: true } }";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uploaded_build_becomes_a_release_waiting_for_apple_to_process_it() {
    let stage = Stage::start(PUBLISH).await;
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.1.0", "7");

    let release = stage.upload(&runner, &ipa, None).await;

    assert_eq!(release["store"], "app_store");
    assert_eq!(release["track"], "app_store");
    assert_eq!(release["origin"], "oore");
    assert_eq!(release["package_name"], BUNDLE_ID);
    assert_eq!(release["version_name"], "1.1.0");
    assert_eq!(release["version_code"], 7);
    assert_eq!(release["state"], "processing");
    assert_eq!(
        release["state_reason"],
        "Uploaded to App Store Connect; waiting for Apple to process the build"
    );
    assert_eq!(release["allowed_actions"], json!(["retry"]));
    // Apple has the build, still processing; nothing is submitted yet.
    let build = stage
        .apple
        .resource("builds", &stage.build_at_apple(&ipa))
        .expect("the build");
    assert_eq!(build["attributes"]["processingState"], "PROCESSING");
    assert!(
        stage
            .apple
            .find_version(&stage.apple_app, "1.1.0")
            .is_none()
    );
    let build_id = release["build_id"].as_str().expect("the build's id");
    assert_eq!(stage.owner.build(build_id).await.status, "succeeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_preflight_tells_the_runner_what_apple_already_has() {
    let stage = Stage::start(PUBLISH).await;
    stage.apple.add_live_version(&stage.apple_app, "1.0.0", "1");
    let runner = stage.runner().await;
    stage.owner.start_build(&stage.app, &stage.pipeline).await;
    let job = runner.claim().await;

    let next = runner
        .preflight(&job, &Ipa::new(BUNDLE_ID, "1.1.0", "2"))
        .await;
    assert_eq!(next, json!({ "app_found": true, "live_version": "1.0.0" }));
    let same = runner
        .preflight(&job, &Ipa::new(BUNDLE_ID, "1.0.0", "2"))
        .await;
    assert_eq!(
        same,
        json!({
            "app_found": true,
            "live_version": "1.0.0",
            "version_state": "READY_FOR_DISTRIBUTION",
            "highest_build_number": "1",
        })
    );
    let unknown = runner
        .preflight(&job, &Ipa::new("build.oore.unknown", "1.0.0", "1"))
        .await;
    assert_eq!(unknown, json!({ "app_found": false }));
}

/// altool refuses a build number Apple already has for the version. The
/// runner fails the build; Oore records no second release and the first
/// build at Apple is untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_number_apple_already_has_is_refused_and_no_release_is_recorded() {
    let stage = Stage::start(PUBLISH).await;
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.1.0", "7");
    stage.upload(&runner, &ipa, None).await;

    let checked = altool(
        &stage.apple,
        "validate",
        &ipa,
        &stage.key.key_id,
        &stage.key.issuer_id,
    )
    .await;
    assert!(!checked.succeeded());
    let (job, uploaded) = stage.upload_attempt(&runner, &ipa).await;
    assert!(!uploaded.succeeded(), "{uploaded:?}");
    assert!(
        uploaded.reason().contains("bundle version must be higher"),
        "altool names the build number: {}",
        uploaded.reason()
    );
    runner.fail(&job, &uploaded.reason()).await;

    assert_eq!(stage.owner.build(&job.build_id).await.status, "failed");
    assert!(
        stage
            .owner
            .releases_of_build(&job.build_id)
            .await
            .is_empty()
    );
    assert_eq!(stage.owner.releases(&stage.app).await.len(), 1);
    assert_eq!(stage.apple.resources("builds").len(), 1);
}

/// The daemon takes the app's identity from the IPA the runner signed for
/// the App Store, not from the runner's report: without one, no release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_report_for_a_build_without_a_signed_ipa_is_refused() {
    let stage = Stage::start(PUBLISH).await;
    let runner = stage.runner().await;
    stage.owner.start_build(&stage.app, &stage.pipeline).await;
    let job = runner.claim().await;

    let (status, answer) = runner
        .try_report_upload(&job, &Ipa::new(BUNDLE_ID, "1.1.0", "7"), None)
        .await;
    assert_eq!(status, 500);
    assert_eq!(answer["code"], "release_record_failed");
    assert!(stage.owner.releases(&stage.app).await.is_empty());
}

/// The publish plan of a build whose file names an App Store upload carries
/// the key of the app's App Store Connect connection. Here that holds without
/// iOS signing, because Apple is a stand-in (`app_store_stand_in_is_set` in
/// `app_store_publish.rs`); against Apple the plan is empty until the build
/// exports for the App Store, which `signing_identities.rs`
/// `app_store_uploads_follow_the_workflow_identity_and_the_app_key` covers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_upload_plan_carries_the_key_of_the_apps_connection() {
    let stage = Stage::start(PUBLISH).await;
    let runner = stage.runner().await;
    stage.owner.start_build(&stage.app, &stage.pipeline).await;
    let job = runner.claim().await;
    let plan = runner.publish_plan(&job).await;
    assert_eq!(plan["app_store"]["credentials"]["key_id"], KEY_ID, "{plan}");
    assert_eq!(plan["app_store"]["credentials"]["issuer_id"], ISSUER_ID);
    // Where the build goes is the file's to say; the runner applies it.
    assert_eq!(plan["app_store"]["config"]["enabled"], true);
}

/// Registering a tester's device goes through the pipeline's iOS signing
/// settings (API mode). Nothing in the public API creates them without a
/// signing identity, so on a fresh daemon the answer is this refusal and
/// Apple is never asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn devices_cannot_be_registered_for_a_pipeline_without_api_signing() {
    let stage = Stage::start(PUBLISH).await;
    stage.apple.served.shared.requests.clear();
    let (status, answer) = stage
        .owner
        .send(
            Method::POST,
            &format!("/v1/pipelines/{}/device-registrations", stage.pipeline.id),
            Some(&json!({})),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(answer["code"], "device_registration_unavailable");
    assert_eq!(stage.apple.served.shared.requests.all().len(), 0);
    assert!(stage.apple.resources("devices").is_empty());
}
