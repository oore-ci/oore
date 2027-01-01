//! The release after the upload: Oore's App Store monitor reads Apple and
//! moves the release on. A new upload and "retry" wake the monitor, so no
//! test waits for its 60-second timer (`Stage::follow`).

use oore_fakes::Fault;
use oore_fakes::apple::{BetaReview, Processed, Review, Role};
use reqwest::Method;
use serde_json::{Value, json};

use crate::asc::AppStoreApi;
use crate::runner::{ActingRunner, Ipa};
use crate::stage::{BUNDLE_ID, Stage, id, offers};

/// Submit for review; once approved, wait for the owner to release.
const MANUAL: &str = "{ app_store: { submit_for_review: true, release_type: manual } }";
const UPLOADED: &str = "Uploaded to App Store Connect; waiting for Apple to process the build";
const SUBMITTED: &str = "Submitted version 1.1.0 for App Store review";

/// Version 1.1.0, build 7, with release notes.
fn next_ipa() -> Ipa {
    Ipa::new(BUNDLE_ID, "1.1.0", "7").with_notes("Faster sync.")
}

/// Apple has 1.0.0 live; Oore's pipeline publishes as `publish` says.
async fn with_live_app(publish: &str) -> (Stage, ActingRunner) {
    let stage = Stage::start(publish).await;
    stage.apple.add_live_version(&stage.apple_app, "1.0.0", "1");
    let runner = stage.runner().await;
    (stage, runner)
}

/// Uploads `ipa` for the App Store and has Apple finish processing it.
async fn uploaded_and_processed(stage: &Stage, runner: &ActingRunner, ipa: &Ipa) -> Value {
    let release = stage.upload(runner, ipa, None).await;
    stage
        .apple
        .finish_processing(&stage.build_at_apple(ipa), Processed::Valid);
    release
}

/// Why each step of the release happened, oldest first.
fn reasons(detail: &Value) -> Vec<String> {
    detail["history"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| step["reason"].as_str().map(str::to_string))
        .collect()
}

fn left_processing(release: &Value) -> bool {
    release["state"] != "processing"
}

/// The one review submission Apple has for the app.
fn only_submission(stage: &Stage) -> Value {
    let submissions = stage.apple.submissions(&stage.apple_app);
    assert_eq!(submissions.len(), 1, "one submission: {submissions:?}");
    submissions[0].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_testflight_build_reaches_its_internal_group_with_what_to_test() {
    let stage = Stage::start("{ testflight: { group: QA } }").await;
    let group = stage
        .apple
        .add_beta_group(&stage.apple_app, "QA", true, false);
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.1.0", "7").with_notes("Try the new sync.");

    let release = stage.upload(&runner, &ipa, Some(&["QA"])).await;
    assert_eq!(release["track"], "QA");
    assert_eq!(release["state"], "processing");
    let build = stage.build_at_apple(&ipa);
    stage.apple.finish_processing(&build, Processed::Valid);

    let detail = stage
        .follow(id(&release), "in TestFlight", left_processing)
        .await;
    assert_eq!(detail["release"]["state"], "complete");
    assert_eq!(
        detail["release"]["state_reason"],
        "Available in TestFlight to QA"
    );
    assert_eq!(detail["release"]["rollout_fraction"], 1.0);
    assert_eq!(
        reasons(&detail),
        [UPLOADED, "Available in TestFlight to QA"]
    );

    let at_apple = stage.apple.resource("builds", &build).expect("the build");
    assert_eq!(at_apple["relationships"]["betaGroups"], json!([group]));
    // The export compliance question was answered for the build.
    assert_eq!(at_apple["attributes"]["usesNonExemptEncryption"], false);
    let notes = stage.apple.resources("betaBuildLocalizations");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["attributes"]["locale"], "en-US");
    assert_eq!(notes[0]["attributes"]["whatsNew"], "Try the new sync.");
    // An internal group needs no beta review.
    assert!(stage.apple.resources("betaAppReviewSubmissions").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_apple_cannot_process_fails_the_release() {
    let stage = Stage::start("{ testflight: { group: QA } }").await;
    let group = stage
        .apple
        .add_beta_group(&stage.apple_app, "QA", true, false);
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.1.0", "7");
    let release = stage.upload(&runner, &ipa, Some(&["QA"])).await;
    let build = stage.build_at_apple(&ipa);
    stage.apple.finish_processing(&build, Processed::Invalid);

    let detail = stage
        .follow(id(&release), "the verdict", left_processing)
        .await;
    assert_eq!(detail["release"]["state"], "failed");
    assert_eq!(
        detail["release"]["state_reason"],
        "Apple could not process the build; check the email App Store Connect sent"
    );
    assert_eq!(detail["release"]["allowed_actions"], json!([]));
    let at_apple = stage.apple.resource("builds", &build).expect("the build");
    assert!(
        at_apple["relationships"]["betaGroups"]
            .as_array()
            .is_none_or(|groups| !groups.contains(&json!(group))),
        "an invalid build reaches nobody"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_external_group_waits_for_beta_review_and_gets_the_build_once_approved() {
    let stage = Stage::start("{ testflight: { group: Friends } }").await;
    let group = stage
        .apple
        .add_beta_group(&stage.apple_app, "Friends", false, false);
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.1.0", "7").with_notes("Try the new sync.");
    let release = stage.upload(&runner, &ipa, Some(&["Friends"])).await;
    let build = stage.build_at_apple(&ipa);
    stage.apple.finish_processing(&build, Processed::Valid);

    let detail = stage
        .follow(id(&release), "beta review", left_processing)
        .await;
    assert_eq!(detail["release"]["state"], "in_review");
    assert_eq!(
        detail["release"]["state_reason"],
        "Added to Friends; waiting for TestFlight beta review"
    );
    let at_apple = stage.apple.resource("builds", &build).expect("the build");
    assert_eq!(at_apple["relationships"]["betaGroups"], json!([group]));
    let reviews = stage.apple.resources("betaAppReviewSubmissions");
    assert_eq!(reviews.len(), 1, "submitted for beta review once");
    assert_eq!(reviews[0]["relationships"]["build"], build);

    stage.apple.beta_review(&build, BetaReview::Approve);
    let detail = stage
        .follow(id(&release), "the approval", |release| {
            release["state"] != "in_review"
        })
        .await;
    assert_eq!(detail["release"]["state"], "complete", "{detail}");
    assert_eq!(stage.apple.resources("betaAppReviewSubmissions").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_beta_review_rejection_is_shown_and_not_sent_again() {
    let stage = Stage::start("{ testflight: { group: Friends } }").await;
    stage
        .apple
        .add_beta_group(&stage.apple_app, "Friends", false, false);
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.1.0", "7");
    let release = stage.upload(&runner, &ipa, Some(&["Friends"])).await;
    let build = stage.build_at_apple(&ipa);
    stage.apple.finish_processing(&build, Processed::Valid);
    stage
        .follow(id(&release), "beta review", left_processing)
        .await;

    stage.apple.beta_review(&build, BetaReview::Reject);
    let detail = stage
        .follow(id(&release), "the rejection", |release| {
            release["state"] != "in_review"
        })
        .await;
    assert_eq!(detail["release"]["state"], "rejected");
    assert_eq!(detail["release"]["store_status"], "BETA_REJECTED");
    assert_eq!(
        detail["release"]["state_reason"],
        "Rejected in TestFlight beta review; read the feedback in App Store Connect"
    );
    assert_eq!(stage.apple.resources("betaAppReviewSubmissions").len(), 1);
}

/// The whole way to the store by hand: uploaded, processed, version made
/// with "What's New" and the build, submitted, approved, held, released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_is_submitted_approved_and_released_when_the_owner_says_so() {
    let (stage, runner) = with_live_app(MANUAL).await;
    let ipa = next_ipa();
    let release = uploaded_and_processed(&stage, &runner, &ipa).await;

    let detail = stage
        .follow(id(&release), "submitted", left_processing)
        .await;
    assert_eq!(detail["release"]["state"], "in_review");
    assert_eq!(detail["release"]["store_status"], "WAITING_FOR_REVIEW");
    assert_eq!(detail["release"]["state_reason"], SUBMITTED);
    assert!(offers(&detail["release"], "pull_from_review"));
    assert!(!offers(&detail["release"], "release_now"));
    // Apple has the version as Oore's file asked for it.
    let version = stage
        .apple
        .find_version(&stage.apple_app, "1.1.0")
        .expect("the version");
    let at_apple = stage
        .apple
        .resource("appStoreVersions", &version)
        .expect("the version");
    assert_eq!(at_apple["attributes"]["releaseType"], "MANUAL");
    assert_eq!(
        at_apple["relationships"]["build"],
        stage.build_at_apple(&ipa)
    );
    assert_eq!(
        stage.apple.whats_new(&version, "en-US").as_deref(),
        Some("Faster sync.")
    );
    assert!(stage.apple.phased_release(&version).is_none());
    let submission = only_submission(&stage);
    assert_eq!(submission["attributes"]["state"], "WAITING_FOR_REVIEW");
    assert_eq!(
        submission["relationships"]["appStoreVersionForReview"],
        version
    );

    stage
        .apple
        .review(submission["id"].as_str().expect("an id"), Review::Approve);
    let detail = stage
        .follow(id(&release), "approved", |release| {
            release["state"] != "in_review"
        })
        .await;
    assert_eq!(detail["release"]["state"], "approved");
    assert_eq!(
        detail["release"]["store_status"],
        "PENDING_DEVELOPER_RELEASE"
    );
    assert_eq!(
        detail["release"]["state_reason"],
        "Approved by App Review; waiting for you to release it"
    );
    assert!(offers(&detail["release"], "release_now"));
    assert_eq!(
        stage.apple.version_state(&version),
        "PENDING_DEVELOPER_RELEASE"
    );

    stage
        .owner
        .release_action(id(&release), "release_now")
        .await;
    assert_eq!(
        stage.apple.version_state(&version),
        "READY_FOR_DISTRIBUTION"
    );
    let detail = stage
        .follow(id(&release), "live", |release| {
            release["state"] != "approved"
        })
        .await;
    assert_eq!(detail["release"]["state"], "complete", "{detail}");
    assert_eq!(detail["release"]["store_status"], "READY_FOR_DISTRIBUTION");
    assert_eq!(detail["release"]["rollout_fraction"], 1.0);
    assert_eq!(only_submission(&stage)["id"], submission["id"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phased_release_starts_on_approval_and_can_be_paused_resumed_and_completed() {
    let (stage, runner) =
        with_live_app("{ app_store: { submit_for_review: true, phased_release: true } }").await;
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;
    stage
        .follow(id(&release), "submitted", left_processing)
        .await;
    let version = stage
        .apple
        .find_version(&stage.apple_app, "1.1.0")
        .expect("the version");
    let phase = || {
        stage
            .apple
            .phased_release(&version)
            .expect("a phased release")["attributes"]["phasedReleaseState"]
            .clone()
    };
    assert_eq!(phase(), "INACTIVE", "asked for before the review");

    let submission = only_submission(&stage);
    stage
        .apple
        .review(submission["id"].as_str().expect("an id"), Review::Approve);
    let detail = stage
        .follow(id(&release), "rolling out", |release| {
            release["state"] != "in_review"
        })
        .await;
    assert_eq!(detail["release"]["state"], "rolling", "{detail}");
    assert_eq!(
        detail["release"]["rollout_fraction"], 0.01,
        "day 1 of 7 is 1%"
    );
    assert_eq!(phase(), "ACTIVE");
    // Apple's schedule owns the percentage: no "raise".
    assert!(!offers(&detail["release"], "raise"));
    assert!(offers(&detail["release"], "pause"));

    let paused = stage.owner.release_action(id(&release), "pause").await;
    assert_eq!(paused["state"], "paused");
    assert_eq!(phase(), "PAUSED");
    let resumed = stage.owner.release_action(id(&release), "resume").await;
    assert_eq!(resumed["state"], "rolling");
    assert_eq!(phase(), "ACTIVE");
    let completed = stage.owner.release_action(id(&release), "complete").await;
    assert_eq!(completed["state"], "complete");
    assert_eq!(completed["rollout_fraction"], 1.0);
    assert_eq!(phase(), "COMPLETE");
}

/// App Review rejects the version. Oore shows it on its next reading of
/// the store, says what to do, and sends nothing back by itself: the one
/// submission stays as Apple left it until the owner resubmits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejection_is_shown_on_the_next_reading_and_only_the_owner_resubmits() {
    let (stage, runner) = with_live_app("{ app_store: { submit_for_review: true } }").await;
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;
    stage
        .follow(id(&release), "submitted", left_processing)
        .await;
    let version = stage
        .apple
        .find_version(&stage.apple_app, "1.1.0")
        .expect("the version");
    let submission = only_submission(&stage);
    let sent = || {
        stage
            .apple
            .served
            .shared
            .requests
            .count("PATCH", "/v1/reviewSubmissions/*")
    };
    assert_eq!(sent(), 1);

    stage.apple.review(
        submission["id"].as_str().expect("an id"),
        Review::Reject {
            reasons: vec!["Guideline 2.1 - Performance - App Completeness".into()],
        },
    );
    let detail = stage
        .follow(id(&release), "the rejection", |release| {
            release["state"] != "in_review"
        })
        .await;
    assert_eq!(detail["release"]["state"], "rejected");
    assert_eq!(detail["release"]["store_status"], "REJECTED");
    assert_eq!(
        detail["release"]["state_reason"],
        "Rejected by App Review. Read the Resolution Center in App Store Connect, \
         fix what it asks, then resubmit."
    );
    assert_eq!(detail["release"]["allowed_actions"], json!(["resubmit"]));
    assert_eq!(
        reasons(&detail),
        [
            UPLOADED,
            SUBMITTED,
            "Rejected by App Review. Read the Resolution Center in App Store Connect, \
             fix what it asks, then resubmit."
        ]
    );
    // The rejection is in the activity feed, where notifications come from.
    let activity = stage.owner.get("/v1/release-events").await;
    assert!(
        activity["events"]
            .as_array()
            .is_some_and(|events| events.iter().any(|event| event["to_state"] == "rejected")),
        "{activity}"
    );
    // Nothing went back to Apple.
    assert_eq!(sent(), 1);
    assert_eq!(stage.apple.version_state(&version), "REJECTED");
    assert_eq!(
        only_submission(&stage)["attributes"]["state"],
        "UNRESOLVED_ISSUES"
    );

    stage.owner.release_action(id(&release), "resubmit").await;
    assert_eq!(stage.apple.version_state(&version), "WAITING_FOR_REVIEW");
    assert_eq!(only_submission(&stage)["id"], submission["id"]);
    let detail = stage
        .follow(id(&release), "in review again", |release| {
            release["state"] != "rejected"
        })
        .await;
    assert_eq!(detail["release"]["state"], "in_review", "{detail}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_submission_apple_blocks_is_shown_with_its_reasons_and_goes_through_once_they_are_gone() {
    let (stage, runner) = with_live_app(MANUAL).await;
    stage.apple.block_submission(
        &stage.apple_app,
        "/v1/appScreenshotSets/9",
        "ENTITY_ERROR.RELATIONSHIP.REQUIRED",
        "You must upload a screenshot for 6.7-inch iPhone displays.",
    );
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;

    let detail = stage.follow(id(&release), "blocked", left_processing).await;
    assert_eq!(detail["release"]["state"], "blocked");
    let reason = detail["release"]["state_reason"]
        .as_str()
        .expect("a reason");
    assert!(
        reason.starts_with("App Store Connect refused the request: ")
            && reason.contains("You must upload a screenshot for 6.7-inch iPhone displays."),
        "{reason}"
    );
    assert!(offers(&detail["release"], "retry"));
    // The version is not in review; Apple holds an unsent draft.
    let version = stage
        .apple
        .find_version(&stage.apple_app, "1.1.0")
        .expect("the version");
    assert_eq!(
        stage.apple.version_state(&version),
        "PREPARE_FOR_SUBMISSION"
    );
    let draft = only_submission(&stage);
    assert_eq!(draft["attributes"]["state"], "READY_FOR_REVIEW");

    stage.apple.clear_submission_blocks(&stage.apple_app);
    let detail = stage
        .follow(id(&release), "submitted", |release| {
            release["state"] != "blocked"
        })
        .await;
    assert_eq!(detail["release"]["state"], "in_review");
    assert_eq!(detail["release"]["state_reason"], SUBMITTED);
    let sent = only_submission(&stage);
    assert_eq!(
        sent["id"], draft["id"],
        "the draft is used, not a second one"
    );
    assert_eq!(sent["attributes"]["state"], "WAITING_FOR_REVIEW");
}

/// An app that was never on the store and whose listing nobody filled in:
/// Apple lists everything that is missing and Oore passes the list on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_version_without_a_listing_is_blocked_with_what_is_missing() {
    let stage = Stage::start(MANUAL).await;
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.0.0", "7");
    let release = uploaded_and_processed(&stage, &runner, &ipa).await;

    let detail = stage.follow(id(&release), "blocked", left_processing).await;
    assert_eq!(detail["release"]["state"], "blocked");
    let error = detail["release"]["store_error"]
        .as_str()
        .expect("the error");
    for missing in [
        "description",
        "keywords",
        "supportUrl",
        "copyright",
        "appStoreReviewDetail",
    ] {
        assert!(error.contains(missing), "{missing} is named in: {error}");
    }
    let version = stage
        .apple
        .find_version(&stage.apple_app, "1.0.0")
        .expect("the version was made");
    assert_eq!(
        stage.apple.version_state(&version),
        "PREPARE_FOR_SUBMISSION"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_version_while_one_waits_for_review_is_blocked_with_apples_reason() {
    let (stage, runner) = with_live_app(MANUAL).await;
    // Someone already has 1.1.0 waiting for review.
    let waiting = stage
        .console()
        .prepare_version(
            &stage.apple_app,
            "1.1.0",
            "2",
            crate::console::ReleaseType::Manual,
            false,
        )
        .await;
    stage.console().submit(&stage.apple_app, &waiting).await;

    let ipa = Ipa::new(BUNDLE_ID, "1.2.0", "8");
    let release = uploaded_and_processed(&stage, &runner, &ipa).await;
    let detail = stage.follow(id(&release), "blocked", left_processing).await;
    assert_eq!(detail["release"]["state"], "blocked");
    let reason = detail["release"]["state_reason"]
        .as_str()
        .expect("a reason");
    assert!(
        reason.contains("409")
            && reason.contains("You cannot create a new version of the App in the current state."),
        "{reason}"
    );
    assert!(
        stage
            .apple
            .find_version(&stage.apple_app, "1.2.0")
            .is_none()
    );
    assert_eq!(stage.apple.version_state(&waiting), "WAITING_FOR_REVIEW");
    assert_eq!(
        only_submission(&stage)["attributes"]["state"],
        "WAITING_FOR_REVIEW"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_revoked_after_the_upload_blocks_the_release_with_apples_answer() {
    let (stage, runner) = with_live_app(MANUAL).await;
    let release = stage.upload(&runner, &next_ipa(), None).await;
    stage.apple.revoke_key(&stage.key.key_id);

    let detail = stage.follow(id(&release), "blocked", left_processing).await;
    assert_eq!(detail["release"]["state"], "blocked");
    let reason = detail["release"]["state_reason"]
        .as_str()
        .expect("a reason");
    // The words the connection test uses for a key Apple turns down.
    assert!(
        reason.starts_with("Apple did not accept this key: ")
            && reason.contains("401")
            && reason.contains("NOT_AUTHORIZED"),
        "{reason}"
    );
    assert!(offers(&detail["release"], "retry"));
    assert_eq!(
        reasons(&detail).len(),
        2,
        "blocked once, on the first refusal"
    );
}

/// Apple answers 429 with its rate-limit header while the release is under
/// way. Oore shows the error on the release, keeps it where it is, and
/// goes on once Apple answers again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limit_mid_release_is_shown_and_the_release_goes_on_after_it() {
    let (stage, runner) = with_live_app(MANUAL).await;
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;
    stage.apple.set_hourly_limit(0);
    stage.apple.served.shared.requests.clear();

    let detail = stage
        .follow(id(&release), "the error", |release| {
            !release["store_error"].is_null()
        })
        .await;
    assert_eq!(detail["release"]["state"], "processing", "not blocked");
    assert!(
        detail["release"]["store_error"]
            .as_str()
            .is_some_and(|error| error.contains("429")),
        "{detail}"
    );
    let refused = stage.apple.served.shared.requests.all();
    assert!(
        refused.len() <= 3,
        "Oore backs off instead of hammering: {} requests",
        refused.len()
    );

    stage.apple.set_hourly_limit(3600);
    let detail = stage
        .follow(id(&release), "submitted", left_processing)
        .await;
    assert_eq!(detail["release"]["state"], "in_review");
    assert!(detail["release"]["store_error"].is_null());
    assert_eq!(
        only_submission(&stage)["attributes"]["state"],
        "WAITING_FOR_REVIEW"
    );
}

/// Has Oore upload 1.1.0 with the answer to its "submit for review" lost
/// on the way, and waits until Oore has made up its mind about it.
async fn after_a_lost_answer_to_submit() -> (Stage, Value) {
    let (stage, runner) = with_live_app(MANUAL).await;
    stage.apple.served.shared.faults.plant(
        Fault::on("PATCH", "/v1/reviewSubmissions/*")
            .lose_reply()
            .once(),
    );
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;
    // First pass: the answer is lost. Apple has the version in review.
    stage
        .follow(id(&release), "the lost answer", |release| {
            !release["store_error"].is_null() || left_processing(release)
        })
        .await;
    let version = stage
        .apple
        .find_version(&stage.apple_app, "1.1.0")
        .expect("the version");
    assert_eq!(stage.apple.version_state(&version), "WAITING_FOR_REVIEW");
    // Second pass: Oore tries again.
    let detail = stage.follow(id(&release), "settled", left_processing).await;
    (stage, detail)
}

/// Apple takes the "submit for review" and the answer is lost on the way.
/// Oore tries the step again and Apple still has one submission.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_answer_to_submit_for_review_does_not_submit_twice() {
    let (stage, _) = after_a_lost_answer_to_submit().await;
    assert_eq!(
        only_submission(&stage)["attributes"]["state"],
        "WAITING_FOR_REVIEW"
    );
    assert_eq!(
        stage
            .apple
            .served
            .shared
            .requests
            .count("POST", "/v1/reviewSubmissions"),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_lost_answer_to_submit_for_review_the_release_is_shown_in_review() {
    let (_stage, detail) = after_a_lost_answer_to_submit().await;
    assert_eq!(detail["release"]["state"], "in_review", "{detail}");
    assert_eq!(detail["release"]["store_status"], "WAITING_FOR_REVIEW");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_404_for_a_version_without_a_phased_release_means_there_is_none() {
    let (stage, runner) = with_live_app(MANUAL).await;
    stage
        .apple
        .set_knobs(|knobs| knobs.missing_to_one_is_404 = true);
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;
    let detail = stage.follow(id(&release), "settled", left_processing).await;
    assert_eq!(detail["release"]["state"], "in_review", "{detail}");
    assert_eq!(
        only_submission(&stage)["attributes"]["state"],
        "WAITING_FOR_REVIEW"
    );
}

/// A Developer key uploads and passes the connection test; making the
/// version is where Apple first says no, a monitor pass after processing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_developer_key_is_refused_when_the_version_is_made() {
    let stage = Stage::start_with_role(MANUAL, Role::Developer).await;
    stage.apple.add_live_version(&stage.apple_app, "1.0.0", "1");
    let runner = stage.runner().await;
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;

    let detail = stage.follow(id(&release), "refused", left_processing).await;
    assert_eq!(detail["release"]["state"], "blocked");
    let reason = detail["release"]["state_reason"]
        .as_str()
        .expect("a reason");
    assert!(
        reason.contains("403") && reason.contains("The API key in use does not allow this request"),
        "{reason}"
    );
    assert!(
        stage
            .apple
            .find_version(&stage.apple_app, "1.1.0")
            .is_none()
    );
    assert!(stage.apple.submissions(&stage.apple_app).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_release_is_sent_with_its_date_and_waits_for_it_once_approved() {
    let (stage, runner) = with_live_app(
        "{ app_store: { submit_for_review: true, release_type: scheduled, \
         earliest_release_date: '2030-01-01T10:00:00Z' } }",
    )
    .await;
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;
    stage
        .follow(id(&release), "submitted", left_processing)
        .await;
    let version = stage
        .apple
        .find_version(&stage.apple_app, "1.1.0")
        .expect("the version");
    let at_apple = stage
        .apple
        .resource("appStoreVersions", &version)
        .expect("the version");
    assert_eq!(at_apple["attributes"]["releaseType"], "SCHEDULED");
    assert_eq!(
        at_apple["attributes"]["earliestReleaseDate"],
        "2030-01-01T10:00:00Z"
    );

    let submission = only_submission(&stage);
    stage
        .apple
        .review(submission["id"].as_str().expect("an id"), Review::Approve);
    let detail = stage
        .follow(id(&release), "approved", |release| {
            release["state"] != "in_review"
        })
        .await;
    assert_eq!(detail["release"]["state"], "approved");
    assert_eq!(detail["release"]["store_status"], "PENDING_APPLE_RELEASE");
    assert_eq!(
        detail["release"]["state_reason"],
        "Approved by App Review; Apple releases it on the scheduled date"
    );
    assert_eq!(stage.apple.version_state(&version), "PENDING_APPLE_RELEASE");
}

/// Two builds of one version wait while Apple takes no notes. Once it does,
/// the newer build gets the version, and the older one leaves it there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_an_outage_an_older_build_does_not_replace_a_newer_one() {
    let (stage, runner) = with_live_app("{ app_store: { submit_for_review: false } }").await;
    let faults = &stage.apple.served.shared.faults;
    let notes = "/v1/appStoreVersionLocalizations*";
    for method in ["POST", "PATCH"] {
        faults.plant(Fault::on(method, notes).reply(503, "down"));
    }
    let ipas = ["7", "8"].map(|number| Ipa::new(BUNDLE_ID, "1.1.0", number).with_notes("Faster."));
    let mut releases = Vec::new();
    for ipa in &ipas {
        let release = uploaded_and_processed(&stage, &runner, ipa).await;
        let attached = || {
            let version = stage.apple.find_version(&stage.apple_app, "1.1.0")?;
            let version = stage.apple.resource("appStoreVersions", &version)?;
            (version["relationships"]["build"] == stage.build_at_apple(ipa)).then_some(())
        };
        let follow = |_: &Value| attached().is_some();
        stage.follow(id(&release), "attached", follow).await;
        releases.push(id(&release).to_string());
    }
    faults.clear();

    let over = |release: &Value| release["state"] == "complete";
    let older = stage.follow(&releases[0], "superseded", over).await;
    assert_eq!(
        reasons(&older).last().unwrap(),
        "Superseded: another build is attached to version 1.1.0 now"
    );
    let blocked = |release: &Value| release["state"] == "blocked";
    let newer = stage.follow(&releases[1], "ready to submit", blocked).await;
    assert!(
        reasons(&newer)
            .last()
            .unwrap()
            .starts_with("Ready to submit"),
        "{newer}"
    );
    let version = stage.apple.find_version(&stage.apple_app, "1.1.0").unwrap();
    let version = stage.apple.resource("appStoreVersions", &version).unwrap();
    assert_eq!(
        version["relationships"]["build"],
        stage.build_at_apple(&ipas[1])
    );
}

/// A TestFlight build promoted to an environment that submits for review.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_promoted_testflight_build_is_submitted() {
    let stage = Stage::start("{ testflight: { group: QA } }").await;
    stage
        .apple
        .add_beta_group(&stage.apple_app, "QA", true, false);
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.1.0", "7");
    let release = stage.upload(&runner, &ipa, Some(&["QA"])).await;
    stage
        .apple
        .finish_processing(&stage.build_at_apple(&ipa), Processed::Valid);
    stage
        .follow(id(&release), "in TestFlight", |release| {
            release["state"] == "complete"
        })
        .await;
    stage
        .console()
        .prepare_version(
            &stage.apple_app,
            "1.1.0",
            "6",
            crate::console::ReleaseType::AfterApproval,
            false,
        )
        .await;
    let app = format!("/v1/projects/{}", stage.app.id);
    let environment = stage
        .owner
        .post(
            &format!("{app}/environments"),
            json!({ "key": "production", "name": "Production", "store": "app_store",
                    "track": "app_store", "submit_for_review": true }),
        )
        .await;
    let environment = environment["id"]
        .as_str()
        .or(environment["environment"]["id"].as_str());
    let (status, answer) = stage
        .owner
        .send(
            Method::POST,
            &format!("{app}/promotions"),
            Some(&json!({ "build_id": release["build_id"], "environment_id": environment })),
        )
        .await;
    assert!(status.is_success(), "{status}: {answer}");
    assert_eq!(stage.apple.submissions(&stage.apple_app).len(), 1);
}

/// Oore submitted the version, and its database took everything but the
/// release's next stage. Pulled from review then, the version stays out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_pulled_before_its_stage_was_stored_is_not_submitted_again() {
    let (stage, runner) = with_live_app(MANUAL).await;
    let database = format!(
        "sqlite://{}",
        stage.oore.data_dir().join("oore.db").display()
    );
    let database = sqlx::SqlitePool::connect(&database).await.unwrap();
    let refuse = "CREATE TRIGGER refuse BEFORE UPDATE OF stage ON app_store_release_links \
                  WHEN OLD.stage = 'distribute' AND NEW.stage = 'review' \
                  BEGIN SELECT RAISE(ABORT, 'busy'); END";
    sqlx::query(refuse).execute(&database).await.unwrap();
    let release = uploaded_and_processed(&stage, &runner, &next_ipa()).await;
    let in_review = |release: &Value| release["state"] == "in_review";
    stage.follow(id(&release), "submitted", in_review).await;
    sqlx::query("DROP TRIGGER refuse")
        .execute(&database)
        .await
        .unwrap();

    stage
        .owner
        .release_action(id(&release), "pull_from_review")
        .await;
    let out = |release: &Value| release["state"] == "rejected";
    stage.follow(id(&release), "pulled", out).await;
    let version = stage.apple.find_version(&stage.apple_app, "1.1.0").unwrap();
    assert_eq!(stage.apple.version_state(&version), "DEVELOPER_REJECTED");
    only_submission(&stage);
}
