//! Adding an App Store Connect key, connecting the app, and what the owner
//! is told when the key or the app is not right.

use std::time::Duration;

use oore_fakes::Fault;
use oore_fakes::apple::{ApiKey, Role};
use serde_json::json;

use crate::asc::AppStoreApi;
use crate::harness::wait_for;
use crate::stage::{BUNDLE_ID, KEY_ID, Stage};

const KEYS_PAGE: &str = "https://appstoreconnect.apple.com/access/integrations/api";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_good_key_reaches_the_app_and_the_owner_is_told_so() {
    let stage = Stage::start("{ app_store: {} }").await;

    let stores = stage.owner.stores(&stage.app).await;
    assert_eq!(stores["app_store"]["bundle_id"], BUNDLE_ID);
    assert_eq!(stores["app_store"]["key"]["key_id"], KEY_ID);
    assert_eq!(stores["app_store"]["key"]["issuer_id"], stage.key.issuer_id);
    assert!(
        !stores.to_string().contains("PRIVATE KEY"),
        "the private key never comes back"
    );

    let tested = stage
        .owner
        .test_app_store(&stage.app, &stage.stored_key, BUNDLE_ID)
        .await;
    assert_eq!(tested["ok"], true, "{tested}");
    assert_eq!(
        tested["message"],
        format!("Key {KEY_ID} can reach {BUNDLE_ID} in App Store Connect.")
    );
    // Apple was asked for exactly this app, with a token of this key.
    let asked = stage
        .apple
        .served
        .shared
        .requests
        .matching("GET", "/v1/apps");
    assert!(!asked.is_empty());
    assert!(asked.iter().all(|request| request.status == 200));
}

/// Storing a key asks Apple nothing, so a key Apple will never accept is
/// stored without a word. The connection test is what finds it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_with_the_wrong_issuer_is_stored_and_only_the_connection_test_finds_it_out() {
    let stage = Stage::start("{ app_store: {} }").await;
    let wrong = ApiKey {
        issuer_id: "00000000-0000-4000-8000-000000000000".into(),
        ..stage.key.clone()
    };
    stage.apple.served.shared.requests.clear();
    let stored = stage.owner.add_app_store_key("Wrong issuer", &wrong).await;
    assert_eq!(
        stage.apple.served.shared.requests.all().len(),
        0,
        "adding a key does not try it"
    );

    let tested = stage
        .owner
        .test_app_store(&stage.app, &stored, BUNDLE_ID)
        .await;
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["problem"]["code"], "key_invalid");
    assert_eq!(
        tested["problem"]["message"],
        "Apple did not accept this key"
    );
    assert_eq!(tested["problem"]["account"], KEY_ID);
    assert_eq!(tested["problem"]["fix_url"], KEYS_PAGE);
    assert!(
        tested["problem"]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("401") && detail.contains("NOT_AUTHORIZED")),
        "Apple's own words are kept: {tested}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_key_is_reported_as_not_accepted_on_the_test_and_on_the_app() {
    let stage = Stage::start("{ app_store: {} }").await;
    stage.apple.add_live_version(&stage.apple_app, "1.0.0", "1");
    stage.apple.revoke_key(KEY_ID);

    let tested = stage
        .owner
        .test_app_store(&stage.app, &stage.stored_key, BUNDLE_ID)
        .await;
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["problem"]["code"], "key_invalid");
    assert_eq!(tested["problem"]["fix_url"], KEYS_PAGE);

    // The app's page shows the same, from the test and from the next read.
    // A read of the app's numbers that started with the connection may
    // still be going, and the page shows no problem until it ends.
    let mut stores = stage.owner.stores(&stage.app).await;
    for _ in 0..100 {
        if stores["app_store"]["status"]["problem"]["code"] == "key_invalid" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        stores = stage.owner.stores(&stage.app).await;
    }
    assert_eq!(stores["app_store"]["last_check"]["ok"], false);
    assert_eq!(
        stores["app_store"]["status"]["problem"]["code"], "key_invalid",
        "{stores:#}"
    );

    let synced = stage.owner.sync_stores(&stage.app).await;
    assert_eq!(synced["adopted"], 0);
    assert!(
        synced["errors"][0]
            .as_str()
            .is_some_and(|error| error.contains(BUNDLE_ID) && error.contains("401")),
        "{synced}"
    );
    assert!(stage.owner.releases(&stage.app).await.is_empty());
    // The read of the app's numbers says the same. "Refresh" starts it now;
    // left alone it would wait for the store monitor's next pass.
    stage
        .owner
        .post(
            "/v1/store-vitals/refresh",
            json!({ "project_id": stage.app.id }),
        )
        .await;
    let status = wait_for("the read of the store to end", || async {
        let stores = stage.owner.stores(&stage.app).await;
        let status = stores["app_store"]["status"].clone();
        (status["reading"] == false).then_some(status)
    })
    .await;
    assert_eq!(status["problem"]["code"], "key_invalid", "{status}");
}

/// A Developer key can upload and use TestFlight but cannot submit for
/// review. The connection test only looks the app up, so it passes; see
/// `a_developer_key_is_refused_when_the_version_is_made` for where it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_developer_key_passes_the_connection_test() {
    let stage = Stage::start_with_role("{ app_store: {} }", Role::Developer).await;
    let tested = stage
        .owner
        .test_app_store(&stage.app, &stage.stored_key, BUNDLE_ID)
        .await;
    assert_eq!(tested["ok"], true, "{tested}");
    assert!(tested["problem"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_with_no_access_to_apps_is_told_so() {
    let stage = Stage::start_with_role("{ app_store: {} }", Role::Sales).await;
    let tested = stage
        .owner
        .test_app_store(&stage.app, &stage.stored_key, BUNDLE_ID)
        .await;
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["problem"]["code"], "no_access");
    assert_eq!(
        tested["problem"]["message"],
        "This key has no access to the app in App Store Connect"
    );
    assert_eq!(tested["problem"]["fix_url"], KEYS_PAGE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_id_apple_does_not_have_is_named() {
    let stage = Stage::start("{ app_store: {} }").await;
    let tested = stage
        .owner
        .test_app_store(&stage.app, &stage.stored_key, "build.oore.unknown")
        .await;
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["problem"]["code"], "app_not_found");
    assert_eq!(
        tested["message"],
        format!(
            "App Store Connect has no app with the bundle ID build.oore.unknown for key {KEY_ID}. \
             Create the app record or check the bundle ID."
        )
    );
}

/// Oore signs a new token for every request, so a long release never
/// outlives one. What does break it is a clock that is far off Apple's:
/// Apple answers 401 and Oore can only say the key was not accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokens_are_fresh_for_every_request_and_a_clock_far_off_reads_as_a_bad_key() {
    let stage = Stage::start("{ app_store: {} }").await;
    let test = || {
        stage
            .owner
            .test_app_store(&stage.app, &stage.stored_key, BUNDLE_ID)
    };
    assert_eq!(test().await["ok"], true);
    let tokens: Vec<_> = stage
        .apple
        .served
        .shared
        .requests
        .matching("GET", "/v1/apps")
        .into_iter()
        .filter_map(|request| request.authorization)
        .collect();
    assert!(!tokens.is_empty());

    // Apple's clock 14 minutes ahead of Oore's: inside a token's life.
    stage
        .apple
        .served
        .shared
        .clock
        .advance(Duration::from_secs(14 * 60));
    assert_eq!(test().await["ok"], true);

    // 21 minutes ahead: every token Oore signs is already over for Apple.
    stage
        .apple
        .served
        .shared
        .clock
        .advance(Duration::from_secs(7 * 60));
    let tested = test().await;
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["problem"]["code"], "key_invalid");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limit_or_an_outage_is_not_blamed_on_the_key() {
    let stage = Stage::start("{ app_store: {} }").await;
    stage.apple.set_hourly_limit(0);
    let tested = stage
        .owner
        .test_app_store(&stage.app, &stage.stored_key, BUNDLE_ID)
        .await;
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["problem"]["code"], "unavailable");
    assert_eq!(
        tested["problem"]["message"],
        "App Store Connect did not answer. Oore tries again soon"
    );
    assert!(
        tested["problem"]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("429")),
        "{tested}"
    );

    stage.apple.set_hourly_limit(3600);
    stage
        .apple
        .served
        .shared
        .faults
        .plant(Fault::on("GET", "/v1/apps").reply(503, "{}").once());
    let tested = stage
        .owner
        .test_app_store(&stage.app, &stage.stored_key, BUNDLE_ID)
        .await;
    assert_eq!(tested["problem"]["code"], "unavailable");

    // And once Apple answers again, slowly, the test passes.
    stage.apple.served.shared.faults.plant(
        Fault::on("GET", "/v1/apps")
            .delay(Duration::from_millis(300))
            .once(),
    );
    let tested = stage
        .owner
        .test_app_store(&stage.app, &stage.stored_key, BUNDLE_ID)
        .await;
    assert_eq!(tested["ok"], true, "{tested}");
}
