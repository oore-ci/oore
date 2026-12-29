//! Connecting a self-managed GitLab with an access token: what Oore lists,
//! what it reads from a project, and what it tells the user about a token
//! that will not do.

use oore_fakes::Fault;
use oore_fakes::gitlab::{Commit, GitLab, Namespace, Role};
use reqwest::Method;
use serde_json::{Value, json};

use crate::harness::wait_for;
use crate::lab::{GitLabCalls, Linked, pipeline_file, start_oore};

/// A 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_connects_gitlab_and_every_project_of_the_user_is_listed() {
    let gitlab = GitLab::start().await;
    let (_oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    // More projects than one page of GitLab's API holds (100), some of them
    // deep in groups, one she owns and one she may not see.
    let acme = gitlab.group(None, "acme");
    let mobile = gitlab.group(Some(acme), "mobile");
    let ios = gitlab.group(Some(mobile), "ios");
    gitlab.add_group_member(acme, ada, Role::Developer);
    for number in 0..104 {
        gitlab.project(Namespace::Group(mobile), &format!("app-{number:03}"));
    }
    let deep = gitlab.project(Namespace::Group(ios), "wallet");
    gitlab.push(deep, "develop", Commit::new("Start").put("README.md", "hi"));
    gitlab.set_default_branch(deep, "develop");
    gitlab.project(Namespace::User(ada), "notes");
    let bob = gitlab.user("bob");
    gitlab.project(Namespace::User(bob), "private-to-bob");
    let token = gitlab.personal_token(ada, &["read_api", "read_repository"], None);

    let (status, answer) = owner.try_connect_token(gitlab.url(), &token).await;

    assert_eq!(status, 200, "{answer}");
    let source = crate::lab::Source {
        id: answer["integration"]["id"].as_str().unwrap().to_string(),
    };
    assert_eq!(answer["integration"]["status"], "active");
    assert_eq!(answer["integration"]["auth_mode"], "personal_token");
    assert_eq!(answer["integration"]["host_url"], gitlab.url());
    assert_eq!(
        answer["integration"]["display_name"],
        format!("Ada ({})", gitlab.url())
    );
    let repositories = owner.repositories(&source).await;
    assert_eq!(repositories.len(), 106, "104 + wallet + notes");
    let wallet = owner.repository(&source, "acme/mobile/ios/wallet").await;
    assert_eq!(wallet["external_id"], deep.to_string());
    assert_eq!(wallet["default_branch"], "develop");
    assert_eq!(wallet["is_private"], true);
    owner.repository(&source, "ada/notes").await;
    assert!(
        !repositories
            .iter()
            .any(|repository| repository["full_name"] == "bob/private-to-bob")
    );
    // Oore asked GitLab for both pages, with the token in GitLab's header.
    let asked = gitlab
        .served
        .shared
        .requests
        .matching("GET", "/api/v4/projects");
    let pages: Vec<&str> = asked.iter().map(|asked| asked.query.as_str()).collect();
    assert_eq!(pages.len(), 2, "{pages:?}");
    assert!(pages[0].ends_with("page=1") && pages[1].ends_with("page=2"));
    // The saved token is healthy, and Oore says until when.
    let (status, health) = owner
        .send(
            Method::POST,
            &format!("/v1/integrations/{}/gitlab-token/check", source.id),
            Some(&json!({})),
        )
        .await;
    assert_eq!(status, 200, "{health}");
    assert_eq!(health["status"], "valid");
    assert_eq!(health["expires_at"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_gitlab_does_not_take_is_refused_and_nothing_is_saved() {
    let gitlab = GitLab::start().await;
    let (_oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    let expired = gitlab.personal_token(ada, &["api"], Some("2020-01-31"));
    let revoked = gitlab.personal_token(ada, &["api"], None);
    gitlab.revoke(&revoked);

    for token in [expired.as_str(), revoked.as_str(), "never-issued"] {
        let (status, answer) = owner.try_connect_token(gitlab.url(), token).await;
        assert_eq!(status, 400, "{answer}");
        assert_eq!(answer["code"], "gitlab_auth_failed", "{answer}");
        assert_eq!(
            answer["error"],
            "GitLab authentication failed (401 Unauthorized). Check your access token."
        );
    }
    // A host that is not GitLab's address, and one that is not there.
    let (status, answer) = owner
        .try_connect_token("http://localhost:9", "any-token")
        .await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(answer["code"], "invalid_input");
    let (status, answer) = owner
        .try_connect_token("http://127.0.0.1:9", "any-token")
        .await;
    assert_eq!(status, 502, "{answer}");
    assert_eq!(answer["code"], "gitlab_api_error");

    let listed = owner.get("/v1/integrations").await;
    assert_eq!(listed["integrations"], json!([]), "{listed}");
}

/// `read_user` reads `/user` and nothing of a project
/// (<https://docs.gitlab.com/user/profile/personal_access_tokens/#personal-access-token-scopes>).
/// Connecting asks for what replacing a token asks for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_that_cannot_read_projects_is_refused_when_connecting() {
    let gitlab = GitLab::start().await;
    let (_oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    gitlab.project(Namespace::User(ada), "app");

    for scopes in [&["read_user"][..], &["read_api"], &["read_repository"]] {
        let token = gitlab.personal_token(ada, scopes, None);
        let (status, answer) = owner.try_connect_token(gitlab.url(), &token).await;
        assert_eq!(status, 400, "{scopes:?}: {answer}");
        assert_eq!(answer["code"], "gitlab_scope_missing", "{answer}");
        assert_eq!(
            answer["error"],
            "The token needs read_api and read_repository access"
        );
    }

    let listed = owner.get("/v1/integrations").await;
    assert_eq!(listed["integrations"], json!([]), "{listed}");
}

/// A GitLab that cannot describe a token (`GET /personal_access_tokens/self`
/// came with 15.5) still connects, as it did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gitlab_that_cannot_describe_a_token_still_connects() {
    let gitlab = GitLab::start().await;
    let (_oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    gitlab.project(Namespace::User(ada), "app");
    let token = gitlab.personal_token(ada, &["api"], None);
    gitlab.served.shared.faults.plant(
        Fault::on("GET", "/api/v4/personal_access_tokens/self")
            .reply(404, r#"{"error":"404 Not Found"}"#),
    );

    let source = owner.connect_token(gitlab.url(), &token).await;

    assert_eq!(owner.repositories(&source).await.len(), 1);
}

/// GitLab's API serves the avatar of a project and of a group, and nothing
/// for a user's. A project under a user that has no avatar of its own gets
/// none, and Oore asks GitLab for none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_under_a_user_has_no_avatar_and_oore_asks_for_none() {
    let lab = Linked::start().await;

    let repository = lab.owner.repository(&lab.source, "ada/app").await;
    assert_eq!(repository["avatar_url"], Value::Null, "{repository}");
    let app = lab.owner.app(&lab.app).await;
    assert_eq!(app["repository_avatar_url"], Value::Null, "{app}");
    // Oore looks for the app's picture in the background. Once it has
    // looked, it has asked for no avatar and logged no error about one.
    wait_for("Oore to look for the app's picture", || async {
        let logos = lab.owner.get("/v1/project-logos").await;
        (logos["pending"] == false).then_some(())
    })
    .await;
    let requests = &lab.gitlab.served.shared.requests;
    assert!(
        requests
            .matching("GET", "/api/v4/projects/*/avatar")
            .is_empty()
    );
    let log = std::fs::read_to_string(lab.oore.root().join("oored.log")).unwrap();
    assert!(!log.contains("avatar request failed"), "{log}");

    // A project's own avatar is still shown.
    lab.gitlab.set_avatar(lab.project, "image/png", PNG);
    lab.owner.sync(&lab.source).await;
    let repository = lab.owner.repository(&lab.source, "ada/app").await;
    assert!(repository["avatar_url"].is_string(), "{repository}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_the_token_checks_its_scopes_its_owner_and_that_it_is_alive() {
    let lab = Linked::start().await;
    let path = format!("/v1/integrations/{}/gitlab-token", lab.source.id);
    let replace = |token: String| {
        let (owner, path) = (lab.owner.clone(), path.clone());
        async move {
            let body = json!({ "access_token": token });
            owner.send(Method::PUT, &path, Some(&body)).await
        }
    };

    let narrow = lab.gitlab.personal_token(lab.ada, &["read_user"], None);
    let (status, answer) = replace(narrow).await;
    assert_eq!(
        (status.as_u16(), &answer["code"]),
        (400, &json!("gitlab_scope_missing"))
    );
    assert_eq!(
        answer["error"],
        "The new token needs read_api and read_repository access"
    );
    let bob = lab.gitlab.user("bob");
    let of_bob = lab.gitlab.personal_token(bob, &["api"], None);
    let (status, answer) = replace(of_bob).await;
    assert_eq!(
        (status.as_u16(), &answer["code"]),
        (409, &json!("gitlab_account_mismatch"))
    );
    let expired = lab
        .gitlab
        .personal_token(lab.ada, &["api"], Some("2020-01-31"));
    let (status, answer) = replace(expired).await;
    assert_eq!(
        (status.as_u16(), &answer["code"]),
        (400, &json!("gitlab_auth_failed"))
    );

    // None of them replaced the token Oore works with.
    let (status, _) = lab.owner.sync(&lab.source).await;
    assert_eq!(status, 200);
    // A good one does, and Oore tells when it runs out.
    let good = lab
        .gitlab
        .personal_token(lab.ada, &["api"], Some("2031-05-01"));
    let (status, answer) = replace(good.clone()).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["status"], "valid");
    assert_eq!(
        answer["expires_at"], 1_935_360_000,
        "2031-05-01 at midnight UTC"
    );
    lab.gitlab.revoke(&lab.token);
    let (status, answer) = lab.owner.sync(&lab.source).await;
    assert_eq!(status, 200, "Oore now works with the new token: {answer}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_made_from_a_gitlab_project_gets_its_pipelines_from_the_repository() {
    let lab = Linked::start().await;

    // The app took the project's default branch and the one file there.
    let app = lab.owner.app(&lab.app).await;
    assert_eq!(app["repository_id"], lab.repository_id.as_str());
    let pipelines = lab.owner.pipelines(&lab.app).await;
    assert_eq!(pipelines.len(), 1, "{pipelines:?}");
    assert_eq!(pipelines[0]["id"], lab.pipeline_id.as_str());
    assert_eq!(pipelines[0]["name"], "Default");
    assert_eq!(pipelines[0]["config_path"], ".oore.yaml");
    let files_path = format!("/v1/projects/{}/repository-config-files", lab.app.id);
    let files = lab.owner.get(&files_path).await;
    assert_eq!(files["branch"], "main");
    assert_eq!(files["commit_sha"], lab.first.as_str());
    assert_eq!(files["files"][0]["path"], ".oore.yaml");
    assert_eq!(files["files"][0]["valid"], true);

    // A second file pushed to the default branch becomes a second pipeline,
    // and a broken one is shown with what is wrong with it.
    let commit = Commit::new("Add a release pipeline")
        .put(".oore.release.yaml", pipeline_file(None))
        .put(".oore.broken.yaml", "version: 2\ntargets: 7\n");
    let pushed = lab.gitlab.push(lab.project, "main", commit);
    lab.deliver(&pushed.events[0]).await;
    let files = wait_for("Oore to read the new files", || async {
        let files = lab.owner.get(&files_path).await;
        (files["commit_sha"] == pushed.sha.as_str()).then_some(files)
    })
    .await;
    let by_path = |path: &str| {
        let files = files["files"].as_array().unwrap();
        files.iter().find(|file| file["path"] == path).cloned()
    };
    let release = by_path(".oore.release.yaml").expect("the release file");
    assert_eq!(release["valid"], true);
    assert_eq!(release["suggested_name"], "Release");
    let broken = by_path(".oore.broken.yaml").expect("the broken file");
    assert_eq!(broken["valid"], false);
    assert_ne!(broken["errors"], json!([]));
    let pipelines = wait_for("the release pipeline", || async {
        let pipelines = lab.owner.pipelines(&lab.app).await;
        (pipelines.len() == 2).then_some(pipelines)
    })
    .await;
    assert!(
        pipelines
            .iter()
            .any(|p| p["config_path"] == ".oore.release.yaml")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_build_builds_the_head_of_the_branch_gitlab_names() {
    let lab = Linked::start().await;
    let (sha, _) = lab.push("main", "The newest commit");
    lab.oore.start_runner(&lab.owner, "builder-1").await;

    let started = lab
        .owner
        .post(
            &format!("/v1/projects/{}/builds", lab.app.id),
            json!({ "pipeline_id": lab.pipeline_id }),
        )
        .await;

    assert_eq!(started["build"]["commit_sha"], sha.as_str());
    let build_id = started["build"]["id"].as_str().unwrap();
    lab.owner.wait_for_build_to_succeed(build_id).await;
    lab.wait_for_status(&sha, "success").await;
    // A branch GitLab does not have is the user's mistake, and said so.
    let (status, answer) = lab
        .owner
        .send(
            Method::POST,
            &format!("/v1/projects/{}/builds", lab.app.id),
            Some(&json!({ "pipeline_id": lab.pipeline_id, "branch": "no-such-branch" })),
        )
        .await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(answer["code"], "invalid_ref");
}

/// A group's avatar in a project's `namespace.avatar_url` is a path on the
/// GitLab host on real instances, not a whole address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_avatar_given_as_a_path_is_shown_for_its_projects() {
    let gitlab = GitLab::start().await;
    let (oore, owner) = start_oore().await;
    let ada = gitlab.user("ada");
    let acme = gitlab.group(None, "acme");
    gitlab.add_group_member(acme, ada, Role::Maintainer);
    gitlab.set_group_avatar(acme, "image/png", PNG);
    gitlab.project(Namespace::Group(acme), "app");
    gitlab.relative_namespace_avatars(true);
    let token = gitlab.personal_token(ada, &["api"], None);

    let source = owner.connect_token(gitlab.url(), &token).await;

    let repository = owner.repository(&source, "acme/app").await;
    let saved = repository["avatar_url"].as_str().expect("an avatar");
    assert!(
        saved.starts_with("/uploads/"),
        "GitLab gave a path: {saved}"
    );
    let avatar = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!(
            "{}/v1/integration-repositories/{}/avatar",
            oore.url,
            repository["id"].as_str().unwrap()
        ))
        .bearer_auth(owner.token().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(avatar.status(), 200);
    assert_eq!(avatar.headers()["content-type"], "image/png");
    assert_eq!(avatar.bytes().await.unwrap(), PNG);
}
