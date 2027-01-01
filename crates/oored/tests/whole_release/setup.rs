//! A fresh Oore becomes usable: set up, signed in, with a runner.

use crate::fixtures::Repo;
use crate::harness::Oore;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_daemon_is_set_up_with_a_token_and_its_owner_creates_an_app() {
    let oore = Oore::start_from_nothing().await;
    let before = oore.api().setup_status().await;
    assert_eq!(before["state"], "bootstrap_pending");
    assert_eq!(before["is_configured"], false);

    let owner = oore.set_up_with_token("owner@example.test").await;

    let after = oore.api().setup_status().await;
    assert_eq!(after["state"], "ready");
    assert_eq!(after["is_configured"], true);
    let me = owner.me().await;
    assert_eq!(me["user"]["email"], "owner@example.test");
    assert_eq!(me["user"]["role"], "owner");

    let repo = Repo::create(oore.new_dir("repo"), &[("README.md", b"an app\n")]);
    let app = owner.create_app("Demo", &repo.path).await;
    let stored = owner.app(&app).await;
    assert_eq!(stored["name"], "Demo");
    assert_eq!(stored["default_branch"], "main");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_local_sign_in_finishes_setup_and_nobody_else_gets_in() {
    let oore = Oore::start_from_nothing().await;

    let owner = oore.sign_in_owner().await;

    assert_eq!(oore.api().setup_status().await["state"], "ready");
    assert_eq!(owner.me().await["user"]["role"], "owner");
    let (status, _) = oore
        .api()
        .send(reqwest::Method::GET, "/v1/projects", None)
        .await;
    assert_eq!(status, 401, "the API answers nobody without a sign-in");
    // An API token stands in for the session in later calls.
    let token = owner
        .create_api_token("whole release", &["read", "build"])
        .await;
    assert_eq!(token.me().await["user"]["role"], "owner");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_joins_and_shows_as_online() {
    let oore = Oore::start().await;
    let owner = oore.sign_in_owner().await;

    let runner = oore.start_runner(&owner, "builder-1").await;

    let listed = owner
        .runner(&runner.id)
        .await
        .expect("the runner is listed");
    assert_eq!(listed["name"], runner.name.as_str());
    assert_eq!(listed["status"], "online");
    assert_eq!(listed["capabilities"]["os"], std::env::consts::OS);
}
