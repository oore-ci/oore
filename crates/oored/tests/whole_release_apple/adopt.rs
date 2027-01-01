//! Versions Oore did not upload: someone made and submitted them in App
//! Store Connect. "Sync stores" finds them, and the release's actions talk
//! to Apple at once, so none of this waits for the monitor.

use oore_fakes::apple::Review;
use serde_json::json;

use crate::asc::AppStoreApi;
use crate::console::ReleaseType;
use crate::stage::{BUNDLE_ID, Stage, id, offers};

const PUBLISH: &str = "{ app_store: {} }";

/// Apple with version 1.0.0 live and 1.1.0 (build 2) made in the console.
/// Returns the stage and Apple's id of 1.1.0.
async fn with_next_version(release: ReleaseType, phased: bool) -> (Stage, String) {
    let stage = Stage::start(PUBLISH).await;
    stage.apple.add_live_version(&stage.apple_app, "1.0.0", "1");
    let version = stage
        .console()
        .prepare_version(&stage.apple_app, "1.1.0", "2", release, phased)
        .await;
    (stage, version)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_live_version_is_found_once_and_not_again() {
    let stage = Stage::start(PUBLISH).await;
    stage.apple.add_live_version(&stage.apple_app, "1.0.0", "1");

    let first = stage.owner.sync_stores(&stage.app).await;
    assert_eq!(first, json!({ "adopted": 1, "apps": 1, "errors": [] }));
    let releases = stage.owner.releases(&stage.app).await;
    assert_eq!(releases.len(), 1);
    let live = &releases[0];
    assert_eq!(live["store"], "app_store");
    assert_eq!(live["track"], "app_store");
    assert_eq!(live["origin"], "adopted");
    assert_eq!(live["package_name"], BUNDLE_ID);
    assert_eq!(live["version_name"], "1.0.0");
    assert_eq!(live["version_code"], 1);
    assert_eq!(live["state"], "complete");
    assert_eq!(live["store_status"], "READY_FOR_DISTRIBUTION");
    assert_eq!(live["state_reason"], "Found live on the App Store");
    assert_eq!(live["rollout_fraction"], 1.0);
    assert_eq!(live["allowed_actions"], json!([]));

    let second = stage.owner.sync_stores(&stage.app).await;
    assert_eq!(second["adopted"], 0);
    assert_eq!(stage.owner.releases(&stage.app).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_nobody_submitted_is_shown_as_waiting_for_someone_to_submit_it() {
    let (stage, version) = with_next_version(ReleaseType::AfterApproval, false).await;
    let release = stage.adopt("1.1.0").await;
    assert_eq!(release["state"], "blocked");
    assert_eq!(release["store_status"], "PREPARE_FOR_SUBMISSION");
    assert_eq!(
        release["state_reason"],
        "Ready to submit: build attached, but nobody has submitted version 1.1.0 for review yet. \
         Submit it in App Store Connect."
    );
    // Finding it changed nothing at Apple.
    assert_eq!(
        stage.apple.version_state(&version),
        "PREPARE_FOR_SUBMISSION"
    );
    assert!(stage.apple.submissions(&stage.apple_app).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_waiting_for_review_can_be_pulled_out_of_review() {
    let (stage, version) = with_next_version(ReleaseType::AfterApproval, false).await;
    stage.console().submit(&stage.apple_app, &version).await;

    let release = stage.adopt("1.1.0").await;
    assert_eq!(release["state"], "in_review");
    assert_eq!(release["store_status"], "WAITING_FOR_REVIEW");
    assert_eq!(release["state_reason"], "Waiting for App Review");
    assert!(offers(&release, "pull_from_review"));
    assert!(!offers(&release, "release_now"));

    let pulled = stage
        .owner
        .release_action(id(&release), "pull_from_review")
        .await;
    assert_eq!(pulled["state_reason"], "Took the version out of App Review");
    assert_eq!(stage.apple.version_state(&version), "DEVELOPER_REJECTED");
    let submissions = stage.apple.submissions(&stage.apple_app);
    assert_eq!(submissions.len(), 1);
    assert_ne!(submissions[0]["attributes"]["state"], "WAITING_FOR_REVIEW");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_version_held_for_manual_release_goes_out_on_release_now() {
    let (stage, version) = with_next_version(ReleaseType::Manual, false).await;
    let submission = stage.console().submit(&stage.apple_app, &version).await;
    stage.apple.review(&submission, Review::Approve);

    let release = stage.adopt("1.1.0").await;
    assert_eq!(release["state"], "approved");
    assert_eq!(release["store_status"], "PENDING_DEVELOPER_RELEASE");
    assert_eq!(
        release["state_reason"],
        "Approved by App Review; waiting for you to release it"
    );
    assert!(offers(&release, "release_now"));
    assert_eq!(
        stage.apple.version_state(&version),
        "PENDING_DEVELOPER_RELEASE"
    );

    let released = stage
        .owner
        .release_action(id(&release), "release_now")
        .await;
    assert_eq!(
        released["state_reason"],
        "Asked App Store Connect to release the approved version now"
    );
    assert_eq!(
        stage.apple.version_state(&version),
        "READY_FOR_DISTRIBUTION"
    );
    assert_eq!(
        stage
            .apple
            .served
            .shared
            .requests
            .count("POST", "/v1/appStoreVersionReleaseRequests"),
        1
    );
}

/// Apple rejects a version someone submitted by hand: Oore shows the
/// rejection with what to do, offers "resubmit", and resubmitting (twice,
/// even) leaves Apple with one submission, waiting for review.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_version_is_shown_as_rejected_and_resubmitting_sends_one_submission() {
    let (stage, version) = with_next_version(ReleaseType::AfterApproval, false).await;
    let submission = stage.console().submit(&stage.apple_app, &version).await;
    stage.apple.review(
        &submission,
        Review::Reject {
            reasons: vec!["Guideline 2.1 - Performance - App Completeness".into()],
        },
    );

    let release = stage.adopt("1.1.0").await;
    assert_eq!(release["state"], "rejected");
    assert_eq!(release["store_status"], "REJECTED");
    assert_eq!(
        release["state_reason"],
        "Rejected by App Review. Read the Resolution Center in App Store Connect, \
         fix what it asks, then resubmit."
    );
    assert_eq!(release["allowed_actions"], json!(["resubmit"]));
    // Looking at it again does not send it back by itself.
    stage.owner.sync_stores(&stage.app).await;
    assert_eq!(stage.apple.version_state(&version), "REJECTED");

    let sent = "Submitted the version for App Review again";
    let answer = stage.owner.release_action(id(&release), "resubmit").await;
    assert_eq!(answer["state_reason"], sent);
    // Oore may have read the new review state by the time of the second press,
    // which it then refuses. Either way nothing is sent twice.
    let (status, again) = stage
        .owner
        .try_release_action(id(&release), "resubmit")
        .await;
    if status.is_success() {
        assert_eq!(again["state_reason"], sent);
    } else {
        assert_eq!(again["code"], "invalid_release_state", "{again}");
    }
    assert_eq!(stage.apple.version_state(&version), "WAITING_FOR_REVIEW");
    let submissions = stage.apple.submissions(&stage.apple_app);
    assert_eq!(submissions.len(), 1, "{submissions:?}");
    assert_eq!(submissions[0]["attributes"]["state"], "WAITING_FOR_REVIEW");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limited_sync_says_so_and_stays_away_from_apple_for_a_while() {
    let stage = Stage::start(PUBLISH).await;
    stage.apple.add_live_version(&stage.apple_app, "1.0.0", "1");
    stage.apple.set_hourly_limit(0);

    let limited = stage.owner.sync_stores(&stage.app).await;
    assert_eq!(limited["adopted"], 0);
    assert!(
        limited["errors"][0]
            .as_str()
            .is_some_and(|error| error.contains("429")),
        "{limited}"
    );
    // Apple sent `Retry-After`/`X-Rate-Limit`; the next sync does not ask.
    stage.apple.set_hourly_limit(3600);
    stage.apple.served.shared.requests.clear();
    let held = stage.owner.sync_stores(&stage.app).await;
    assert!(
        held["errors"][0]
            .as_str()
            .is_some_and(|error| error.contains("the store asked Oore to slow down")),
        "{held}"
    );
    assert_eq!(stage.apple.served.shared.requests.all().len(), 0);
    assert!(stage.owner.releases(&stage.app).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_now_is_only_offered_for_a_version_waiting_for_the_developer() {
    let (stage, version) =
        with_next_version(ReleaseType::Scheduled { hours_ahead: 48 }, false).await;
    let submission = stage.console().submit(&stage.apple_app, &version).await;
    stage.apple.review(&submission, Review::Approve);

    let release = stage.adopt("1.1.0").await;
    assert_eq!(release["state"], "approved");
    assert_eq!(release["store_status"], "PENDING_APPLE_RELEASE");
    assert!(
        !offers(&release, "release_now"),
        "Oore offers what Apple refuses: {}",
        release["allowed_actions"]
    );
}

/// Asking anyway (an old page, a script): Oore says no itself and sends
/// nothing to Apple.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_now_on_a_scheduled_version_is_refused_without_asking_apple() {
    let (stage, version) =
        with_next_version(ReleaseType::Scheduled { hours_ahead: 48 }, false).await;
    let submission = stage.console().submit(&stage.apple_app, &version).await;
    stage.apple.review(&submission, Review::Approve);
    let release = stage.adopt("1.1.0").await;
    assert_eq!(
        release["state_reason"],
        "Approved by App Review; Apple releases it on the scheduled date"
    );

    let (status, answer) = stage
        .owner
        .try_release_action(id(&release), "release_now")
        .await;
    assert_eq!(status, 409);
    assert_eq!(answer["code"], "invalid_release_state");
    assert_eq!(
        stage
            .apple
            .served
            .shared
            .requests
            .count("POST", "/v1/appStoreVersionReleaseRequests"),
        0
    );
    assert_eq!(stage.apple.version_state(&version), "PENDING_APPLE_RELEASE");
    let after = stage.owner.release(id(&release)).await;
    assert_eq!(after["release"]["state"], "approved");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_version_in_a_phased_release_is_found_as_rolling_out() {
    let (stage, version) = with_next_version(ReleaseType::AfterApproval, true).await;
    let submission = stage.console().submit(&stage.apple_app, &version).await;
    stage.apple.review(&submission, Review::Approve);
    let phased = stage
        .apple
        .phased_release(&version)
        .expect("a phased release");
    assert_eq!(phased["attributes"]["phasedReleaseState"], "ACTIVE");
    assert_eq!(phased["attributes"]["currentDayNumber"], 1);

    let release = stage.adopt("1.1.0").await;
    assert_eq!(release["state"], "rolling", "{release}");
    assert!(
        release["rollout_fraction"]
            .as_f64()
            .is_some_and(|part| part < 1.0)
    );
    assert_eq!(release["rollout_fraction"], 0.01, "day 1 of 7 is 1%");
    assert_eq!(release["store_status"], "READY_FOR_DISTRIBUTION");
    assert_eq!(
        release["state_reason"],
        "Found live on the App Store. Phased release in progress"
    );
    assert!(offers(&release, "pause"));
    assert!(!offers(&release, "raise"));

    let paused = stage.owner.release_action(id(&release), "pause").await;
    assert_eq!(paused["state"], "paused");
    let phased = stage
        .apple
        .phased_release(&version)
        .expect("a phased release");
    assert_eq!(phased["attributes"]["phasedReleaseState"], "PAUSED");
    // The next sync does not find it a second time.
    assert_eq!(stage.owner.sync_stores(&stage.app).await["adopted"], 0);
}
