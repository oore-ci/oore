//! What an app and the organization have stored, and what uses it.
//!
//! Secrets, App Store Connect keys and signing identities are stored apart.
//! This module lists them together, says which connections and pipelines use
//! each, and takes them away from what uses them when they are deleted.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use oore_contract::{
    Credential, CredentialKind, CredentialPurpose, CredentialUse, ListCredentialsResponse,
    SecretScope,
};
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use tracing::warn;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::ProjectPermission;
use crate::rbac::check_permission;
use crate::util::{ApiResult, store_error};

/// Where a secret is stored, without its value.
#[derive(Debug, Clone, FromRow)]
struct SecretPlace {
    id: String,
    name: String,
    #[sqlx(try_from = "String")]
    scope: Scope,
    project_id: Option<String>,
    pipeline_id: Option<String>,
    pipeline_name: Option<String>,
    value_encrypted: String,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Instance,
    Project,
    Pipeline,
}

impl From<String> for Scope {
    fn from(raw: String) -> Self {
        match raw.as_str() {
            "pipeline" => Self::Pipeline,
            "project" => Self::Project,
            _ => Self::Instance,
        }
    }
}

impl From<Scope> for SecretScope {
    fn from(scope: Scope) -> Self {
        match scope {
            Scope::Instance => Self::Instance,
            Scope::Project => Self::Project,
            Scope::Pipeline => Self::Pipeline,
        }
    }
}

/// A service account named by a connection or by a pipeline's settings.
#[derive(Debug, FromRow)]
struct AccountUse {
    secret: String,
    firebase: bool,
    project_id: String,
    project_name: String,
    pipeline_id: Option<String>,
    pipeline_name: Option<String>,
    /// A pipeline that names no account of its own and takes the app's.
    follows_app: bool,
}

impl AccountUse {
    fn describe(&self) -> CredentialUse {
        CredentialUse {
            purpose: if self.firebase {
                CredentialPurpose::Firebase
            } else {
                CredentialPurpose::GooglePlay
            },
            project_id: self.project_id.clone(),
            project_name: self.project_name.clone(),
            pipeline_id: self.pipeline_id.clone(),
            pipeline_name: self.pipeline_name.clone(),
        }
    }

    /// The secret this use reads: the narrowest one of that name it can see.
    /// `without` is left out, to see what would take over once it is gone.
    fn reads<'a>(
        &self,
        secrets: &'a [SecretPlace],
        without: Option<&str>,
    ) -> Option<&'a SecretPlace> {
        secrets
            .iter()
            .filter(|secret| secret.name == self.secret && Some(secret.id.as_str()) != without)
            .filter(|secret| match secret.scope {
                Scope::Instance => true,
                Scope::Project => secret.project_id.as_ref() == Some(&self.project_id),
                Scope::Pipeline => {
                    self.pipeline_id.is_some() && secret.pipeline_id == self.pipeline_id
                }
            })
            .max_by_key(|secret| secret.scope)
    }
}

/// Every service account in use, of one app or of all.
async fn account_uses(
    pool: &SqlitePool,
    project_id: Option<&str>,
) -> sqlx::Result<Vec<AccountUse>> {
    sqlx::query_as(
        "SELECT * FROM ( \
           SELECT c.service_account_secret AS secret, 0 AS firebase, c.project_id, \
                  pr.name AS project_name, NULL AS pipeline_id, NULL AS pipeline_name, \
                  0 AS follows_app \
           FROM project_store_connections c JOIN projects pr ON pr.id = c.project_id \
           WHERE c.store = 'google_play' AND c.service_account_secret IS NOT NULL \
           UNION ALL \
           SELECT f.service_account_secret, 1, f.project_id, pr.name, NULL, NULL, 0 \
           FROM project_firebase f JOIN projects pr ON pr.id = f.project_id \
           UNION ALL \
           SELECT COALESCE(own.secret, c.service_account_secret), 0, p.project_id, pr.name, \
                  p.id, p.name, own.secret IS NULL \
           FROM (SELECT pipeline_id, \
                        NULLIF(trim(json_extract(config, '$.service_account_secret')), '') AS secret \
                 FROM pipeline_publish_targets \
                 WHERE store = 'google_play' AND json_valid(config)) own \
           JOIN pipelines p ON p.id = own.pipeline_id \
           JOIN projects pr ON pr.id = p.project_id \
           LEFT JOIN project_store_connections c \
             ON c.project_id = p.project_id AND c.store = 'google_play' \
           WHERE COALESCE(own.secret, c.service_account_secret) IS NOT NULL \
         ) WHERE ?1 IS NULL OR project_id = ?1 \
         ORDER BY project_name, project_id, firebase, pipeline_name",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}

/// The secrets an app and its pipelines can see, or with no app the
/// organization's.
async fn secret_places(
    pool: &SqlitePool,
    project_id: Option<&str>,
) -> sqlx::Result<Vec<SecretPlace>> {
    sqlx::query_as(
        "SELECT s.id, s.name, s.scope, s.project_id, s.pipeline_id, p.name AS pipeline_name, \
                s.value_encrypted, s.created_at, s.updated_at \
         FROM secrets s LEFT JOIN pipelines p ON p.id = s.pipeline_id \
         WHERE s.scope = 'instance' OR s.project_id = ?1 \
         ORDER BY s.name, s.scope, p.name",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}

/// What stops working when the secret `name` of that place is deleted. A
/// wider secret of the same name takes over, so its users are not listed.
pub(crate) async fn needs_secret(
    pool: &SqlitePool,
    scope: SecretScope,
    project_id: Option<&str>,
    pipeline_id: Option<&str>,
    name: &str,
) -> sqlx::Result<Vec<CredentialUse>> {
    let secrets: Vec<SecretPlace> = sqlx::query_as(
        "SELECT id, name, scope, project_id, pipeline_id, NULL AS pipeline_name, \
                '' AS value_encrypted, created_at, updated_at \
         FROM secrets WHERE name = ?1",
    )
    .bind(name)
    .fetch_all(pool)
    .await?;
    let Some(target) = secrets.iter().find(|secret| {
        SecretScope::from(secret.scope) == scope
            && secret.project_id.as_deref() == project_id
            && secret.pipeline_id.as_deref() == pipeline_id
    }) else {
        return Ok(Vec::new());
    };
    let uses = account_uses(pool, project_id).await?;
    Ok(users_of(target, &secrets, &uses, true))
}

/// The uses that read `target`. With `lost`, only those that nothing else
/// would serve once it is gone.
fn users_of(
    target: &SecretPlace,
    secrets: &[SecretPlace],
    uses: &[AccountUse],
    lost: bool,
) -> Vec<CredentialUse> {
    let reads = |using: &AccountUse| {
        using
            .reads(secrets, None)
            .is_some_and(|read| read.id == target.id)
            && !(lost && using.reads(secrets, Some(&target.id)).is_some())
    };
    uses.iter()
        .filter(|using| reads(using))
        // The app's connection already stands for the pipelines that follow
        // it, unless a pipeline's own secret of that name steps in.
        .filter(|using| {
            !using.follows_app
                || !uses.iter().any(|app| {
                    app.pipeline_id.is_none()
                        && !app.firebase
                        && app.project_id == using.project_id
                        && reads(app)
                })
        })
        .map(AccountUse::describe)
        .collect()
}

/// "Google Play for Coin", "the pipeline Coin Release".
fn name_use(using: &CredentialUse) -> String {
    if let Some(pipeline) = &using.pipeline_name {
        return format!("the pipeline {pipeline} of {}", using.project_name);
    }
    let what = match using.purpose {
        CredentialPurpose::GooglePlay => "Google Play",
        CredentialPurpose::Firebase => "Firebase",
        CredentialPurpose::AppStore => "the App Store",
        CredentialPurpose::Signing => "signing",
    };
    format!("{what} of {}", using.project_name)
}

/// A few of the uses in words, for a refusal.
pub(crate) fn name_uses(uses: &[CredentialUse]) -> String {
    const SHOWN: usize = 3;
    let mut listed = uses
        .iter()
        .take(SHOWN)
        .map(name_use)
        .collect::<Vec<_>>()
        .join(", ");
    if uses.len() > SHOWN {
        listed.push_str(&format!(" and {} more", uses.len() - SHOWN));
    }
    listed
}

/// The service account's email, when the secret holds a Google key. One that
/// does not decrypt is listed as a plain secret, so it can still be deleted.
fn account_email(secret: &SecretPlace, encryption_key: &[u8]) -> Option<String> {
    let value = match crate::crypto::decrypt(&secret.value_encrypted, encryption_key) {
        Ok(value) => zeroize::Zeroizing::new(value),
        Err(error) => {
            warn!(%error, secret = %secret.name, "could not read a secret to tell its kind");
            return None;
        }
    };
    value
        .trim_start()
        .starts_with('{')
        .then(|| oore_google_play::service_account_email(&value).ok())
        .flatten()
}

async fn list(
    state: &AppState,
    project_id: Option<&str>,
) -> anyhow::Result<ListCredentialsResponse> {
    let pool = &state.db;
    // Whether an app hides an organization's secret is asked per app, so the
    // organization's own list needs every app's secrets to count its users.
    let secrets = secret_places(pool, project_id).await?;
    let everywhere = match project_id {
        Some(_) => None,
        None => Some(
            sqlx::query_as::<_, SecretPlace>(
                "SELECT id, name, scope, project_id, pipeline_id, NULL AS pipeline_name, \
                        '' AS value_encrypted, created_at, updated_at FROM secrets",
            )
            .fetch_all(pool)
            .await?,
        ),
    };
    let seen = everywhere.as_deref().unwrap_or(&secrets);
    let uses = account_uses(pool, project_id).await?;
    let mut credentials: Vec<Credential> = secrets
        .iter()
        .map(|secret| {
            let email = account_email(secret, &state.encryption_key);
            Credential {
                id: secret.id.clone(),
                kind: if email.is_some() {
                    CredentialKind::GoogleServiceAccount
                } else {
                    CredentialKind::Secret
                },
                scope: secret.scope.into(),
                name: secret.name.clone(),
                project_id: secret.project_id.clone(),
                pipeline_id: secret.pipeline_id.clone(),
                pipeline_name: secret.pipeline_name.clone(),
                detail: email,
                issuer_id: None,
                expires_at: None,
                overridden: secret.scope == Scope::Instance
                    && secrets
                        .iter()
                        .any(|other| other.scope == Scope::Project && other.name == secret.name),
                used_by: users_of(secret, seen, &uses, false),
                created_at: secret.created_at,
                updated_at: secret.updated_at,
            }
        })
        .collect();
    credentials.extend(crate::app_store_connect_keys::credentials(pool, project_id).await?);
    if let Some(project_id) = project_id {
        credentials.extend(crate::signing_identities::credentials(pool, project_id).await?);
    }
    Ok(ListCredentialsResponse { credentials })
}

/// `GET /v1/credentials`
pub async fn list_instance_credentials(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<ListCredentialsResponse> {
    check_permission(&state.enforcer, &auth.0.role, "instance_settings", "read").await?;
    list(&state, None)
        .await
        .map(Json)
        .map_err(|e| store_error("Failed to list credentials", e))
}

/// `GET /v1/projects/{project_id}/credentials`
pub async fn list_project_credentials(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ListCredentialsResponse> {
    crate::store_connections::require_project(
        &state,
        &auth,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    list(&state, Some(&project_id))
        .await
        .map(Json)
        .map_err(|e| store_error("Failed to list credentials", e))
}

/// Unlinks an app's keys and signing identities before the app is deleted.
/// Connections and pipelines refuse to lose what they point at, also when
/// they are being deleted with it.
pub(crate) async fn release_all_of_project(
    connection: &mut SqliteConnection,
    project_id: &str,
) -> sqlx::Result<()> {
    for sql in [
        "DELETE FROM project_store_connections WHERE project_id = ?1",
        "DELETE FROM pipeline_workflow_settings \
         WHERE pipeline_id IN (SELECT id FROM pipelines WHERE project_id = ?1)",
        "UPDATE pipeline_android_signing_profiles SET identity_id = NULL \
         WHERE pipeline_id IN (SELECT id FROM pipelines WHERE project_id = ?1)",
        "UPDATE pipeline_ios_signing_settings SET identity_id = NULL, shared_api_key_id = NULL \
         WHERE pipeline_id IN (SELECT id FROM pipelines WHERE project_id = ?1)",
    ] {
        sqlx::query(sql)
            .bind(project_id)
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
