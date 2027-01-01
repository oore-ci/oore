use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use axum::Json;
use axum::extract::{ConnectInfo, Path as AxumPath, Query, State};
use axum::http::HeaderMap;
use oore_contract::{
    BrowseLocalGitDirectoriesResponse, CreateLocalGitIntegrationRequest,
    CreateLocalGitIntegrationResponse, Integration, IntegrationRepository,
    ListIntegrationsResponse, LocalGitDirectoryEntry, LocalGitPathSuggestion, OkResponse,
};
use serde::Deserialize;
use sqlx::Row;
use tracing::{info, warn};
use uuid::Uuid;

use super::{delete_integration_records, row_to_integration};
use crate::AppState;
use crate::extractors::AuthUser;
use crate::rbac::check_permission;
use crate::util::{
    ApiFailure, ApiResult, bad_request, conflict, forbidden, internal_err, log_internal_err,
    map_store_error, not_found, now_unix,
};

const MAX_BROWSE_DIRECTORY_ENTRIES: usize = 300;

pub(crate) fn normalize_repo_path(raw: &str, field: &str) -> Result<PathBuf, ApiFailure> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad_request("invalid_input", format!("{field} is required")));
    }

    let candidate = PathBuf::from(trimmed);
    if !candidate.is_absolute() {
        return Err(bad_request(
            "invalid_input",
            format!("{field} must be an absolute path"),
        ));
    }

    std::fs::canonicalize(&candidate).map_err(|_| {
        bad_request(
            "invalid_input",
            format!("{field} does not exist or is not accessible"),
        )
    })
}

pub(crate) fn assert_git_repo(path: &std::path::Path, field: &str) -> Result<(), ApiFailure> {
    let path_str = path.to_string_lossy().into_owned();

    // Prints one line per question, and either answer is a repository.
    let output = Command::new("git")
        .args([
            "-C",
            path_str.as_str(),
            "rev-parse",
            "--is-inside-work-tree",
            "--is-bare-repository",
        ])
        .output();
    if let Ok(output) = output
        && output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "true")
    {
        return Ok(());
    }

    Err(bad_request(
        "invalid_repository",
        format!("{field} is not a valid git repository"),
    ))
}

pub(crate) fn resolve_default_branch(path: &std::path::Path) -> Option<String> {
    let path_str = path.to_string_lossy().into_owned();
    Command::new("git")
        .args(["-C", path_str.as_str(), "symbolic-ref", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) async fn resolve_branch_commit(
    repo_path: &str,
    branch: &str,
) -> Result<super::BranchHead, ApiFailure> {
    let repo_path = repo_path.to_string();
    let branch = branch.to_string();
    tokio::task::spawn_blocking(move || {
        let output = Command::new("git")
            .args([
                "-C",
                repo_path.as_str(),
                "log",
                "-1",
                "--format=%H%x1f%s",
                "--end-of-options",
                &format!("refs/heads/{branch}^{{commit}}"),
                "--",
            ])
            .output()
            .map_err(log_internal_err(
                "git_error",
                "Failed to inspect the local repository",
            ))?;
        if !output.status.success() {
            return Err(bad_request(
                "invalid_ref",
                format!("Branch '{branch}' was not found in the linked repository"),
            ));
        }
        parse_branch_head(&String::from_utf8_lossy(&output.stdout))
            .ok_or_else(|| internal_err("git_error", "Git returned an invalid commit identifier"))
    })
    .await
    .map_err(log_internal_err(
        "git_error",
        "Failed to inspect the local repository",
    ))?
}

/// `git log --format=%H%x1f%s` output as a branch head.
fn parse_branch_head(output: &str) -> Option<super::BranchHead> {
    let (sha, title) = output.trim_end_matches('\n').split_once('\x1f')?;
    let sha = sha.trim();
    if sha.is_empty() {
        return None;
    }
    let title = title.trim();
    Some(super::BranchHead {
        sha: sha.to_string(),
        title: (!title.is_empty()).then(|| title.to_string()),
    })
}

pub(crate) async fn compare_commits(
    repo_path: &str,
    base: &str,
    head: &str,
) -> Result<Vec<super::CommitSummary>, ApiFailure> {
    let repo_path = repo_path.to_string();
    let range = format!("{base}..{head}");
    tokio::task::spawn_blocking(move || {
        let output = Command::new("git")
            .args([
                "-C",
                repo_path.as_str(),
                "log",
                "--reverse",
                "--format=%s%x1f%an%x1e",
                &range,
            ])
            .output()
            .map_err(log_internal_err(
                "git_error",
                "Failed to compare repository revisions",
            ))?;
        if !output.status.success() {
            return Err(bad_request(
                "invalid_ref",
                "The previous or target commit is unavailable",
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .split('\x1e')
            .filter_map(|record| {
                let (title, author) = record.trim().split_once('\x1f')?;
                Some(super::CommitSummary {
                    title: title.to_string(),
                    author: author.to_string(),
                })
            })
            .collect())
    })
    .await
    .map_err(log_internal_err(
        "git_error",
        "Failed to compare repository revisions",
    ))?
}

pub(crate) struct LocalGitRepoInspection {
    pub canonical_str: String,
    pub default_branch: Option<String>,
    pub repo_name: String,
}

/// `field` is the request field that errors name.
pub(crate) async fn inspect_local_git_repo(
    raw_path: &str,
    field: &'static str,
) -> Result<LocalGitRepoInspection, ApiFailure> {
    let raw_path = raw_path.to_string();
    tokio::task::spawn_blocking(move || {
        let canonical_path = normalize_repo_path(&raw_path, field)?;
        assert_git_repo(&canonical_path, field)?;

        let default_branch = resolve_default_branch(&canonical_path);
        let canonical_str = canonical_path.to_string_lossy().into_owned();
        let repo_name = canonical_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "local-repo".to_string());

        Ok(LocalGitRepoInspection {
            canonical_str,
            default_branch,
            repo_name,
        })
    })
    .await
    .map_err(map_store_error("Failed to inspect the repository"))?
}

pub(crate) struct LocalGitRegistration {
    pub integration_id: String,
    pub installation_id: String,
    pub repository_id: String,
    pub created_at: i64,
}

/// Stores a local repository with an integration and installation of its own.
pub(crate) async fn register_local_git_repo(
    pool: &sqlx::SqlitePool,
    actor_user_id: &str,
    display_name: &str,
    inspection: &LocalGitRepoInspection,
) -> sqlx::Result<LocalGitRegistration> {
    let now = now_unix();
    let integration_id = Uuid::new_v4().to_string();
    let installation_id = Uuid::new_v4().to_string();
    let repository_id = Uuid::new_v4().to_string();

    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO integrations (id, provider, host_url, auth_mode, status, display_name, created_by, created_at, updated_at) \
         VALUES (?1, 'local_git', 'local://filesystem', 'local_path', 'active', ?2, ?3, ?4, ?4)",
    )
    .bind(&integration_id)
    .bind(display_name)
    .bind(actor_user_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO integration_installations (id, integration_id, external_id, account_name, account_type, permissions, created_at, updated_at) \
         VALUES (?1, ?2, ?3, 'local', 'filesystem', '{}', ?4, ?4)",
    )
    .bind(&installation_id)
    .bind(&integration_id)
    .bind(&inspection.canonical_str)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, default_branch, is_private, html_url, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?7)",
    )
    .bind(&repository_id)
    .bind(&installation_id)
    .bind(&inspection.canonical_str)
    .bind(&inspection.repo_name)
    .bind(&inspection.default_branch)
    .bind(&inspection.canonical_str)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(LocalGitRegistration {
        integration_id,
        installation_id,
        repository_id,
        created_at: now,
    })
}

#[derive(Debug, Deserialize)]
pub struct BrowseLocalGitDirectoriesQuery {
    pub path: Option<String>,
}

fn canonicalize_directory(raw: &str) -> Result<PathBuf, ApiFailure> {
    let canonical = normalize_repo_path(raw, "path")?;
    if !canonical.is_dir() {
        return Err(bad_request(
            "invalid_input",
            "path must point to a directory",
        ));
    }
    Ok(canonical)
}

fn looks_like_git_repository(path: &std::path::Path) -> bool {
    let dot_git = path.join(".git");
    dot_git.is_dir() || dot_git.is_file()
}

fn build_browse_suggestions(current_path: &std::path::Path) -> Vec<LocalGitPathSuggestion> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_if_dir = |label: &str, candidate: PathBuf| {
        let canonical = match std::fs::canonicalize(&candidate) {
            Ok(value) => value,
            Err(_) => return,
        };
        if !canonical.is_dir() {
            return;
        }
        let path = canonical.to_string_lossy().into_owned();
        if seen.insert(path.clone()) {
            out.push(LocalGitPathSuggestion {
                label: label.to_string(),
                path,
            });
        }
    };

    if let Some(home) = dirs::home_dir() {
        push_if_dir("Home", home.clone());
        push_if_dir("Desktop", home.join("Desktop"));
        push_if_dir("Documents", home.join("Documents"));
        push_if_dir("Downloads", home.join("Downloads"));
        push_if_dir("Code", home.join("Code"));
        push_if_dir("Projects", home.join("Projects"));
    }

    push_if_dir("Current", current_path.to_path_buf());
    out
}

/// `GET /v1/integrations/local-git/directories`
///
/// Lists child directories for local filesystem browsing.
pub async fn browse_local_git_directories(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    auth: AuthUser,
    Query(params): Query<BrowseLocalGitDirectoriesQuery>,
) -> ApiResult<BrowseLocalGitDirectoriesResponse> {
    if check_permission(&state.enforcer, &auth.0.role, "integrations", "write")
        .await
        .is_err()
    {
        check_permission(&state.enforcer, &auth.0.role, "projects", "write").await?;
    }

    let effective_ip = crate::effective_client_ip(peer_addr, &headers);
    if !effective_ip.is_loopback() {
        warn!(
            peer_ip = %peer_addr.ip(),
            source_ip = %effective_ip,
            "blocked local git directory browsing from non-loopback client"
        );
        return Err(forbidden(
            "loopback_required",
            "Local filesystem browsing is only available from loopback clients",
        ));
    }

    let requested_path = params.path.clone();
    let response = tokio::task::spawn_blocking(move || {
        let current_path = if let Some(path) = requested_path.as_deref() {
            canonicalize_directory(path)?
        } else {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
            std::fs::canonicalize(&home).unwrap_or(home)
        };

        let read_dir = std::fs::read_dir(&current_path).map_err(|_| {
            bad_request("invalid_input", "path does not exist or is not accessible")
        })?;

        let mut directories = Vec::new();
        for entry_result in read_dir {
            let entry = match entry_result {
                Ok(value) => value,
                Err(_) => continue,
            };
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.starts_with('.') {
                continue;
            }

            let candidate = entry.path();
            let metadata = match std::fs::metadata(&candidate) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if !metadata.is_dir() {
                continue;
            }

            let canonical = std::fs::canonicalize(&candidate).unwrap_or(candidate);
            directories.push(LocalGitDirectoryEntry {
                name: file_name,
                path: canonical.to_string_lossy().into_owned(),
                is_git_repository: looks_like_git_repository(&canonical),
            });
        }

        directories.sort_by(|a, b| {
            b.is_git_repository
                .cmp(&a.is_git_repository)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        directories.truncate(MAX_BROWSE_DIRECTORY_ENTRIES);

        let current_path_str = current_path.to_string_lossy().into_owned();
        let parent_path = current_path
            .parent()
            .map(|path| path.to_string_lossy().into_owned())
            .filter(|path| path != &current_path_str && !path.is_empty());

        Ok(BrowseLocalGitDirectoriesResponse {
            current_path: current_path_str,
            current_is_git_repository: looks_like_git_repository(&current_path),
            parent_path,
            directories,
            suggestions: build_browse_suggestions(&current_path),
        })
    })
    .await
    .map_err(map_store_error("Failed to browse local filesystem"))??;

    Ok(Json(response))
}

/// `POST /v1/integrations/local-git`
///
/// Registers a local filesystem git repository as an integration source.
pub async fn create_local_git_integration(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<CreateLocalGitIntegrationRequest>,
) -> ApiResult<CreateLocalGitIntegrationResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "write").await?;

    let pool = state.db.clone();

    let inspection = inspect_local_git_repo(&req.repository_path, "repository_path").await?;
    let display_name = req
        .display_name
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| inspection.repo_name.clone());

    let existing_id: Option<String> = sqlx::query_scalar(
        "SELECT i.id FROM integrations i \
         JOIN integration_installations inst ON inst.integration_id = i.id \
         JOIN integration_repositories r ON r.installation_id = inst.id \
         WHERE i.provider = 'local_git' AND r.external_id = ?1 \
         LIMIT 1",
    )
    .bind(&inspection.canonical_str)
    .fetch_optional(&pool)
    .await
    .map_err(map_store_error("Failed to check existing integrations"))?;
    if let Some(integration_id) = existing_id {
        return Err(conflict(
            "already_exists",
            format!("Repository already connected via integration {integration_id}"),
        ));
    }

    let ids = register_local_git_repo(&pool, &auth.0.user_id, &display_name, &inspection)
        .await
        .map_err(map_store_error("Failed to create integration"))?;
    let details = serde_json::json!({
        "provider": "local_git",
        "repository_path": inspection.canonical_str,
        "created_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "integration_created",
        "integration",
        Some(&ids.integration_id),
        Some(&details),
    )
    .await;

    info!(
        integration_id = %ids.integration_id,
        repo_name = %inspection.repo_name,
        "local git integration created"
    );

    let integration = Integration {
        id: ids.integration_id,
        provider: "local_git".to_string(),
        host_url: "local://filesystem".to_string(),
        auth_mode: "local_path".to_string(),
        status: "active".to_string(),
        status_reason: None,
        status_checked_at: None,
        display_name: Some(display_name),
        app_id: None,
        app_slug: None,
        created_by: auth.0.user_id,
        created_at: ids.created_at,
        updated_at: ids.created_at,
    };
    let repository = IntegrationRepository {
        id: ids.repository_id,
        installation_id: ids.installation_id,
        external_id: inspection.canonical_str,
        full_name: inspection.repo_name,
        default_branch: inspection.default_branch,
        is_private: true,
        avatar_url: None,
        created_at: ids.created_at,
        updated_at: ids.created_at,
    };

    Ok(Json(CreateLocalGitIntegrationResponse {
        integration,
        repository,
    }))
}

/// `GET /v1/integrations/local-git`
///
/// Lists local git integrations.
pub async fn list_local_git_integrations(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<ListIntegrationsResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "read").await?;
    let pool = state.db.clone();

    let rows = sqlx::query(
        "SELECT * FROM integrations WHERE provider = 'local_git' ORDER BY created_at DESC",
    )
    .fetch_all(&pool)
    .await
    .map_err(map_store_error("Failed to list integrations"))?;
    let total = i64::try_from(rows.len()).unwrap_or(0);
    let active_total = i64::try_from(
        rows.iter()
            .filter(|row| row.get::<String, _>("status") == "active")
            .count(),
    )
    .unwrap_or(0);
    let integrations = rows.iter().map(row_to_integration).collect::<Vec<_>>();

    Ok(Json(ListIntegrationsResponse {
        integrations,
        total,
        active_total,
    }))
}

/// `DELETE /v1/integrations/local-git/{id}`
///
/// Deletes a local git integration.
pub async fn delete_local_git_integration(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<OkResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "delete").await?;
    let pool = state.db.clone();

    let row = sqlx::query(
        "SELECT display_name FROM integrations WHERE id = ?1 AND provider = 'local_git'",
    )
    .bind(&id)
    .fetch_optional(&pool)
    .await
    .map_err(map_store_error("Failed to query integration"))?
    .ok_or_else(|| not_found("not_found", "Local git integration not found"))?;

    let display_name: Option<String> = row.get("display_name");

    super::refuse_with_active_builds(&pool, &id).await?;
    delete_integration_records(&pool, &id)
        .await
        .map_err(map_store_error("Failed to delete integration"))?;

    let details = serde_json::json!({
        "provider": "local_git",
        "display_name": display_name,
        "deleted_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "integration_deleted",
        "integration",
        Some(&id),
        Some(&details),
    )
    .await;

    Ok(Json(OkResponse { ok: true }))
}

#[cfg(test)]
mod branch_head_tests {
    use super::parse_branch_head;

    #[test]
    fn reads_sha_and_subject() {
        let head = parse_branch_head("abc123\x1ffix: show the head commit\n").unwrap();
        assert_eq!(head.sha, "abc123");
        assert_eq!(head.title.as_deref(), Some("fix: show the head commit"));
    }

    #[test]
    fn empty_subject_is_none() {
        let head = parse_branch_head("abc123\x1f\n").unwrap();
        assert_eq!(head.title, None);
        assert!(parse_branch_head("\n").is_none());
    }
}
