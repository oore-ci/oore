//! The Firebase project an app reports to, connected once per app: a service
//! account and the app's Android and iOS Firebase app IDs. `version_use`
//! reads Crashlytics with it.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use oore_contract::{
    FirebaseAppChoice, FirebaseAppRead, ListFirebaseAppsResponse, ProjectFirebaseApp,
    ProjectFirebaseConnection, ProjectFirebaseResponse, UpdateProjectFirebaseRequest,
};
use oore_google_play::crashlytics::{CRASHLYTICS_SCOPE, app_platform};
use serde::Deserialize;
use sqlx::{FromRow, SqlitePool};
use tracing::info;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::ProjectPermission;
use crate::secrets::{resolve_secret_value, secret_name};
use crate::store_connections::{account_reference, describe_account, require_project};
use crate::store_problem::NotConnected;
use crate::util::{ApiFailure, ApiResult, bad_request, now_unix, store_error};

pub(crate) const ANDROID: &str = "android";
pub(crate) const IOS: &str = "ios";
const LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// The service account key that `reference` points at.
pub(crate) async fn account_key(
    state: &AppState,
    project_id: &str,
    reference: &str,
) -> anyhow::Result<zeroize::Zeroizing<String>> {
    resolve_secret_value(
        &state.db,
        &state.encryption_key,
        project_id,
        None,
        reference,
    )
    .await
    .and_then(|key| {
        key.ok_or_else(|| NotConnected("The service account key is no longer stored".into()).into())
    })
    .map(zeroize::Zeroizing::new)
}

/// A token that reads Crashlytics, and whose it is, from the service account
/// that `reference` points at.
pub(crate) async fn access_token(
    state: &AppState,
    http: &reqwest::Client,
    project_id: &str,
    reference: &str,
) -> (Option<String>, anyhow::Result<String>) {
    let key = match account_key(state, project_id, reference).await {
        Ok(key) => key,
        Err(error) => return (None, Err(error)),
    };
    let email = oore_google_play::service_account_email(&key).ok();
    let token = oore_google_play::access_token_with_scope(http, &key, CRASHLYTICS_SCOPE).await;
    (email, token)
}

#[derive(Debug, FromRow)]
struct SavedApp {
    platform: String,
    app_id: String,
    read_at: Option<i64>,
    error: Option<String>,
    next_read_at: i64,
    reading_since: Option<i64>,
    checked_at: Option<i64>,
    problem: Option<String>,
}

impl SavedApp {
    fn shown(self, now: i64) -> ProjectFirebaseApp {
        ProjectFirebaseApp {
            status: crate::store_problem::status(
                crate::version_use::is_reading(self.next_read_at, self.reading_since, now),
                self.checked_at,
                self.problem.as_deref(),
            ),
            platform: self.platform,
            app_id: self.app_id,
            read_at: self.read_at,
            error: self.error,
        }
    }
}

/// How the last read of every connected app went, for the pages that watch
/// over all of them. `member` limits it to the projects of one person.
pub(crate) async fn reads(
    pool: &SqlitePool,
    member: Option<&String>,
    now: i64,
) -> sqlx::Result<Vec<FirebaseAppRead>> {
    #[derive(FromRow)]
    struct Found {
        project_id: String,
        project_name: String,
        #[sqlx(flatten)]
        app: SavedApp,
    }
    let found: Vec<Found> = sqlx::query_as(
        "SELECT f.project_id, p.name AS project_name, f.platform, f.app_id, f.read_at, f.error, \
           f.next_read_at, f.reading_since, f.checked_at, f.problem \
         FROM firebase_apps f JOIN projects p ON p.id = f.project_id \
         WHERE ?1 IS NULL OR EXISTS (SELECT 1 FROM project_members pm \
           WHERE pm.project_id = f.project_id AND pm.user_id = ?1) \
         ORDER BY p.name COLLATE NOCASE, f.platform",
    )
    .bind(member)
    .fetch_all(pool)
    .await?;
    Ok(found
        .into_iter()
        .map(|row| {
            let app = row.app.shown(now);
            FirebaseAppRead {
                project_id: row.project_id,
                project_name: row.project_name,
                platform: app.platform,
                app_id: app.app_id,
                status: app.status,
            }
        })
        .collect())
}

type Saved = (String, i64, Vec<ProjectFirebaseApp>);

/// The account's reference, when it was saved, and the apps.
async fn load_saved(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Option<Saved>> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT service_account_secret, updated_at FROM project_firebase WHERE project_id = ?1",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    let Some((reference, updated_at)) = row else {
        return Ok(None);
    };
    let apps: Vec<SavedApp> = sqlx::query_as(
        "SELECT platform, app_id, read_at, error, next_read_at, reading_since, checked_at, \
           problem FROM firebase_apps \
         WHERE project_id = ?1 ORDER BY platform",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let now = now_unix();
    let apps = apps.into_iter().map(|app| app.shown(now)).collect();
    Ok(Some((reference, updated_at, apps)))
}

async fn load_connection(
    state: &AppState,
    project_id: &str,
) -> anyhow::Result<Option<ProjectFirebaseConnection>> {
    let Some((reference, updated_at, apps)) = load_saved(&state.db, project_id).await? else {
        return Ok(None);
    };
    let account = describe_account(state, project_id, &reference).await?;
    Ok(Some(ProjectFirebaseConnection {
        service_account_secret_present: account.credential_id.is_some(),
        service_account_secret: account.name,
        credential_id: account.credential_id,
        account: account.email,
        shared: account.shared,
        apps,
        updated_at,
    }))
}

async fn respond(state: &AppState, project_id: String) -> ApiResult<ProjectFirebaseResponse> {
    let connection = load_connection(state, &project_id)
        .await
        .map_err(|e| store_error("Failed to load the Firebase connection", e))?;
    Ok(Json(ProjectFirebaseResponse {
        project_id,
        connection,
    }))
}

/// What to save, checked for form.
#[derive(Debug, PartialEq, Eq)]
struct Connection {
    /// Platform and Firebase app ID.
    apps: Vec<(&'static str, String)>,
}

impl Connection {
    fn from_request(request: &UpdateProjectFirebaseRequest) -> Result<Self, ApiFailure> {
        let mut apps = Vec::new();
        for (platform, app_id) in [
            (ANDROID, &request.android_app_id),
            (IOS, &request.ios_app_id),
        ] {
            let app_id = app_id.as_deref().unwrap_or_default().trim().to_string();
            if app_id.is_empty() {
                continue;
            }
            if app_platform(&app_id) != Some(platform) {
                return Err(bad_request(
                    "invalid_input",
                    format!(
                        "{platform}_app_id must be a Firebase app ID such as \
                         1:1234567890:{platform}:321abc456def7890, from Project settings in the \
                         Firebase console"
                    ),
                ));
            }
            apps.push((platform, app_id));
        }
        if apps.is_empty() {
            return Err(bad_request(
                "invalid_input",
                "Send android_app_id, ios_app_id or both",
            ));
        }
        Ok(Self { apps })
    }
}

/// Save the connection. An app that stays keeps its numbers until the next
/// read, which is due at once.
async fn save(
    pool: &SqlitePool,
    project_id: &str,
    account: &str,
    connection: &Connection,
    user_id: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO project_firebase \
           (project_id, service_account_secret, updated_by, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?4) \
         ON CONFLICT (project_id) DO UPDATE SET \
           service_account_secret = excluded.service_account_secret, \
           updated_by = excluded.updated_by, updated_at = excluded.updated_at",
    )
    .bind(project_id)
    .bind(account)
    .bind(user_id)
    .bind(now_unix())
    .execute(&mut *tx)
    .await?;
    for platform in [ANDROID, IOS] {
        let app_id = connection
            .apps
            .iter()
            .find_map(|(each, app_id)| (*each == platform).then_some(app_id));
        sqlx::query(
            "DELETE FROM firebase_apps \
             WHERE project_id = ?1 AND platform = ?2 AND app_id IS NOT ?3",
        )
        .bind(project_id)
        .bind(platform)
        .bind(app_id)
        .execute(&mut *tx)
        .await?;
        if let Some(app_id) = app_id {
            sqlx::query(
                "INSERT INTO firebase_apps (project_id, platform, app_id) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (project_id, platform) DO UPDATE SET \
                   error = NULL, problem = NULL, next_read_at = 0",
            )
            .bind(project_id)
            .bind(platform)
            .bind(app_id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await
}

async fn audit(state: &AppState, auth: &AuthUser, action: &str, project_id: &str, secret: &str) {
    let details = serde_json::json!({
        "service_account_secret": secret,
        "updated_by": &auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        &state.db,
        Some(&auth.0.user_id),
        action,
        "project",
        Some(project_id),
        Some(&details),
    )
    .await;
}

/// `GET /v1/projects/{project_id}/firebase`
pub async fn get_project_firebase(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ProjectFirebaseResponse> {
    require_project(&state, &auth, &project_id, ProjectPermission::Read).await?;
    respond(&state, project_id).await
}

/// `PUT /v1/projects/{project_id}/firebase`
pub async fn update_project_firebase(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateProjectFirebaseRequest>,
) -> ApiResult<ProjectFirebaseResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    let connection = Connection::from_request(&request)?;
    let account = account_reference(
        &state.db,
        &project_id,
        request.credential_id.as_deref(),
        request.service_account_secret.as_deref(),
    )
    .await?;
    let described = describe_account(&state, &project_id, &account)
        .await
        .map_err(|e| store_error("Failed to read the service account", e))?;
    if described.credential_id.is_some() && described.email.is_none() {
        return Err(bad_request(
            "invalid_credential",
            format!("{} is not a Google service account key", described.name),
        ));
    }
    save(
        &state.db,
        &project_id,
        &account,
        &connection,
        &auth.0.user_id,
    )
    .await
    .map_err(|e| store_error("Failed to save the Firebase connection", e))?;
    // The apps are read at once; each one's status says how that went.
    state.events.store_changed(&project_id, true);
    crate::version_use::wake();
    audit(
        &state,
        &auth,
        "project_firebase_connected",
        &project_id,
        &described.name,
    )
    .await;
    info!(%project_id, actor = %auth.0.email, "connected Firebase");
    respond(&state, project_id).await
}

#[derive(Debug, Deserialize)]
pub struct FirebaseAppsQuery {
    pub credential_id: String,
}

/// `GET /v1/projects/{project_id}/firebase/apps`
pub async fn list_project_firebase_apps(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Query(query): Query<FirebaseAppsQuery>,
) -> ApiResult<ListFirebaseAppsResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    let account =
        account_reference(&state.db, &project_id, Some(&query.credential_id), None).await?;
    let http = reqwest::Client::builder()
        .connect_timeout(crate::crashes::CONNECT_TIMEOUT)
        .timeout(LIST_TIMEOUT)
        .build()
        .map_err(|e| store_error("Failed to ask Firebase", e))?;
    let (email, token) = access_token(&state, &http, &project_id, &account).await;
    let found = match token {
        Ok(token) => oore_google_play::firebase::list_apps(&http, &token).await,
        Err(error) => Err(error),
    };
    Ok(Json(match found {
        Ok(apps) => ListFirebaseAppsResponse {
            apps: apps
                .into_iter()
                .map(|app| FirebaseAppChoice {
                    platform: app.platform,
                    app_id: app.app_id,
                    identifier: app.identifier,
                    name: app.name,
                    firebase_project: app.project,
                })
                .collect(),
            problem: None,
        },
        Err(error) => ListFirebaseAppsResponse {
            apps: Vec::new(),
            problem: Some(crate::store_problem::explain("Firebase", email, &error)),
        },
    }))
}

/// `DELETE /v1/projects/{project_id}/firebase`
pub async fn delete_project_firebase(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ProjectFirebaseResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    let secret: Option<String> = sqlx::query_scalar(
        "DELETE FROM project_firebase WHERE project_id = ?1 RETURNING service_account_secret",
    )
    .bind(&project_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| store_error("Failed to disconnect Firebase", e))?;
    if let Some(secret) = secret {
        state.events.store_changed(&project_id, false);
        let secret = secret_name(&state.db, &secret)
            .await
            .map_err(|e| store_error("Failed to load the service account", e))?;
        audit(
            &state,
            &auth,
            "project_firebase_disconnected",
            &project_id,
            &secret,
        )
        .await;
    }
    respond(&state, project_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(android: Option<&str>, ios: Option<&str>) -> UpdateProjectFirebaseRequest {
        UpdateProjectFirebaseRequest {
            service_account_secret: Some("PLAY_KEY".into()),
            credential_id: None,
            android_app_id: android.map(str::to_string),
            ios_app_id: ios.map(str::to_string),
        }
    }

    fn connection(android: Option<&str>, ios: Option<&str>) -> Connection {
        Connection::from_request(&request(android, ios)).unwrap()
    }

    #[test]
    fn an_app_id_belongs_in_the_field_of_its_platform() {
        let both = connection(Some(" 1:42:android:ab "), Some("1:42:ios:cd"));
        assert_eq!(
            both.apps,
            [
                (ANDROID, "1:42:android:ab".to_string()),
                (IOS, "1:42:ios:cd".to_string())
            ]
        );
        assert_eq!(connection(Some("  "), Some("1:42:ios:cd")).apps.len(), 1);
        for (android, ios) in [
            (Some("1:42:ios:cd"), None),
            (None, Some("com.example.app")),
            (None, None),
        ] {
            assert!(Connection::from_request(&request(android, ios)).is_err());
        }
    }

    #[tokio::test]
    async fn saving_again_keeps_the_numbers_of_an_app_that_stays() {
        let pool = crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u1', 0, 0)",
        ])
        .await;
        let both = connection(Some("1:42:android:ab"), Some("1:42:ios:cd"));
        save(&pool, "p1", "s1", &both, "u1").await.unwrap();
        sqlx::query(
            "UPDATE firebase_apps SET versions_json = '[]', read_at = 5, error = 'x', next_read_at = 9",
        )
        .execute(&pool)
        .await
        .unwrap();

        let moved = connection(Some("1:42:android:ab"), Some("1:42:ios:ee"));
        save(&pool, "p1", "s1", &moved, "u1").await.unwrap();
        let app = |platform: &str, app_id: &str, read_at| ProjectFirebaseApp {
            platform: platform.into(),
            app_id: app_id.into(),
            read_at,
            error: None,
            // Read again at once, so nothing is said of the last read.
            status: oore_contract::StoreReadStatus {
                reading: true,
                ..Default::default()
            },
        };
        let (_, _, saved) = load_saved(&pool, "p1").await.unwrap().unwrap();
        assert_eq!(
            saved,
            [
                app(ANDROID, "1:42:android:ab", Some(5)),
                app(IOS, "1:42:ios:ee", None)
            ]
        );
        let due: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM firebase_apps WHERE next_read_at = 0")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(due, 2);

        save(
            &pool,
            "p1",
            "s1",
            &connection(None, Some("1:42:ios:ee")),
            "u1",
        )
        .await
        .unwrap();
        let (_, _, saved) = load_saved(&pool, "p1").await.unwrap().unwrap();
        assert_eq!(saved.len(), 1);
        let member = "u1".to_string();
        assert_eq!(
            reads(&pool, None, 5).await.unwrap()[0].app_id,
            "1:42:ios:ee"
        );
        assert!(reads(&pool, Some(&member), 5).await.unwrap().is_empty());
    }
}
