//! An Android release: a build makes an App Bundle, and Oore uploads it to
//! Google Play, where the Google stand-in listens.
//!
//! The "build" copies a bundle the repository holds, so no Android SDK is
//! needed. Everything after it is the real path: the runner reads the bundle,
//! stores it, signs in to Google with the app's key and publishes.

use oore_contract::service_urls::Service;
use oore_fakes::Fault;
use oore_fakes::google::Google;
use oore_fakes::google::play::Status;

use crate::api::{Api, App, Pipeline};
use crate::fixtures::{BUNDLE_PATH, Repo, android_pipeline, app_bundle, copy_bundle_script};
use crate::harness::Oore;

const PACKAGE: &str = "build.oore.wholerelease";
const VERSION_CODE: u32 = 42;
const SERVICE_ACCOUNT: &str = "publisher@whole-release.iam.gserviceaccount.com";
const KEY_SECRET: &str = "PLAY_SERVICE_ACCOUNT";
/// The step the runner adds for the upload.
const PLAY_STEP: &str = "publish-play";

/// An Oore whose daemon and runner reach `google` instead of Google, with an
/// app whose pipeline "builds" an App Bundle (a copy of a committed one) and
/// publishes it to the internal track with a key the stand-in issued.
async fn oore_with_a_release_pipeline(google: &Google) -> (Oore, Api, App, Pipeline) {
    let publish = format!("{{ play: {{ track: internal, service_account: {KEY_SECRET} }} }}");
    oore_with_a_bundle_pipeline(google, &publish).await
}

/// The same, with `publish` as the pipeline file's `publish` for Android:
/// empty for a pipeline that only builds.
async fn oore_with_a_bundle_pipeline(google: &Google, publish: &str) -> (Oore, Api, App, Pipeline) {
    let oore = Oore::start_with(&[(Service::GoogleApis.env(), google.served.url.clone())]).await;
    let owner = oore.sign_in_owner().await;
    oore.start_runner(&owner, "builder-1").await;
    let pipeline_file = android_pipeline(
        &copy_bundle_script(),
        "build/app/outputs/bundle/release/*.aab",
        publish,
    );
    let repo = Repo::create(
        oore.new_dir("repo"),
        &[
            (".oore.yaml", pipeline_file.as_bytes()),
            (
                "fixtures/app-release.aab",
                &app_bundle(PACKAGE, VERSION_CODE, "1.0.0"),
            ),
        ],
    );
    let app = owner.create_app("Demo", &repo.path).await;
    owner
        .connect_google_play(
            &app,
            KEY_SECRET,
            &google.service_account(SERVICE_ACCOUNT),
            PACKAGE,
        )
        .await;
    let pipeline = owner.create_pipeline(&app, "release", ".oore.yaml").await;
    (oore, owner, app, pipeline)
}

/// The app exists at Google Play and the app's service account may release
/// it: what a person sets up in Play Console before Oore can publish.
fn google_knows_the_app(google: &Google) {
    google.play.add_app(PACKAGE);
    google.play.grant(SERVICE_ACCOUNT, PACKAGE);
}

/// The one release on the internal track at Google, checked to be this
/// test's bundle, live for everyone on the track.
fn assert_live_on_the_internal_track(google: &Google) {
    let uploaded = google.play.bundles(PACKAGE);
    assert_eq!(uploaded.len(), 1, "{uploaded:?}");
    assert_eq!(uploaded[0].version_code, i64::from(VERSION_CODE));
    assert_eq!(
        uploaded[0].bytes,
        app_bundle(PACKAGE, VERSION_CODE, "1.0.0").len(),
        "Google got the file the build left at {BUNDLE_PATH}"
    );
    let track = google.play.track(PACKAGE, "internal");
    assert_eq!(track.len(), 1, "{track:?}");
    assert_eq!(track[0].version_codes, [i64::from(VERSION_CODE)]);
    assert_eq!(track[0].status, Status::Completed);
    assert_eq!(track[0].user_fraction, None);
    let commits = google.play.committed_edits(PACKAGE);
    assert_eq!(commits.len(), 1, "{commits:?}");
    assert_eq!(commits[0].by, SERVICE_ACCOUNT);
    assert!(google.play.open_edits(PACKAGE).is_empty());
}

/// The one release Oore recorded for the build, checked to be this test's
/// app on the internal track.
async fn assert_oore_recorded_the_release(owner: &Api, app: &App, build_id: &str) {
    let releases = owner.releases_of_build(build_id).await;
    assert_eq!(releases.len(), 1, "{releases:?}");
    let release = &releases[0];
    assert_eq!(release["project_id"], app.id.as_str(), "{release}");
    assert_eq!(release["store"], "google_play", "{release}");
    assert_eq!(release["track"], "internal", "{release}");
    assert_eq!(release["package_name"], PACKAGE, "{release}");
    assert_eq!(release["version_code"], VERSION_CODE, "{release}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_android_release_reaches_the_internal_track_and_oore_records_it() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    let (_oore, owner, app, pipeline) = oore_with_a_release_pipeline(&google).await;

    let queued = owner.start_build(&app, &pipeline).await;
    let build = owner.wait_for_build_to_succeed(&queued.id).await;

    assert_eq!(
        build.steps(),
        ["checkout", "Build Android", "artifacts", PLAY_STEP]
            .map(|step| (step.to_string(), "succeeded".to_string()))
    );
    let artifacts = owner.artifacts(&build.id).await;
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].kind, "aab");
    // The runner read the app's identity out of the bundle.
    let identity = &artifacts[0].json["metadata"]["android_app"];
    assert_eq!(identity["package_name"], PACKAGE);
    assert_eq!(identity["version_code"], VERSION_CODE.to_string());
    assert_eq!(
        owner.download(&artifacts[0]).await,
        app_bundle(PACKAGE, VERSION_CODE, "1.0.0")
    );
    assert_live_on_the_internal_track(&google);
    assert_oore_recorded_the_release(&owner, &app, &build.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sending_a_finished_build_to_play_uploads_its_stored_bundle_without_building_again() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    let (_oore, owner, app, pipeline) = oore_with_a_bundle_pipeline(&google, "").await;
    let stores = owner.stores(&app).await;
    assert_eq!(stores["google_play"]["package_name"], PACKAGE, "{stores}");
    let queued = owner.start_build(&app, &pipeline).await;
    let built = owner.wait_for_build_to_succeed(&queued.id).await;
    assert_eq!(
        built.step(PLAY_STEP),
        None,
        "the pipeline publishes nowhere"
    );
    assert!(google.play.bundles(PACKAGE).is_empty());

    let sending = owner.send_to_google_play(&built.id, "internal").await;
    let sent = owner.wait_for_build_to_succeed(&sending.id).await;

    assert_ne!(sent.id, built.id, "the upload is a build of its own");
    assert_eq!(
        sent.steps(),
        ["artifacts", PLAY_STEP].map(|step| (step.to_string(), "succeeded".to_string())),
        "nothing is checked out or built again"
    );
    assert_live_on_the_internal_track(&google);
    assert_oore_recorded_the_release(&owner, &app, &sent.id).await;
    assert!(owner.releases_of_build(&built.id).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_google_play_does_not_know_for_the_app_fails_the_upload_and_publishes_nothing() {
    let google = Google::start().await;
    // The app exists, and nobody invited the service account to it.
    google.play.add_app(PACKAGE);
    let (_oore, owner, app, pipeline) = oore_with_a_release_pipeline(&google).await;

    let queued = owner.start_build(&app, &pipeline).await;
    let build = owner.wait_for_build_to_end(&queued.id).await;

    assert_eq!(build.status, "failed");
    assert_eq!(build.step("artifacts").as_deref(), Some("succeeded"));
    assert_eq!(build.step(PLAY_STEP).as_deref(), Some("failed"));
    // The key itself is good: Google issued a token, then refused the app.
    let tokens = google.served.shared.requests.matching("POST", "/token");
    assert!(tokens.iter().any(|asked| asked.status == 200), "{tokens:?}");
    assert!(google.play.bundles(PACKAGE).is_empty());
    assert!(google.play.track(PACKAGE, "internal").is_empty());
    assert!(google.play.open_edits(PACKAGE).is_empty());
    assert!(owner.releases_of_build(&build.id).await.is_empty());
    // The bundle is kept, so it can be sent again once the key is invited.
    assert_eq!(owner.artifacts(&build.id).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_whose_commit_answer_is_lost_is_still_recorded_once() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    // Google commits the edit, and the answer never arrives.
    google.served.shared.faults.plant(
        Fault::on("POST", "/androidpublisher/v3/applications/*/edits/*:commit")
            .lose_reply()
            .once(),
    );
    let (_oore, owner, app, pipeline) = oore_with_a_release_pipeline(&google).await;

    let queued = owner.start_build(&app, &pipeline).await;
    let build = owner.wait_for_build_to_succeed(&queued.id).await;

    // Oore looked at the track instead of publishing a second time.
    assert_live_on_the_internal_track(&google);
    assert_oore_recorded_the_release(&owner, &app, &build.id).await;
    let log = owner.build_log(&build.id).await;
    assert!(
        log.iter()
            .any(|line| line.contains("reply to the commit was lost")),
        "the build log says what happened: {log:#?}"
    );
}
