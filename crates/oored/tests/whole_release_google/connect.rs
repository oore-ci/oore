//! Connecting an app to Google Play and the "Test" button of the
//! connection: what the person is told for a good key and for each way a
//! key can be wrong.

use std::time::Duration;

use oore_fakes::Fault;
use oore_fakes::google::Google;
use serde_json::{Value, json};

use crate::api::{Api, App};
use crate::common::{
    KEY_SECRET, PACKAGE, SERVICE_ACCOUNT, google_knows_the_app, oore_at,
    oore_with_a_release_pipeline,
};
use crate::fixtures::Repo;
use crate::harness::{Oore, wait_for};

const EDITS_PATH: &str = "/androidpublisher/v3/applications/*/edits";
const BUNDLE_UPLOAD_PATH: &str = "/upload/androidpublisher/v3/applications/*/edits/*/bundles";

/// An Oore with an app connected to Google Play with a key the stand-in
/// issued. Connecting asks Google nothing; the check does.
async fn a_connected_app(google: &Google) -> (Oore, Api, App) {
    let (oore, owner) = oore_at(google).await;
    let repo = Repo::create(oore.new_dir("repo"), &[("README.md", b"an app\n")]);
    let app = owner.create_app("Demo", &repo.path).await;
    let connected = owner
        .connect_google_play(
            &app,
            KEY_SECRET,
            &google.service_account(SERVICE_ACCOUNT),
            PACKAGE,
        )
        .await;
    let connection = &connected["google_play"];
    assert_eq!(connection["account"], SERVICE_ACCOUNT, "{connected}");
    assert_eq!(connection["package_name"], PACKAGE, "{connected}");
    assert_eq!(connection["service_account_secret_present"], true);
    assert!(
        connection.get("last_check").is_none(),
        "nothing was checked yet: {connected}"
    );
    (oore, owner, app)
}

/// Presses "Test" on the saved connection.
async fn check(owner: &Api, app: &App) -> Value {
    let checked = owner
        .post(
            &format!("/v1/projects/{}/stores/google-play/test", app.id),
            json!({ "service_account_secret": KEY_SECRET, "package_name": PACKAGE }),
        )
        .await;
    assert_eq!(checked["service_account_secret"], KEY_SECRET, "{checked}");
    assert_eq!(checked["package_name"], PACKAGE, "{checked}");
    checked
}

/// A failed check: the short reason, with the problem's code checked and the
/// same problem shown on the connection afterwards.
async fn assert_failed(owner: &Api, app: &App, checked: &Value, code: &str) -> String {
    assert_eq!(checked["ok"], false, "{checked}");
    assert_eq!(checked["problem"]["code"], code, "{checked}");
    let stores = owner.stores(app).await;
    let connection = &stores["google_play"];
    assert_eq!(connection["last_check"]["ok"], false, "{stores}");
    assert_eq!(connection["status"]["problem"]["code"], code, "{stores}");
    checked["problem"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The check changed nothing at Google and left no edit open.
fn assert_google_play_untouched(google: &Google) {
    assert!(google.play.open_edits(PACKAGE).is_empty());
    assert!(google.play.committed_edits(PACKAGE).is_empty());
    assert!(google.play.bundles(PACKAGE).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_good_key_passes_the_check_and_the_connection_remembers_it() {
    let google = Google::start().await;
    google.play.add_app(PACKAGE);
    google.play.grant(SERVICE_ACCOUNT, PACKAGE);
    let (_oore, owner, app) = a_connected_app(&google).await;

    let checked = check(&owner, &app).await;

    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(checked["service_account_email"], SERVICE_ACCOUNT);
    assert_eq!(
        checked["message"],
        format!("{SERVICE_ACCOUNT} can publish {PACKAGE} on Google Play.")
    );
    assert!(checked.get("problem").is_none(), "{checked}");
    let stores = owner.stores(&app).await;
    let connection = &stores["google_play"];
    assert_eq!(connection["last_check"]["ok"], true, "{stores}");
    assert!(connection["status"].get("problem").is_none(), "{stores}");
    // The check opened one edit and discarded it.
    assert_eq!(google.served.shared.requests.count("POST", EDITS_PATH), 1);
    assert_google_play_untouched(&google);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_nobody_invited_to_the_app_is_told_where_to_invite_it() {
    let google = Google::start().await;
    // The app exists, and the account is not under Users and permissions.
    google.play.add_app(PACKAGE);
    let (_oore, owner, app) = a_connected_app(&google).await;

    let checked = check(&owner, &app).await;

    let reason = assert_failed(&owner, &app, &checked, "no_access").await;
    assert_eq!(
        reason,
        "This account has no access to the app in Google Play"
    );
    assert_eq!(checked["problem"]["account"], SERVICE_ACCOUNT);
    assert_eq!(
        checked["problem"]["fix_url"],
        "https://play.google.com/console/developers/users-and-permissions"
    );
    let message = checked["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("403") && message.contains("Users and permissions"),
        "{checked}"
    );
    assert_google_play_untouched(&google);

    // Invited in Play Console, the same key passes.
    google.play.grant(SERVICE_ACCOUNT, PACKAGE);
    let checked = check(&owner, &app).await;
    assert_eq!(checked["ok"], true, "{checked}");
    let stores = owner.stores(&app).await;
    assert!(
        stores["google_play"]["status"].get("problem").is_none(),
        "the old problem is gone: {stores}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_may_only_view_the_app_does_not_pass_as_one_that_can_publish() {
    let google = Google::start().await;
    google.play.add_app(PACKAGE);
    google.play.grant_view_only(SERVICE_ACCOUNT, PACKAGE);
    let (_oore, owner, app) = a_connected_app(&google).await;

    let checked = check(&owner, &app).await;

    assert_failed(&owner, &app, &checked, "no_access").await;
    assert_google_play_untouched(&google);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_package_google_play_does_not_have_is_named_as_the_problem() {
    let google = Google::start().await;
    let (_oore, owner, app) = a_connected_app(&google).await;

    let checked = check(&owner, &app).await;

    let reason = assert_failed(&owner, &app, &checked, "app_not_found").await;
    assert_eq!(reason, "Google Play has no app with this package name");
    // The key itself is good, and the person can see which account asked.
    assert_eq!(checked["service_account_email"], SERVICE_ACCOUNT);
    let message = checked["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("404") && message.contains(PACKAGE),
        "{checked}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_deleted_at_google_is_reported_as_a_key_google_does_not_accept() {
    let google = Google::start().await;
    google.play.add_app(PACKAGE);
    google.play.grant(SERVICE_ACCOUNT, PACKAGE);
    let (_oore, owner, app) = a_connected_app(&google).await;
    assert_eq!(check(&owner, &app).await["ok"], true);
    // Someone deletes the key under the service account in Google Cloud.
    google.accounts.delete_key(SERVICE_ACCOUNT);
    google.served.shared.requests.clear();

    let checked = check(&owner, &app).await;

    let reason = assert_failed(&owner, &app, &checked, "key_invalid").await;
    assert_eq!(reason, "Google did not accept this account's key");
    assert_eq!(checked["problem"]["account"], SERVICE_ACCOUNT);
    assert!(
        checked["message"]
            .as_str()
            .unwrap_or_default()
            .starts_with("Google rejected the service account (400 Bad Request)"),
        "{checked}"
    );
    // Oore stopped at the refused sign-in and never asked Play about the app.
    assert_eq!(google.served.shared.requests.count("POST", EDITS_PATH), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disabled_service_account_is_reported_as_a_key_google_does_not_accept() {
    let google = Google::start().await;
    google.play.add_app(PACKAGE);
    google.play.grant(SERVICE_ACCOUNT, PACKAGE);
    let (_oore, owner, app) = a_connected_app(&google).await;
    google.accounts.disable(SERVICE_ACCOUNT);

    let checked = check(&owner, &app).await;

    let reason = assert_failed(&owner, &app, &checked, "key_invalid").await;
    assert_eq!(reason, "Google did not accept this account's key");
    assert_eq!(google.served.shared.requests.count("POST", EDITS_PATH), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_that_is_not_a_service_account_key_fails_before_google_is_asked() {
    let google = Google::start().await;
    let (_oore, owner, app) = a_connected_app(&google).await;
    owner
        .create_app_secret(&app, "NOT_A_KEY", "pasted the wrong thing")
        .await;

    let checked = owner
        .post(
            &format!("/v1/projects/{}/stores/google-play/test", app.id),
            json!({ "service_account_secret": "NOT_A_KEY", "package_name": PACKAGE }),
        )
        .await;

    assert_eq!(checked["ok"], false, "{checked}");
    assert_eq!(checked["problem"]["code"], "key_invalid", "{checked}");
    assert_eq!(
        checked["problem"]["message"],
        "This is not a Google service account key"
    );
    assert!(google.served.shared.requests.all().is_empty());
    // The saved connection was not the one tested, so it shows no check.
    let stores = owner.stores(&app).await;
    assert!(
        stores["google_play"].get("last_check").is_none(),
        "{stores}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_opens_no_edit_while_a_build_is_uploading_the_app() {
    // Long enough for the check to happen while Google holds the upload.
    const UPLOAD_TAKES: Duration = Duration::from_secs(8);
    let google = Google::start().await;
    google_knows_the_app(&google);
    let setup = oore_with_a_release_pipeline(&google, "track: internal").await;
    let owner = &setup.owner;
    // Google is slow to take the bundle, so the runner's edit stays open.
    google.served.shared.faults.plant(
        Fault::on("POST", BUNDLE_UPLOAD_PATH)
            .delay(UPLOAD_TAKES)
            .once(),
    );
    let queued = owner.start_build(&setup.app, &setup.pipeline).await;
    wait_for("the daemon to know the upload step began", || async {
        let log = owner.build_log(&queued.id).await;
        log.iter()
            .any(|line| line.contains("[oore-step]") && line.contains("publish-play"))
            .then_some(())
    })
    .await;
    // The runner opens an edit to read the version codes before this one.
    wait_for("Google to hold the upload", || async {
        google.served.shared.faults.used_up().then_some(())
    })
    .await;
    let runners_edit = google.play.open_edits(PACKAGE).pop().unwrap();
    let edits_opened = google.served.shared.requests.count("POST", EDITS_PATH);

    // Someone presses "Test" on the connection in the middle of the upload.
    let checked = check(owner, &setup.app).await;

    assert_eq!(
        owner.build(&queued.id).await.status,
        "running",
        "the upload ended before the check: this machine was too slow for the {UPLOAD_TAKES:?} the test holds it open"
    );
    // A new edit of the same account would have invalidated the runner's:
    // https://developers.google.com/android-publisher/edits
    assert_eq!(
        google.served.shared.requests.count("POST", EDITS_PATH),
        edits_opened,
        "the check opened no edit"
    );
    assert_eq!(google.play.open_edits(PACKAGE), [runners_edit]);
    assert_eq!(checked["ok"], false, "{checked}");
    assert_eq!(checked["service_account_email"], SERVICE_ACCOUNT);
    assert_eq!(checked["problem"]["code"], "unavailable", "{checked}");
    let message = checked["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("Google accepted the key")
            && message.contains("a build is uploading this app"),
        "{checked}"
    );

    // The upload goes through, and then the check does too.
    let build = owner.wait_for_build_to_succeed(&queued.id).await;
    assert_eq!(owner.releases_of_build(&build.id).await.len(), 1);
    assert_eq!(google.play.committed_edits(PACKAGE).len(), 1);
    let checked = check(owner, &setup.app).await;
    assert_eq!(checked["ok"], true, "{checked}");
    assert!(google.play.open_edits(PACKAGE).is_empty());
}
