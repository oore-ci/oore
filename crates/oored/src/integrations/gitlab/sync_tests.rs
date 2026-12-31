//! Reading the projects of a GitLab source, and the checkouts its runners do
//! through Oore, against the GitLab stand-in.

use oore_fakes::Fault;
use oore_fakes::gitlab::{Commit, GitLab, Namespace};
use sqlx::SqlitePool;

use super::*;
use crate::store::test_db::{TestDaemon, pool_with_sql};
use crate::token::hash_token;

const KEY: [u8; 32] = [7; 32];

const SOURCE: &[&str] = &[
    "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
     VALUES ('u1', 'a@example.com', 'u1', 'owner', 0, 0)",
    "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
     VALUES ('src', 'gitlab', '', 'personal_token', 'u1', 0, 0)",
    "INSERT INTO integration_installations (id, integration_id, external_id, account_name, \
       account_type, created_at, updated_at) VALUES ('ins', 'src', '1', 'ada', 'user', 0, 0)",
];

/// Points `src` at the stand-in, with a token of `user`, and reads its projects.
async fn connect(pool: &SqlitePool, gitlab: &GitLab, user: u64) {
    sqlx::query("UPDATE integrations SET host_url = ?1")
        .bind(gitlab.url())
        .execute(pool)
        .await
        .unwrap();
    let token = gitlab.personal_token(user, &["read_api", "read_repository"], None);
    let sealed = crypto::encrypt(&token, &KEY).unwrap();
    upsert_credential(pool, "src", "access_token", &sealed, None, 0)
        .await
        .unwrap();
    sync(pool).await.unwrap();
}

/// What pressing "Sync" does. Returns the code of a failure.
async fn sync(pool: &SqlitePool) -> Result<(), String> {
    match perform_sync_installations(pool, &KEY, "src").await {
        Ok(_) => Ok(()),
        Err((_, body)) => Err(body.0.code),
    }
}

/// Makes the app `p1`, with the pipeline `pl1`, from the repository `name`.
async fn link_app(pool: &SqlitePool, name: &str) {
    sqlx::query(
        "INSERT INTO projects (id, name, repository_id, created_by, created_at, updated_at) \
         SELECT 'p1', 'Kite', id, 'u1', 0, 0 FROM integration_repositories WHERE full_name = ?1",
    )
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
         VALUES ('pl1', 'p1', 'Android', 0, 0)",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn add_build(pool: &SqlitePool, id: &str, number: i64, status: &str, runner: Option<&str>) {
    sqlx::query(
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
           config_snapshot, runner_id, queued_at, created_at, updated_at) \
         SELECT ?1, 'p1', 'pl1', ?2, ?3, 'manual', \
           json_object('repository_id', repository_id), ?4, 0, 0, 0 FROM projects",
    )
    .bind(id)
    .bind(number)
    .bind(status)
    .bind(runner)
    .execute(pool)
    .await
    .unwrap();
}

async fn repositories(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM integration_repositories")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn app_has_a_source(pool: &SqlitePool) -> bool {
    sqlx::query_scalar("SELECT repository_id IS NOT NULL FROM projects WHERE id = 'p1'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_sync_that_fails_midway_takes_no_repository_away() {
    let gitlab = GitLab::start().await;
    let ada = gitlab.user("ada");
    // Two pages.
    for number in 0..104 {
        gitlab.project(Namespace::User(ada), &format!("app-{number:03}"));
    }
    let pool = pool_with_sql(SOURCE).await;
    connect(&pool, &gitlab, ada).await;
    link_app(&pool, "ada/app-000").await;
    assert_eq!(repositories(&pool).await, 104);

    let faults = &gitlab.served.shared.faults;
    let projects = || Fault::on("GET", "/api/v4/projects");
    for first_page_that_fails in [1, 0] {
        faults.plant(projects().times(first_page_that_fails));
        faults.plant(projects().reply(502, "Bad gateway").once());
        assert_eq!(sync(&pool).await, Err("gitlab_api_error".to_string()));
        assert_eq!(repositories(&pool).await, 104);
        assert!(app_has_a_source(&pool).await);
    }

    // A proxy in front of GitLab answers with its own page.
    faults.plant(projects().reply(200, "<html>Sign in</html>").once());
    assert_eq!(sync(&pool).await, Err("gitlab_parse_error".to_string()));
    assert_eq!(repositories(&pool).await, 104);
    assert!(app_has_a_source(&pool).await);

    sync(&pool).await.unwrap();
}

#[tokio::test]
async fn a_deleted_project_ends_its_waiting_builds_and_not_the_running_one() {
    let gitlab = GitLab::start().await;
    let ada = gitlab.user("ada");
    let app = gitlab.project(Namespace::User(ada), "app");
    let pool = pool_with_sql(SOURCE).await;
    connect(&pool, &gitlab, ada).await;
    link_app(&pool, "ada/app").await;
    add_build(&pool, "running", 1, "running", None).await;
    add_build(&pool, "waiting", 2, "queued", None).await;
    let status = async |id: &str| -> String {
        sqlx::query_scalar("SELECT status FROM builds WHERE id = ?1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    gitlab.delete_project(app);
    sync(&pool).await.unwrap();
    assert_eq!(status("running").await, "running");
    assert_eq!(status("waiting").await, "canceled");
    assert!(!app_has_a_source(&pool).await);
    // The running build still reads its repository from here.
    assert_eq!(repositories(&pool).await, 1);

    sqlx::query("UPDATE builds SET status = 'succeeded' WHERE id = 'running'")
        .execute(&pool)
        .await
        .unwrap();
    sync(&pool).await.unwrap();
    assert_eq!(repositories(&pool).await, 0);
}

/// A daemon with the runner `mac`, whose running build `b1` is of `ada/app`.
async fn daemon_with_a_running_build(gitlab: &GitLab) -> TestDaemon {
    let ada = gitlab.user("ada");
    for name in ["app", "other"] {
        let project = gitlab.project(Namespace::User(ada), name);
        let start = Commit::new("Start").put("README.md", "hi");
        gitlab.push(project, "main", start);
    }
    let daemon = TestDaemon::start(SOURCE).await;
    connect(&daemon.pool, gitlab, ada).await;
    link_app(&daemon.pool, "ada/app").await;
    for runner in ["mac", "linux"] {
        sqlx::query(
            "INSERT INTO runners (id, name, token_hash, status, capabilities, labels, created_at, updated_at) \
             VALUES (?1, ?1, ?2, 'online', '{}', '[]', 0, 0)",
        )
        .bind(runner)
        .bind(hash_token(runner))
        .execute(&daemon.pool)
        .await
        .unwrap();
    }
    add_build(&daemon.pool, "b1", 1, "running", Some("mac")).await;
    daemon
}

/// What Git asks first when `runner` clones, or with `git-receive-pack` when
/// it pushes. Returns the status and the error code.
async fn ask_refs(
    daemon: &TestDaemon,
    runner: &str,
    repository: &str,
    service: &str,
) -> (u16, String) {
    let path =
        format!("/v1/runners/{runner}/jobs/b1/gitlab/{repository}.git/info/refs?service={service}");
    let (status, answer) = daemon.request("GET", Some(runner), &path, None).await;
    let code = answer["code"].as_str().unwrap_or_default();
    (status, code.to_string())
}

#[tokio::test]
async fn a_build_can_fetch_its_own_repository_and_nothing_else() {
    let gitlab = GitLab::start().await;
    let daemon = daemon_with_a_running_build(&gitlab).await;
    let refused = (403, "checkout_path_forbidden".to_string());

    let fetch = "git-upload-pack";
    assert_eq!(ask_refs(&daemon, "mac", "ada/app", fetch).await.0, 200);
    assert_eq!(ask_refs(&daemon, "mac", "ada/other", fetch).await, refused);
    // Nor can it push.
    let push = "git-receive-pack";
    assert_eq!(ask_refs(&daemon, "mac", "ada/app", push).await, refused);
    // A push as Git sends it, so that only its path can be what is refused.
    let url = format!(
        "{}/v1/runners/mac/jobs/b1/gitlab/ada/app.git/git-receive-pack",
        daemon.base
    );
    let answer = daemon
        .client
        .post(url)
        .bearer_auth("mac")
        .header("content-type", "application/x-git-receive-pack-request")
        .send()
        .await
        .unwrap();
    let status = answer.status().as_u16();
    let answer: serde_json::Value = answer.json().await.unwrap_or_default();
    let code = answer["code"].as_str().unwrap_or_default().to_string();
    assert_eq!((status, code), refused);
}

#[tokio::test]
async fn a_checkout_is_only_for_the_runner_of_a_running_build() {
    let gitlab = GitLab::start().await;
    let daemon = daemon_with_a_running_build(&gitlab).await;
    let gone = (404, "checkout_not_found".to_string());

    let ask = async |runner| ask_refs(&daemon, runner, "ada/app", "git-upload-pack").await;
    assert_eq!(ask("mac").await.0, 200);
    assert_eq!(ask("linux").await, gone);
    sqlx::query("UPDATE builds SET status = 'canceled'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(ask("mac").await, gone);
}
