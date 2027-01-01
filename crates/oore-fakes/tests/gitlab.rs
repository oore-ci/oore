//! The GitLab stand-in, driven over HTTP as GitLab's documents describe.
#![cfg(feature = "gitlab")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::HeaderMap;
use axum::routing::post;
use oore_fakes::gitlab::{Commit, GitLab, Hook, Namespace, Role, Visibility};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};

fn http() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

/// A request to the API with a `PRIVATE-TOKEN`, or without a token.
async fn api(gitlab: &GitLab, method: Method, token: &str, path: &str, body: Value) -> Response {
    let mut request = http().request(method, format!("{}/api/v4{path}", gitlab.url()));
    if !token.is_empty() {
        request = request.header("PRIVATE-TOKEN", token);
    }
    if !body.is_null() {
        request = request.json(&body);
    }
    request.send().await.unwrap()
}

async fn get(gitlab: &GitLab, token: &str, path: &str) -> Response {
    api(gitlab, Method::GET, token, path, Value::Null).await
}

async fn get_json(gitlab: &GitLab, token: &str, path: &str) -> Value {
    let response = get(gitlab, token, path).await;
    assert_eq!(response.status(), 200, "GET {path}");
    response.json().await.unwrap()
}

async fn post_json(gitlab: &GitLab, token: &str, path: &str, body: Value) -> (u16, Value) {
    let response = api(gitlab, Method::POST, token, path, body).await;
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// A user with a project that has one commit on `main`, and the user's
/// token with the `api` scope.
struct Setup {
    gitlab: GitLab,
    ada: u64,
    app: u64,
    token: String,
    first: String,
}

async fn setup() -> Setup {
    let gitlab = GitLab::start().await;
    let ada = gitlab.user("ada");
    let app = gitlab.project(Namespace::User(ada), "app");
    let token = gitlab.personal_token(ada, &["api"], None);
    let first = gitlab
        .push(
            app,
            "main",
            Commit::new("Start\n\nThe first commit.")
                .put("README.md", "hello\n")
                .put(".oore/release.yaml", "name: release\n")
                .put(".oore/nested/debug.yaml", "name: debug\n"),
        )
        .sha;
    Setup {
        gitlab,
        ada,
        app,
        token,
        first,
    }
}

#[tokio::test]
async fn a_token_works_in_either_header_until_it_expires_or_is_revoked() {
    let gitlab = GitLab::start().await;
    let ada = gitlab.user("ada");
    let tomorrow = (gitlab.served.shared.clock.now_utc() + chrono::Days::new(1))
        .date_naive()
        .to_string();
    let token = gitlab.personal_token(ada, &["read_api"], Some(&tomorrow));

    let user = get_json(&gitlab, &token, "/user").await;
    assert_eq!(user["username"], "ada");
    let as_bearer = http()
        .get(format!("{}/api/v4/user", gitlab.url()))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(as_bearer.status(), 200);

    let own = get_json(&gitlab, &token, "/personal_access_tokens/self").await;
    assert_eq!(own["active"], true);
    assert_eq!(own["revoked"], false);
    assert_eq!(own["expires_at"], tomorrow);
    assert_eq!(own["scopes"], json!(["read_api"]));

    let nobody = get(&gitlab, "", "/user").await;
    assert_eq!(nobody.status(), 401);
    assert_eq!(
        nobody.json::<Value>().await.unwrap(),
        json!({ "message": "401 Unauthorized" })
    );

    // The token expires at midnight UTC as its day starts.
    gitlab
        .served
        .shared
        .clock
        .advance(Duration::from_secs(24 * 3600));
    let expired = get(&gitlab, &token, "/user").await;
    assert_eq!(expired.status(), 401);
    assert_eq!(
        expired.json::<Value>().await.unwrap(),
        json!({ "message": "401 Unauthorized" })
    );

    let other = gitlab.personal_token(ada, &["api"], None);
    assert_eq!(get(&gitlab, &other, "/user").await.status(), 200);
    gitlab.revoke(&other);
    assert_eq!(get(&gitlab, &other, "/user").await.status(), 401);
}

#[tokio::test]
async fn a_token_without_the_scope_is_refused_with_the_scopes_that_would_do() {
    let Setup {
        gitlab, ada, app, ..
    } = setup().await;
    let read_only = gitlab.personal_token(ada, &["read_api"], None);
    let (status, body) = post_json(
        &gitlab,
        &read_only,
        &format!("/projects/{app}/hooks"),
        json!({ "url": "https://ci.example.com/hook" }),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(body["error"], "insufficient_scope");
    assert_eq!(body["scope"], "api");

    // `read_repository` reads files through the API and nothing else.
    let repository_only = gitlab.personal_token(ada, &["read_repository"], None);
    let file = get(
        &gitlab,
        &repository_only,
        &format!("/projects/{app}/repository/files/README.md/raw"),
    )
    .await;
    assert_eq!(file.status(), 200);
    let tree = get(
        &gitlab,
        &repository_only,
        &format!("/projects/{app}/repository/tree"),
    )
    .await;
    assert_eq!(tree.status(), 403);
    let challenge = tree.headers()["www-authenticate"].to_str().unwrap();
    assert!(challenge.contains("error=\"insufficient_scope\""));
    assert!(challenge.contains("scope=\"api read_api\""));
}

#[tokio::test]
async fn a_personal_token_rotates_itself_into_a_new_one() {
    let gitlab = GitLab::start().await;
    let ada = gitlab.user("ada");
    let token = gitlab.personal_token(ada, &["api"], None);
    let in_a_week = || {
        (gitlab.served.shared.clock.now_utc() + chrono::Days::new(7))
            .date_naive()
            .to_string()
    };
    // The day can change while the stand-in answers.
    let asked = in_a_week();
    let (status, rotated) = post_json(
        &gitlab,
        &token,
        "/personal_access_tokens/self/rotate",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200);
    let new = rotated["token"].as_str().unwrap();
    assert_eq!(get(&gitlab, &token, "/user").await.status(), 401);
    assert_eq!(get(&gitlab, new, "/user").await.status(), 200);
    // "Creates a new token that expires after one week."
    let expires_at = rotated["expires_at"].as_str().unwrap();
    assert!([asked, in_a_week()].iter().any(|day| day == expires_at));
}

#[tokio::test]
async fn a_project_the_token_cannot_see_is_not_found() {
    let Setup { gitlab, app, .. } = setup().await;
    let eve = gitlab.user("eve");
    let eves = gitlab.personal_token(eve, &["api"], None);
    let hidden = get(&gitlab, &eves, &format!("/projects/{app}")).await;
    assert_eq!(hidden.status(), 404);
    assert_eq!(
        hidden.json::<Value>().await.unwrap(),
        json!({ "message": "404 Project Not Found" })
    );

    // A Guest sees a private project, and not its code.
    gitlab.add_member(app, eve, Role::Guest);
    assert_eq!(
        get(&gitlab, &eves, &format!("/projects/{app}"))
            .await
            .status(),
        200
    );
    let code = get(&gitlab, &eves, &format!("/projects/{app}/repository/tree")).await;
    assert_eq!(code.status(), 403);

    // Anyone reads a public project, without a token too.
    gitlab.set_visibility(app, Visibility::Public);
    let public = get_json(&gitlab, "", &format!("/projects/{app}")).await;
    assert_eq!(public["path_with_namespace"], "ada/app");
}

#[tokio::test]
async fn projects_are_reached_by_encoded_path_and_listed_by_membership() {
    let gitlab = GitLab::start().await;
    let ada = gitlab.user("ada");
    let token = gitlab.personal_token(ada, &["read_api"], None);
    let acme = gitlab.group(None, "acme");
    let mobile = gitlab.group(Some(acme), "mobile");
    gitlab.add_group_member(acme, ada, Role::Developer);
    let ios = gitlab.project(Namespace::Group(mobile), "ios");
    let android = gitlab.project(Namespace::Group(mobile), "android");
    let own = gitlab.project(Namespace::User(ada), "notes");
    // A public project of someone else: visible, and not a membership.
    let eve = gitlab.user("eve");
    let other = gitlab.project(Namespace::User(eve), "public-thing");
    gitlab.set_visibility(other, Visibility::Public);
    gitlab.push(ios, "main", Commit::new("Start").put("a", "a"));

    // Membership of a group reaches the projects of its subgroups.
    let by_path = get_json(&gitlab, &token, "/projects/acme%2Fmobile%2Fios").await;
    assert_eq!(by_path["id"], ios);
    assert_eq!(by_path["default_branch"], "main");
    assert_eq!(by_path["namespace"]["full_path"], "acme/mobile");
    assert_eq!(by_path["permissions"]["group_access"]["access_level"], 30);
    // A path that is not encoded matches no endpoint.
    let unencoded = get(&gitlab, &token, "/projects/acme/mobile/ios").await;
    assert_eq!(unencoded.status(), 404);

    let first = get(
        &gitlab,
        &token,
        "/projects?membership=true&simple=true&per_page=2&order_by=id&sort=asc",
    )
    .await;
    let headers = first.headers().clone();
    assert_eq!(headers["x-total"], "3");
    assert_eq!(headers["x-total-pages"], "2");
    assert_eq!(headers["x-page"], "1");
    assert_eq!(headers["x-per-page"], "2");
    assert_eq!(headers["x-next-page"], "2");
    assert_eq!(headers["x-prev-page"], "");
    let link = headers["link"].to_str().unwrap();
    let next = format!(
        "<{}/api/v4/projects?membership=true&simple=true&order_by=id&sort=asc&page=2&per_page=2>; rel=\"next\"",
        gitlab.url()
    );
    assert!(link.contains(&next), "{link}");
    assert!(link.contains("rel=\"last\""));
    let page: Vec<Value> = first.json().await.unwrap();
    let ids: Vec<u64> = page.iter().map(|p| p["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [ios, android]);
    // An empty repository has no default branch yet.
    assert_eq!(page[1]["default_branch"], Value::Null);
    assert!(page[0].get("permissions").is_none(), "simple=true");

    let second = get(
        &gitlab,
        &token,
        "/projects?membership=true&simple=true&per_page=2&order_by=id&sort=asc&page=2",
    )
    .await;
    assert_eq!(second.headers()["x-next-page"], "");
    let page: Vec<Value> = second.json().await.unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0]["id"], own);

    // Without `membership` the public project of someone else is there too.
    let all: Vec<Value> = get_json(&gitlab, &token, "/projects")
        .await
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(all.len(), 4);
    let owned = get_json(&gitlab, &token, "/projects?min_access_level=40").await;
    assert_eq!(owned.as_array().unwrap().len(), 1);
    let found = get_json(&gitlab, &token, "/projects?search=AND").await;
    assert_eq!(found[0]["id"], android);

    // Keyset pagination gives only a link to follow.
    let keyset = get(
        &gitlab,
        &token,
        "/projects?pagination=keyset&per_page=3&order_by=id&sort=asc",
    )
    .await;
    assert!(keyset.headers().get("x-total").is_none());
    let next = keyset.headers()["link"].to_str().unwrap().to_string();
    assert!(next.contains(&format!("id_after={own}")), "{next}");
    let next = next
        .trim_start_matches('<')
        .split('>')
        .next()
        .unwrap()
        .to_string();
    let rest = http()
        .get(next)
        .header("PRIVATE-TOKEN", &token)
        .send()
        .await
        .unwrap();
    let rest: Vec<Value> = rest.json().await.unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0]["id"], other);
}

#[tokio::test]
async fn the_repository_gives_commits_trees_and_files() {
    let Setup {
        gitlab,
        app,
        token,
        first,
        ..
    } = setup().await;
    let base = format!("/projects/{app}/repository");

    let head = get_json(&gitlab, &token, &format!("{base}/commits/main")).await;
    assert_eq!(head["id"], first);
    assert_eq!(head["title"], "Start");
    assert_eq!(head["message"], "Start\n\nThe first commit.");
    assert_eq!(head["parent_ids"], json!([]));
    let missing = get(&gitlab, &token, &format!("{base}/commits/nope")).await;
    assert_eq!(missing.status(), 404);

    let root = get_json(&gitlab, &token, &format!("{base}/tree?ref=main")).await;
    let names: Vec<(&str, &str)> = root
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["type"].as_str().unwrap(), e["path"].as_str().unwrap()))
        .collect();
    assert_eq!(names, [("tree", ".oore"), ("blob", "README.md")]);
    let nested = get_json(
        &gitlab,
        &token,
        &format!("{base}/tree?ref={first}&path=.oore&recursive=true"),
    )
    .await;
    let paths: Vec<&str> = nested
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            ".oore/nested",
            ".oore/nested/debug.yaml",
            ".oore/release.yaml"
        ]
    );

    // Since 17.7 a folder that is not there is 404, before it was an empty list.
    let absent = format!("{base}/tree?ref=main&path=fastlane");
    assert_eq!(get(&gitlab, &token, &absent).await.status(), 404);
    gitlab.set_version("17.6.1-ee");
    assert_eq!(get_json(&gitlab, &token, &absent).await, json!([]));

    let path = format!("{base}/files/.oore%2Frelease.yaml");
    let no_ref = get(&gitlab, &token, &path).await;
    assert_eq!(no_ref.status(), 400);
    let file = get_json(&gitlab, &token, &format!("{path}?ref=main")).await;
    assert_eq!(file["file_path"], ".oore/release.yaml");
    assert_eq!(file["file_name"], "release.yaml");
    assert_eq!(file["encoding"], "base64");
    assert_eq!(file["content"], "bmFtZTogcmVsZWFzZQo=");
    assert_eq!(file["size"], 14);
    assert_eq!(file["commit_id"], first);
    // The blob ID is the one Git gives the content.
    assert_eq!(file["blob_id"], "71648934303c4f4041f1c8eef352def2ea469547");

    let raw = get(&gitlab, &token, &format!("{path}/raw")).await;
    assert_eq!(raw.headers()["x-gitlab-file-path"], ".oore/release.yaml");
    assert_eq!(raw.text().await.unwrap(), "name: release\n");
    let head = api(
        &gitlab,
        Method::HEAD,
        &token,
        &format!("{path}?ref=HEAD"),
        Value::Null,
    )
    .await;
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["x-gitlab-size"], "14");
    assert_eq!(head.headers()["x-gitlab-ref"], "HEAD");
    let gone = get(
        &gitlab,
        &token,
        &format!("{base}/files/nope.txt/raw?ref=main"),
    )
    .await;
    assert_eq!(gone.status(), 404);
    assert_eq!(
        gone.json::<Value>().await.unwrap(),
        json!({ "message": "404 File Not Found" })
    );
}

#[tokio::test]
async fn a_comparison_starts_from_the_merge_base_unless_it_is_straight() {
    let Setup {
        gitlab, app, token, ..
    } = setup().await;
    gitlab.create_branch(app, "feature", "main");
    gitlab.push(
        app,
        "feature",
        Commit::new("Move the readme")
            .rename("README.md", "docs/README.md")
            .author("Grace", "grace@example.com"),
    );
    gitlab.push(
        app,
        "main",
        Commit::new("Add a license").put("LICENSE", "MIT"),
    );
    let compare = format!("/projects/{app}/repository/compare?from=main&to=feature");

    let from_base = get_json(&gitlab, &token, &compare).await;
    let commits = from_base["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["title"], "Move the readme");
    assert_eq!(commits[0]["author_name"], "Grace");
    assert_eq!(from_base["commit"]["id"], commits[0]["id"]);
    assert_eq!(from_base["compare_timeout"], false);
    let diffs = from_base["diffs"].as_array().unwrap();
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0]["old_path"], "README.md");
    assert_eq!(diffs[0]["new_path"], "docs/README.md");
    assert_eq!(diffs[0]["renamed_file"], true);

    // Straight, the license `main` gained since counts as removed.
    let straight = get_json(&gitlab, &token, &format!("{compare}&straight=true")).await;
    let paths: Vec<&str> = straight["diffs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["new_path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["LICENSE", "docs/README.md"]);
    assert_eq!(straight["diffs"][0]["deleted_file"], true);

    gitlab.set_compare_timeout(true);
    let timed_out = get_json(&gitlab, &token, &compare).await;
    assert_eq!(timed_out["compare_timeout"], true);
    assert_eq!(timed_out["commits"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn commit_statuses_move_through_a_pipeline_and_refuse_what_gitlab_refuses() {
    let Setup {
        gitlab,
        ada,
        app,
        token,
        first,
    } = setup().await;
    let path = format!("/projects/{app}/statuses/{first}");
    let build = |state: &str| {
        json!({
            "state": state,
            "name": "Oore: release",
            "ref": "main",
            "target_url": "https://ci.example.com/builds/1",
            "description": "Build 1",
        })
    };

    let (status, pending) = post_json(&gitlab, &token, &path, build("pending")).await;
    assert_eq!(status, 201);
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["name"], "Oore: release");
    assert_eq!(pending["ref"], "main");
    assert_eq!(pending["author"]["username"], "ada");
    assert_eq!(pending["finished_at"], Value::Null);

    // The same state again is not a transition.
    let (status, twice) = post_json(&gitlab, &token, &path, build("pending")).await;
    assert_eq!(status, 400);
    assert!(
        twice["message"]
            .as_str()
            .unwrap()
            .starts_with("Cannot transition status via :enqueue from :pending"),
        "{twice}"
    );

    let (status, running) = post_json(&gitlab, &token, &path, build("running")).await;
    assert_eq!(status, 201);
    // A pending or running job of that name is updated, not added to.
    assert_eq!(running["id"], pending["id"]);
    let (status, again) = post_json(&gitlab, &token, &path, build("running")).await;
    assert_eq!(status, 400);
    assert!(
        again["message"]
            .as_str()
            .unwrap()
            .starts_with("Cannot transition status via :run from :running")
    );
    let (status, done) = post_json(&gitlab, &token, &path, build("success")).await;
    assert_eq!(status, 201);
    assert!(done["finished_at"].is_string());

    // One pipeline was made for the commit, and it holds the status.
    let pipelines = gitlab.pipelines(app);
    assert_eq!(pipelines.len(), 1);
    assert_eq!(pipelines[0].source, "external");
    let commit = get_json(
        &gitlab,
        &token,
        &format!("/projects/{app}/repository/commits/{first}"),
    )
    .await;
    assert_eq!(commit["status"], "success");
    assert_eq!(commit["last_pipeline"]["id"], pipelines[0].id);

    // A finished job is not updated: a new one replaces it, in that pipeline.
    let (status, rerun) = post_json(&gitlab, &token, &path, build("failed")).await;
    assert_eq!(status, 201);
    assert_ne!(rerun["id"], done["id"]);
    assert_eq!(gitlab.pipelines(app).len(), 1);
    let listed = get_json(
        &gitlab,
        &token,
        &format!("/projects/{app}/repository/commits/{first}/statuses"),
    )
    .await;
    let states: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["status"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["failed"]);
    let all = get_json(
        &gitlab,
        &token,
        &format!("/projects/{app}/repository/commits/{first}/statuses?all=true"),
    )
    .await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    assert_eq!(gitlab.latest_statuses(app, &first)[0].state, "failed");

    // Refusals.
    let unknown = format!("/projects/{app}/statuses/{}", "0".repeat(40));
    let (status, body) = post_json(&gitlab, &token, &unknown, build("pending")).await;
    assert_eq!(
        (status, &body["message"]),
        (404, &json!("404 Commit Not Found"))
    );
    let (status, body) = post_json(&gitlab, &token, &path, json!({ "state": "passed" })).await;
    assert_eq!(status, 400, "{body}");
    let mut long = build("pending");
    long["description"] = json!("x".repeat(256));
    let (status, body) = post_json(&gitlab, &token, &path, long).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["message"]["description"][0],
        "is too long (maximum is 255 characters)"
    );
    let mut elsewhere = build("pending");
    elsewhere["pipeline_id"] = json!(999_999);
    let (status, _) = post_json(&gitlab, &token, &path, elsewhere).await;
    assert_eq!(status, 404);

    // Posting a status takes the Developer role and the `api` scope.
    let reporter = gitlab.project_token(app, Role::Reporter, &["api"], None);
    let (status, _) = post_json(&gitlab, &reporter, &path, build("pending")).await;
    assert_eq!(status, 403);
    let read_only = gitlab.personal_token(ada, &["read_api"], None);
    let (status, body) = post_json(&gitlab, &read_only, &path, build("pending")).await;
    assert_eq!(
        (status, &body["error"]),
        (403, &json!("insufficient_scope"))
    );

    // Two updates of one SHA and ref at once: the second is told to retry.
    gitlab.status_updates_in_progress(1);
    let (status, _) = post_json(&gitlab, &token, &path, build("pending")).await;
    assert_eq!(status, 409);
    let developer = gitlab.project_token(app, Role::Developer, &["api"], None);
    let (status, body) = post_json(&gitlab, &developer, &path, build("pending")).await;
    assert_eq!(status, 201, "{body}");
}

#[tokio::test]
async fn merge_requests_are_found_by_branch_and_commit_and_take_notes() {
    let Setup {
        gitlab,
        ada,
        app,
        token,
        ..
    } = setup().await;
    gitlab.create_branch(app, "feature", "main");
    let pushed = gitlab.push(app, "feature", Commit::new("Work").put("work.txt", "1"));
    let (iid, _) = gitlab.open_merge_request(app, "feature", "main", ada, "Add work");
    let base = format!("/projects/{app}/merge_requests");

    let open = get_json(
        &gitlab,
        &token,
        &format!("{base}?state=opened&source_branch=feature"),
    )
    .await;
    assert_eq!(open.as_array().unwrap().len(), 1);
    assert_eq!(open[0]["iid"], iid);
    assert_eq!(open[0]["sha"], pushed.sha);
    assert_eq!(open[0]["target_branch"], "main");
    let none = get_json(&gitlab, &token, &format!("{base}?state=merged")).await;
    assert_eq!(none, json!([]));
    let of_commit = get_json(
        &gitlab,
        &token,
        &format!(
            "/projects/{app}/repository/commits/{}/merge_requests",
            pushed.sha
        ),
    )
    .await;
    assert_eq!(of_commit[0]["iid"], iid);

    let notes = format!("{base}/{iid}/notes");
    let (status, note) =
        post_json(&gitlab, &token, &notes, json!({ "body": "Build 1 passed" })).await;
    assert_eq!(status, 201);
    assert_eq!(note["noteable_type"], "MergeRequest");
    let (status, _) = post_json(&gitlab, &token, &notes, json!({})).await;
    assert_eq!(status, 400);
    let changed = api(
        &gitlab,
        Method::PUT,
        &token,
        &format!("{notes}/{}", note["id"]),
        json!({ "body": "Build 2 passed" }),
    )
    .await;
    assert_eq!(changed.status(), 200);
    // Someone else may read the comment and not change it.
    let eve = gitlab.user("eve");
    gitlab.add_member(app, eve, Role::Developer);
    let eves = gitlab.personal_token(eve, &["api"], None);
    let theirs = api(
        &gitlab,
        Method::PUT,
        &eves,
        &format!("{notes}/{}", note["id"]),
        json!({ "body": "mine now" }),
    )
    .await;
    assert_eq!(theirs.status(), 403);
    let listed = get_json(&gitlab, &eves, &notes).await;
    assert_eq!(listed[0]["body"], "Build 2 passed");
    assert_eq!(gitlab.notes(app, iid)[0].body, "Build 2 passed");

    let events = gitlab.merge(app, iid);
    assert_eq!(events[0].payload["object_attributes"]["action"], "merge");
    let merged = get_json(&gitlab, &token, &format!("{base}/{iid}")).await;
    assert_eq!(merged["state"], "merged");
    assert_eq!(
        merged["merge_commit_sha"].as_str(),
        gitlab.branch_head(app, "main").as_deref()
    );
    let file = get(
        &gitlab,
        &token,
        &format!("/projects/{app}/repository/files/work.txt/raw?ref=main"),
    )
    .await;
    assert_eq!(file.status(), 200);
}

#[tokio::test]
async fn hooks_need_a_maintainer_and_an_address_gitlab_may_call() {
    let Setup {
        gitlab, app, token, ..
    } = setup().await;
    let path = format!("/projects/{app}/hooks");
    let developer = gitlab.project_token(app, Role::Developer, &["api"], None);
    let (status, _) = post_json(
        &gitlab,
        &developer,
        &path,
        json!({ "url": "https://ci.example.com/hook" }),
    )
    .await;
    assert_eq!(status, 403);

    let (status, body) = post_json(&gitlab, &token, &path, json!({})).await;
    assert_eq!((status, body), (400, json!({ "error": "url is missing" })));

    // A new instance does not call addresses on its own network.
    let local = json!({ "url": "http://127.0.0.1:8787/v1/webhooks/gitlab", "token": "s3cret" });
    let (status, body) = post_json(&gitlab, &token, &path, local.clone()).await;
    assert_eq!(
        (status, body),
        (422, json!({ "message": "Invalid url given" }))
    );
    gitlab.allow_local_hook_urls(true);
    let (status, hook) = post_json(&gitlab, &token, &path, local).await;
    assert_eq!(status, 201);
    assert_eq!(hook["push_events"], true);
    assert_eq!(hook["merge_requests_events"], false);
    assert_eq!(hook["enable_ssl_verification"], true);
    // The secret is kept and never shown.
    assert!(hook.get("token").is_none());
    assert_eq!(hook["token_present"], true);
    assert_eq!(gitlab.hooks(app)[0].token.as_deref(), Some("s3cret"));

    let one = format!("{path}/{}", hook["id"]);
    let changed = api(
        &gitlab,
        Method::PUT,
        &token,
        &one,
        json!({ "merge_requests_events": true, "push_events": false }),
    )
    .await;
    let changed: Value = changed.json().await.unwrap();
    assert_eq!(changed["merge_requests_events"], true);
    assert_eq!(changed["push_events"], false);
    assert_eq!(changed["url"], hook["url"]);

    let deleted = api(&gitlab, Method::DELETE, &token, &one, Value::Null).await;
    assert_eq!(deleted.status(), 204);
    assert_eq!(get_json(&gitlab, &token, &path).await, json!([]));
}

async fn token_request(gitlab: &GitLab, form: &[(&str, &str)]) -> (u16, Value) {
    let response = http()
        .post(format!("{}/oauth/token", gitlab.url()))
        .form(form)
        .send()
        .await
        .unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

#[tokio::test]
async fn an_oauth_token_lives_two_hours_and_its_refresh_token_works_once() {
    let gitlab = GitLab::start().await;
    let ada = gitlab.user("ada");
    let redirect = "https://oore.example.com/v1/integrations/gitlab/callback";
    let app = gitlab.oauth_app(redirect, &["read_api", "read_repository"]);
    let authorize = format!(
        "{}/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&state=xyz&scope=read_api+read_repository",
        gitlab.url(),
        app.client_id,
        "https%3A%2F%2Foore.example.com%2Fv1%2Fintegrations%2Fgitlab%2Fcallback",
    );
    let back = gitlab.approve(&authorize, ada).unwrap();
    assert!(back.starts_with(redirect), "{back}");
    assert!(back.ends_with("&state=xyz"), "{back}");
    let code = back
        .split_once("code=")
        .unwrap()
        .1
        .split('&')
        .next()
        .unwrap()
        .to_string();

    // An application may not ask for more than it was registered with.
    let greedy = gitlab
        .approve(&authorize.replace("read_api+read_repository", "api"), ada)
        .unwrap();
    assert!(greedy.contains("error=invalid_scope"), "{greedy}");

    let grant = async |redirect_uri: &str, secret: &str| {
        token_request(
            &gitlab,
            &[
                ("client_id", app.client_id.as_str()),
                ("client_secret", secret),
                ("code", code.as_str()),
                ("redirect_uri", redirect_uri),
                ("grant_type", "authorization_code"),
            ],
        )
        .await
    };
    let (status, body) = grant(redirect, "wrong").await;
    assert_eq!((status, &body["error"]), (401, &json!("invalid_client")));
    let (status, body) = grant("https://elsewhere.example.com/", &app.client_secret).await;
    assert_eq!((status, &body["error"]), (400, &json!("invalid_grant")));
    let (status, tokens) = grant(redirect, &app.client_secret).await;
    assert_eq!(status, 200, "{tokens}");
    assert_eq!(tokens["token_type"], "bearer");
    assert_eq!(tokens["expires_in"], 7200);
    // A code is traded once.
    let (status, _) = grant(redirect, &app.client_secret).await;
    assert_eq!(status, 400);

    let access = tokens["access_token"].as_str().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let user = async |token: &str| {
        http()
            .get(format!("{}/api/v4/user", gitlab.url()))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    assert_eq!(user(access).await, 200);
    // An OAuth token is not a `PRIVATE-TOKEN`.
    assert_eq!(get(&gitlab, access, "/user").await.status(), 401);

    gitlab
        .served
        .shared
        .clock
        .advance(Duration::from_secs(7200));
    assert_eq!(user(access).await, 401);

    let renew = async |refresh: &str| {
        token_request(
            &gitlab,
            &[
                ("client_id", app.client_id.as_str()),
                ("client_secret", app.client_secret.as_str()),
                ("refresh_token", refresh),
                ("grant_type", "refresh_token"),
            ],
        )
        .await
    };
    let (status, renewed) = renew(refresh).await;
    assert_eq!(status, 200, "{renewed}");
    assert_ne!(renewed["refresh_token"], tokens["refresh_token"]);
    let latest = renewed["access_token"].as_str().unwrap();
    assert_eq!(user(latest).await, 200);
    let (status, body) = renew(refresh).await;
    assert_eq!((status, &body["error"]), (400, &json!("invalid_grant")));

    // The user revokes the application: the token and its refresh token go.
    gitlab.revoke(latest);
    assert_eq!(user(latest).await, 401);
    let (status, _) = renew(renewed["refresh_token"].as_str().unwrap()).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn a_rate_limit_answers_429_until_its_minute_is_over() {
    let Setup { gitlab, token, .. } = setup().await;
    // A self-managed instance has no limit and sends no limit headers.
    let free = get(&gitlab, &token, "/user").await;
    assert!(free.headers().get("ratelimit-limit").is_none());

    gitlab.set_rate_limit(Some(2));
    let first = get(&gitlab, &token, "/user").await;
    assert_eq!(first.headers()["ratelimit-limit"], "2");
    assert_eq!(first.headers()["ratelimit-remaining"], "1");
    assert_eq!(get(&gitlab, &token, "/user").await.status(), 200);
    let limited = get(&gitlab, &token, "/user").await;
    assert_eq!(limited.status(), 429);
    let wait: u64 = limited.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&wait));
    assert_eq!(limited.headers()["ratelimit-observed"], "3");
    assert!(limited.headers().contains_key("ratelimit-resettime"));
    assert_eq!(limited.text().await.unwrap().trim(), "Retry later");

    gitlab
        .served
        .shared
        .clock
        .advance(Duration::from_secs(wait));
    assert_eq!(get(&gitlab, &token, "/user").await.status(), 200);
}

/// A webhook receiver that keeps what it was sent.
#[derive(Clone, Default)]
struct Receiver(Arc<Mutex<Vec<(HeaderMap, Value)>>>);

impl Receiver {
    async fn start() -> (Self, String) {
        let receiver = Self::default();
        let kept = receiver.clone();
        let router = Router::new().route(
            "/hook",
            post(move |headers: HeaderMap, body: String| {
                let payload = serde_json::from_str(&body).unwrap();
                kept.0.lock().unwrap().push((headers, payload));
                async { "ok" }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (receiver, url)
    }

    fn take(&self) -> Vec<(HeaderMap, Value)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

#[tokio::test]
async fn a_push_reaches_the_hook_with_gitlabs_headers_and_payload() {
    let Setup {
        gitlab,
        ada,
        app,
        first,
        ..
    } = setup().await;
    let (receiver, url) = Receiver::start().await;
    let hook = gitlab.add_hook(app, Hook::for_ci(&url, "s3cret"));

    let pushed = gitlab.push(
        app,
        "main",
        Commit::new("Change the readme")
            .put("README.md", "hello again\n")
            .put("ios/Podfile", "pods")
            .remove(".oore/nested/debug.yaml"),
    );
    let delivered = gitlab.deliver(&pushed.events[0]).await;
    assert_eq!(delivered.len(), 1);
    assert_eq!(
        (delivered[0].status, delivered[0].hook_id),
        (200, Some(hook))
    );

    let (headers, payload) = receiver.take().remove(0);
    assert_eq!(headers["x-gitlab-event"], "Push Hook");
    assert_eq!(headers["x-gitlab-token"], "s3cret");
    assert_eq!(headers["x-gitlab-instance"], gitlab.url());
    assert_eq!(headers["user-agent"], "GitLab/19.7.0-ee");
    assert_eq!(headers["content-type"], "application/json");
    let event_uuid = headers["x-gitlab-event-uuid"].clone();
    let idempotency_key = headers["idempotency-key"].clone();
    assert_eq!(headers["webhook-id"], idempotency_key);
    assert_eq!(headers["x-gitlab-webhook-uuid"].len(), 36);

    assert_eq!(payload["object_kind"], "push");
    assert_eq!(payload["event_name"], "push");
    assert_eq!(payload["before"], first);
    assert_eq!(payload["after"], pushed.sha);
    assert_eq!(payload["checkout_sha"], pushed.sha);
    assert_eq!(payload["ref"], "refs/heads/main");
    assert_eq!(payload["user_username"], "ada");
    assert_eq!(payload["project_id"], app);
    assert_eq!(payload["project"]["id"], app);
    assert_eq!(payload["project"]["path_with_namespace"], "ada/app");
    assert_eq!(payload["project"]["visibility_level"], 0);
    assert_eq!(payload["total_commits_count"], 1);
    let commit = &payload["commits"][0];
    assert_eq!(commit["id"], pushed.sha);
    assert_eq!(commit["added"], json!(["ios/Podfile"]));
    assert_eq!(commit["modified"], json!(["README.md"]));
    assert_eq!(commit["removed"], json!([".oore/nested/debug.yaml"]));

    // Sent again, the event keeps the key a receiver knows it by.
    gitlab.deliver(&pushed.events[0]).await;
    let (again, _) = receiver.take().remove(0);
    assert_eq!(again["idempotency-key"], idempotency_key);
    assert_eq!(again["x-gitlab-event-uuid"], event_uuid);
    assert_ne!(
        again["x-gitlab-webhook-uuid"],
        headers["x-gitlab-webhook-uuid"]
    );

    // More than 20 commits at once: the newest 20, and the true count.
    let many = (1..=23)
        .map(|n| Commit::new(&format!("Commit {n}")).put("counter", n.to_string()))
        .collect();
    let pushed = gitlab.push_as(app, "main", ada, many);
    gitlab.deliver(&pushed.events[0]).await;
    let (_, payload) = receiver.take().remove(0);
    assert_eq!(payload["total_commits_count"], 23);
    let commits = payload["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 20);
    assert_eq!(commits[0]["title"], "Commit 4");
    assert_eq!(commits[19]["id"], pushed.sha);

    // Before 17.4 there was no idempotency key.
    gitlab.set_version("17.3.0");
    gitlab.deliver(&pushed.events[0]).await;
    let (old, _) = receiver.take().remove(0);
    assert!(old.get("idempotency-key").is_none());
    assert_eq!(old["user-agent"], "GitLab/17.3.0");
}

#[tokio::test]
async fn branches_tags_and_merge_requests_fire_their_events() {
    let Setup {
        gitlab,
        ada,
        app,
        first,
        ..
    } = setup().await;
    let (receiver, url) = Receiver::start().await;
    gitlab.add_hook(app, Hook::for_ci(&url, "s3cret"));
    // A hook that asked for pushes only gets pushes.
    let (pushes_only, pushes_url) = Receiver::start().await;
    gitlab.add_hook(app, Hook::new(&pushes_url));

    let created = gitlab.create_branch(app, "feature", "main");
    assert_eq!(created.payload["before"], GitLab::ZEROS);
    assert_eq!(created.payload["commits"], json!([]));
    gitlab.push(app, "feature", Commit::new("Work").put("work.txt", "1"));

    let (iid, opened) = gitlab.open_merge_request(app, "feature", "main", ada, "Add work");
    gitlab.deliver(&opened).await;
    let (headers, payload) = receiver.take().remove(0);
    assert_eq!(headers["x-gitlab-event"], "Merge Request Hook");
    assert_eq!(payload["object_kind"], "merge_request");
    assert_eq!(payload["user"]["username"], "ada");
    // Ada shows no public email.
    assert_eq!(payload["user"]["email"], "[REDACTED]");
    assert_eq!(payload["project"]["id"], app);
    let attributes = &payload["object_attributes"];
    assert_eq!(attributes["action"], "open");
    assert_eq!(attributes["iid"], iid);
    assert_eq!(attributes["state"], "opened");
    assert_eq!(attributes["source_branch"], "feature");
    assert_eq!(attributes["target_branch"], "main");
    assert_eq!(attributes["source_project_id"], app);
    assert_eq!(attributes["target_project_id"], app);
    assert!(attributes.get("oldrev").is_none());
    let opened_at = attributes["last_commit"]["id"].clone();

    // A push to the source branch is a push and an update of the request.
    let pushed = gitlab.push(app, "feature", Commit::new("More").put("work.txt", "2"));
    assert_eq!(pushed.events.len(), 2);
    gitlab.deliver_all(&pushed.events).await;
    let sent = receiver.take();
    assert_eq!(sent[0].0["x-gitlab-event"], "Push Hook");
    let update = &sent[1].1["object_attributes"];
    assert_eq!(update["action"], "update");
    assert_eq!(update["oldrev"], opened_at);
    assert_eq!(update["last_commit"]["id"], pushed.sha);
    assert_eq!(pushes_only.take().len(), 1);

    // A merge request from a fork names the fork as its source.
    let eve = gitlab.user("eve");
    let fork = gitlab.fork(app, eve);
    gitlab.push(fork, "patch", Commit::new("Patch").put("patch.txt", "p"));
    let (_, from_fork) = gitlab.open_merge_request_from(app, fork, "patch", "main", eve, "Patch");
    assert_eq!(from_fork.project_id, app);
    assert_eq!(
        from_fork.payload["object_attributes"]["source_project_id"],
        fork
    );
    assert_eq!(
        from_fork.payload["object_attributes"]["target_project_id"],
        app
    );

    let tagged = gitlab.tag(app, "v1.0.0", "main");
    gitlab.deliver(&tagged).await;
    let (headers, payload) = receiver.take().remove(0);
    assert_eq!(headers["x-gitlab-event"], "Tag Push Hook");
    assert_eq!(payload["object_kind"], "tag_push");
    assert_eq!(payload["ref"], "refs/tags/v1.0.0");
    assert_eq!(payload["checkout_sha"], first);
    assert!(pushes_only.take().is_empty());

    // A deleted branch: zeros after, and nothing to check out.
    let deleted = gitlab.delete_branch(app, "feature");
    assert_eq!(deleted.name, "Push Hook");
    assert_eq!(deleted.payload["after"], GitLab::ZEROS);
    assert_eq!(deleted.payload["checkout_sha"], Value::Null);
    assert_eq!(deleted.payload["total_commits_count"], 0);

    // An address nothing listens on: the delivery fails, the test goes on.
    let lost = gitlab
        .send("http://127.0.0.1:9/hook", Some("s3cret"), &deleted)
        .await;
    assert_eq!(lost.status, 0);
}

#[tokio::test]
async fn the_instance_tells_its_version_to_those_signed_in() {
    let Setup { gitlab, token, .. } = setup().await;
    assert_eq!(get(&gitlab, "", "/version").await.status(), 401);
    gitlab.set_version("17.11.2-ee");
    let version = get_json(&gitlab, &token, "/version").await;
    assert_eq!(version["version"], "17.11.2-ee");
    let unknown = get(&gitlab, &token, "/nothing/here").await;
    assert_eq!(unknown.status(), 404);

    // A blocked user's token stops working; a renamed user is found by ID.
    let eve = gitlab.user("eve");
    let eves = gitlab.personal_token(eve, &["read_user"], None);
    gitlab.rename_user(eve, "eve-new");
    let by_name = get_json(&gitlab, &eves, "/users?username=eve-new").await;
    assert_eq!(by_name[0]["id"], eve);
    assert_eq!(
        get_json(&gitlab, &eves, "/users?username=eve").await,
        json!([])
    );
    gitlab.block(eve);
    assert_eq!(get(&gitlab, &eves, "/user").await.status(), 403);
}

/// Runs the real `git` with no setting of the developer's and no prompt for
/// a password. Returns whether it succeeded, and its output and errors.
async fn git(dir: &std::path::Path, args: &[&str]) -> (bool, String) {
    let mut command = std::process::Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1");
    let output = tokio::task::spawn_blocking(move || command.output().expect("run git"))
        .await
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text.trim().to_string())
}

/// The project's `.git` address with the token as the password.
fn git_url(gitlab: &GitLab, user: &str, token: &str, full_path: &str) -> String {
    let host = gitlab.url().trim_start_matches("http://");
    format!("http://{user}:{token}@{host}/{full_path}.git")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_fetches_a_commit_by_its_sha_with_a_token_as_the_password() {
    let s = setup().await;
    let second = s
        .gitlab
        .push(
            s.app,
            "main",
            Commit::new("Add the app").put("lib/src/app.dart", "void main() {}\n"),
        )
        .sha;
    s.gitlab.tag(s.app, "v1", "main");
    let scratch = std::env::temp_dir().join(format!("gitlab-git-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();

    // What a CI runner does: one commit, by SHA, without history.
    let url = git_url(&s.gitlab, "oauth2", &s.token, "ada/app");
    let (ok, said) = git(&scratch, &["init", "--quiet", "work"]).await;
    assert!(ok, "{said}");
    let work = scratch.join("work");
    let (ok, said) = git(&work, &["fetch", "--depth", "1", "--", &url, &second]).await;
    assert!(ok, "{said}");
    let (_, head) = git(&work, &["rev-parse", "FETCH_HEAD"]).await;
    assert_eq!(head, second, "the API and Git name the commit alike");
    let (ok, said) = git(&work, &["checkout", "--quiet", "FETCH_HEAD"]).await;
    assert!(ok, "{said}");
    assert_eq!(
        std::fs::read_to_string(work.join("lib/src/app.dart")).unwrap(),
        "void main() {}\n"
    );

    // A whole clone has the history, the branch and the tag, and Git finds
    // nothing wrong with the objects.
    let (ok, said) = git(&scratch, &["clone", "--quiet", &url, "clone"]).await;
    assert!(ok, "{said}");
    let clone = scratch.join("clone");
    let (_, log) = git(&clone, &["log", "--format=%H %an <%ae> %s"]).await;
    assert_eq!(
        log,
        format!(
            "{second} Ada <ada@example.com> Add the app\n{} Ada <ada@example.com> Start",
            s.first
        )
    );
    let (_, tagged) = git(&clone, &["rev-parse", "v1"]).await;
    assert_eq!(tagged, second);
    let (ok, said) = git(&clone, &["fsck", "--strict"]).await;
    assert!(ok, "{said}");

    // No password, a token that reads only the API, a Guest, a revoked token.
    let (ok, said) = git(
        &scratch,
        &["ls-remote", &format!("{}/ada/app.git", s.gitlab.url())],
    )
    .await;
    assert!(!ok && said.contains("could not read Username"), "{said}");
    let api_only = s.gitlab.personal_token(s.ada, &["read_api"], None);
    let url = git_url(&s.gitlab, "ada", &api_only, "ada/app");
    let (ok, said) = git(&scratch, &["ls-remote", &url]).await;
    assert!(!ok && said.contains("Authentication failed"), "{said}");
    let guest = s.gitlab.user("guest");
    s.gitlab.add_member(s.app, guest, Role::Guest);
    let guest_token = s.gitlab.personal_token(guest, &["read_repository"], None);
    let url = git_url(&s.gitlab, "guest", &guest_token, "ada/app");
    let (ok, said) = git(&scratch, &["ls-remote", &url]).await;
    assert!(!ok && said.contains("403"), "{said}");
    s.gitlab.revoke(&s.token);
    let url = git_url(&s.gitlab, "oauth2", &s.token, "ada/app");
    let (ok, said) = git(&scratch, &["ls-remote", &url]).await;
    assert!(!ok && said.contains("Authentication failed"), "{said}");

    let _ = std::fs::remove_dir_all(&scratch);
}
