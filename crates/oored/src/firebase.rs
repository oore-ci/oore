//! The Firebase project an app reports to, connected once per app: a service
//! account and the app's Android and iOS Firebase app IDs. `version_use`
//! reads Crashlytics with it.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use chrono::Utc;
use oore_contract::{
    ProjectFirebaseApp, ProjectFirebaseConnection, ProjectFirebaseResponse,
    UpdateProjectFirebaseRequest,
};
use oore_google_play::crashlytics::{
    CRASHLYTICS_SCOPE, Crashlytics, CrashlyticsError, app_platform,
};
use sqlx::{FromRow, SqlitePool};
use tracing::info;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::ProjectPermission;
use crate::secrets::{resolve_secret_value, secret_name_visible};
use crate::store_connections::require_project;
use crate::util::{ApiFailure, ApiResult, bad_gateway, bad_request, now_unix, store_error};

pub(crate) const ANDROID: &str = "android";
pub(crate) const IOS: &str = "ios";
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Why Google does not let Oore read an app.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub message: String,
    /// The same read may work later without a change.
    pub transient: bool,
}

impl From<CrashlyticsError> for Refusal {
    fn from(error: CrashlyticsError) -> Self {
        Self {
            message: error.to_string(),
            transient: error.is_transient(),
        }
    }
}

/// A token that reads Crashlytics, from the service account in `secret`.
pub(crate) async fn access_token(
    state: &AppState,
    http: &reqwest::Client,
    project_id: &str,
    secret: &str,
) -> anyhow::Result<Result<String, Refusal>> {
    let Some(service_account) =
        resolve_secret_value(&state.db, &state.encryption_key, project_id, None, secret)
            .await?
            .map(zeroize::Zeroizing::new)
    else {
        return Ok(Err(Refusal {
            message: format!("The secret {secret} is not set"),
            transient: false,
        }));
    };
    let token =
        oore_google_play::access_token_with_scope(http, &service_account, CRASHLYTICS_SCOPE).await;
    Ok(token.map_err(|error| Refusal {
        transient: error.chain().any(|cause| cause.is::<reqwest::Error>()),
        message: format!("{error:#}"),
    }))
}

#[derive(Debug, FromRow)]
struct AppRow {
    platform: String,
    app_id: String,
    read_at: Option<i64>,
    error: Option<String>,
}

async fn load_connection(
    pool: &SqlitePool,
    project_id: &str,
) -> anyhow::Result<Option<ProjectFirebaseConnection>> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT service_account_secret, updated_at FROM project_firebase WHERE project_id = ?1",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    let Some((service_account_secret, updated_at)) = row else {
        return Ok(None);
    };
    let apps: Vec<AppRow> = sqlx::query_as(
        "SELECT platform, app_id, read_at, error FROM firebase_apps \
         WHERE project_id = ?1 ORDER BY platform",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(Some(ProjectFirebaseConnection {
        service_account_secret_present: secret_name_visible(
            pool,
            project_id,
            None,
            &service_account_secret,
        )
        .await?,
        service_account_secret,
        apps: apps
            .into_iter()
            .map(|app| ProjectFirebaseApp {
                platform: app.platform,
                app_id: app.app_id,
                read_at: app.read_at,
                error: app.error,
            })
            .collect(),
        updated_at,
    }))
}

async fn respond(state: &AppState, project_id: String) -> ApiResult<ProjectFirebaseResponse> {
    let connection = load_connection(&state.db, &project_id)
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
    secret: String,
    /// Platform and Firebase app ID.
    apps: Vec<(&'static str, String)>,
}

impl Connection {
    fn from_request(request: UpdateProjectFirebaseRequest) -> Result<Self, ApiFailure> {
        let secret = request.service_account_secret.trim().to_string();
        if let Err(error) = oore_contract::validate_secret_name(&secret) {
            return Err(bad_request(
                "invalid_secret_name",
                format!("service_account_secret {error}"),
            ));
        }
        let mut apps = Vec::new();
        for (platform, app_id) in [(ANDROID, request.android_app_id), (IOS, request.ios_app_id)] {
            let app_id = app_id.unwrap_or_default().trim().to_string();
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
        Ok(Self { secret, apps })
    }
}

/// Read each app once, so a connection that is saved is one that works.
async fn check(
    state: &AppState,
    project_id: &str,
    connection: &Connection,
) -> Result<(), ApiFailure> {
    let refused = |refusal: Refusal| {
        if refusal.transient {
            bad_gateway("firebase_unavailable", refusal.message)
        } else {
            bad_request("firebase_refused", refusal.message)
        }
    };
    let http = reqwest::Client::builder()
        .timeout(CHECK_TIMEOUT)
        .build()
        .map_err(|e| store_error("Failed to start the Crashlytics check", e))?;
    let token = access_token(state, &http, project_id, &connection.secret)
        .await
        .map_err(|e| store_error("Failed to read the service account secret", e))?
        .map_err(refused)?;
    for (platform, app_id) in &connection.apps {
        Crashlytics::new(&http, &token, app_id)
            .versions(crate::version_use::last_week(Utc::now()))
            .await
            .map_err(|error| {
                let mut refusal = Refusal::from(error);
                let name = if *platform == IOS { "iOS" } else { "Android" };
                refusal.message = format!("{name}: {}", refusal.message);
                refused(refusal)
            })?;
    }
    Ok(())
}

/// Save the connection. An app that stays keeps its numbers until the next
/// read, which is due at once.
async fn save(
    pool: &SqlitePool,
    project_id: &str,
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
    .bind(&connection.secret)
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
                 ON CONFLICT (project_id, platform) DO UPDATE SET error = NULL, next_read_at = 0",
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
    let connection = Connection::from_request(request)?;
    check(&state, &project_id, &connection).await?;
    save(&state.db, &project_id, &connection, &auth.0.user_id)
        .await
        .map_err(|e| store_error("Failed to save the Firebase connection", e))?;
    crate::version_use::wake();
    audit(
        &state,
        &auth,
        "project_firebase_connected",
        &project_id,
        &connection.secret,
    )
    .await;
    info!(%project_id, actor = %auth.0.email, "connected Firebase");
    respond(&state, project_id).await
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
            service_account_secret: " PLAY_KEY ".into(),
            android_app_id: android.map(str::to_string),
            ios_app_id: ios.map(str::to_string),
        }
    }

    fn connection(android: Option<&str>, ios: Option<&str>) -> Connection {
        Connection::from_request(request(android, ios)).unwrap()
    }

    #[test]
    fn an_app_id_belongs_in_the_field_of_its_platform() {
        let both = connection(Some(" 1:42:android:ab "), Some("1:42:ios:cd"));
        assert_eq!(both.secret, "PLAY_KEY");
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
            assert!(Connection::from_request(request(android, ios)).is_err());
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
        save(&pool, "p1", &both, "u1").await.unwrap();
        sqlx::query(
            "UPDATE firebase_apps SET versions_json = '[]', read_at = 5, error = 'x', next_read_at = 9",
        )
        .execute(&pool)
        .await
        .unwrap();

        let moved = connection(Some("1:42:android:ab"), Some("1:42:ios:ee"));
        save(&pool, "p1", &moved, "u1").await.unwrap();
        let app = |platform: &str, app_id: &str, read_at| ProjectFirebaseApp {
            platform: platform.into(),
            app_id: app_id.into(),
            read_at,
            error: None,
        };
        let saved = load_connection(&pool, "p1").await.unwrap().unwrap();
        assert!(!saved.service_account_secret_present);
        assert_eq!(
            saved.apps,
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

        save(&pool, "p1", &connection(None, Some("1:42:ios:ee")), "u1")
            .await
            .unwrap();
        let saved = load_connection(&pool, "p1").await.unwrap().unwrap();
        assert_eq!(saved.apps.len(), 1);
    }
}
