//! Store connections per app.
//!
//! An app connects Google Play and App Store Connect once: the service
//! account secret or stored App Store Connect key, and the package or bundle
//! ID. Its pipelines then only pick a track. A pipeline can still keep its own
//! credentials (a named Play secret, or `upload_with_signing_key` for App
//! Store Connect). Those are listed as overrides, also while the app has no
//! connection: that is how `oore pipeline validate` knows they can
//! upload. Without a connection, pipelines keep working with their own
//! settings as before.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use oore_contract::{
    AppStoreConnectionTestResponse, GooglePlayCredentialsTestResponse, ProjectAppStoreConnection,
    ProjectGooglePlayConnection, ProjectStoreOverride, ProjectStoreUpload, ProjectStoresResponse,
    PublishStore, StoreProblem, StoreProblemCode, StoreReadStatus,
    UpdateProjectAppStoreConnectionRequest, UpdateProjectGooglePlayConnectionRequest,
};
use sqlx::{FromRow, SqlitePool};
use tracing::{info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::app_store_connect::{AppStoreConnect, AscApi};
use crate::extractors::AuthUser;
use crate::project_rbac::{ProjectPermission, require_project_permission};
use crate::secrets::{
    resolve_secret_value, secret_name, visible_secret_id, visible_secret_version,
};
use crate::util::{ApiFailure, ApiResult, bad_request, not_found, now_unix, store_error};

const GOOGLE_PLAY: &str = "google_play";
const APP_STORE: &str = "app_store";

/// An app's Google Play connection, as uploads use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GooglePlayConnection {
    pub service_account_secret: String,
    pub package_name: Option<String>,
}

#[derive(Debug, FromRow)]
struct ConnectionRow {
    service_account_secret: Option<String>,
    app_store_connect_key_id: Option<String>,
    app_identifier: Option<String>,
    reports_bucket: Option<String>,
    last_check: Option<String>,
    last_check_fingerprint: Option<String>,
    updated_at: i64,
}

async fn load_row(
    pool: &SqlitePool,
    project_id: &str,
    store: &str,
) -> sqlx::Result<Option<ConnectionRow>> {
    sqlx::query_as::<_, ConnectionRow>(
        "SELECT service_account_secret, app_store_connect_key_id, app_identifier, \
                reports_bucket, last_check, last_check_fingerprint, updated_at \
         FROM project_store_connections WHERE project_id = ?1 AND store = ?2",
    )
    .bind(project_id)
    .bind(store)
    .fetch_optional(pool)
    .await
}

/// The Google Play connection of the pipeline's app.
pub(crate) async fn pipeline_google_play_connection(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> sqlx::Result<Option<GooglePlayConnection>> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT c.service_account_secret, c.app_identifier \
         FROM project_store_connections c JOIN pipelines p ON p.project_id = c.project_id \
         WHERE p.id = ?1 AND c.store = 'google_play' AND c.service_account_secret IS NOT NULL",
    )
    .bind(pipeline_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(service_account_secret, package_name)| GooglePlayConnection {
            service_account_secret,
            package_name,
        },
    ))
}

pub(crate) async fn require_project(
    state: &AppState,
    auth: &AuthUser,
    project_id: &str,
    permission: ProjectPermission,
) -> Result<(), ApiFailure> {
    let role = crate::project_rbac::require_project_access(
        &state.db,
        &auth.0,
        project_id,
        ProjectPermission::Read,
    )
    .await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM projects WHERE id = ?1")
        .bind(project_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| store_error("Failed to load the app", e))?;
    if exists.is_none() {
        return Err(not_found("not_found", "App not found"));
    }
    require_project_permission(&role, permission)
}

/// An Android application ID such as `com.example.app`.
pub(crate) fn valid_package(package: &str) -> bool {
    package.len() <= 255
        && package.split('.').count() >= 2
        && package.split('.').all(|part| {
            part.chars()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic())
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// An Apple bundle ID such as `com.example.app`.
fn valid_bundle_id(bundle_id: &str) -> bool {
    !bundle_id.is_empty()
        && bundle_id.len() <= 155
        && bundle_id.contains('.')
        && bundle_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
}

/// The fingerprint a Google Play check is pinned to: the version of the
/// secret the name resolves to in the app's scope.
async fn play_fingerprint(
    pool: &SqlitePool,
    project_id: &str,
    secret: &str,
) -> anyhow::Result<Option<String>> {
    visible_secret_version(pool, project_id, None, secret).await
}

/// The fingerprint an App Store Connect check is pinned to: the key and
/// when it last changed.
async fn key_fingerprint(pool: &SqlitePool, key_id: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT id || ':' || updated_at FROM app_store_connect_keys WHERE id = ?1")
        .bind(key_id)
        .fetch_optional(pool)
        .await
}

async fn overrides(
    pool: &SqlitePool,
    project_id: &str,
    app_secret: &str,
    app_store: bool,
) -> sqlx::Result<Vec<ProjectStoreOverride>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT p.id, p.name, trim(json_extract(t.config, '$.service_account_secret')) \
         FROM pipeline_publish_targets t JOIN pipelines p ON p.id = t.pipeline_id \
         WHERE p.project_id = ?1 AND t.store = 'google_play' AND json_valid(t.config) \
           AND trim(COALESCE(json_extract(t.config, '$.service_account_secret'), '')) \
               NOT IN ('', ?2) \
         ORDER BY p.name, p.id",
    )
    .bind(project_id)
    .bind(app_secret)
    .fetch_all(pool)
    .await?;
    let mut found: Vec<_> = rows
        .into_iter()
        .map(
            |(pipeline_id, pipeline_name, secret)| ProjectStoreOverride {
                pipeline_id,
                pipeline_name,
                store: PublishStore::GooglePlay,
                detail: format!("Uses the secret {secret}"),
            },
        )
        .collect();
    // Without a connection, any key in a pipeline's iOS signing uploads.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.id, p.name FROM pipelines p \
         WHERE p.project_id = ?1 AND CASE WHEN ?2 THEN EXISTS ( \
             SELECT 1 FROM pipeline_publish_targets t \
             WHERE t.pipeline_id = p.id AND t.store = 'app_store' AND json_valid(t.config) \
               AND COALESCE(json_extract(t.config, '$.upload_with_signing_key'), 0) = 1) \
           ELSE EXISTS ( \
             SELECT 1 FROM pipeline_ios_signing_settings s \
             WHERE s.pipeline_id = p.id \
               AND (s.shared_api_key_id IS NOT NULL OR s.api_private_key_encrypted IS NOT NULL)) \
           END \
         ORDER BY p.name, p.id",
    )
    .bind(project_id)
    .bind(app_store)
    .fetch_all(pool)
    .await?;
    found.extend(
        rows.into_iter()
            .map(|(pipeline_id, pipeline_name)| ProjectStoreOverride {
                pipeline_id,
                pipeline_name,
                store: PublishStore::AppStore,
                detail: "Uses the key in its iOS signing".to_string(),
            }),
    );
    Ok(found)
}

async fn stores_response(
    state: &AppState,
    project_id: &str,
) -> anyhow::Result<ProjectStoresResponse> {
    let pool = &state.db;
    let google_play = match load_row(pool, project_id, GOOGLE_PLAY).await? {
        Some(row) => {
            let secret = row.service_account_secret.clone().unwrap_or_default();
            let account = describe_account(state, project_id, &secret).await?;
            let fingerprint = play_fingerprint(pool, project_id, &secret).await?;
            let last_check = row
                .last_check
                .as_deref()
                .filter(|_| fingerprint.is_some() && row.last_check_fingerprint == fingerprint)
                .and_then(|raw| {
                    serde_json::from_str::<GooglePlayCredentialsTestResponse>(raw).ok()
                });
            let tested = last_check
                .as_ref()
                .map(|check| (check.checked_at, check.problem.clone()));
            Some(ProjectGooglePlayConnection {
                service_account_secret: account.name,
                service_account_secret_present: account.credential_id.is_some(),
                credential_id: account.credential_id,
                account: account.email,
                shared: account.shared,
                status: read_status(
                    pool,
                    project_id,
                    GOOGLE_PLAY,
                    tested,
                    row.app_identifier.is_some(),
                )
                .await?,
                package_name: row.app_identifier,
                reports_bucket: row.reports_bucket,
                last_check,
                updated_at: row.updated_at,
            })
        }
        None => None,
    };
    let app_store = match load_row(pool, project_id, APP_STORE).await? {
        Some(row) => {
            let key_id = row.app_store_connect_key_id.clone().unwrap_or_default();
            match crate::app_store_connect_keys::load_summary(pool, &key_id).await? {
                Some(key) => {
                    let fingerprint = key_fingerprint(pool, &key_id).await?;
                    let last_check = row
                        .last_check
                        .as_deref()
                        .filter(|_| row.last_check_fingerprint == fingerprint)
                        .and_then(|raw| {
                            serde_json::from_str::<AppStoreConnectionTestResponse>(raw).ok()
                        });
                    let tested = last_check
                        .as_ref()
                        .map(|check| (check.checked_at, check.problem.clone()));
                    Some(ProjectAppStoreConnection {
                        key,
                        status: read_status(
                            pool,
                            project_id,
                            APP_STORE,
                            tested,
                            row.app_identifier.is_some(),
                        )
                        .await?,
                        bundle_id: row.app_identifier,
                        last_check,
                        updated_at: row.updated_at,
                    })
                }
                None => None,
            }
        }
        None => None,
    };
    let overrides = overrides(
        pool,
        project_id,
        google_play
            .as_ref()
            .map(|connection: &ProjectGooglePlayConnection| {
                connection.service_account_secret.as_str()
            })
            .unwrap_or_default(),
        app_store.is_some(),
    )
    .await?;
    Ok(ProjectStoresResponse {
        project_id: project_id.to_string(),
        google_play,
        app_store,
        overrides,
        uploads: uploads(pool, project_id).await?,
    })
}

async fn respond(state: &AppState, project_id: &str) -> ApiResult<ProjectStoresResponse> {
    stores_response(state, project_id)
        .await
        .map(Json)
        .map_err(|e| store_error("Failed to load the app's stores", e))
}

async fn audit(
    state: &AppState,
    auth: &AuthUser,
    action: &str,
    project_id: &str,
    details: serde_json::Value,
) {
    let details = details.to_string();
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

/// What a save does to the bucket with the account's reports.
#[derive(Clone, Copy)]
enum ReportsBucket<'a> {
    Keep,
    Forget,
    Set(&'a str),
}

impl<'a> ReportsBucket<'a> {
    fn requested(text: Option<&'a str>) -> Result<Self, ApiFailure> {
        match text.map(str::trim) {
            None => Ok(Self::Keep),
            Some("") => Ok(Self::Forget),
            Some(text) => oore_google_play::reports_bucket(text)
                .map(Self::Set)
                .ok_or_else(|| {
                    bad_request(
                        "invalid_reports_bucket",
                        "reports_bucket must be the Cloud Storage URI from Play Console, such as gs://pubsite_prod_rev_0123",
                    )
                }),
        }
    }
}

/// Save one connection. A changed credential or app forgets the last test.
#[allow(clippy::too_many_arguments)]
async fn save_connection(
    pool: &SqlitePool,
    project_id: &str,
    store: &str,
    service_account_secret: Option<&str>,
    app_store_connect_key_id: Option<&str>,
    app_identifier: Option<&str>,
    reports_bucket: ReportsBucket<'_>,
    user_id: &str,
) -> sqlx::Result<()> {
    let now = now_unix();
    sqlx::query(
        "INSERT INTO project_store_connections ( \
            id, project_id, store, service_account_secret, app_store_connect_key_id, \
            app_identifier, created_by, updated_by, created_at, updated_at, reports_bucket \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?8, ?9) \
         ON CONFLICT (project_id, store) DO UPDATE SET \
            last_check = CASE WHEN service_account_secret IS excluded.service_account_secret \
                               AND app_store_connect_key_id IS excluded.app_store_connect_key_id \
                               AND app_identifier IS excluded.app_identifier \
                              THEN last_check END, \
            last_check_fingerprint = CASE WHEN service_account_secret IS excluded.service_account_secret \
                               AND app_store_connect_key_id IS excluded.app_store_connect_key_id \
                               AND app_identifier IS excluded.app_identifier \
                              THEN last_check_fingerprint END, \
            service_account_secret = excluded.service_account_secret, \
            app_store_connect_key_id = excluded.app_store_connect_key_id, \
            app_identifier = excluded.app_identifier, \
            reports_bucket = CASE WHEN ?10 THEN reports_bucket ELSE excluded.reports_bucket END, \
            updated_by = excluded.updated_by, \
            updated_at = excluded.updated_at",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(project_id)
    .bind(store)
    .bind(service_account_secret)
    .bind(app_store_connect_key_id)
    .bind(app_identifier)
    .bind(user_id)
    .bind(now)
    .bind(match reports_bucket {
        ReportsBucket::Set(bucket) => Some(bucket),
        ReportsBucket::Keep | ReportsBucket::Forget => None,
    })
    .bind(matches!(reports_bucket, ReportsBucket::Keep))
    .execute(pool)
    .await?;
    Ok(())
}

/// Keep a test result on the saved connection when it tested what is saved.
async fn remember_check(
    pool: &SqlitePool,
    project_id: &str,
    store: &str,
    credential: &str,
    app_identifier: Option<&str>,
    fingerprint: Option<&str>,
    check: &str,
) {
    let Some(fingerprint) = fingerprint else {
        return;
    };
    let result = sqlx::query(
        "UPDATE project_store_connections SET last_check = ?1, last_check_fingerprint = ?2 \
         WHERE project_id = ?3 AND store = ?4 \
           AND COALESCE(service_account_secret, app_store_connect_key_id) = ?5 \
           AND app_identifier IS ?6",
    )
    .bind(check)
    .bind(fingerprint)
    .bind(project_id)
    .bind(store)
    .bind(credential)
    .bind(app_identifier)
    .execute(pool)
    .await;
    if let Err(error) = result {
        warn!(%error, project_id, store, "failed to save the store connection test");
    }
}

/// The stored secret a request means, by its id. A name with nothing stored
/// under it yet stays a name.
pub(crate) async fn account_reference(
    pool: &SqlitePool,
    project_id: &str,
    credential_id: Option<&str>,
    name: Option<&str>,
) -> Result<String, ApiFailure> {
    let id = credential_id.map(str::trim).filter(|id| !id.is_empty());
    let name = name.map(str::trim).unwrap_or_default();
    if id.is_none()
        && let Err(error) = oore_contract::validate_secret_name(name)
    {
        return Err(bad_request(
            "invalid_secret_name",
            format!("service_account_secret {error}"),
        ));
    }
    let found = visible_secret_id(pool, project_id, id.unwrap_or(name))
        .await
        .map_err(|e| store_error("Failed to find the service account", e))?;
    match (found, id) {
        (Some(found), _) => Ok(found),
        (None, None) => Ok(name.to_string()),
        (None, Some(_)) => Err(bad_request(
            "invalid_credential",
            "This app cannot use that credential, or it is no longer stored",
        )),
    }
}

/// Who a connection's account is, for people.
pub(crate) struct Account {
    pub name: String,
    pub credential_id: Option<String>,
    pub email: Option<String>,
    pub shared: bool,
}

pub(crate) async fn describe_account(
    state: &AppState,
    project_id: &str,
    reference: &str,
) -> anyhow::Result<Account> {
    let stored: Option<(String, String, String)> =
        match visible_secret_id(&state.db, project_id, reference).await? {
            Some(id) => {
                sqlx::query_as("SELECT id, name, scope FROM secrets WHERE id = ?1")
                    .bind(id)
                    .fetch_optional(&state.db)
                    .await?
            }
            None => None,
        };
    let Some((id, name, scope)) = stored else {
        return Ok(Account {
            name: reference.to_string(),
            credential_id: None,
            email: None,
            shared: false,
        });
    };
    // A key that does not decrypt is still named, so it can be replaced.
    let email = resolve_secret_value(&state.db, &state.encryption_key, project_id, None, &id)
        .await
        .ok()
        .flatten()
        .map(zeroize::Zeroizing::new)
        .and_then(|value| oore_google_play::service_account_email(&value).ok());
    Ok(Account {
        name,
        credential_id: Some(id),
        email,
        shared: scope == "instance",
    })
}

/// Pipelines whose saved Google Play settings name no account of their own.
async fn uploads(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Vec<ProjectStoreUpload>> {
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT p.id, p.name, t.enabled \
         FROM pipeline_publish_targets t JOIN pipelines p ON p.id = t.pipeline_id \
         WHERE p.project_id = ?1 AND t.store = 'google_play' AND json_valid(t.config) \
           AND trim(COALESCE(json_extract(t.config, '$.service_account_secret'), '')) = '' \
         ORDER BY p.name, p.id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(pipeline_id, pipeline_name, enabled)| ProjectStoreUpload {
            pipeline_id,
            pipeline_name,
            store: PublishStore::GooglePlay,
            enabled,
        })
        .collect())
}

async fn turn_on_uploads(pool: &SqlitePool, project_id: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE pipeline_publish_targets \
         SET enabled = 1, config = json_set(config, '$.enabled', json('true')), updated_at = ?2 \
         WHERE store = 'google_play' AND enabled = 0 AND json_valid(config) \
           AND trim(COALESCE(json_extract(config, '$.service_account_secret'), '')) = '' \
           AND pipeline_id IN (SELECT id FROM pipelines WHERE project_id = ?1)",
    )
    .bind(project_id)
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

/// What Oore last heard from the store: the newer of the connection's own
/// test and the reads of the app's numbers and releases.
async fn read_status(
    pool: &SqlitePool,
    project_id: &str,
    store: &str,
    tested: Option<(i64, Option<StoreProblem>)>,
    app_known: bool,
) -> sqlx::Result<StoreReadStatus> {
    let mut status = crate::store_vitals::store_status(pool, project_id, store).await?;
    if let Some((tested_at, problem)) = tested
        && status.checked_at.is_none_or(|read_at| read_at <= tested_at)
    {
        status.checked_at = Some(tested_at);
        // A key that works for uploads may still not read the numbers.
        if !status.reading && problem.is_some() {
            status.problem = problem;
        }
    }
    // Neither the connection nor any pipeline says which app to read.
    if !app_known && !status.reading && status.checked_at.is_none() && status.problem.is_none() {
        let name = if store == APP_STORE {
            "bundle ID"
        } else {
            "package name"
        };
        status.problem = Some(StoreProblem {
            code: StoreProblemCode::AppUnknown,
            message: format!("The app's {name} is missing"),
            detail: None,
            account: None,
            fix_url: None,
        });
    }
    Ok(status)
}

/// The account changed: what a store said about the old one is void, and
/// both stores are read again at once.
async fn account_changed(state: &AppState, project_id: &str) {
    if let Err(error) = crate::store_vitals::account_changed(state, Some(project_id)).await {
        warn!(%error, project_id, "failed to read the stores again after a change");
    }
}

/// `GET /v1/projects/{project_id}/stores`
pub async fn get_project_stores(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ProjectStoresResponse> {
    require_project(&state, &auth, &project_id, ProjectPermission::Read).await?;
    respond(&state, &project_id).await
}

/// `PUT /v1/projects/{project_id}/stores/google-play`
pub async fn update_project_google_play_connection(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateProjectGooglePlayConnectionRequest>,
) -> ApiResult<ProjectStoresResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    let secret = &account_reference(
        &state.db,
        &project_id,
        request.credential_id.as_deref(),
        request.service_account_secret.as_deref(),
    )
    .await?;
    let package = crate::util::trim_opt(request.package_name.clone());
    if package
        .as_deref()
        .is_some_and(|package| !valid_package(package))
    {
        return Err(bad_request(
            "invalid_package_name",
            "package_name must be an Android application id such as com.example.app",
        ));
    }
    let bucket = ReportsBucket::requested(request.reports_bucket.as_deref())?;
    let other_bucket = match bucket {
        ReportsBucket::Keep => false,
        ReportsBucket::Forget => true,
        ReportsBucket::Set(new) => load_row(&state.db, &project_id, GOOGLE_PLAY)
            .await
            .map_err(|e| store_error("Failed to load the Google Play connection", e))?
            .is_none_or(|row| row.reports_bucket.as_deref() != Some(new)),
    };
    save_connection(
        &state.db,
        &project_id,
        GOOGLE_PLAY,
        Some(secret),
        None,
        package.as_deref(),
        bucket,
        &auth.0.user_id,
    )
    .await
    .map_err(|e| store_error("Failed to save the Google Play connection", e))?;
    if other_bucket {
        crate::play_installs::forget(&state.db, &project_id)
            .await
            .map_err(|e| store_error("Failed to forget the old reports", e))?;
    }
    if request.turn_on_uploads == Some(true) {
        turn_on_uploads(&state.db, &project_id)
            .await
            .map_err(|e| store_error("Failed to turn uploads on", e))?;
    }
    account_changed(&state, &project_id).await;
    let saved_bucket = load_row(&state.db, &project_id, GOOGLE_PLAY)
        .await
        .map_err(|e| store_error("Failed to load the Google Play connection", e))?
        .and_then(|row| row.reports_bucket);
    let name = secret_name(&state.db, secret)
        .await
        .map_err(|e| store_error("Failed to load the service account", e))?;
    audit(
        &state,
        &auth,
        "project_store_connected",
        &project_id,
        serde_json::json!({
            "store": GOOGLE_PLAY,
            "service_account_secret": name,
            "package_name": package,
            "reports_bucket": saved_bucket,
            "updated_by": &auth.0.email,
        }),
    )
    .await;
    info!(project_id = %project_id, actor = %auth.0.email, "connected Google Play");
    respond(&state, &project_id).await
}

/// `DELETE /v1/projects/{project_id}/stores/google-play`
pub async fn delete_project_google_play_connection(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ProjectStoresResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    sqlx::query("DELETE FROM project_store_connections WHERE project_id = ?1 AND store = ?2")
        .bind(&project_id)
        .bind(GOOGLE_PLAY)
        .execute(&state.db)
        .await
        .map_err(|e| store_error("Failed to disconnect Google Play", e))?;
    account_changed(&state, &project_id).await;
    audit(
        &state,
        &auth,
        "project_store_disconnected",
        &project_id,
        serde_json::json!({ "store": GOOGLE_PLAY, "updated_by": &auth.0.email }),
    )
    .await;
    respond(&state, &project_id).await
}

/// `POST /v1/projects/{project_id}/stores/google-play/test`
pub async fn test_project_google_play_connection(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateProjectGooglePlayConnectionRequest>,
) -> ApiResult<GooglePlayCredentialsTestResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    let secret = &account_reference(
        &state.db,
        &project_id,
        request.credential_id.as_deref(),
        request.service_account_secret.as_deref(),
    )
    .await?;
    let requested_package = crate::util::trim_opt(request.package_name.clone());
    let package_name = match requested_package.clone() {
        Some(package) => Some(package),
        None => sqlx::query_scalar(
            "SELECT package_name FROM releases \
             WHERE project_id = ?1 AND store = 'google_play' AND package_name IS NOT NULL \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| store_error("Failed to load the app's package", e))?,
    };
    let fingerprint = play_fingerprint(&state.db, &project_id, secret)
        .await
        .map_err(|e| store_error("Failed to read the service account secret", e))?;
    let service_account =
        resolve_secret_value(&state.db, &state.encryption_key, &project_id, None, secret)
            .await
            .map_err(|e| store_error("Failed to read the service account secret", e))?
            .map(zeroize::Zeroizing::new);
    let name = secret_name(&state.db, secret)
        .await
        .map_err(|e| store_error("Failed to load the service account", e))?;
    let http = reqwest::Client::builder()
        .connect_timeout(crate::crashes::CONNECT_TIMEOUT)
        .timeout(crate::pipeline_publish::PLAY_CHECK_TIMEOUT)
        .build()
        .map_err(|e| store_error("Failed to start the Google Play check", e))?;
    let outcome = crate::pipeline_publish::check_play_credentials(
        &state.db,
        &http,
        &oore_google_play::play_api_base(),
        &name,
        service_account.as_ref().map(|value| value.as_str()),
        package_name.as_deref(),
    )
    .await;
    let response = GooglePlayCredentialsTestResponse {
        ok: outcome.ok,
        service_account_secret: name.clone(),
        problem: outcome.problem,
        message: outcome.message,
        package_name,
        service_account_email: outcome.service_account_email,
        checked_at: now_unix(),
    };
    if let Ok(check) = serde_json::to_string(&response) {
        remember_check(
            &state.db,
            &project_id,
            GOOGLE_PLAY,
            secret,
            requested_package.as_deref(),
            fingerprint.as_deref(),
            &check,
        )
        .await;
    }
    audit(
        &state,
        &auth,
        "project_store_tested",
        &project_id,
        serde_json::json!({
            "store": GOOGLE_PLAY,
            "service_account_secret": name,
            "package_name": &response.package_name,
            "ok": response.ok,
            "checked_by": &auth.0.email,
        }),
    )
    .await;
    Ok(Json(response))
}

async fn require_key(state: &AppState, project_id: &str, key_id: &str) -> Result<(), ApiFailure> {
    let usable = crate::app_store_connect_keys::usable_in_project(&state.db, key_id, project_id)
        .await
        .map_err(|e| store_error("Failed to load the App Store Connect key", e))?;
    if usable {
        Ok(())
    } else {
        Err(bad_request(
            "invalid_api_key",
            "The selected App Store Connect key no longer exists",
        ))
    }
}

fn normalize_app_store_request(
    request: &UpdateProjectAppStoreConnectionRequest,
) -> Result<(String, Option<String>), ApiFailure> {
    let key_id = request.app_store_connect_key_id.trim().to_string();
    if key_id.is_empty() {
        return Err(bad_request(
            "invalid_api_key",
            "app_store_connect_key_id is required",
        ));
    }
    let bundle_id = crate::util::trim_opt(request.bundle_id.clone());
    if bundle_id
        .as_deref()
        .is_some_and(|bundle| !valid_bundle_id(bundle))
    {
        return Err(bad_request(
            "invalid_bundle_id",
            "bundle_id must be a bundle ID such as com.example.app",
        ));
    }
    Ok((key_id, bundle_id))
}

/// `PUT /v1/projects/{project_id}/stores/app-store`
pub async fn update_project_app_store_connection(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateProjectAppStoreConnectionRequest>,
) -> ApiResult<ProjectStoresResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    let (key_id, bundle_id) = normalize_app_store_request(&request)?;
    require_key(&state, &project_id, &key_id).await?;
    save_connection(
        &state.db,
        &project_id,
        APP_STORE,
        None,
        Some(&key_id),
        bundle_id.as_deref(),
        ReportsBucket::Keep,
        &auth.0.user_id,
    )
    .await
    .map_err(|e| store_error("Failed to save the App Store Connect connection", e))?;
    account_changed(&state, &project_id).await;
    audit(
        &state,
        &auth,
        "project_store_connected",
        &project_id,
        serde_json::json!({
            "store": APP_STORE,
            "app_store_connect_key_id": key_id,
            "bundle_id": bundle_id,
            "updated_by": &auth.0.email,
        }),
    )
    .await;
    info!(project_id = %project_id, actor = %auth.0.email, "connected App Store Connect");
    respond(&state, &project_id).await
}

/// `DELETE /v1/projects/{project_id}/stores/app-store`
pub async fn delete_project_app_store_connection(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ProjectStoresResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    sqlx::query("DELETE FROM project_store_connections WHERE project_id = ?1 AND store = ?2")
        .bind(&project_id)
        .bind(APP_STORE)
        .execute(&state.db)
        .await
        .map_err(|e| store_error("Failed to disconnect App Store Connect", e))?;
    account_changed(&state, &project_id).await;
    audit(
        &state,
        &auth,
        "project_store_disconnected",
        &project_id,
        serde_json::json!({ "store": APP_STORE, "updated_by": &auth.0.email }),
    )
    .await;
    respond(&state, &project_id).await
}

/// `POST /v1/projects/{project_id}/stores/app-store/test`
pub async fn test_project_app_store_connection(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateProjectAppStoreConnectionRequest>,
) -> ApiResult<AppStoreConnectionTestResponse> {
    require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    let (key_id, bundle_id) = normalize_app_store_request(&request)?;
    require_key(&state, &project_id, &key_id).await?;
    let credentials =
        crate::app_store_connect_keys::load_credentials(&state.db, &state.encryption_key, &key_id)
            .await
            .map_err(|e| store_error("Failed to load the App Store Connect key", e))?
            .ok_or_else(|| {
                bad_request(
                    "invalid_api_key",
                    "The selected App Store Connect key no longer exists",
                )
            })?;
    let account = Some(credentials.key_id.clone());
    let refused = |code, short: &str, message: String| {
        let problem = StoreProblem {
            code,
            message: short.to_string(),
            detail: Some(message.clone()),
            account: account.clone(),
            fix_url: None,
        };
        (false, message, Some(problem))
    };
    let (ok, message, problem) = match bundle_id.as_deref() {
        None => refused(
            StoreProblemCode::AppUnknown,
            "The app's bundle ID is missing",
            "Oore does not know which app to check yet. Set the bundle ID, then test again."
                .to_string(),
        ),
        Some(bundle) => {
            let http = crate::app_store_publish::app_store_http_client();
            match AppStoreConnect::new(&http, &credentials, &state.db)
                .find_app_id(bundle)
                .await
            {
                Ok(Some(_)) => (
                    true,
                    format!(
                        "Key {} can reach {bundle} in App Store Connect.",
                        credentials.key_id
                    ),
                    None,
                ),
                Ok(None) => refused(
                    StoreProblemCode::AppNotFound,
                    "App Store Connect has no app with this bundle ID for this key",
                    format!(
                        "App Store Connect has no app with the bundle ID {bundle} for key {}. Create the app record or check the bundle ID.",
                        credentials.key_id
                    ),
                ),
                Err(error) => {
                    let message = error.to_string();
                    let problem = crate::store_problem::explain(
                        "App Store Connect",
                        account.clone(),
                        &error.into(),
                    );
                    (false, message, Some(problem))
                }
            }
        }
    };
    let response = AppStoreConnectionTestResponse {
        ok,
        message,
        problem,
        bundle_id: bundle_id.clone(),
        checked_at: now_unix(),
    };
    let fingerprint = key_fingerprint(&state.db, &key_id)
        .await
        .map_err(|e| store_error("Failed to load the App Store Connect key", e))?;
    if let Ok(check) = serde_json::to_string(&response) {
        remember_check(
            &state.db,
            &project_id,
            APP_STORE,
            &key_id,
            bundle_id.as_deref(),
            fingerprint.as_deref(),
            &check,
        )
        .await;
    }
    audit(
        &state,
        &auth,
        "project_store_tested",
        &project_id,
        serde_json::json!({
            "store": APP_STORE,
            "bundle_id": bundle_id,
            "ok": response.ok,
            "checked_by": &auth.0.email,
        }),
    )
    .await;
    Ok(Json(response))
}

#[cfg(test)]
mod tests;
