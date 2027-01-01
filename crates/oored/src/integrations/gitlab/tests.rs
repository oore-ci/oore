//! A GitLab source against a loopback GitLab: token renewal, a scheduled
//! build during an outage, and disconnecting.

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use sqlx::SqlitePool;

use super::*;

const KEY: [u8; 32] = [7; 32];

/// Answers of the loopback GitLab, set by each test.
#[derive(Default)]
struct GitLab {
    token_status: AtomicU16,
    file_status: AtomicU16,
    /// Gets a permit when a token is asked for.
    token_asked: tokio::sync::Notify,
}

/// A source `src` on a loopback GitLab, whose OAuth token has expired, with
/// app `p1` and pipeline `pl1`.
async fn source() -> (SqlitePool, Arc<GitLab>) {
    let gitlab = Arc::new(GitLab {
        token_status: AtomicU16::new(200),
        file_status: AtomicU16::new(404),
        token_asked: tokio::sync::Notify::new(),
    });
    let answers = gitlab.clone();
    let app = axum::Router::new().fallback(move |request: Request| {
        let answers = answers.clone();
        async move {
            let path = request.uri().path().to_string();
            if path == "/oauth/token" {
                answers.token_asked.notify_one();
                let status = answers.token_status.load(Ordering::SeqCst);
                let body = serde_json::json!({
                    "access_token": "fresh", "refresh_token": "next", "expires_in": 7200,
                });
                return (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
            }
            if !signed_in(request.headers()) {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            if path == "/api/v4/user" {
                let user = serde_json::json!({ "id": 7, "username": "new-name" });
                return Json(user).into_response();
            }
            if path == "/api/v4/users" {
                let users = match request.uri().query() {
                    Some("username=someone-else") => {
                        serde_json::json!([{ "id": 9, "username": "someone-else" }])
                    }
                    _ => serde_json::json!([]),
                };
                return Json(users).into_response();
            }
            if path.contains("/repository/files/") {
                let status = answers.file_status.load(Ordering::SeqCst);
                return StatusCode::from_u16(status).unwrap().into_response();
            }
            let commit = serde_json::json!({ "id": "a".repeat(40), "title": "Fix login" });
            Json(commit).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let pool = crate::store::test_db::pool_with_sql(&[
        "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
         VALUES ('u1', 'a@example.com', 'u1', 'owner', 0, 0)",
        "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
         VALUES ('src', 'gitlab', '', 'oauth_app', 'u1', 0, 0)",
        "INSERT INTO integration_installations (id, integration_id, external_id, account_name, \
           account_type, created_at, updated_at) VALUES ('ins', 'src', '1', 'acme', 'group', 0, 0)",
        "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, \
           default_branch, html_url, created_at, updated_at) \
         VALUES ('repo', 'ins', '42', 'acme/app', 'main', \
           'https://gitlab.example.com/acme/app', 0, 0)",
        "INSERT INTO projects (id, name, repository_id, default_branch, created_by, created_at, updated_at) \
         VALUES ('p1', 'Kite', 'repo', 'main', 'u1', 0, 0)",
        "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
         VALUES ('pl1', 'p1', 'Android', 0, 0)",
    ])
    .await;
    sqlx::query("UPDATE integrations SET host_url = ?1")
        .bind(&host)
        .execute(&pool)
        .await
        .unwrap();
    for (kind, value) in [
        ("access_token", "expired"),
        ("refresh_token", "old"),
        ("oauth_client_id", "id"),
        ("oauth_client_secret", "secret"),
    ] {
        let sealed = crypto::encrypt(value, &KEY).unwrap();
        upsert_credential(&pool, "src", kind, &sealed, Some(1), 0)
            .await
            .unwrap();
    }
    (pool, gitlab)
}

fn signed_in(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .is_some_and(|value| value == "Bearer fresh")
}

async fn status(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT status FROM integrations WHERE id = 'src'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_outage_keeps_the_source_on_and_a_refusal_turns_it_off() {
    let (pool, gitlab) = source().await;
    gitlab.token_status.store(503, Ordering::SeqCst);
    let (code, _) = access_token(&pool, &KEY, "src").await.unwrap_err();
    assert_eq!(code, StatusCode::BAD_GATEWAY);
    assert_eq!(status(&pool).await, "active");

    gitlab.token_status.store(200, Ordering::SeqCst);
    assert_eq!(access_token(&pool, &KEY, "src").await.unwrap(), "fresh");

    let (pool, gitlab) = source().await;
    gitlab.token_status.store(400, Ordering::SeqCst);
    let (code, _) = access_token(&pool, &KEY, "src").await.unwrap_err();
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(status(&pool).await, "error");
}

#[tokio::test]
async fn a_renewal_is_stored_even_if_the_reader_leaves() {
    let (pool, gitlab) = source().await;
    tokio::select! {
        biased;
        () = gitlab.token_asked.notified() => {}
        _ = access_token(&pool, &KEY, "src") => panic!("GitLab was not asked"),
    }
    // The next reader waits for that renewal instead of using the old token again.
    gitlab.token_status.store(400, Ordering::SeqCst);
    assert_eq!(access_token(&pool, &KEY, "src").await.unwrap(), "fresh");
}

#[tokio::test]
async fn reading_a_pipeline_file_renews_an_expired_token() {
    let (pool, _gitlab) = source().await;
    let file =
        crate::repository_workflows::load_pipeline_file(&pool, &KEY, "p1", ".oore.yaml", None)
            .await
            .unwrap();
    assert!(matches!(
        file,
        Some(crate::repository_workflows::PipelineFile::Missing)
    ));
}

#[tokio::test]
async fn a_scheduled_build_waits_until_its_pipeline_file_can_be_read() {
    let (pool, gitlab) = source().await;
    let schedule: oore_contract::ScheduleTrigger =
        serde_json::from_value(serde_json::json!({ "cron": "0 3 * * *" })).unwrap();
    gitlab.file_status.store(500, Ordering::SeqCst);
    let (code, _) = crate::builds::create_scheduled_build(&pool, &KEY, "pl1", &schedule)
        .await
        .unwrap_err();
    // The schedule tries again after a server error.
    assert!(code.is_server_error());

    gitlab.file_status.store(404, Ordering::SeqCst);
    crate::builds::create_scheduled_build(&pool, &KEY, "pl1", &schedule)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_source_that_started_builds_can_be_disconnected() {
    let (pool, _gitlab) = source().await;
    for sql in [
        "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
         VALUES ('w1', 'src', 'd1', 'push', '{}', 0)",
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
           webhook_id, queued_at, created_at, updated_at) \
         VALUES ('b1', 'p1', 'pl1', 1, 'succeeded', 'webhook', 'w1', 0, 0, 0)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    record_credential_health(&pool, "src", "oauth_app", "refresh_failed")
        .await
        .unwrap();
    assert!(
        crate::integrations::delete_integration_records(&pool, "src")
            .await
            .unwrap()
    );
    assert_eq!(open_incidents(&pool).await, 0, "nobody can repair it now");
    let webhook: Option<String> =
        sqlx::query_scalar("SELECT webhook_id FROM builds WHERE id = 'b1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(webhook, None);
}

async fn open_incidents(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM operator_incidents WHERE status = 'open'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_request_that_meets_an_ended_token_goes_again_with_the_renewed_one() {
    let (pool, gitlab) = source().await;
    // Oore's clock says the token is good for another day.
    sqlx::query("UPDATE integration_credentials SET expires_at = ?1")
        .bind(now_unix() + 86_400)
        .execute(&pool)
        .await
        .unwrap();
    let host: String = sqlx::query_scalar("SELECT host_url FROM integrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    let commit = async || {
        resolve_branch_commit(&pool, &KEY, "src", &host, "oauth_app", "42", "main", true).await
    };
    assert_eq!(commit().await.unwrap().sha, "a".repeat(40));
    assert_eq!(saved_token(&pool).await, "fresh");

    // While GitLab cannot renew it, the 401 stands and the source stays on.
    let sealed = crypto::encrypt("expired", &KEY).unwrap();
    sqlx::query("UPDATE integration_credentials SET encrypted_value = ?1 WHERE credential_type = 'access_token'")
        .bind(sealed)
        .execute(&pool)
        .await
        .unwrap();
    gitlab.token_status.store(503, Ordering::SeqCst);
    assert!(commit().await.is_err());
    assert_eq!(status(&pool).await, "active");
}

/// The saved access token of `src`.
async fn saved_token(pool: &SqlitePool) -> String {
    let sealed: String = sqlx::query_scalar(
        "SELECT encrypted_value FROM integration_credentials \
         WHERE integration_id = 'src' AND credential_type = 'access_token'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    crypto::decrypt(&sealed, &KEY).unwrap()
}

#[tokio::test]
async fn one_forbidden_project_does_not_turn_the_source_off() {
    let (pool, _gitlab) = source().await;
    let sent = Sent {
        encryption_key: &KEY,
        token: "fresh",
    };
    let classify = async |code| {
        classify_authenticated_gitlab_response(&pool, "src", "oauth_app", sent, code).await
    };
    assert_eq!(classify(StatusCode::FORBIDDEN).await.unwrap(), None);
    assert_eq!(status(&pool).await, "active");
    // Nor does a 401 while `GET /user` still takes the token.
    assert_eq!(classify(StatusCode::UNAUTHORIZED).await.unwrap(), None);
    assert_eq!(status(&pool).await, "active");
}

#[tokio::test]
async fn a_refused_oauth_token_is_renewed_once_before_the_source_is_turned_off() {
    let (pool, gitlab) = source().await;
    let sent = Sent {
        encryption_key: &KEY,
        token: "expired",
    };
    let classify = async || {
        let code = StatusCode::UNAUTHORIZED;
        classify_authenticated_gitlab_response(&pool, "src", "oauth_app", sent, code).await
    };
    // GitLab refuses `expired` at `GET /user` too, and renews it.
    assert_eq!(classify().await.unwrap(), None);
    assert_eq!(status(&pool).await, "active");
    assert_eq!(saved_token(&pool).await, "fresh");

    // A late 401 for the old token finds the new pair and spends no refresh
    // token: GitLab would refuse this one.
    gitlab.token_status.store(400, Ordering::SeqCst);
    assert_eq!(classify().await.unwrap(), None);
    assert_eq!(status(&pool).await, "active");

    // A token GitLab refuses and will not renew turns the source off.
    let (pool, gitlab) = source().await;
    gitlab.token_status.store(400, Ordering::SeqCst);
    let classify = async || {
        let code = StatusCode::UNAUTHORIZED;
        classify_authenticated_gitlab_response(&pool, "src", "oauth_app", sent, code).await
    };
    assert!(classify().await.unwrap().is_some());
    assert_eq!(status(&pool).await, "error");
}

#[tokio::test]
async fn a_late_refusal_of_a_replaced_personal_token_leaves_the_source_on() {
    let (pool, _gitlab) = source().await;
    let classify = async |token| {
        let sent = Sent {
            encryption_key: &KEY,
            token,
        };
        let code = StatusCode::UNAUTHORIZED;
        classify_authenticated_gitlab_response(&pool, "src", "personal_token", sent, code).await
    };
    // The source has the token `expired`. GitLab refuses it and `old`.
    assert_eq!(classify("old").await.unwrap(), None);
    assert_eq!(status(&pool).await, "active");
    assert!(classify("expired").await.unwrap().is_some());
    assert_eq!(status(&pool).await, "error");
}

#[tokio::test]
async fn an_expiry_warning_stays_until_the_token_is_checked_again() {
    let (pool, _gitlab) = source().await;
    let open = async || -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM operator_incidents WHERE status = 'open'")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    record_credential_health(&pool, "src", "personal_token", "expiring")
        .await
        .unwrap();
    let sent = Sent {
        encryption_key: &KEY,
        token: "fresh",
    };
    classify_authenticated_gitlab_response(&pool, "src", "personal_token", sent, StatusCode::OK)
        .await
        .unwrap();
    assert_eq!(open().await, 1);

    // The daily check, after someone replaced the token.
    record_credential_health(&pool, "src", "personal_token", "valid")
        .await
        .unwrap();
    assert_eq!(open().await, 0);
}

/// Reconnects `src` as GitLab user `new-name` with these accounts saved,
/// oldest first; returns the outcome and the accounts saved after it.
async fn reconnect(saved: &[(&str, &str)]) -> (Result<(), String>, Vec<(String, String)>) {
    let (pool, _gitlab) = source().await;
    for (at, (id, name)) in saved.iter().enumerate() {
        // `ins` holds the linked repository, so it is always the first.
        sqlx::query(
            "INSERT INTO integration_installations (id, integration_id, external_id, account_name, \
               created_at, updated_at) VALUES (?1, 'src', ?2, ?2, ?3, ?3) \
             ON CONFLICT(id) DO UPDATE SET external_id = ?2, account_name = ?2, \
               created_at = ?3, updated_at = ?3",
        )
        .bind(id)
        .bind(name)
        .bind(at as i64)
        .execute(&pool)
        .await
        .unwrap();
    }
    let result = exchange_gitlab_code(&pool, &KEY, "code", "src", "https://ci.example.com").await;
    let accounts = sqlx::query_as(
        "SELECT id, account_name FROM integration_installations \
         WHERE account_name = external_id ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    (result, accounts)
}

fn accounts(saved: &[(&str, &str)]) -> Vec<(String, String)> {
    saved
        .iter()
        .map(|(id, name)| (id.to_string(), name.to_string()))
        .collect()
}

#[tokio::test]
async fn a_source_reconnects_after_its_gitlab_user_was_renamed() {
    let (result, saved) = reconnect(&[("ins", "old-name")]).await;
    result.unwrap();
    assert_eq!(saved, accounts(&[("ins", "new-name")]));

    // Another account still has the saved name.
    let (result, saved) = reconnect(&[("ins", "someone-else")]).await;
    assert!(result.unwrap_err().contains("connected as 'someone-else'"));
    assert_eq!(saved, accounts(&[("ins", "someone-else")]));
}

#[tokio::test]
async fn a_source_with_two_saved_accounts_reconnects() {
    let (result, saved) = reconnect(&[("ins", UNKNOWN_OAUTH_ACCOUNT)]).await;
    result.unwrap();
    assert_eq!(saved, accounts(&[("ins", "new-name")]));

    for older in [UNKNOWN_OAUTH_ACCOUNT, "someone-else"] {
        let both = [("ins", older), ("ins2", "new-name")];
        let (result, saved) = reconnect(&both).await;
        result.unwrap();
        assert_eq!(saved, accounts(&both));
    }
}

type Pieces = tokio::sync::mpsc::UnboundedSender<Result<&'static str, std::io::Error>>;

/// Starts a loopback server that answers with the pieces the sender gives it.
async fn piece_server() -> (url::Url, Pieces) {
    let (sender, pieces) = tokio::sync::mpsc::unbounded_channel();
    let body = Arc::new(std::sync::Mutex::new(Some(Body::from_stream(
        tokio_stream::wrappers::UnboundedReceiverStream::new(pieces),
    ))));
    let app = axum::Router::new()
        .fallback(move || async move { body.lock().unwrap().take().unwrap().into_response() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url.parse().unwrap(), sender)
}

#[tokio::test(start_paused = true)]
async fn a_git_transfer_lasts_while_gitlab_keeps_sending() {
    // The clock moves only where the test says so: a blocking task keeps it
    // from jumping ahead while an answer is on its way.
    let (_clock, held) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || held.recv());

    // Reads one piece that GitLab sends after so many seconds.
    async fn piece(
        response: &mut reqwest::Response,
        sender: &Pieces,
        seconds: u64,
    ) -> reqwest::Result<Option<axum::body::Bytes>> {
        let send = async {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            // The client may have given up.
            let _ = sender.send(Ok("pack"));
        };
        tokio::join!(response.chunk(), send).0
    }
    let transfer = async |limit| {
        let (url, sender) = piece_server().await;
        sender.send(Ok("pack")).unwrap();
        let request = git_transfer(Method::POST, url, Duration::from_secs(limit)).unwrap();
        let mut response = request.send().await.unwrap();
        assert_eq!(response.chunk().await.unwrap().unwrap(), "pack");
        (response, sender)
    };

    // An hour, in which every pause is longer than an API call may take.
    let (mut response, sender) = transfer(3700).await;
    for _ in 0..60 {
        let read = piece(&mut response, &sender, 60).await.unwrap();
        assert_eq!(read.unwrap(), "pack");
    }
    // Then the time limit of the build.
    let error = piece(&mut response, &sender, 110).await.unwrap_err();
    assert!(error.is_timeout(), "{error:?}");

    // Stuck.
    let (mut response, sender) = transfer(3700).await;
    let error = piece(&mut response, &sender, 121).await.unwrap_err();
    assert!(error.is_timeout(), "{error:?}");

    // API calls keep their short limit.
    let (url, sender) = piece_server().await;
    sender.send(Ok("json")).unwrap();
    let request = gitlab_http_client().unwrap().get(url);
    let mut response = request.send().await.unwrap();
    response.chunk().await.unwrap();
    let error = piece(&mut response, &sender, 16).await.unwrap_err();
    assert!(error.is_timeout(), "{error:?}");
}
