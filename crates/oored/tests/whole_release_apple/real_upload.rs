//! The runner's own upload: the real runner builds, asks the daemon what
//! Apple already has, calls `xcrun altool` (the stand-in on its `PATH`) and
//! reports; the daemon records the release and its monitor carries it on.
//!
//! No Mac and no signing are needed for it, by three exceptions that only
//! hold while App Store Connect is replaced by a stand-in on this machine
//! (`app_store_stand_in_is_set` in `oore-runner/src/lib.rs` and in
//! `oored/src/app_store_publish.rs`): the runner takes the iOS build on any
//! host, takes the text file the build wrote (`xcrun::stand_in_ipa`) for a
//! signed IPA, and the daemon hands out the upload plan without iOS signing.

use std::time::Duration;

use oore_fakes::Fault;
use oore_fakes::apple::{Processed, Role};
use reqwest::Method;
use serde_json::{Value, json};

use crate::api::{Api, Build};
use crate::asc::AppStoreApi;
use crate::harness::{Oore, Runner};
use crate::runner::{Ipa, altool};
use crate::stage::{BUNDLE_ID, Stage, id};
use crate::xcrun::{stand_in_ipa, write_fake_xcrun};

/// Version 1.1.0, build 7.
fn next_ipa() -> Ipa {
    Ipa::new(BUNDLE_ID, "1.1.0", "7")
}

/// A `.oore.yaml` whose iOS build writes the stand-in IPA and publishes as
/// `publish` says: the YAML of the target's `publish`.
pub fn pipeline_that_builds(ipa: &Ipa, publish: &str) -> String {
    let lines: Vec<String> = stand_in_ipa(ipa)
        .lines()
        .map(|line| format!("'{line}'"))
        .collect();
    format!(
        "version: 2\ntargets:\n  ios:\n    build: |\n      mkdir -p build/ios/ipa\n      printf '%s\\n' {} > build/ios/ipa/Runner.ipa\n    artifacts: ['build/ios/ipa/*.ipa']\n    publish: {publish}\n",
        lines.join(" ")
    )
}

/// A real runner that takes iOS builds: the scheduler gives them to runners
/// labelled `macos`.
async fn runner_for_ios(oore: &Oore, owner: &Api) -> Runner {
    let runner = oore.start_runner(owner, "builder").await;
    let (status, answer) = owner
        .send(
            Method::PATCH,
            &format!("/v1/runners/{}", runner.id),
            Some(&json!({ "custom_labels": ["macos"] })),
        )
        .await;
    assert!(status.is_success(), "{status}: {answer}");
    runner
}

/// Apple with 1.0.0 live, and Oore with a pipeline that builds version
/// 1.1.0 (7) from a repository with en-US release notes, and a real runner
/// that has the stand-in `xcrun`.
async fn with_a_real_runner(publish: &str) -> Stage {
    with_files_a_real_runner_and_key(publish, &[NOTES], Role::Admin).await
}

/// The same, with a key of `role`.
async fn with_a_real_runner_and_key(publish: &str, role: Role) -> Stage {
    with_files_a_real_runner_and_key(publish, &[NOTES], role).await
}

/// The same, with `files` in the repository beside its `.oore.yaml`.
pub async fn with_files_and_a_real_runner(publish: &str, files: &[(&str, &[u8])]) -> Stage {
    with_files_a_real_runner_and_key(publish, files, Role::Admin).await
}

const NOTES: (&str, &[u8]) = ("notes/en-US.txt", b"Faster sync.\n");

async fn with_files_a_real_runner_and_key(
    publish: &str,
    files: &[(&str, &[u8])],
    role: Role,
) -> Stage {
    let file = pipeline_that_builds(&next_ipa(), publish);
    let mut all: Vec<(&str, &[u8])> = vec![(".oore.yaml", file.as_bytes())];
    all.extend(files);
    let stage = Stage::start_with_files(&all, role).await;
    stage.apple.add_live_version(&stage.apple_app, "1.0.0", "1");
    let runner = runner_for_ios(&stage.oore, &stage.owner).await;
    write_fake_xcrun(&runner.tools_dir, &stage.apple);
    stage
}

/// Runs the pipeline to its end.
pub async fn build(stage: &Stage) -> Build {
    let build = stage.owner.start_build(&stage.app, &stage.pipeline).await;
    stage.owner.wait_for_build_to_end(&build.id).await
}

pub async fn log_of(stage: &Stage, build: &Build) -> String {
    stage.owner.build_log(&build.id).await.join("\n")
}

/// The one release Oore recorded for a build.
pub async fn release_of(stage: &Stage, build: &Build) -> Value {
    let releases = stage.owner.releases_of_build(&build.id).await;
    assert_eq!(releases.len(), 1, "one release for the build: {releases:?}");
    releases[0].clone()
}

pub fn left_processing(release: &Value) -> bool {
    release["state"] != "processing"
}

/// How often the runner ran `altool --upload-app` and reached Apple.
pub fn uploads(stage: &Stage) -> usize {
    stage
        .apple
        .served
        .shared
        .requests
        .count("POST", "/stand-in/altool/upload")
}

/// A build whose upload failed: the step, and that Oore has no release.
async fn assert_upload_failed(stage: &Stage, ended: &Build) {
    assert_eq!(ended.status, "failed", "{}", ended.json);
    assert_eq!(ended.step("publish-app-store").as_deref(), Some("failed"));
    assert!(stage.owner.releases(&stage.app).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runner_uploads_with_altool_and_the_version_goes_to_review() {
    let stage =
        with_a_real_runner("{ app_store: { submit_for_review: true, release_notes_dir: notes } }")
            .await;

    let ended = build(&stage).await;
    let log = log_of(&stage, &ended).await;
    assert_eq!(ended.status, "succeeded", "{}\n{log}", ended.json);
    assert_eq!(
        ended.step("publish-app-store").as_deref(),
        Some("succeeded")
    );
    assert!(log.contains("No errors uploading 'Runner.ipa'."), "{log}");
    // The runner asked what Apple has before it uploaded, and got an answer.
    assert!(!log.contains("Pre-flight"), "{log}");
    assert_eq!(uploads(&stage), 1);

    let release = release_of(&stage, &ended).await;
    assert_eq!(release["track"], "app_store");
    assert_eq!(release["package_name"], BUNDLE_ID);
    assert_eq!(release["version_name"], "1.1.0");
    assert_eq!(release["version_code"], 7);
    let at_apple = stage.build_at_apple(&next_ipa());
    stage.apple.finish_processing(&at_apple, Processed::Valid);

    let detail = stage
        .follow(id(&release), "submitted", left_processing)
        .await;
    assert_eq!(detail["release"]["state"], "in_review", "{detail}");
    assert_eq!(detail["release"]["store_status"], "WAITING_FOR_REVIEW");
    let version = stage
        .apple
        .find_version(&stage.apple_app, "1.1.0")
        .expect("the version");
    let at_version = stage
        .apple
        .resource("appStoreVersions", &version)
        .expect("the version");
    assert_eq!(at_version["relationships"]["build"], at_apple);
    // The notes the runner read from the repository.
    assert_eq!(
        stage.apple.whats_new(&version, "en-US").as_deref(),
        Some("Faster sync.")
    );
    assert_eq!(stage.apple.submissions(&stage.apple_app).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runner_uploads_for_testflight_and_the_group_gets_the_build() {
    let stage = with_a_real_runner("{ testflight: { group: QA } }").await;
    let group = stage
        .apple
        .add_beta_group(&stage.apple_app, "QA", true, false);

    let ended = build(&stage).await;
    assert_eq!(ended.status, "succeeded", "{}", ended.json);
    let release = release_of(&stage, &ended).await;
    assert_eq!(release["track"], "QA");
    let at_apple = stage.build_at_apple(&next_ipa());
    stage.apple.finish_processing(&at_apple, Processed::Valid);

    let detail = stage
        .follow(id(&release), "in TestFlight", left_processing)
        .await;
    assert_eq!(detail["release"]["state"], "complete", "{detail}");
    assert_eq!(
        detail["release"]["state_reason"],
        "Available in TestFlight to QA"
    );
    let build = stage
        .apple
        .resource("builds", &at_apple)
        .expect("the build");
    assert_eq!(build["relationships"]["betaGroups"], json!([group]));
}

/// The two `publish` blocks and the key role that the docs' "Deliver to
/// TestFlight and the App Store" gives the reader. The second one also names
/// the notes, which Apple wants for an update of a live app, as the guide says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_publish_blocks_of_the_testflight_guide_work_with_an_app_manager_key() {
    let testflight = async {
        let stage = with_a_real_runner_and_key(
            "{ app_store: { destination: testflight, groups: [Internal QA] } }",
            Role::AppManager,
        )
        .await;
        let group = stage
            .apple
            .add_beta_group(&stage.apple_app, "Internal QA", true, false);
        let ended = build(&stage).await;
        assert_eq!(ended.status, "succeeded", "{}", ended.json);
        let release = release_of(&stage, &ended).await;
        assert_eq!(release["state"], "processing");
        let at_apple = stage.build_at_apple(&next_ipa());
        stage.apple.finish_processing(&at_apple, Processed::Valid);
        let detail = stage
            .follow(id(&release), "in TestFlight", left_processing)
            .await;
        assert_eq!(detail["release"]["state"], "complete", "{detail}");
        let build = stage
            .apple
            .resource("builds", &at_apple)
            .expect("the build");
        assert_eq!(build["relationships"]["betaGroups"], json!([group]));
    };
    let app_store = async {
        let stage = with_a_real_runner_and_key(
            "{ app_store: { destination: app_store, submit_for_review: true, release_notes_dir: notes } }",
            Role::AppManager,
        )
        .await;
        let ended = build(&stage).await;
        assert_eq!(ended.status, "succeeded", "{}", ended.json);
        let release = release_of(&stage, &ended).await;
        let at_apple = stage.build_at_apple(&next_ipa());
        stage.apple.finish_processing(&at_apple, Processed::Valid);
        let detail = stage
            .follow(id(&release), "submitted", left_processing)
            .await;
        assert_eq!(detail["release"]["state"], "in_review", "{detail}");
    };
    tokio::join!(testflight, app_store);
}

/// Apple already has 1.1.0 (7). With the pre-flight off, altool is the one
/// to say so: the step fails with Apple's reason and how to raise the
/// number, and Oore records no release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_number_apple_has_fails_the_upload_step_with_apples_reason() {
    let stage = with_a_real_runner("{ app_store: { preflight: off } }").await;
    let had = altool(
        &stage.apple,
        "upload",
        &next_ipa(),
        &stage.key.key_id,
        &stage.key.issuer_id,
    )
    .await;
    assert!(had.succeeded(), "{had:?}");

    let ended = build(&stage).await;
    assert_upload_failed(&stage, &ended).await;
    let log = log_of(&stage, &ended).await;
    assert!(
        log.contains("App Store Connect upload failed")
            && log
                .contains("The bundle version must be higher than the previously uploaded version")
            && log.contains("Bump the +N in pubspec.yaml"),
        "{log}"
    );
    assert_eq!(uploads(&stage), 2, "the one before, and the refused one");
    assert_eq!(
        stage.apple.resources("builds").len(),
        2,
        "1.0.0 and the one before"
    );
}

/// The same with the pre-flight set to block: the runner learns from the
/// daemon that Apple has the number, and does not start altool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocking_preflight_stops_a_used_build_number_before_altool() {
    let stage = with_a_real_runner("{ app_store: { preflight: block } }").await;
    let had = altool(
        &stage.apple,
        "upload",
        &next_ipa(),
        &stage.key.key_id,
        &stage.key.issuer_id,
    )
    .await;
    assert!(had.succeeded(), "{had:?}");

    let ended = build(&stage).await;
    assert_upload_failed(&stage, &ended).await;
    let log = log_of(&stage, &ended).await;
    assert!(
        log.contains("nothing was uploaded") && log.contains("Build number 7 is already used"),
        "{log}"
    );
    assert_eq!(uploads(&stage), 1, "only the one before");
}

/// The key is revoked between the connection and the build. The pre-flight
/// cannot read Apple and lets the upload go ahead; altool is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_revoked_before_the_upload_fails_the_step_and_records_no_release() {
    let stage = with_a_real_runner("{ app_store: { submit_for_review: true } }").await;
    stage.apple.revoke_key(&stage.key.key_id);

    let ended = build(&stage).await;
    assert_upload_failed(&stage, &ended).await;
    let log = log_of(&stage, &ended).await;
    assert!(
        log.contains("Could not check App Store Connect for 1.1.0 (7)")
            && log.contains("the upload goes ahead"),
        "{log}"
    );
    assert!(
        log.contains("App Store Connect upload failed") && log.contains("401"),
        "{log}"
    );
    assert_eq!(stage.apple.resources("builds").len(), 1, "only 1.0.0");
}

/// altool takes its time. The build waits for it and the release is
/// recorded once, for the one upload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_altool_is_waited_for() {
    let stage = with_a_real_runner("{ app_store: { submit_for_review: true } }").await;
    stage.apple.served.shared.faults.plant(
        Fault::on("POST", "/stand-in/altool/upload")
            .delay(Duration::from_secs(2))
            .once(),
    );

    let ended = build(&stage).await;
    assert_eq!(ended.status, "succeeded", "{}", ended.json);
    assert_eq!(uploads(&stage), 1);
    let release = release_of(&stage, &ended).await;
    assert_eq!(release["state"], "processing");
    assert_eq!(stage.apple.resources("builds").len(), 2);
}

/// Without a stand-in for Apple, as in production, a Linux runner that is
/// given an iOS build (its `macos` label is a mistake) stops before any
/// step, and the build's log says why.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_linux_runner_given_an_ios_build_refuses_it_and_the_log_says_why() {
    use crate::fixtures::Repo;

    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;
    let file = pipeline_that_builds(&next_ipa(), "{ app_store: {} }");
    let repo = Repo::create(oore.new_dir("repo"), &[(".oore.yaml", file.as_bytes())]);
    let app = owner.create_app("Demo", &repo.path).await;
    let pipeline = owner.create_pipeline(&app, "release", ".oore.yaml").await;
    runner_for_ios(&oore, &owner).await;

    let build = owner.start_build(&app, &pipeline).await;
    let ended = owner.wait_for_build_to_end(&build.id).await;
    assert_eq!(ended.status, "failed");
    assert_eq!(
        ended.steps(),
        [("checkout".to_string(), "succeeded".to_string())],
        "no step after the checkout ran"
    );
    const WHY: &str = "This runner runs linux, and iOS builds need a Mac.";
    let log = owner.build_log(&build.id).await.join("\n");
    assert!(log.contains(WHY), "{log}");
}
