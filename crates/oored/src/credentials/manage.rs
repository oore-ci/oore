//! Renaming, sharing, removing and deleting stored credentials.
//!
//! Deleting never breaks an app by surprise: it is refused while a connection
//! or a pipeline uses the credential. Removing it from one app, or from all,
//! is a step of its own, which says what it was removed from.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use oore_contract::{
    Credential, CredentialKind, CredentialPurpose, CredentialUse, DetachCredentialRequest,
    DetachCredentialResponse, OkResponse, SecretScope, UpdateCredentialRequest,
    validate_secret_name,
};
use sqlx::{Row, SqliteConnection, SqlitePool};
use tracing::{info, warn};

use super::{AccountUse, Scope, SecretPlace, account_uses, changed_by, name_uses, users_of};
use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::ProjectPermission;
use crate::rbac::check_permission;
use crate::secrets::SecretTarget;
use crate::util::{
    ApiFailure, ApiResult, bad_request, conflict, is_foreign_key_violation, is_unique_violation,
    not_found, now_unix, store_error, trim_opt,
};

/// Signing files a pipeline keeps from before the signing library. Those the
/// library took over are linked to an identity and are not listed again.
macro_rules! pipeline_files_query {
    () => {
        concat!(
            "SELECT s.id, 'android' AS platform, s.pipeline_id, ",
            "COALESCE(s.keystore_filename, s.build_type || ' keystore') AS name, ",
            "NULL AS team_id, NULL AS expires_at, s.enabled, s.created_at, s.updated_at, s.updated_by ",
            "FROM pipeline_android_signing_profiles s ",
            "WHERE s.keystore_encrypted IS NOT NULL AND s.identity_id IS NULL ",
            "UNION ALL ",
            "SELECT s.id, 'ios', s.pipeline_id, COALESCE(s.p12_filename, 'iOS certificate'), ",
            "s.team_id, s.p12_expires_at, s.enabled, s.created_at, s.updated_at, s.updated_by ",
            "FROM pipeline_ios_signing_settings s ",
            "WHERE s.p12_encrypted IS NOT NULL AND s.identity_id IS NULL"
        )
    };
}

/// A stored credential, found by its ID.
#[derive(Debug, Clone)]
pub(crate) enum Stored {
    Secret {
        id: String,
        name: String,
        target: SecretTarget,
    },
    AppleKey {
        id: String,
        name: String,
    },
    Identity {
        id: String,
        project_id: String,
        name: String,
    },
    /// Signing files a pipeline keeps itself.
    PipelineFile {
        id: String,
        project_id: String,
        name: String,
        ios: bool,
    },
}

impl Stored {
    fn id(&self) -> &str {
        match self {
            Self::Secret { id, .. }
            | Self::AppleKey { id, .. }
            | Self::Identity { id, .. }
            | Self::PipelineFile { id, .. } => id,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Secret { name, .. }
            | Self::AppleKey { name, .. }
            | Self::Identity { name, .. }
            | Self::PipelineFile { name, .. } => name,
        }
    }
}

/// A credential and the app it belongs to, `None` when it is shared.
pub(super) async fn find(
    pool: &SqlitePool,
    id: &str,
) -> sqlx::Result<Option<(Stored, Option<String>)>> {
    if let Some(row) =
        sqlx::query("SELECT name, scope, project_id, pipeline_id FROM secrets WHERE id = ?1")
            .bind(id)
            .fetch_optional(pool)
            .await?
    {
        let owner: Option<String> = row.get("project_id");
        let target = SecretTarget {
            scope: crate::secrets::parse_scope(&row.get::<String, _>("scope")),
            project_id: owner.clone(),
            pipeline_id: row.get("pipeline_id"),
        };
        return Ok(Some((
            Stored::Secret {
                id: id.to_string(),
                name: row.get("name"),
                target,
            },
            owner,
        )));
    }
    if let Some((name, owner)) = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT name, project_id FROM app_store_connect_keys WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    {
        let id = id.to_string();
        return Ok(Some((Stored::AppleKey { id, name }, owner)));
    }
    if let Some((name, project_id)) = sqlx::query_as::<_, (String, String)>(
        "SELECT name, project_id FROM project_signing_identities WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    {
        return Ok(Some((
            Stored::Identity {
                id: id.to_string(),
                project_id: project_id.clone(),
                name,
            },
            Some(project_id),
        )));
    }
    let file: Option<(String, String, String)> = sqlx::query_as(concat!(
        "SELECT f.name, f.platform, p.project_id FROM (",
        pipeline_files_query!(),
        ") f JOIN pipelines p ON p.id = f.pipeline_id WHERE f.id = ?1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(file.map(|(name, platform, project_id)| {
        (
            Stored::PipelineFile {
                id: id.to_string(),
                project_id: project_id.clone(),
                name,
                ios: platform == "ios",
            },
            Some(project_id),
        )
    }))
}

/// Pipelines' own signing files, for the credentials list.
pub(super) async fn pipeline_files(
    pool: &SqlitePool,
    project_id: Option<&str>,
) -> sqlx::Result<Vec<Credential>> {
    let rows = sqlx::query(concat!(
        "SELECT f.*, p.name AS pipeline_name, p.project_id, pr.name AS project_name, ",
        changed_by!("u"),
        " AS changed_by FROM (",
        pipeline_files_query!(),
        ") f JOIN pipelines p ON p.id = f.pipeline_id JOIN projects pr ON pr.id = p.project_id ",
        "LEFT JOIN users u ON u.id = f.updated_by ",
        "WHERE ?1 IS NULL OR p.project_id = ?1 ORDER BY pr.name, p.name, f.name"
    ))
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let using = CredentialUse {
                purpose: CredentialPurpose::Signing,
                project_id: row.get("project_id"),
                project_name: row.get("project_name"),
                pipeline_id: row.get("pipeline_id"),
                pipeline_name: row.get("pipeline_name"),
            };
            Credential {
                id: row.get("id"),
                kind: if row.get::<String, _>("platform") == "ios" {
                    CredentialKind::IosDistribution
                } else {
                    CredentialKind::AndroidKeystore
                },
                scope: SecretScope::Pipeline,
                name: row.get("name"),
                project_id: Some(using.project_id.clone()),
                project_name: Some(using.project_name.clone()),
                pipeline_id: using.pipeline_id.clone(),
                pipeline_name: using.pipeline_name.clone(),
                detail: row.get("team_id"),
                issuer_id: None,
                expires_at: row.get("expires_at"),
                overridden: false,
                used_by: if row.get::<bool, _>("enabled") {
                    vec![using]
                } else {
                    Vec::new()
                },
                named_in: Vec::new(),
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
                updated_by: row.get("changed_by"),
            }
        })
        .collect())
}

/// Every place a secret of this name is stored, without the values.
async fn places_named(pool: &SqlitePool, names: [&str; 2]) -> sqlx::Result<Vec<SecretPlace>> {
    sqlx::query_as(
        "SELECT id, name, scope, project_id, NULL AS project_name, pipeline_id, \
                NULL AS pipeline_name, '' AS value_encrypted, created_at, updated_at, \
                NULL AS updated_by \
         FROM secrets WHERE name IN (?1, ?2)",
    )
    .bind(names[0])
    .bind(names[1])
    .fetch_all(pool)
    .await
}

/// What stops working when the credential is deleted. A wider secret of the
/// same name takes over, so its users are left out.
pub(crate) async fn uses_of(
    pool: &SqlitePool,
    stored: &Stored,
) -> sqlx::Result<Vec<CredentialUse>> {
    match stored {
        Stored::Secret { id, name, target } => {
            let places = places_named(pool, [name, name]).await?;
            let uses = account_uses(pool, target.project_id.as_deref()).await?;
            Ok(places
                .iter()
                .find(|place| place.id == *id)
                .map(|place| users_of(place, &places, &uses, true))
                .unwrap_or_default())
        }
        Stored::AppleKey { id, .. } => crate::app_store_connect_keys::uses_of_key(pool, id).await,
        Stored::Identity { id, .. } => crate::signing_identities::uses_of_identity(pool, id).await,
        Stored::PipelineFile { id, .. } => Ok(pipeline_files(pool, None)
            .await?
            .into_iter()
            .find(|file| file.id == *id)
            .map(|file| file.used_by)
            .unwrap_or_default()),
    }
}

/// Every use that reads this secret now, also those another would serve.
async fn readers(pool: &SqlitePool, id: &str, name: &str) -> sqlx::Result<Vec<AccountUse>> {
    let places = places_named(pool, [name, name]).await?;
    let mut uses = account_uses(pool, None).await?;
    uses.retain(|using| {
        using
            .reads(&places, None)
            .is_some_and(|place| place.id == id)
    });
    Ok(uses)
}

/// Stops an account's use: a connection is disconnected, and a pipeline with
/// an account of its own goes back to the app's. Without an account a
/// pipeline does not upload; it starts again once the app is connected.
async fn stop_use(connection: &mut SqliteConnection, using: &AccountUse) -> sqlx::Result<()> {
    let (statements, bound): (&[&str], &str) = match (&using.pipeline_id, using.firebase) {
        (Some(pipeline), _) => (
            &["UPDATE pipeline_publish_targets \
               SET config = json_set(config, '$.service_account_secret', '') \
               WHERE pipeline_id = ?1 AND store = 'google_play' AND json_valid(config)"],
            pipeline,
        ),
        (None, true) => (
            &["DELETE FROM project_firebase WHERE project_id = ?1"],
            &using.project_id,
        ),
        (None, false) => (
            &["DELETE FROM project_store_connections \
               WHERE project_id = ?1 AND store = 'google_play'"],
            &using.project_id,
        ),
    };
    for sql in statements {
        sqlx::query(sqlx::AssertSqlSafe(*sql))
            .bind(bound)
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

/// Takes a credential away from one app, or from all, and keeps it stored.
pub(crate) async fn detach(
    pool: &SqlitePool,
    stored: &Stored,
    project_id: Option<&str>,
) -> sqlx::Result<Vec<CredentialUse>> {
    let within = |using: &str| project_id.is_none_or(|project| project == using);
    let (removed, reading) = match stored {
        Stored::Secret { id, name, .. } => {
            let mut reading = readers(pool, id, name).await?;
            reading.retain(|using| within(&using.project_id));
            let removed = reading.iter().map(AccountUse::describe).collect();
            (removed, reading)
        }
        _ => {
            let mut uses = uses_of(pool, stored).await?;
            uses.retain(|using| within(&using.project_id));
            (uses, Vec::new())
        }
    };
    let mut transaction = pool.begin().await?;
    for using in &reading {
        stop_use(&mut transaction, using).await?;
    }
    match stored {
        Stored::Secret { .. } => {}
        Stored::AppleKey { id, .. } => {
            crate::app_store_connect_keys::detach_key(&mut transaction, id, project_id).await?;
        }
        Stored::Identity { id, project_id, .. } if within(project_id) => {
            crate::signing_identities::stop_signing_with(&mut transaction, id).await?;
        }
        Stored::PipelineFile {
            id,
            project_id,
            ios,
            ..
        } if within(project_id) => {
            let sql = if *ios {
                "UPDATE pipeline_ios_signing_settings SET enabled = 0 WHERE id = ?1"
            } else {
                "UPDATE pipeline_android_signing_profiles SET enabled = 0 WHERE id = ?1"
            };
            sqlx::query(sql).bind(id).execute(&mut *transaction).await?;
        }
        Stored::Identity { .. } | Stored::PipelineFile { .. } => {}
    }
    transaction.commit().await?;
    Ok(removed)
}

/// Deletes a credential nothing uses.
pub(super) async fn remove(pool: &SqlitePool, stored: &Stored) -> sqlx::Result<()> {
    let mut transaction = pool.begin().await?;
    let sql = match stored {
        Stored::Secret { .. } => "DELETE FROM secrets WHERE id = ?1",
        Stored::AppleKey { id, .. } => {
            crate::app_store_connect_keys::delete_key(&mut transaction, id).await?;
            return transaction.commit().await;
        }
        Stored::Identity { id, .. } => {
            // Pipelines with signing off can still point at it.
            crate::signing_identities::stop_signing_with(&mut transaction, id).await?;
            "DELETE FROM project_signing_identities WHERE id = ?1"
        }
        Stored::PipelineFile { ios: true, .. } => {
            "UPDATE pipeline_ios_signing_settings SET p12_encrypted = NULL, \
               p12_password_encrypted = NULL, p12_filename = NULL, p12_fingerprint = NULL, \
               p12_expires_at = NULL WHERE id = ?1"
        }
        Stored::PipelineFile { ios: false, .. } => {
            "UPDATE pipeline_android_signing_profiles SET keystore_encrypted = NULL, \
               store_password_encrypted = NULL, key_alias_encrypted = NULL, \
               key_password_encrypted = NULL, keystore_filename = NULL WHERE id = ?1"
        }
    };
    if let Stored::PipelineFile { id, ios: true, .. } = stored {
        sqlx::query(
            "UPDATE pipeline_ios_provisioning_profiles SET profile_encrypted = NULL \
             WHERE pipeline_id = (SELECT pipeline_id FROM pipeline_ios_signing_settings \
                                  WHERE id = ?1)",
        )
        .bind(id)
        .execute(&mut *transaction)
        .await?;
    }
    sqlx::query(sql)
        .bind(stored.id())
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await
}

fn in_use(stored: &Stored, uses: &[CredentialUse]) -> ApiFailure {
    let code = match stored {
        Stored::Secret { .. } => "secret_in_use",
        Stored::AppleKey { .. } => "key_in_use",
        Stored::Identity { .. } | Stored::PipelineFile { .. } => "identity_in_use",
    };
    let by = if uses.is_empty() {
        // Something started using it while it was being deleted.
        "an app".to_string()
    } else {
        name_uses(uses)
    };
    conflict(
        code,
        format!(
            "{} is in use: {by}. Remove it there first, then it can be deleted.",
            stored.name()
        ),
    )
}

/// Who may change what an app owns, or what is shared.
async fn require_manage(
    state: &AppState,
    auth: &AuthUser,
    owner: Option<&str>,
) -> Result<(), ApiFailure> {
    match owner {
        Some(project_id) => {
            crate::store_connections::require_project(
                state,
                auth,
                project_id,
                ProjectPermission::ManagePipelines,
            )
            .await
        }
        None => check_permission(&state.enforcer, &auth.0.role, "instance_settings", "write").await,
    }
}

/// Loads a credential without a permission check. One that does not exist is
/// only reported to people who may change shared ones; others are refused, so
/// they learn nothing about apps they cannot see.
async fn load(
    state: &AppState,
    auth: &AuthUser,
    id: &str,
) -> Result<(Stored, Option<String>), ApiFailure> {
    match find(&state.db, id)
        .await
        .map_err(|e| store_error("Failed to load the credential", e))?
    {
        Some(found) => Ok(found),
        None => {
            require_manage(state, auth, None).await?;
            Err(not_found("not_found", "Credential not found"))
        }
    }
}

async fn note(state: &AppState, auth: &AuthUser, action: &str, stored: &Stored) {
    match stored {
        Stored::Secret { name, target, .. } => {
            crate::secrets::audit(&state.db, auth, &format!("secret_{action}"), target, name).await;
        }
        Stored::AppleKey { id, name } => {
            let action = format!("app_store_connect_key_{action}");
            crate::app_store_connect_keys::audit(&state.db, auth, &action, id, name).await;
        }
        Stored::Identity {
            project_id, name, ..
        }
        | Stored::PipelineFile {
            project_id, name, ..
        } => {
            let action = format!("signing_identity_{action}");
            crate::signing_identities::audit(&state.db, auth, &action, project_id, name).await;
        }
    }
    info!(name = %stored.name(), action, actor = %auth.0.email, "changed a stored credential");
}

/// Deletes a credential the caller may delete, unless something uses it.
pub(crate) async fn release(
    state: &AppState,
    auth: &AuthUser,
    stored: &Stored,
) -> ApiResult<OkResponse> {
    let uses = uses_of(&state.db, stored)
        .await
        .map_err(|e| store_error("Failed to check where the credential is used", e))?;
    if !uses.is_empty() {
        return Err(in_use(stored, &uses));
    }
    remove(&state.db, stored).await.map_err(|e| {
        if is_foreign_key_violation(&e) {
            in_use(stored, &[])
        } else {
            store_error("Failed to delete the credential", e)
        }
    })?;
    note(state, auth, "deleted", stored).await;
    Ok(Json(OkResponse { ok: true }))
}

/// Reads the stores again with the accounts they have now.
pub(crate) async fn read_again(state: &AppState, project_id: Option<&str>) {
    if let Err(error) = crate::store_vitals::account_changed(state, project_id).await {
        warn!(%error, "failed to read the stores again after a change");
    }
}

/// `DELETE /v1/credentials/{id}`
pub async fn delete_credential(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<OkResponse> {
    let (stored, owner) = load(&state, &auth, &id).await?;
    require_manage(&state, &auth, owner.as_deref()).await?;
    release(&state, &auth, &stored).await
}

/// `POST /v1/credentials/{id}/detach`
pub async fn detach_credential(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(request): Json<DetachCredentialRequest>,
) -> ApiResult<DetachCredentialResponse> {
    let project_id = trim_opt(request.project_id);
    let (stored, owner) = load(&state, &auth, &id).await?;
    let owned = owner.is_some();
    // Someone who manages an app may stop it from using a shared credential.
    let asked = match owner {
        Some(owner) => Some(owner),
        None => project_id.clone(),
    };
    require_manage(&state, &auth, asked.as_deref()).await?;
    let removed = detach(&state.db, &stored, project_id.as_deref())
        .await
        .map_err(|e| store_error("Failed to remove the credential", e))?;
    if !removed.is_empty() {
        note(&state, &auth, "detached", &stored).await;
        read_again(&state, project_id.as_deref()).await;
    }
    let deleted = request.delete_unused == Some(true)
        && owned
        && uses_of(&state.db, &stored)
            .await
            .map_err(|e| store_error("Failed to check where the credential is used", e))?
            .is_empty();
    if deleted {
        let _ = release(&state, &auth, &stored).await?;
    }
    Ok(Json(DetachCredentialResponse { removed, deleted }))
}

/// Who a credential belongs to once it is changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Owner {
    Shared,
    App(String),
    /// Where it is now.
    Same,
}

fn wanted_owner(request: &UpdateCredentialRequest) -> Result<Owner, ApiFailure> {
    match (request.shared, trim_opt(request.project_id.clone())) {
        (Some(true), None) => Ok(Owner::Shared),
        (None | Some(false), Some(project_id)) => Ok(Owner::App(project_id)),
        (None, None) => Ok(Owner::Same),
        (Some(true), Some(_)) => Err(bad_request(
            "invalid_input",
            "Set `shared` or `project_id`, not both",
        )),
        (Some(false), None) => Err(bad_request(
            "invalid_input",
            "Set `project_id` to the app that keeps it",
        )),
    }
}

fn other_apps(uses: &[CredentialUse]) -> ApiFailure {
    conflict(
        "credential_in_use",
        format!(
            "It cannot belong to one app while others use it: {}. Remove it there first.",
            name_uses(uses)
        ),
    )
}

/// Renames or moves a secret, and points what reads it at the new name.
pub(super) async fn change_secret(
    pool: &SqlitePool,
    (id, name, target): (&str, &str, &SecretTarget),
    new_name: &str,
    owner: &Owner,
    user_id: &str,
) -> Result<(), ApiFailure> {
    let failed = |e| store_error("Failed to save the secret", e);
    let new_target = match owner {
        Owner::Same => target.clone(),
        Owner::Shared => SecretTarget::instance(),
        Owner::App(project_id) => SecretTarget {
            scope: SecretScope::Project,
            project_id: Some(project_id.clone()),
            pipeline_id: None,
        },
    };
    // Everything that reads it must still find it, and nothing else first.
    let mut reading = readers(pool, id, name).await.map_err(failed)?;
    let mut places = places_named(pool, [name, new_name]).await.map_err(failed)?;
    if let Some(place) = places.iter_mut().find(|place| place.id == id) {
        place.name = new_name.to_string();
        place.scope = Scope::from(new_target.scope.as_str().to_string());
        place.project_id.clone_from(&new_target.project_id);
        place.pipeline_id.clone_from(&new_target.pipeline_id);
    }
    // What points at the secret by its id finds it under any name.
    for using in reading.iter_mut().filter(|using| using.secret == name) {
        using.secret = new_name.to_string();
    }
    let mut lost: Vec<CredentialUse> = Vec::new();
    for using in &reading {
        match using.reads(&places, None) {
            Some(place) if place.id == id => {}
            Some(_) => {
                return Err(conflict(
                    "name_shadowed",
                    format!(
                        "{} has its own secret named {new_name}, which would be used instead",
                        using.project_name
                    ),
                ));
            }
            None => lost.push(using.describe()),
        }
    }
    if !lost.is_empty() {
        return Err(other_apps(&lost));
    }

    let mut transaction = pool.begin().await.map_err(failed)?;
    sqlx::query(
        "UPDATE secrets SET name = ?2, scope = ?3, project_id = ?4, pipeline_id = ?5, \
           updated_by = ?6, updated_at = ?7 WHERE id = ?1",
    )
    .bind(id)
    .bind(new_name)
    .bind(new_target.scope.as_str())
    .bind(&new_target.project_id)
    .bind(&new_target.pipeline_id)
    .bind(user_id)
    .bind(now_unix())
    .execute(&mut *transaction)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            crate::secrets::secret_exists(new_name)
        } else {
            failed(e)
        }
    })?;
    if new_name != name {
        for using in reading
            .iter()
            .filter(|using| !using.follows_app && using.secret == new_name)
        {
            let (sql, bound) = match (&using.pipeline_id, using.firebase) {
                (Some(pipeline), _) => (
                    "UPDATE pipeline_publish_targets \
                     SET config = json_set(config, '$.service_account_secret', ?2) \
                     WHERE pipeline_id = ?1 AND store = 'google_play' AND json_valid(config)",
                    pipeline,
                ),
                (None, true) => (
                    "UPDATE project_firebase SET service_account_secret = ?2 WHERE project_id = ?1",
                    &using.project_id,
                ),
                (None, false) => (
                    "UPDATE project_store_connections SET service_account_secret = ?2 \
                     WHERE project_id = ?1 AND store = 'google_play'",
                    &using.project_id,
                ),
            };
            sqlx::query(sql)
                .bind(bound)
                .bind(new_name)
                .execute(&mut *transaction)
                .await
                .map_err(failed)?;
        }
    }
    transaction.commit().await.map_err(failed)
}

/// `PATCH /v1/credentials/{id}`
pub async fn update_credential(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(request): Json<UpdateCredentialRequest>,
) -> ApiResult<OkResponse> {
    let mut wanted = wanted_owner(&request)?;
    let (stored, owner) = load(&state, &auth, &id).await?;
    require_manage(&state, &auth, owner.as_deref()).await?;
    let pipeline_level = matches!(&stored, Stored::Secret { target, .. }
        if target.scope == SecretScope::Pipeline);
    // Asking for the owner it has is not a move.
    if !pipeline_level
        && match &wanted {
            Owner::Shared => owner.is_none(),
            Owner::App(project_id) => owner.as_ref() == Some(project_id),
            Owner::Same => true,
        }
    {
        wanted = Owner::Same;
    }
    match &wanted {
        Owner::Same => {}
        Owner::Shared => require_manage(&state, &auth, None).await?,
        Owner::App(project_id) => require_manage(&state, &auth, Some(project_id)).await?,
    }
    let name = request.name.as_deref().unwrap_or(stored.name()).trim();
    let new_owner = match &wanted {
        Owner::Same => owner.clone(),
        Owner::Shared => None,
        Owner::App(project_id) => Some(project_id.clone()),
    };
    match &stored {
        Stored::Secret {
            id,
            name: old,
            target,
        } => {
            validate_secret_name(name)
                .map_err(|error| bad_request("invalid_input", format!("Secret name {error}")))?;
            change_secret(&state.db, (id, old, target), name, &wanted, &auth.0.user_id).await?;
        }
        Stored::AppleKey { id, .. } => {
            let name = crate::app_store_connect_keys::normalize_name(name)?;
            if let Some(owner) = &new_owner {
                let mut elsewhere = uses_of(&state.db, &stored)
                    .await
                    .map_err(|e| store_error("Failed to check where the key is used", e))?;
                elsewhere.retain(|using| using.project_id != *owner);
                if !elsewhere.is_empty() {
                    return Err(other_apps(&elsewhere));
                }
            }
            sqlx::query(
                "UPDATE app_store_connect_keys \
                 SET name = ?2, project_id = ?3, updated_by = ?4, updated_at = ?5 WHERE id = ?1",
            )
            .bind(id)
            .bind(&name)
            .bind(&new_owner)
            .bind(&auth.0.user_id)
            .bind(now_unix())
            .execute(&state.db)
            .await
            .map_err(|e| crate::app_store_connect_keys::save_error(&name, e))?;
        }
        Stored::Identity { id, .. } => {
            if wanted != Owner::Same {
                return Err(bad_request(
                    "invalid_input",
                    "Signing files belong to one app. Add them to the other app instead.",
                ));
            }
            let name = crate::signing_identities::normalize_name(name)?;
            sqlx::query(
                "UPDATE project_signing_identities \
                 SET name = ?2, updated_by = ?3, updated_at = ?4 WHERE id = ?1",
            )
            .bind(id)
            .bind(&name)
            .bind(&auth.0.user_id)
            .bind(now_unix())
            .execute(&state.db)
            .await
            .map_err(|e| crate::signing_identities::map_save_identity_err(e, &name))?;
        }
        Stored::PipelineFile { .. } => {
            return Err(bad_request(
                "invalid_input",
                "A pipeline keeps these files itself. They can be removed and deleted, not changed.",
            ));
        }
    }
    if let Some((changed, _)) = find(&state.db, &id)
        .await
        .map_err(|e| store_error("Failed to load the credential", e))?
    {
        if changed.name() != stored.name() {
            note(&state, &auth, "renamed", &changed).await;
        }
        if wanted != Owner::Same {
            note(&state, &auth, "moved", &changed).await;
        }
    }
    Ok(Json(OkResponse { ok: true }))
}
