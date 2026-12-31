//! Store pictures from the repository on their way to Google Play.

use std::fs;

use oore_fakes::google::Google;
use sha2::{Digest, Sha256};

use crate::common::{
    PACKAGE, Setup, google_knows_the_app, oore_with_a_release_pipeline, release_pipeline,
};
use crate::fixtures::{app_bundle, picture};

const DIR: &str = "fastlane/metadata/android";

/// A phone screenshot, told apart by its shade.
fn phone(shade: u8) -> Vec<u8> {
    picture(400, 800, shade, false)
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Commits version `code` of the app with these pictures, each a path under
/// `images` of a language.
fn commit(setup: &Setup, code: u32, pictures: &[(&str, &str, &[u8])]) {
    let bundle = app_bundle(PACKAGE, code, "1.0.0");
    let paths: Vec<String> = pictures
        .iter()
        .map(|(language, path, _)| format!("{DIR}/{language}/images/{path}"))
        .collect();
    let mut files: Vec<(&str, &[u8])> = vec![("fixtures/app-release.aab", &bundle)];
    files.extend(
        paths
            .iter()
            .zip(pictures)
            .map(|(path, (_, _, bytes))| (path.as_str(), *bytes)),
    );
    setup.repo.commit("next version", &files);
}

/// What Google shows of one type, as checksums in order.
fn shown(google: &Google, language: &str, image_type: &str) -> Vec<String> {
    google
        .play
        .images(PACKAGE, language, image_type)
        .into_iter()
        .map(|image| image.sha256)
        .collect()
}

fn pictures_sent(google: &Google) -> usize {
    let path = "/upload/androidpublisher/v3/applications/*/edits/*/listings/*";
    google.served.shared.requests.count("POST", path)
}

/// Four versions of one app: the first brings pictures, the second the same
/// ones, the third changes one type of one language, the fourth has a
/// picture Google would refuse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_store_shows_the_repositorys_pictures_and_keeps_the_rest() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    let setup = oore_with_a_release_pipeline(
        &google,
        &format!("track: production, listing_dir: {DIR}, screenshots: true"),
    )
    .await;
    let (one, two, three) = (phone(1), phone(2), phone(3));
    let icon = picture(512, 512, 9, false);
    let titles = ["en-US", "de-DE"].map(|language| format!("{DIR}/{language}/title.txt"));
    let titles = titles.each_ref().map(|path| (path.as_str(), &b"Demo"[..]));
    setup.repo.commit("listing", &titles);

    commit(
        &setup,
        43,
        &[
            // Ten comes before two by name, and that is the store's order.
            ("en-US", "phoneScreenshots/2.png", &two),
            ("en-US", "phoneScreenshots/10.png", &one),
            ("en-US", "icon.png", &icon),
            ("de-DE", "phoneScreenshots/1.png", &one),
        ],
    );
    setup.release().await;
    assert_eq!(
        shown(&google, "en-US", "phoneScreenshots"),
        [sha256(&one), sha256(&two)]
    );
    assert_eq!(shown(&google, "en-US", "icon"), [sha256(&icon)]);
    assert_eq!(shown(&google, "de-DE", "phoneScreenshots"), [sha256(&one)]);
    assert_eq!(pictures_sent(&google), 4);

    commit(&setup, 44, &[]);
    setup.release().await;
    assert_eq!(pictures_sent(&google), 4, "nothing changed");
    assert_eq!(shown(&google, "en-US", "phoneScreenshots").len(), 2);

    // German pictures and the icon leave the repository; the store keeps
    // them. One English screenshot is replaced.
    fs::remove_dir_all(setup.repo.path.join(DIR).join("de-DE/images")).unwrap();
    let english = setup.repo.path.join(DIR).join("en-US/images");
    fs::remove_file(english.join("icon.png")).unwrap();
    fs::remove_file(english.join("phoneScreenshots/10.png")).unwrap();
    commit(&setup, 45, &[("en-US", "phoneScreenshots/3.png", &three)]);
    setup.release().await;
    assert_eq!(
        shown(&google, "en-US", "phoneScreenshots"),
        [sha256(&two), sha256(&three)]
    );
    assert_eq!(shown(&google, "en-US", "icon"), [sha256(&icon)]);
    assert_eq!(shown(&google, "de-DE", "phoneScreenshots"), [sha256(&one)]);

    let commits = google.play.committed_edits(PACKAGE).len();
    let requests = google.served.shared.requests.all().len();
    let small = picture(200, 800, 1, false);
    commit(&setup, 46, &[("en-US", "phoneScreenshots/4.png", &small)]);
    let queued = setup.owner.start_build(&setup.app, &setup.pipeline).await;
    let failed = setup.owner.wait_for_build_to_end(&queued.id).await;
    assert_eq!(failed.step("publish-play").as_deref(), Some("failed"));
    let log = setup.owner.build_log(&failed.id).await.join("\n");
    assert!(log.contains("4.png is 200 x 800 pixels"), "{log}");
    assert_eq!(google.play.committed_edits(PACKAGE).len(), commits);
    let asked = google.served.shared.requests.all().split_off(requests);
    assert!(
        asked.iter().all(|asked| !asked.path.contains("/edits")),
        "{asked:?}"
    );
}

/// A pipeline from before `screenshots` existed: it names `listing_dir`, and
/// its repository has pictures. Its next release sends the text and leaves
/// the store's pictures alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_that_does_not_ask_leaves_the_stores_pictures_alone() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    let text_only = format!("track: production, listing_dir: {DIR}");
    let setup =
        oore_with_a_release_pipeline(&google, &format!("{text_only}, screenshots: true")).await;
    let title = format!("{DIR}/en-US/title.txt");
    setup.repo.commit("listing", &[(&title, b"Before")]);
    let live = phone(1);
    commit(&setup, 43, &[("en-US", "phoneScreenshots/1.png", &live)]);
    setup.release().await;

    let file = release_pipeline(&text_only);
    let files = [(".oore.yaml", file.as_bytes()), (&title, b"After")];
    setup.repo.commit("no pictures", &files);
    // Not even a picture Google would refuse matters.
    let small = picture(200, 800, 1, false);
    let changed = [
        ("en-US", "phoneScreenshots/1.png", &phone(2)[..]),
        ("en-US", "phoneScreenshots/2.png", &small[..]),
    ];
    commit(&setup, 44, &changed);
    setup.release().await;

    let listing = google.play.listing(PACKAGE, "en-US").unwrap();
    assert_eq!(listing.title.as_deref(), Some("After"));
    assert_eq!(shown(&google, "en-US", "phoneScreenshots"), [sha256(&live)]);
    assert_eq!(pictures_sent(&google), 1);
}
