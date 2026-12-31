//! App Store screenshots from the repository: the real runner reads them,
//! and the daemon sets them on the version before Apple is asked to review.

use std::fs;

use oore_fakes::Fault;
use oore_fakes::apple::{Processed, Review};
use serde_json::Value;

use crate::asc::AppStoreApi;
use crate::fixtures::picture;
use crate::harness::wait_for;
use crate::real_upload::{
    build, left_processing, log_of, pipeline_that_builds, release_of, uploads,
    with_files_and_a_real_runner,
};
use crate::runner::Ipa;
use crate::stage::{BUNDLE_ID, Stage, id};

const PUBLISH: &str = "{ app_store: { submit_for_review: true, listing_dir: fastlane/metadata, screenshots: true, release_notes_dir: notes } }";
const DIR: &str = "fastlane/screenshots";
/// What Apple calls the display of [`shot`]'s size.
const DISPLAY: &str = "APP_IPHONE_35";

/// The same for a pipeline that does not turn `screenshots` on.
fn without_screenshots() -> String {
    let publish = PUBLISH.replace(" screenshots: true,", "");
    assert_ne!(publish, PUBLISH);
    publish
}

/// A screenshot of the smallest phone, told apart by its shade.
fn shot(shade: u8) -> Vec<u8> {
    picture(640, 960, shade, false)
}

/// The screenshots, each named by its path under [`DIR`], as files of the
/// repository.
fn in_repo(shots: &[(&str, Vec<u8>)]) -> Vec<(String, Vec<u8>)> {
    shots
        .iter()
        .map(|(path, bytes)| (format!("{DIR}/{path}"), bytes.clone()))
        .collect()
}

fn borrowed(files: &[(String, Vec<u8>)]) -> impl Iterator<Item = (&str, &[u8])> {
    files
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
}

async fn stage_with(shots: &[(&str, Vec<u8>)]) -> Stage {
    let shots = in_repo(shots);
    let mut files: Vec<(&str, &[u8])> = vec![
        ("notes/en-US.txt", b"Faster sync."),
        ("notes/de-DE.txt", b"Schneller."),
        ("fastlane/metadata/de-DE/description.txt", b"Eine App."),
        ("fastlane/metadata/de-DE/keywords.txt", b"app"),
        (
            "fastlane/metadata/de-DE/support_url.txt",
            b"https://example.com",
        ),
    ];
    files.extend(borrowed(&shots));
    with_files_and_a_real_runner(PUBLISH, &files).await
}

/// Commits `version` with these screenshots.
fn commit(stage: &Stage, version: &str, number: &str, shots: &[(&str, Vec<u8>)]) -> Ipa {
    commit_publishing(PUBLISH, stage, version, number, shots)
}

fn commit_publishing(
    publish: &str,
    stage: &Stage,
    version: &str,
    number: &str,
    shots: &[(&str, Vec<u8>)],
) -> Ipa {
    let ipa = Ipa::new(BUNDLE_ID, version, number);
    let file = pipeline_that_builds(&ipa, publish);
    let shots = in_repo(shots);
    let mut files: Vec<(&str, &[u8])> = vec![(".oore.yaml", file.as_bytes())];
    files.extend(borrowed(&shots));
    stage.repo.commit("next version", &files);
    ipa
}

/// Builds and uploads, and lets Apple process the build. Returns the release.
async fn upload(stage: &Stage, ipa: &Ipa) -> Value {
    let ended = build(stage).await;
    let log = log_of(stage, &ended).await;
    assert_eq!(ended.status, "succeeded", "{}\n{log}", ended.json);
    let release = release_of(stage, &ended).await;
    let at_apple = stage.build_at_apple(ipa);
    stage.apple.finish_processing(&at_apple, Processed::Valid);
    release
}

async fn reaches_review(stage: &Stage, release: &Value) {
    let detail = stage
        .follow(id(release), "submitted", |release| {
            release["state"] == "in_review"
        })
        .await;
    assert_eq!(detail["release"]["store_status"], "WAITING_FOR_REVIEW");
}

fn version(stage: &Stage, name: &str) -> String {
    stage
        .apple
        .find_version(&stage.apple_app, name)
        .expect("the version")
}

/// The processed screenshots of a language, in the order shown.
fn shown(stage: &Stage, version_name: &str, locale: &str) -> Vec<String> {
    stage
        .apple
        .screenshots(&version(stage, version_name), locale, DISPLAY)
        .into_iter()
        .map(|(name, state)| {
            assert_eq!(state, "COMPLETE", "{name}");
            name
        })
        .collect()
}

fn reserved(stage: &Stage) -> usize {
    let requests = &stage.apple.served.shared.requests;
    requests.count("POST", "/v1/appScreenshots")
}

fn has_a_build(stage: &Stage, version_name: &str) -> bool {
    let version = stage
        .apple
        .resource("appStoreVersions", &version(stage, version_name))
        .expect("the version");
    !version["relationships"]["build"].is_null()
}

/// Four versions of one app: the first brings screenshots, the second the
/// same ones, the third changes one language, the fourth has one Apple would
/// refuse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_store_shows_the_repositorys_screenshots_and_keeps_the_rest() {
    let stage = stage_with(&[
        ("en-US/2.png", shot(2)),
        ("en-US/10.png", shot(1)),
        ("de-DE/1.png", shot(1)),
    ])
    .await;
    let finish = async |release: &Value| {
        reaches_review(&stage, release).await;
        let submissions = stage.apple.submissions(&stage.apple_app);
        let last = submissions.last().unwrap()["id"].as_str().unwrap();
        stage.apple.review(last, Review::Approve);
        stage
            .follow(id(release), "live", |release| {
                !matches!(release["state"].as_str(), Some("in_review" | "processing"))
            })
            .await;
    };

    let release = upload(&stage, &Ipa::new(BUNDLE_ID, "1.1.0", "7")).await;
    finish(&release).await;
    assert_eq!(shown(&stage, "1.1.0", "en-US"), ["10.png", "2.png"]);
    assert_eq!(shown(&stage, "1.1.0", "de-DE"), ["1.png"]);
    assert_eq!(reserved(&stage), 3);

    let ipa = commit(&stage, "1.2.0", "8", &[]);
    let release = upload(&stage, &ipa).await;
    finish(&release).await;
    assert_eq!(shown(&stage, "1.2.0", "en-US"), ["10.png", "2.png"]);
    assert_eq!(reserved(&stage), 3, "nothing changed");

    // The German ones leave the repository; the store keeps them.
    fs::remove_dir_all(stage.repo.path.join(DIR).join("de-DE")).unwrap();
    fs::remove_file(stage.repo.path.join(DIR).join("en-US/10.png")).unwrap();
    let ipa = commit(&stage, "1.3.0", "9", &[("en-US/3.png", shot(3))]);
    let release = upload(&stage, &ipa).await;
    finish(&release).await;
    assert_eq!(shown(&stage, "1.3.0", "en-US"), ["2.png", "3.png"]);
    assert_eq!(shown(&stage, "1.3.0", "de-DE"), ["1.png"]);

    // One more in front, and the kept ones change places.
    let moved = stage.repo.path.join(DIR).join("en-US");
    fs::rename(moved.join("2.png"), moved.join("4.png")).unwrap();
    let before = reserved(&stage);
    let ipa = commit(&stage, "1.4.0", "10", &[("en-US/0.png", shot(9))]);
    let release = upload(&stage, &ipa).await;
    finish(&release).await;
    assert_eq!(shown(&stage, "1.4.0", "en-US"), ["0.png", "3.png", "2.png"]);
    assert_eq!(reserved(&stage), before + 1, "only the new one is sent");

    let sent = uploads(&stage);
    let clear = picture(640, 960, 4, true);
    commit(&stage, "1.5.0", "11", &[("en-US/4.png", clear)]);
    let failed = build(&stage).await;
    assert_eq!(failed.step("publish-app-store").as_deref(), Some("failed"));
    let log = log_of(&stage, &failed).await;
    assert!(log.contains("4.png has an alpha channel"), "{log}");
    assert_eq!(uploads(&stage), sent, "Apple got no build");
}

/// The connection breaks in the second of three screenshots. The version has
/// no build then, so nobody can submit it, and the next pass sends only what
/// is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screenshots_that_broke_halfway_are_finished_before_the_review() {
    let stage = stage_with(&[
        ("en-US/1.png", shot(1)),
        ("en-US/2.png", shot(2)),
        ("en-US/3.png", shot(3)),
    ])
    .await;
    let faults = &stage.apple.served.shared.faults;
    let second_part = Fault::on("PUT", "/stand-in/screenshots/*/1024").once();
    faults.plant(second_part.clone());
    faults.plant(second_part.reply(500, ""));

    let release = upload(&stage, &Ipa::new(BUNDLE_ID, "1.1.0", "7")).await;
    // Without asking for a retry, which would finish it at once.
    let requests = &stage.apple.served.shared.requests;
    wait_for("the broken upload", async || {
        let parts = requests.matching("PUT", "/stand-in/screenshots/*");
        parts.iter().any(|asked| asked.status == 500).then_some(())
    })
    .await;
    let detail = stage.owner.release(id(&release)).await;
    assert_eq!(detail["release"]["state"], "processing", "{detail}");
    assert!(!has_a_build(&stage, "1.1.0"));
    assert!(stage.apple.submissions(&stage.apple_app).is_empty());

    reaches_review(&stage, &release).await;
    assert_eq!(shown(&stage, "1.1.0", "en-US"), ["1.png", "2.png", "3.png"]);
    assert_eq!(reserved(&stage), 5, "the first one was kept");
}

/// Apple refuses a screenshot while processing it. The release says which
/// and why, stays out of review, and goes on once Apple takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screenshot_apple_cannot_process_holds_the_release_and_says_why() {
    let stage = stage_with(&[("en-US/1.png", shot(1)), ("en-US/2.png", shot(2))]).await;
    stage
        .apple
        .fail_screenshot("2.png", Some("The colour space is not supported."));

    let release = upload(&stage, &Ipa::new(BUNDLE_ID, "1.1.0", "7")).await;
    let detail = stage.follow(id(&release), "blocked", left_processing).await;
    assert_eq!(detail["release"]["state"], "blocked", "{detail}");
    let why = detail["release"].to_string();
    assert!(
        why.contains("2.png") && why.contains("The colour space is not supported."),
        "{why}"
    );
    assert!(!has_a_build(&stage, "1.1.0"));
    assert!(stage.apple.submissions(&stage.apple_app).is_empty());

    stage.apple.fail_screenshot("2.png", None);
    stage.owner.release_action(id(&release), "retry").await;
    reaches_review(&stage, &release).await;
    assert_eq!(shown(&stage, "1.1.0", "en-US"), ["1.png", "2.png"]);
}

/// Apple rejected build 7. Build 8 replaces all ten screenshots, and the
/// connection breaks after the first old one is gone. Apple alone would now
/// review the version with nine of them, so Oore must not ask it to: not for
/// build 7, and not for a build 9 that brings no screenshots.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_build_goes_to_review_with_half_the_screenshots_of_another() {
    let names: Vec<String> = (10..20).map(|at| format!("en-US/{at}.png")).collect();
    let ten = |first: u8| -> Vec<(&str, Vec<u8>)> {
        let shades = first..;
        names
            .iter()
            .zip(shades)
            .map(|(name, shade)| (name.as_str(), shot(shade)))
            .collect()
    };
    let stage = stage_with(&ten(0)).await;
    let older = upload(&stage, &Ipa::new(BUNDLE_ID, "1.1.0", "7")).await;
    reaches_review(&stage, &older).await;
    let submissions = stage.apple.submissions(&stage.apple_app);
    let submission = submissions[0]["id"].as_str().unwrap();
    let reasons = vec!["Guideline 2.1".to_string()];
    stage.apple.review(submission, Review::Reject { reasons });
    stage
        .follow(id(&older), "rejected", |release| {
            release["state"] == "rejected"
        })
        .await;

    let faults = &stage.apple.served.shared.faults;
    faults.plant(Fault::on("POST", "/v1/appScreenshots").reply(503, "{}"));
    let ipa = commit(&stage, "1.2.0", "8", &ten(100));
    let newer = upload(&stage, &ipa).await;
    let version = version(&stage, "1.1.0");
    stage.owner.release_action(id(&newer), "retry").await;
    wait_for("the broken pass", async || {
        let shown = stage.apple.screenshots(&version, "en-US", DISPLAY);
        (shown.len() == 9).then_some(())
    })
    .await;
    let (status, answer) = stage.owner.try_release_action(id(&older), "resubmit").await;
    assert!(!status.is_success(), "{answer}");
    assert!(answer.to_string().contains("half replaced"), "{answer}");
    assert_eq!(stage.apple.version_state(&version), "REJECTED");

    fs::remove_dir_all(stage.repo.path.join(DIR)).unwrap();
    let ipa = commit_publishing(&without_screenshots(), &stage, "1.2.0", "9", &[]);
    let newest = upload(&stage, &ipa).await;
    let detail = stage
        .follow(id(&newest), "held back", left_processing)
        .await;
    assert_eq!(detail["release"]["state"], "blocked", "{detail}");
    assert!(detail.to_string().contains("half replaced"), "{detail}");
    assert_eq!(stage.apple.version_state(&version), "REJECTED");

    faults.clear();
    stage.owner.release_action(id(&newer), "retry").await;
    // It finishes the screenshots, and the newest build keeps the version.
    let over = |release: &Value| release["state"] == "complete";
    stage.follow(id(&newer), "superseded", over).await;
    reaches_review(&stage, &newest).await;
    let at_apple = stage.apple.resource("appStoreVersions", &version).unwrap();
    assert_eq!(
        at_apple["relationships"]["build"],
        stage.build_at_apple(&ipa)
    );
    assert_eq!(shown(&stage, "1.2.0", "en-US").len(), 10);
}

/// A pipeline from before `screenshots` existed: it names `listing_dir`, and
/// its repository has pictures. Its next release leaves the store's alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_that_does_not_ask_leaves_the_stores_screenshots_alone() {
    let stage = stage_with(&[("en-US/1.png", shot(1))]).await;
    let release = upload(&stage, &Ipa::new(BUNDLE_ID, "1.1.0", "7")).await;
    reaches_review(&stage, &release).await;
    let submissions = stage.apple.submissions(&stage.apple_app);
    let submission = submissions[0]["id"].as_str().unwrap();
    stage.apple.review(submission, Review::Approve);
    stage
        .follow(id(&release), "live", |release| {
            !matches!(release["state"].as_str(), Some("in_review" | "processing"))
        })
        .await;

    // Not even a picture Apple would refuse matters.
    let changed = [
        ("en-US/1.png", shot(2)),
        ("en-US/2.png", picture(640, 960, 3, true)),
    ];
    let ipa = commit_publishing(&without_screenshots(), &stage, "1.2.0", "8", &changed);
    let release = upload(&stage, &ipa).await;
    reaches_review(&stage, &release).await;
    assert_eq!(shown(&stage, "1.2.0", "en-US"), ["1.png"]);
    let requests = &stage.apple.served.shared.requests;
    assert_eq!(reserved(&stage), 1, "only the first release sent one");
    assert_eq!(requests.count("DELETE", "/v1/appScreenshots/*"), 0);
}
