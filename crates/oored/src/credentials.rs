//! What an app and the organization have stored, and what uses it.
//!
//! Secrets, App Store Connect keys and signing identities are stored apart.
//! This module lists them together and says which connections and pipelines
//! use each. `manage` renames, shares, removes and deletes them.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use oore_contract::{
    Credential, CredentialKind, CredentialMention, CredentialPurpose, CredentialUse,
    ListCredentialsResponse, NamedCredential, NamedCredentialKind, SecretScope,
};
use serde::Deserialize;
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use tracing::warn;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::ProjectPermission;
use crate::rbac::check_permission;
use crate::util::{ApiResult, store_error};

mod manage;

#[cfg(test)]
pub(crate) use manage::uses_of;
pub(crate) use manage::{Stored, read_again, release};
pub use manage::{delete_credential, detach_credential, update_credential};

/// Whose credentials to list.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Holder<'a> {
    /// What every app can use.
    Organization,
    /// What one app and its pipelines can use, shared ones included.
    App(&'a str),
    /// Everything stored.
    Everyone,
}

impl<'a> Holder<'a> {
    pub(crate) fn app(self) -> Option<&'a str> {
        match self {
            Self::App(project_id) => Some(project_id),
            Self::Organization | Self::Everyone => None,
        }
    }

    pub(crate) fn everyone(self) -> bool {
        matches!(self, Self::Everyone)
    }
}

/// How the person who last changed a row is shown.
macro_rules! changed_by {
    ($user:literal) => {
        concat!(
            "COALESCE(NULLIF(trim(",
            $user,
            ".display_name), ''), ",
            $user,
            ".email)"
        )
    };
}
pub(crate) use changed_by;

/// Where a secret is stored, without its value.
#[derive(Debug, Clone, FromRow)]
struct SecretPlace {
    id: String,
    name: String,
    #[sqlx(try_from = "String")]
    scope: Scope,
    project_id: Option<String>,
    project_name: Option<String>,
    pipeline_id: Option<String>,
    pipeline_name: Option<String>,
    value_encrypted: String,
    created_at: i64,
    updated_at: i64,
    updated_by: Option<String>,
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

    /// The secret this use reads: the exact one it points at by id, else the
    /// narrowest one of that name it can see.
    /// `without` is left out, to see what would take over once it is gone.
    fn reads<'a>(
        &self,
        secrets: &'a [SecretPlace],
        without: Option<&str>,
    ) -> Option<&'a SecretPlace> {
        secrets
            .iter()
            .filter(|secret| {
                (secret.id == self.secret || secret.name == self.secret)
                    && Some(secret.id.as_str()) != without
            })
            .filter(|secret| self.sees(secret))
            .max_by_key(|secret| secret.scope)
    }

    /// Whether a secret of the right name is in reach of this use.
    fn sees(&self, secret: &SecretPlace) -> bool {
        match secret.scope {
            Scope::Instance => true,
            Scope::Project => secret.project_id.as_ref() == Some(&self.project_id),
            Scope::Pipeline => self.pipeline_id.is_some() && secret.pipeline_id == self.pipeline_id,
        }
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
                 , enabled FROM pipeline_publish_targets \
                 WHERE store = 'google_play' AND json_valid(config)) own \
           JOIN pipelines p ON p.id = own.pipeline_id \
           JOIN projects pr ON pr.id = p.project_id \
           LEFT JOIN project_store_connections c \
             ON c.project_id = p.project_id AND c.store = 'google_play' \
           WHERE own.secret IS NOT NULL \
              OR (own.enabled = 1 AND c.service_account_secret IS NOT NULL) \
         ) WHERE ?1 IS NULL OR project_id = ?1 \
         ORDER BY project_name, project_id, firebase, pipeline_name",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}

async fn secret_places(pool: &SqlitePool, holder: Holder<'_>) -> sqlx::Result<Vec<SecretPlace>> {
    sqlx::query_as(concat!(
        "SELECT s.id, s.name, s.scope, s.project_id, pr.name AS project_name, s.pipeline_id, ",
        "p.name AS pipeline_name, s.value_encrypted, s.created_at, s.updated_at, ",
        changed_by!("u"),
        " AS updated_by FROM secrets s LEFT JOIN pipelines p ON p.id = s.pipeline_id ",
        "LEFT JOIN projects pr ON pr.id = s.project_id LEFT JOIN users u ON u.id = s.updated_by ",
        "WHERE ?2 OR s.scope = 'instance' OR s.project_id = ?1 ",
        "ORDER BY s.name, s.scope, pr.name, p.name"
    ))
    .bind(holder.app())
    .bind(holder.everyone())
    .fetch_all(pool)
    .await
}

/// The uses that read `target`. With `lost`, only those that nothing else
/// would serve once it is gone: a wider secret of the same name takes over.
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

/// What every secret is used by, in the order of `secrets`. The same answers
/// as `users_of(secret, secrets, uses, false)` for each, with each use
/// resolved once through an index instead of once per secret: a list of all
/// apps otherwise costs secrets x uses x secrets.
fn users_of_each(secrets: &[SecretPlace], uses: &[AccountUse]) -> Vec<Vec<CredentialUse>> {
    use std::collections::{HashMap, HashSet};
    let mut named: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, secret) in secrets.iter().enumerate() {
        named.entry(secret.id.as_str()).or_default().push(index);
        if secret.name != secret.id {
            named.entry(secret.name.as_str()).or_default().push(index);
        }
    }
    // Candidates stay in the order of `secrets`, so a tie between equal
    // scopes goes to the same secret as in `AccountUse::reads`.
    let read: Vec<Option<usize>> = uses
        .iter()
        .map(|using| {
            named
                .get(using.secret.as_str())
                .into_iter()
                .flatten()
                .copied()
                .filter(|&index| using.sees(&secrets[index]))
                // The last of the narrowest, as `max_by_key` picks.
                .max_by_key(|&index| (secrets[index].scope, index))
        })
        .collect();
    let app_reads: HashSet<(&str, usize)> = uses
        .iter()
        .zip(&read)
        .filter(|(using, _)| using.pipeline_id.is_none() && !using.firebase)
        .filter_map(|(using, read)| read.map(|index| (using.project_id.as_str(), index)))
        .collect();
    let mut users: Vec<Vec<CredentialUse>> = vec![Vec::new(); secrets.len()];
    for (using, read) in uses.iter().zip(&read) {
        let Some(index) = *read else { continue };
        if using.follows_app && app_reads.contains(&(using.project_id.as_str(), index)) {
            continue;
        }
        users[index].push(using.describe());
    }
    users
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

/// The pipeline files that name credentials, on the default branch of one
/// app or of all.
async fn naming_files(
    pool: &SqlitePool,
    project_id: Option<&str>,
) -> sqlx::Result<Vec<(CredentialMention, Vec<NamedCredential>)>> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT f.project_id, p.name, f.path, f.credentials \
         FROM repository_config_files f JOIN projects p ON p.id = f.project_id \
         LEFT JOIN integration_repositories r ON r.id = p.repository_id \
         WHERE f.credentials IS NOT NULL AND (?1 IS NULL OR f.project_id = ?1) \
           AND f.branch = COALESCE(NULLIF(TRIM(p.default_branch), ''), TRIM(r.default_branch)) \
         ORDER BY p.name, f.project_id, f.path",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(project_id, project_name, path, credentials)| {
            (
                CredentialMention {
                    project_id,
                    project_name,
                    path,
                },
                serde_json::from_str(&credentials).unwrap_or_default(),
            )
        })
        .collect())
}

/// Fills in `named_in`. A name means the app's own secret before a shared
/// one; one that only a pipeline has is that pipeline's.
fn note_mentions(
    credentials: &mut [Credential],
    secrets: &[SecretPlace],
    files: &[(CredentialMention, Vec<NamedCredential>)],
) {
    for credential in credentials {
        let kind = match credential.kind {
            CredentialKind::Secret | CredentialKind::GoogleServiceAccount => {
                NamedCredentialKind::Secret
            }
            CredentialKind::AndroidKeystore | CredentialKind::IosDistribution => {
                NamedCredentialKind::SigningIdentity
            }
            CredentialKind::AppStoreConnectKey => continue,
        };
        // Files cannot name what a pipeline holds from before the library.
        if kind == NamedCredentialKind::SigningIdentity && credential.pipeline_id.is_some() {
            continue;
        }
        credential.named_in = files
            .iter()
            .filter(|(file, names)| {
                names
                    .iter()
                    .any(|named| named.kind == kind && named.name == credential.name)
                    && match &credential.project_id {
                        Some(owner) => *owner == file.project_id,
                        None => !secrets.iter().any(|own| {
                            own.scope == Scope::Project
                                && own.name == credential.name
                                && own.project_id.as_ref() == Some(&file.project_id)
                        }),
                    }
            })
            .map(|(file, _)| file.clone())
            .collect();
    }
}

async fn list(state: &AppState, holder: Holder<'_>) -> anyhow::Result<ListCredentialsResponse> {
    let pool = &state.db;
    // Whether an app hides a shared secret is asked per app, so counting the
    // users of one takes every app's secrets.
    let seen = match holder {
        Holder::App(_) => secret_places(pool, holder).await?,
        Holder::Organization | Holder::Everyone => secret_places(pool, Holder::Everyone).await?,
    };
    let uses = account_uses(pool, holder.app()).await?;
    let mut users = users_of_each(&seen, &uses).into_iter();
    let mut credentials: Vec<Credential> = seen
        .iter()
        .map(|secret| (secret, users.next().unwrap_or_default()))
        .filter(|(secret, _)| {
            !matches!(holder, Holder::Organization) || secret.scope == Scope::Instance
        })
        .map(|(secret, used_by)| {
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
                project_name: secret.project_name.clone(),
                pipeline_id: secret.pipeline_id.clone(),
                pipeline_name: secret.pipeline_name.clone(),
                detail: email,
                issuer_id: None,
                expires_at: None,
                overridden: holder.app().is_some()
                    && secret.scope == Scope::Instance
                    && seen
                        .iter()
                        .any(|other| other.scope == Scope::Project && other.name == secret.name),
                used_by,
                named_in: Vec::new(),
                created_at: secret.created_at,
                updated_at: secret.updated_at,
                updated_by: secret.updated_by.clone(),
            }
        })
        .collect();
    credentials.extend(crate::app_store_connect_keys::credentials(pool, holder).await?);
    if !matches!(holder, Holder::Organization) {
        credentials.extend(crate::signing_identities::credentials(pool, holder.app()).await?);
        credentials.extend(manage::pipeline_files(pool, holder.app()).await?);
    }
    let files = naming_files(pool, holder.app()).await?;
    note_mentions(&mut credentials, &seen, &files);
    Ok(ListCredentialsResponse { credentials })
}

#[derive(Debug, Default, Deserialize)]
pub struct InstanceCredentialsQuery {
    /// Also list what each app keeps for itself.
    #[serde(default)]
    pub apps: bool,
}

/// `GET /v1/credentials`
pub async fn list_instance_credentials(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(query): Query<InstanceCredentialsQuery>,
) -> ApiResult<ListCredentialsResponse> {
    check_permission(&state.enforcer, &auth.0.role, "instance_settings", "read").await?;
    if query.apps && crate::session::current_project_limit().is_some() {
        return Err(crate::rbac::limited_to_apps());
    }
    let holder = if query.apps {
        Holder::Everyone
    } else {
        Holder::Organization
    };
    list(&state, holder)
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
    list(&state, Holder::App(&project_id))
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
