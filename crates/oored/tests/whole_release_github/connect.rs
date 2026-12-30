//! Connecting GitHub: the manifest flow, installations and repositories, and
//! an app made from a repository.

use std::time::Duration;

use oore_fakes::github::{Commit, GitHub, Repos, Webhook};
use reqwest::StatusCode;
use serde_json::json;

use crate::harness::wait_for;
use crate::source::Mirror;
use crate::world::{self, APP_OWNER, Demo, GitHubSources, PUBLIC_URL, REPO};

/// The names of `listed`, each the string at `key`.
fn names(listed: &[serde_json::Value], key: &str) -> Vec<String> {
    let mut names: Vec<String> = listed
        .iter()
        .filter_map(|item| item[key].as_str().map(str::to_string))
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_manifest_flow_registers_an_app_that_can_report_checks_and_hear_pushes() {
    let github = GitHub::start().await;
    let (oore, owner) = world::start(&github, &[]).await;

    let connected = world::register_app(&oore, &owner, &github).await;

    // What Oore asked GitHub for.
    let manifest = &connected.manifest;
    assert_eq!(
        manifest["hook_attributes"]["url"],
        format!("{PUBLIC_URL}/v1/webhooks/github")
    );
    assert_eq!(manifest["public"], false);
    let permissions = &manifest["default_permissions"];
    assert_eq!(permissions["checks"], "write", "{manifest}");
    assert_eq!(permissions["contents"], "read", "{manifest}");
    assert_eq!(permissions["pull_requests"], "write", "{manifest}");
    for event in ["push", "pull_request"] {
        assert!(
            manifest["default_events"]
                .as_array()
                .is_some_and(|events| events.iter().any(|listed| listed == event)),
            "{manifest}"
        );
    }
    // What GitHub registered, and where Oore sent the browser next.
    assert!(connected.app.webhook_secret.is_some());
    assert_eq!(
        connected.install_page,
        format!(
            "https://github.com/apps/{}/installations/new",
            connected.app.slug
        )
    );
    assert_eq!(
        github
            .served
            .shared
            .requests
            .count("POST", "/app-manifests/*/conversions"),
        1
    );
    // What Oore shows. The app's key and secrets are not part of it.
    let listed = owner.get("/v1/integrations").await;
    let integration = &listed["integrations"][0];
    assert_eq!(integration["provider"], "github");
    assert_eq!(integration["status"], "active");
    assert_eq!(integration["app_id"], connected.app.id.to_string());
    assert_eq!(integration["display_name"], "oore-ci (acme)");
    let shown = listed.to_string();
    assert!(!shown.contains("PRIVATE KEY"), "{shown}");
    assert!(
        !shown.contains(connected.app.webhook_secret.as_deref().unwrap()),
        "{shown}"
    );
    assert!(!shown.contains(&connected.app.client_secret), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installing_the_app_brings_its_accounts_and_repositories_into_oore() {
    let github = GitHub::start().await;
    github.create_repo("acme/app", true);
    github.create_repo("acme/website", false);
    github.set_default_branch("acme/website", "trunk");
    github.user("mona");
    github.create_repo("mona/notes", true);
    github.create_repo("mona/diary", true);
    github.user("mona");
    let (oore, owner) = world::start(&github, &[]).await;
    let connected = world::register_app(&oore, &owner, &github).await;

    connected
        .install(&oore, &github, APP_OWNER, Repos::All)
        .await;
    let integration = &connected.integration_id;
    let installations = owner.installations(integration).await;
    assert_eq!(names(&installations, "account_name"), ["acme"]);
    assert_eq!(installations[0]["account_type"], "Organization");

    // A second account installs the app on one of its repositories. Its
    // browser has no cookie of this Oore, so Oore learns of it on a sync.
    let on_mona = github.install(
        connected.app.id,
        "mona",
        Repos::Selected(vec!["mona/notes".to_string()]),
    );
    let (status, synced) = owner.sync(integration).await;
    assert_eq!(status, StatusCode::OK, "{synced}");

    let installations = owner.installations(integration).await;
    assert_eq!(names(&installations, "account_name"), ["acme", "mona"]);
    let mona = installations
        .iter()
        .find(|installation| installation["account_name"] == "mona")
        .unwrap();
    assert_eq!(mona["account_type"], "User");
    assert_eq!(mona["external_id"], on_mona.id.to_string());
    let repositories = owner.repositories(integration).await;
    assert_eq!(
        names(&repositories, "full_name"),
        ["acme/app", "acme/website", "mona/notes"]
    );
    let website = repositories
        .iter()
        .find(|repository| repository["full_name"] == "acme/website")
        .unwrap();
    assert_eq!(website["default_branch"], "trunk");
    assert_eq!(website["is_private"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_made_from_a_repository_gets_its_pipeline_from_the_file_on_github() {
    let github = GitHub::start().await;
    let mirror = Mirror::new();
    let on = "push: { branches: [main] }\ntag: v*";

    let demo = Demo::start(&github, &mirror, on).await;

    let pipelines = demo.owner.pipelines(&demo.app).await;
    assert_eq!(pipelines.len(), 1, "{pipelines:?}");
    assert_eq!(pipelines[0]["config_path"], ".oore.yaml");
    let files = demo
        .owner
        .get(&format!(
            "/v1/projects/{}/repository-config-files",
            demo.app.id
        ))
        .await;
    assert_eq!(files["branch"], "main", "{files}");
    assert_eq!(files["files"][0]["path"], ".oore.yaml", "{files}");
    let workflows = demo
        .owner
        .get(&format!(
            "/v1/projects/{}/repository-workflows",
            demo.app.id
        ))
        .await;
    assert_eq!(workflows["provider"], "github", "{workflows}");
    let workflow = &workflows["workflows"][0];
    assert_eq!(workflow["path"], ".oore.yaml", "{workflows}");
    assert_eq!(workflow["valid"], true, "{workflows}");
    assert_eq!(workflow["execution"]["platforms"], json!(["android"]));
    // Oore read the file through the API, as the installation.
    let head = github.head(REPO, "main").unwrap();
    let requests = &github.served.shared.requests;
    assert!(requests.count("GET", &format!("/repos/{REPO}/git/trees/*")) >= 1);
    let read = requests.matching("GET", &format!("/repos/{REPO}/contents/.oore.yaml"));
    assert!(
        read.iter().any(|asked| asked.query.contains(&head)),
        "{read:?}"
    );

    // A change to the file on GitHub reaches Oore with the push.
    let broken = demo
        .push(
            "main",
            "break the file",
            &[(".oore.yaml", b"version: 2\ntargets: 7\n")],
        )
        .await;
    wait_for("Oore to show the broken file", || async {
        let files = demo
            .owner
            .get(&format!(
                "/v1/projects/{}/repository-config-files",
                demo.app.id
            ))
            .await;
        (files["commit_sha"] == broken.sha.as_str() && files["files"][0]["valid"] == false)
            .then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_github_no_longer_takes_connects_nothing() {
    let github = GitHub::start().await;
    let (oore, owner) = world::start(&github, &[]).await;

    // The code is good for an hour, and the person took longer.
    let (status, page) =
        world::register_app_after(&oore, &owner, &github, Duration::from_secs(2 * 60 * 60)).await;

    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Setup failed"), "{page}");
    let listed = owner.get("/v1/integrations").await;
    assert_eq!(listed["total"], 0, "{listed}");
    assert!(github.app("oore-ci").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_link_github_sends_the_browser_back_with_works_once() {
    let github = GitHub::start().await;
    let (oore, owner) = world::start(&github, &[]).await;
    let connected = world::register_app(&oore, &owner, &github).await;

    // The same link again, as from the browser's history.
    let (status, page) = world::open(&connected.callback_url).await;

    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Invalid or expired link"), "{page}");
    assert_eq!(owner.get("/v1/integrations").await["total"], 1);
    assert_eq!(
        github
            .served
            .shared
            .requests
            .count("POST", "/app-manifests/*/conversions"),
        1,
        "Oore did not ask GitHub for the app again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manifest_code_can_be_traded_through_the_api_as_the_cli_does() {
    let github = GitHub::start().await;
    let (_oore, owner) = world::start(&github, &[]).await;
    let manifest = json!({
        "name": "oore-ci",
        "url": "https://oore.build",
        "public": false,
        "default_permissions": { "contents": "read", "checks": "write" },
    });
    github.prepare_manifest_code("code-from-the-cli", manifest, APP_OWNER);

    let completed = owner
        .post(
            "/v1/integrations/github/complete",
            json!({ "code": "code-from-the-cli" }),
        )
        .await;

    let integration = &completed["integration"];
    let app = github.app("oore-ci").expect("GitHub registered the app");
    assert_eq!(integration["app_id"], app.id.to_string(), "{completed}");
    assert_eq!(integration["status"], "active");
    // GitHub takes a code once.
    let (status, refused) = owner
        .send(
            reqwest::Method::POST,
            "/v1/integrations/github/complete",
            Some(&json!({ "code": "code-from-the-cli" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    assert_eq!(owner.get("/v1/integrations").await["total"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enterprise_installation_does_not_stop_the_others_from_syncing() {
    let github = GitHub::start().await;
    github.create_repo("acme/app", true);
    github.enterprise("globex");
    let (oore, owner) = world::start(&github, &[]).await;
    let connected = world::register_app(&oore, &owner, &github).await;
    // An enterprise installation has an account with a slug and no login.
    let on_enterprise = github.install(connected.app.id, "globex", Repos::All);
    connected
        .install(&oore, &github, APP_OWNER, Repos::All)
        .await;

    let (status, synced) = owner.sync(&connected.integration_id).await;

    assert_eq!(status, StatusCode::OK, "{synced}");
    let installations = owner.installations(&connected.integration_id).await;
    assert_eq!(names(&installations, "account_name"), ["acme", "globex"]);
    let enterprise = installations
        .iter()
        .find(|installation| installation["account_name"] == "globex")
        .unwrap();
    assert_eq!(enterprise["external_id"], on_enterprise.id.to_string());
    assert_eq!(enterprise["account_type"], "Enterprise");
    let repositories = owner.repositories(&connected.integration_id).await;
    assert_eq!(names(&repositories, "full_name"), ["acme/app"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sync_follows_what_changed_on_github() {
    let github = GitHub::start().await;
    github.create_repo("acme/app", true);
    github.create_repo("acme/website", true);
    github.push(
        "acme/app",
        "main",
        Commit::new("first commit").write("README.md", "hi"),
    );
    let (oore, owner) = world::start(&github, &[]).await;
    let (connected, installed) = world::connect(&oore, &owner, &github).await;
    let integration = &connected.integration_id;
    let repository_id = owner.repository_id(integration, "acme/app").await.unwrap();
    let app = owner
        .create_app_from_repository("Demo", &repository_id)
        .await;

    // The account's owner takes one repository away from the app.
    github.remove_repos(installed.id, &["acme/website"]);
    let (status, _) = owner.sync(integration).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        names(&owner.repositories(integration).await, "full_name"),
        ["acme/app"]
    );

    // A suspended installation keeps what Oore knew of it.
    github.suspend(installed.id);
    let (status, synced) = owner.sync(integration).await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    assert_eq!(owner.installations(integration).await.len(), 1);
    assert_eq!(
        names(&owner.repositories(integration).await, "full_name"),
        ["acme/app"]
    );

    // The app's own repository is taken away: the app made from it has no
    // source any more, and the installation is still there.
    github.unsuspend(installed.id);
    github.remove_repos(installed.id, &["acme/app"]);
    let (status, synced) = owner.sync(integration).await;
    assert_eq!(status, StatusCode::OK, "{synced}");
    assert!(owner.repositories(integration).await.is_empty());
    assert_eq!(owner.installations(integration).await.len(), 1);
    let project = owner.app(&app).await;
    assert!(project["repository_id"].is_null(), "{project}");
}

/// GitHub tells an app when it is installed, suspended or removed, and when
/// its repositories change
/// (<https://docs.github.com/en/webhooks/webhook-events-and-payloads#installation>,
/// `#installation_repositories`). Oore then reads from GitHub what is true,
/// as "Sync" does, and nobody has to press it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhooks_about_the_installation_are_followed_without_a_sync() {
    let github = GitHub::start().await;
    github.create_repo("acme/app", true);
    github.create_repo("acme/website", true);
    github.push(
        "acme/app",
        "main",
        Commit::new("first commit").write("README.md", "hi"),
    );
    github.user("mona");
    github.create_repo("mona/notes", true);
    let (oore, owner) = world::start(&github, &[]).await;
    let (connected, installed) = world::connect(&oore, &owner, &github).await;
    let integration = &connected.integration_id;
    let repository_id = owner.repository_id(integration, "acme/app").await.unwrap();
    let app = owner
        .create_app_from_repository("Demo", &repository_id)
        .await;
    let hook = format!("{}/v1/webhooks/github", oore.url);
    let deliver = async |webhooks: Vec<Webhook>| {
        for webhook in &webhooks {
            let answer = github.deliver(&hook, webhook).await.unwrap();
            assert_eq!(
                answer.status(),
                StatusCode::OK,
                "a {} webhook",
                webhook.event
            );
        }
    };
    let repositories = async || names(&owner.repositories(integration).await, "full_name");
    let accounts = async || names(&owner.installations(integration).await, "account_name");
    let syncs = || {
        github
            .served
            .shared
            .requests
            .count("GET", "/app/installations")
    };

    // One repository is taken away from the app.
    deliver(github.remove_repos(installed.id, &["acme/website"])).await;
    wait_for("Oore to stop listing the repository", || async {
        (repositories().await == ["acme/app"]).then_some(())
    })
    .await;

    // A suspended installation keeps what Oore knew of it.
    let before = syncs();
    deliver(github.suspend(installed.id)).await;
    wait_for("Oore to ask GitHub after the suspension", || async {
        (syncs() > before).then_some(())
    })
    .await;
    assert_eq!(accounts().await, ["acme"]);
    assert_eq!(repositories().await, ["acme/app"]);
    deliver(github.unsuspend(installed.id)).await;

    // An account this Oore has not heard of installs the app.
    let on_mona = github.install(connected.app.id, "mona", Repos::All);
    deliver(on_mona.webhooks).await;
    wait_for("Oore to list the new installation", || async {
        (accounts().await == ["acme", "mona"]).then_some(())
    })
    .await;
    wait_for("Oore to list the new installation's repository", || async {
        (repositories().await == ["acme/app", "mona/notes"]).then_some(())
    })
    .await;

    // The first account uninstalls the app: its installation and its
    // repositories go, and the app made from one has no source any more.
    deliver(github.uninstall(installed.id)).await;
    wait_for("Oore to forget the installation", || async {
        (accounts().await == ["mona"]).then_some(())
    })
    .await;
    assert_eq!(repositories().await, ["mona/notes"]);
    let project = owner.app(&app).await;
    assert!(project["repository_id"].is_null(), "{project}");
}

/// Only GitHub's signature starts that sync, and the payload is not what
/// Oore believes: a signed event about an installation that is not there
/// changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installation_webhook_is_believed_only_as_far_as_github_confirms_it() {
    let github = GitHub::start().await;
    github.create_repo("acme/app", true);
    let (oore, owner) = world::start(&github, &[]).await;
    let (connected, installed) = world::connect(&oore, &owner, &github).await;
    let integration = &connected.integration_id;
    let hook = format!("{}/v1/webhooks/github", oore.url);
    let syncs = || {
        github
            .served
            .shared
            .requests
            .count("GET", "/app/installations")
    };
    let before = syncs();

    // Signed with another secret: refused, and GitHub is not asked.
    let payload = json!({
        "action": "deleted",
        "installation": { "id": installed.id, "app_id": connected.app.id },
    });
    let forged = github.webhook("installation", payload.clone(), "not-the-secret");
    let answer = forged.send(&hook).await.unwrap();
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);

    // Signed by the app, and not true: the installation is still there on
    // GitHub, and so it is in Oore.
    let secret = connected.app.webhook_secret.clone().unwrap_or_default();
    let untrue = github.webhook("installation", payload, &secret);
    let answer = untrue.send(&hook).await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    wait_for("Oore to ask GitHub", || async {
        (syncs() > before).then_some(())
    })
    .await;
    assert_eq!(syncs(), before + 1, "the refused webhook asked nothing");
    assert_eq!(owner.installations(integration).await.len(), 1);
    let repositories = owner.repositories(integration).await;
    assert_eq!(names(&repositories, "full_name"), ["acme/app"]);
}
