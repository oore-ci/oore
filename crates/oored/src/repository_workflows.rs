use crate::util::ApiFailure;
use crate::util::{bad_gateway, bad_request, conflict, internal_err, not_found};
use crate::util::{log_bad_gateway, log_internal_err};
use std::collections::HashSet;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use futures_util::{StreamExt, TryStreamExt, stream};
use oore_contract::{
    BuildPlatform, DiscoverRepositoryWorkflowsResponse, PipelineExecutionConfig, PlanRequest,
    ProjectAppDetection, RepositoryConfig, RepositoryWorkflowExecutionPreview,
    RepositoryWorkflowPreview, ScmProvider, parse_repository_config,
    validate_repository_config_path,
};
use serde::Deserialize;
use sqlx::Row;

use crate::AppState;
use crate::app_icon::RepositoryFile;
use crate::extractors::AuthUser;
use crate::project_rbac::ProjectPermission;
use crate::util::{api_err, map_store_error};

use crate::util::ApiResult;

const MAX_WORKFLOW_FILES: usize = 16;
const MAX_WORKFLOW_BYTES: usize = 128 * 1024;
const MAX_DIRECTORY_RESPONSE_BYTES: usize = 512 * 1024;
/// Files read from GitHub at a time. GitHub allows an app 100 requests at
/// once, shared by everything the daemon does.
const MAX_PARALLEL_READS: usize = 8;

#[derive(Debug, Deserialize)]
pub struct DiscoverRepositoryWorkflowsQuery {
    #[serde(rename = "ref")]
    reference: Option<String>,
    path: Option<String>,
}

pub(crate) struct ProjectSource {
    pub(crate) repository_id: String,
    pub(crate) provider: ScmProvider,
    integration_id: String,
    installation_external_id: String,
    repository_external_id: String,
    full_name: String,
    host_url: String,
    auth_mode: String,
    local_path: Option<String>,
    pub(crate) default_reference: Option<String>,
}

fn validate_reference(reference: &str) -> Result<String, ApiFailure> {
    let reference = reference.trim();
    if reference.is_empty()
        || reference.len() > 255
        || reference.starts_with('-')
        || reference.chars().any(char::is_control)
    {
        return Err(bad_request(
            "invalid_ref",
            "ref must be a non-empty branch, tag, or commit name up to 255 characters",
        ));
    }
    Ok(reference.to_string())
}

fn workflow_candidates(
    explicit_path: Option<&str>,
    directory_paths: impl IntoIterator<Item = String>,
) -> Result<(Vec<String>, bool), ApiFailure> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for path in explicit_path
        .into_iter()
        .map(str::to_string)
        .chain([".oore.yaml".to_string(), ".oore.yml".to_string()])
        .chain(directory_paths)
    {
        if validate_repository_config_path(&path).is_err() || !seen.insert(path.clone()) {
            continue;
        }
        if paths.len() == MAX_WORKFLOW_FILES {
            return Ok((paths, true));
        }
        paths.push(path);
    }
    Ok((paths, false))
}

/// Whether a repository root entry is a config file such as
/// `.oore.release.yaml`. `.oore.yaml` and `.oore.yml` are always tried first.
fn is_root_config_name(name: &str) -> bool {
    name.starts_with(".oore.")
        && (name.ends_with(".yaml") || name.ends_with(".yml"))
        && !name.contains('/')
}

fn is_yaml_name(name: &str) -> bool {
    name.ends_with(".yaml") || name.ends_with(".yml")
}

/// Directories under `.oore` that discovery lists, one level deep.
const MAX_CONFIG_SUBDIRECTORIES: usize = 8;

/// `.oore/` config files from paths relative to `.oore`: files directly in it
/// and one directory below, such as `.oore/release/nightly.yaml`.
fn directory_config_paths<'a>(relative: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut top = Vec::new();
    let mut nested = Vec::new();
    for path in relative {
        if !is_yaml_name(path) {
            continue;
        }
        match path.matches('/').count() {
            0 => top.push(format!(".oore/{path}")),
            1 => nested.push(format!(".oore/{path}")),
            _ => {}
        }
    }
    top.sort();
    nested.sort();
    top.extend(nested);
    top
}

fn root_config_paths<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut paths = names
        .into_iter()
        .filter(|name| is_root_config_name(name))
        .map(str::to_string)
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

/// The execution a discovered file stands for, in the v1 preview shape. A v2
/// file with several workflows previews its first one.
fn preview_execution(config: RepositoryConfig) -> Result<PipelineExecutionConfig, String> {
    match config {
        RepositoryConfig::V1(config) => Ok(*config),
        RepositoryConfig::V2(v2) => {
            let first = v2.workflow_names().first().map(|name| name.to_string());
            RepositoryConfig::V2(v2)
                .plan(PlanRequest {
                    workflow: first.as_deref(),
                    ..PlanRequest::default()
                })
                .map(|plan| plan.to_execution_config())
        }
    }
}

fn preview(path: String, raw: &str) -> RepositoryWorkflowPreview {
    let parsed = parse_repository_config(raw).and_then(|config| {
        let workflows = config
            .workflow_names()
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        preview_execution(config).map(|execution| (execution, workflows))
    });
    match parsed {
        Ok((config, workflows)) => RepositoryWorkflowPreview {
            path,
            valid: true,
            errors: Vec::new(),
            workflows,
            execution: Some(RepositoryWorkflowExecutionPreview {
                platforms: config.platforms,
                flutter_version: config.flutter_version,
                commands: config.commands,
                platform_build_args: config.platform_build_args,
                platform_commands: config.platform_commands,
                env_keys: config.env.into_iter().map(|entry| entry.key).collect(),
                artifact_patterns: config.artifact_patterns,
                build_number_offset: config.build_number_offset,
                runs_on: config.runs_on,
                isolation: config.isolation,
            }),
        },
        Err(error) => RepositoryWorkflowPreview {
            path,
            valid: false,
            errors: if error.starts_with("YAML parse error:") {
                let location = error
                    .rfind(" at line ")
                    .map_or_default(|index| &error[index..]);
                vec![format!(
                    "YAML is invalid{location}; check its syntax and value types"
                )]
            } else {
                error.lines().map(str::to_string).collect()
            },
            execution: None,
            workflows: Vec::new(),
        },
    }
}

async fn response_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ApiFailure> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(bad_gateway(
            "source_response_too_large",
            "The source provider returned more data than workflow discovery allows",
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(log_bad_gateway(
        "source_api_error",
        "Failed to read the source provider response",
    ))? {
        if bytes.len() + chunk.len() > max_bytes {
            return Err(bad_gateway(
                "source_response_too_large",
                "The source provider returned more data than workflow discovery allows",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn provider_error(provider: &str, status: reqwest::StatusCode) -> ApiFailure {
    bad_gateway(
        "source_api_error",
        format!("{provider} returned {status} while discovering repository workflows"),
    )
}

fn gitlab_api_url(host_url: &str, suffix: &[&str]) -> Result<url::Url, ApiFailure> {
    let mut url = url::Url::parse(host_url)
        .map_err(|_| internal_err("invalid_source_host", "The linked GitLab host is invalid"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(internal_err(
            "invalid_source_host",
            "The linked GitLab host is invalid",
        ));
    }
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .map_err(|_| internal_err("invalid_source_host", "The linked GitLab host is invalid"))?
        .clear()
        .extend(["api", "v4"])
        .extend(suffix.iter().copied());
    Ok(url)
}

fn source_client() -> Result<&'static reqwest::Client, ApiFailure> {
    crate::integrations::scm_http_client().map_err(log_internal_err(
        "http_client_error",
        "Failed to create the source provider client",
    ))
}

async fn gitlab_request(
    client: &reqwest::Client,
    source: &ProjectSource,
    token: &str,
    url: url::Url,
) -> Result<reqwest::Response, ApiFailure> {
    let request = client.get(url).header("User-Agent", "oore-ci");
    let request = if source.auth_mode == "oauth_app" {
        request.header("Authorization", format!("Bearer {token}"))
    } else {
        request.header("PRIVATE-TOKEN", token)
    };
    request.send().await.map_err(log_bad_gateway(
        "source_api_error",
        "Failed to communicate with GitLab",
    ))
}

/// Root `.oore.*.yaml` files. Listing the root is best effort: a repository
/// whose root is too large to list still discovers the usual paths.
async fn gitlab_root_config_paths(
    client: &reqwest::Client,
    source: &ProjectSource,
    token: &str,
    reference: &str,
) -> Vec<String> {
    #[derive(Deserialize)]
    struct TreeEntry {
        name: String,
        #[serde(rename = "type")]
        kind: String,
    }
    let Ok(mut url) = gitlab_api_url(
        &source.host_url,
        &[
            "projects",
            &source.repository_external_id,
            "repository",
            "tree",
        ],
    ) else {
        return Vec::new();
    };
    url.query_pairs_mut()
        .append_pair("ref", reference)
        .append_pair("per_page", "100");
    let Ok(response) = gitlab_request(client, source, token, url).await else {
        return Vec::new();
    };
    if !response.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = response_bytes(response, MAX_DIRECTORY_RESPONSE_BYTES).await else {
        return Vec::new();
    };
    let entries = serde_json::from_slice::<Vec<TreeEntry>>(&body).unwrap_or_default();
    root_config_paths(
        entries
            .iter()
            .filter(|entry| entry.kind == "blob")
            .map(|entry| entry.name.as_str()),
    )
}

async fn discover_gitlab(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    reference: &str,
    explicit_path: Option<&str>,
) -> Result<(Vec<RepositoryWorkflowPreview>, bool), ApiFailure> {
    let token =
        crate::integrations::gitlab::access_token(pool, encryption_key, &source.integration_id)
            .await?;
    let client = source_client()?;
    let mut tree_url = gitlab_api_url(
        &source.host_url,
        &[
            "projects",
            &source.repository_external_id,
            "repository",
            "tree",
        ],
    )?;
    tree_url
        .query_pairs_mut()
        .append_pair("path", ".oore")
        .append_pair("ref", reference)
        .append_pair("recursive", "true")
        .append_pair("per_page", "100");
    let tree_response = gitlab_request(client, source, &token, tree_url).await?;
    let tree_truncated = tree_response
        .headers()
        .get("x-next-page")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.is_empty());
    let directory_paths = if tree_response.status() == StatusCode::NOT_FOUND {
        Vec::new()
    } else if tree_response.status().is_success() {
        #[derive(Deserialize)]
        struct TreeEntry {
            path: String,
            #[serde(rename = "type")]
            kind: String,
        }
        let body = response_bytes(tree_response, MAX_DIRECTORY_RESPONSE_BYTES).await?;
        let entries = serde_json::from_slice::<Vec<TreeEntry>>(&body).map_err(log_bad_gateway(
            "source_parse_error",
            "Failed to parse the GitLab repository tree",
        ))?;
        directory_config_paths(
            entries
                .iter()
                .filter(|entry| entry.kind == "blob")
                .filter_map(|entry| entry.path.strip_prefix(".oore/")),
        )
    } else {
        return Err(provider_error("GitLab", tree_response.status()));
    };

    let root_paths = gitlab_root_config_paths(client, source, &token, reference).await;
    let (paths, truncated) =
        workflow_candidates(explicit_path, root_paths.into_iter().chain(directory_paths))?;
    let mut workflows = Vec::new();
    for path in paths {
        let mut file_url = gitlab_api_url(
            &source.host_url,
            &[
                "projects",
                &source.repository_external_id,
                "repository",
                "files",
                &path,
                "raw",
            ],
        )?;
        file_url.query_pairs_mut().append_pair("ref", reference);
        let response = gitlab_request(client, source, &token, file_url).await?;
        if response.status() == StatusCode::NOT_FOUND {
            continue;
        }
        if !response.status().is_success() {
            return Err(provider_error("GitLab", response.status()));
        }
        let body = response_bytes(response, MAX_WORKFLOW_BYTES).await?;
        let raw = std::str::from_utf8(&body).map_err(|_| {
            bad_gateway(
                "invalid_workflow_encoding",
                format!("{path} must be UTF-8 text"),
            )
        })?;
        workflows.push(preview(path, raw));
    }
    Ok((workflows, truncated || tree_truncated))
}

async fn github_get(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    path: &str,
    reference: &str,
    raw: bool,
) -> Result<reqwest::Response, ApiFailure> {
    let url = github_contents_url(&source.full_name, path, reference);
    let accept = if raw {
        "application/vnd.github.raw+json"
    } else {
        "application/vnd.github+json"
    };
    github_request(pool, encryption_key, source, url, accept).await
}

async fn github_request(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    url: url::Url,
    accept: &str,
) -> Result<reqwest::Response, ApiFailure> {
    crate::integrations::github::send_as_installation(
        pool,
        encryption_key,
        &source.integration_id,
        &source.installation_external_id,
        |client, token| {
            client
                .get(url.clone())
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", accept)
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header("User-Agent", "oore-ci")
        },
    )
    .await?
    .map_err(log_bad_gateway(
        "source_api_error",
        "Failed to communicate with GitHub",
    ))
}

fn github_api_url() -> url::Url {
    url::Url::parse(&crate::integrations::github::api_base_url()).expect("static GitHub API URL")
}

fn github_contents_url(full_name: &str, path: &str, reference: &str) -> url::Url {
    let mut url = github_api_url();
    url.path_segments_mut()
        .expect("GitHub API URL supports path segments")
        .extend(["repos"])
        .extend(full_name.split('/'))
        .extend(["contents"])
        .extend(path.split('/'));
    url.query_pairs_mut().append_pair("ref", reference);
    url
}

/// Root `.oore.*.yaml` files, best effort like [`gitlab_root_config_paths`].
async fn github_root_config_paths(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    reference: &str,
) -> Vec<String> {
    #[derive(Deserialize)]
    struct ContentEntry {
        name: String,
        #[serde(rename = "type")]
        kind: String,
    }
    let Ok(response) = github_get(pool, encryption_key, source, "", reference, false).await else {
        return Vec::new();
    };
    if !response.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = response_bytes(response, MAX_DIRECTORY_RESPONSE_BYTES).await else {
        return Vec::new();
    };
    let entries = serde_json::from_slice::<Vec<ContentEntry>>(&body).unwrap_or_default();
    root_config_paths(
        entries
            .iter()
            .filter(|entry| entry.kind == "file")
            .map(|entry| entry.name.as_str()),
    )
}

/// Config files in the root and in `.oore`, listed one directory at a time.
async fn list_github_config_paths(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    reference: &str,
) -> Result<(Vec<String>, bool), ApiFailure> {
    let tree_response = github_get(pool, encryption_key, source, ".oore", reference, false).await?;
    let mut skipped_directories = false;
    let directory_paths = if tree_response.status() == StatusCode::NOT_FOUND {
        Vec::new()
    } else if tree_response.status().is_success() {
        #[derive(Deserialize)]
        struct ContentEntry {
            name: String,
            #[serde(rename = "type")]
            kind: String,
        }
        let body = response_bytes(tree_response, MAX_DIRECTORY_RESPONSE_BYTES).await?;
        let entries =
            serde_json::from_slice::<Vec<ContentEntry>>(&body).map_err(log_bad_gateway(
                "source_parse_error",
                "Failed to parse the GitHub repository contents",
            ))?;
        let mut relative = entries
            .iter()
            .filter(|entry| entry.kind == "file")
            .map(|entry| entry.name.clone())
            .collect::<Vec<_>>();
        // One directory below `.oore`, best effort like the root listing.
        let mut directories = entries
            .iter()
            .filter(|entry| entry.kind == "dir")
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        directories.sort();
        skipped_directories = directories.len() > MAX_CONFIG_SUBDIRECTORIES;
        for directory in directories.into_iter().take(MAX_CONFIG_SUBDIRECTORIES) {
            let path = format!(".oore/{directory}");
            let Ok(response) =
                github_get(pool, encryption_key, source, &path, reference, false).await
            else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let Ok(body) = response_bytes(response, MAX_DIRECTORY_RESPONSE_BYTES).await else {
                continue;
            };
            relative.extend(
                serde_json::from_slice::<Vec<ContentEntry>>(&body)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|entry| entry.kind == "file")
                    .map(|entry| format!("{directory}/{}", entry.name)),
            );
        }
        directory_config_paths(relative.iter().map(String::as_str))
    } else {
        return Err(provider_error("GitHub", tree_response.status()));
    };

    let mut paths = github_root_config_paths(pool, encryption_key, source, reference).await;
    paths.extend(directory_paths);
    Ok((paths, skipped_directories))
}

#[derive(Deserialize)]
struct GithubTree {
    tree: Vec<GithubTreeEntry>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
struct GithubTreeEntry {
    path: String,
    sha: String,
    #[serde(default)]
    mode: String,
    #[serde(rename = "type")]
    kind: String,
}

impl GithubTree {
    fn has_file(&self, path: &str) -> bool {
        self.tree
            .iter()
            .any(|entry| entry.kind == "blob" && entry.path == path)
    }

    /// The same files, in the same order, as [`list_github_config_paths`].
    fn config_paths(&self) -> (Vec<String>, bool) {
        const SYMLINK_MODE: &str = "120000";
        let mut directories = self
            .tree
            .iter()
            .filter(|entry| entry.kind == "tree")
            .filter_map(|entry| entry.path.strip_prefix(".oore/"))
            .filter(|directory| !directory.contains('/'))
            .collect::<Vec<_>>();
        directories.sort();
        let skipped_directories = directories.len() > MAX_CONFIG_SUBDIRECTORIES;
        directories.truncate(MAX_CONFIG_SUBDIRECTORIES);
        let files = || {
            self.tree
                .iter()
                .filter(|entry| entry.kind == "blob" && entry.mode != SYMLINK_MODE)
                .map(|entry| entry.path.as_str())
        };
        let mut paths = root_config_paths(files());
        paths.extend(directory_config_paths(
            files()
                .filter_map(|path| path.strip_prefix(".oore/"))
                .filter(|path| {
                    path.split_once('/')
                        .is_none_or(|(directory, _)| directories.contains(&directory))
                }),
        ));
        (paths, skipped_directories)
    }
}

/// GitHub's list of all files at `reference`: a commit, branch or tag.
async fn github_tree_response(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    reference: &str,
) -> Result<reqwest::Response, ApiFailure> {
    let mut url = github_api_url();
    url.path_segments_mut()
        .expect("GitHub API URL supports path segments")
        .extend(["repos"])
        .extend(source.full_name.split('/'))
        .extend(["git", "trees", reference]);
    url.query_pairs_mut().append_pair("recursive", "1");
    github_request(
        pool,
        encryption_key,
        source,
        url,
        "application/vnd.github+json",
    )
    .await
}

/// All files at `reference`, or `None` when GitHub cannot list them in one
/// reasonable answer and they have to be looked up one by one.
async fn complete_github_tree(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    reference: &str,
) -> Result<Option<GithubTree>, ApiFailure> {
    /// Over ten thousand files. A longer list takes more time to download
    /// than the single reads it saves.
    const MAX_BYTES: usize = 4 * 1024 * 1024;

    let response = github_tree_response(pool, encryption_key, source, reference).await?;
    // The single reads would get the same answer.
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) {
        return Err(provider_error("GitHub", response.status()));
    }
    if !response.status().is_success() {
        return Ok(None);
    }
    let Ok(body) = response_bytes(response, MAX_BYTES).await else {
        return Ok(None);
    };
    Ok(serde_json::from_slice::<GithubTree>(&body)
        .ok()
        .filter(|tree| !tree.truncated))
}

/// `Ok(None)` when the file does not exist, or no longer does.
async fn read_github_workflow(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    path: String,
    reference: &str,
) -> Result<Option<RepositoryWorkflowPreview>, ApiFailure> {
    let raw = read_repository_file(pool, encryption_key, source, &path, reference).await?;
    Ok(raw.map(|raw| preview(path, &raw)))
}

/// `tree` is the complete list of files, when there is one.
async fn discover_github(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    reference: &str,
    explicit_path: Option<&str>,
    tree: Option<&GithubTree>,
) -> Result<(Vec<RepositoryWorkflowPreview>, bool), ApiFailure> {
    let (listed, skipped_directories) = match tree {
        Some(tree) => tree.config_paths(),
        None => list_github_config_paths(pool, encryption_key, source, reference).await?,
    };
    let (mut paths, truncated) = workflow_candidates(explicit_path, listed)?;
    if let Some(tree) = tree {
        paths.retain(|path| explicit_path == Some(path.as_str()) || tree.has_file(path));
    }
    let reads = paths
        .into_iter()
        .map(|path| read_github_workflow(pool, encryption_key, source, path, reference))
        .collect::<Vec<_>>();
    // In order, so the first error is the one reading one by one would give.
    let workflows = stream::iter(reads)
        .buffered(MAX_PARALLEL_READS)
        .try_collect::<Vec<_>>()
        .await?;
    Ok((
        workflows.into_iter().flatten().collect(),
        truncated || skipped_directories,
    ))
}

fn read_limited_stdout(
    mut command: Command,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, std::io::Error> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut output)?;
    let status = child.wait()?;
    // Checked first: git is killed for writing more than was read, so its
    // status would say the file is missing.
    if output.len() > max_bytes {
        return Err(std::io::Error::other("git output exceeded discovery limit"));
    }
    if !status.success() {
        return Ok(None);
    }
    Ok(Some(output))
}

async fn discover_local(
    repo_path: &str,
    reference: &str,
    explicit_path: Option<&str>,
) -> Result<(Vec<RepositoryWorkflowPreview>, bool), ApiFailure> {
    let repo_path = repo_path.to_string();
    let reference = reference.to_string();
    let explicit_path = explicit_path.map(str::to_string);
    tokio::task::spawn_blocking(move || {
        let commit_output = Command::new("git")
            .args([
                "-C",
                repo_path.as_str(),
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ])
            .output()
            .map_err(log_internal_err(
                "git_error",
                "Failed to inspect the local repository",
            ))?;
        if !commit_output.status.success() {
            return Err(bad_request(
                "invalid_ref",
                format!("ref '{reference}' was not found in the linked repository"),
            ));
        }
        let commit = String::from_utf8(commit_output.stdout)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                internal_err("git_error", "Git returned an invalid commit identifier")
            })?;

        let mut tree = Command::new("git");
        tree.args([
            "-C",
            repo_path.as_str(),
            "ls-tree",
            "-r",
            "--name-only",
            &format!("{commit}:.oore"),
        ]);
        let directory_paths = match read_limited_stdout(tree, MAX_DIRECTORY_RESPONSE_BYTES) {
            Ok(Some(bytes)) => directory_config_paths(String::from_utf8_lossy(&bytes).lines()),
            Ok(None) => Vec::new(),
            Err(_) => {
                return Err(api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "repository_tree_too_large",
                    "The repository contains too many workflow files to discover safely",
                ));
            }
        };
        let mut root = Command::new("git");
        root.args(["-C", repo_path.as_str(), "ls-tree", "--name-only", &commit]);
        let root_paths = match read_limited_stdout(root, MAX_DIRECTORY_RESPONSE_BYTES) {
            Ok(Some(bytes)) => root_config_paths(String::from_utf8_lossy(&bytes).lines()),
            _ => Vec::new(),
        };
        let (paths, truncated) = workflow_candidates(
            explicit_path.as_deref(),
            root_paths.into_iter().chain(directory_paths),
        )?;
        let mut workflows = Vec::new();
        for path in paths {
            let object = format!("{commit}:{path}");
            let size = Command::new("git")
                .args(["-C", repo_path.as_str(), "cat-file", "-s", &object])
                .output()
                .map_err(log_internal_err(
                    "git_error",
                    "Failed to inspect the local repository",
                ))?;
            if !size.status.success() {
                continue;
            }
            let size = String::from_utf8_lossy(&size.stdout)
                .trim()
                .parse::<usize>()
                .unwrap_or(usize::MAX);
            if size > MAX_WORKFLOW_BYTES {
                return Err(api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "workflow_too_large",
                    format!("{path} exceeds the {MAX_WORKFLOW_BYTES} byte discovery limit"),
                ));
            }
            let mut cat = Command::new("git");
            cat.args(["-C", repo_path.as_str(), "cat-file", "blob", &object]);
            let body = read_limited_stdout(cat, MAX_WORKFLOW_BYTES)
                .map_err(|_| {
                    internal_err("git_error", "Failed to read the local repository workflow")
                })?
                .ok_or_else(|| {
                    internal_err("git_error", "Failed to read the local repository workflow")
                })?;
            let raw = std::str::from_utf8(&body).map_err(|_| {
                bad_request(
                    "invalid_workflow_encoding",
                    format!("{path} must be UTF-8 text"),
                )
            })?;
            workflows.push(preview(path, raw));
        }
        Ok((workflows, truncated))
    })
    .await
    .map_err(log_internal_err(
        "git_error",
        "Failed to inspect the local repository",
    ))?
}

pub(crate) async fn load_project_source(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> Result<ProjectSource, ApiFailure> {
    let row = sqlx::query(
        "SELECT p.repository_id, i.id AS integration_id, i.provider, i.host_url, i.auth_mode, \
                inst.external_id AS installation_external_id, r.external_id AS repository_external_id, \
                r.full_name, r.default_branch AS repository_default_branch, \
                p.default_branch AS project_default_branch \
         FROM projects p \
         JOIN integration_repositories r ON r.id = p.repository_id \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN integrations i ON i.id = inst.integration_id \
         WHERE p.id = ?1 AND i.status = 'active'",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .map_err(crate::util::map_store_error("Failed to load the project source"))?
    .ok_or_else(|| {
        not_found("source_not_found",
            "The project does not have an active linked repository",
        )
    })?;
    let provider_raw: String = row.get("provider");
    let provider = provider_raw.parse::<ScmProvider>().map_err(|_| {
        bad_request(
            "unsupported_provider",
            "The linked repository provider does not support workflow discovery",
        )
    })?;
    let repository_external_id: String = row.get("repository_external_id");
    let project_default: Option<String> = row.get("project_default_branch");
    let repository_default: Option<String> = row.get("repository_default_branch");
    let set = |branch: &String| !branch.trim().is_empty();
    let default_reference = project_default
        .filter(set)
        .or(repository_default.filter(set));
    Ok(ProjectSource {
        repository_id: row.get("repository_id"),
        provider,
        integration_id: row.get("integration_id"),
        installation_external_id: row.get("installation_external_id"),
        repository_external_id: repository_external_id.clone(),
        full_name: row.get("full_name"),
        host_url: row.get("host_url"),
        auth_mode: row.get("auth_mode"),
        local_path: (provider == ScmProvider::LocalGit).then_some(repository_external_id),
        default_reference,
    })
}

/// Config files at `reference`, read through the project's source provider.
/// The bool is true when more files existed than discovery reads.
pub(crate) async fn discover_at(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    reference: &str,
    explicit_path: Option<&str>,
) -> Result<(Vec<RepositoryWorkflowPreview>, bool), ApiFailure> {
    match source.provider {
        ScmProvider::Github => {
            let tree = complete_github_tree(pool, encryption_key, source, reference).await?;
            discover_github(
                pool,
                encryption_key,
                source,
                reference,
                explicit_path,
                tree.as_ref(),
            )
            .await
        }
        ScmProvider::Gitlab => {
            discover_gitlab(pool, encryption_key, source, reference, explicit_path).await
        }
        ScmProvider::LocalGit => {
            discover_local(
                source.local_path.as_deref().unwrap_or_default(),
                reference,
                explicit_path,
            )
            .await
        }
    }
}

/// The commit `branch` points at, through the project's source provider.
pub(crate) async fn resolve_source_branch(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    branch: &str,
) -> Result<String, ApiFailure> {
    let branch = validate_reference(branch)?;
    crate::integrations::resolve_branch_commit(pool, encryption_key, &source.repository_id, &branch)
        .await
}

// ── Reading one pipeline file ───────────────────────────────────

/// Paths the runner tries, in order, for a pipeline's repository file:
/// `config_path`, then the legacy `.oore.yml` when it is `.oore.yaml`.
pub(crate) fn config_path_candidates(config_path: &str) -> Vec<String> {
    let path = config_path.trim();
    if path == ".oore.yaml" {
        vec![path.to_string(), ".oore.yml".to_string()]
    } else {
        vec![path.to_string()]
    }
}

/// Read one repository text file at `reference`. `Ok(None)` when it does not
/// exist.
async fn read_repository_file(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    path: &str,
    reference: &str,
) -> Result<Option<String>, ApiFailure> {
    let body = read_repository_bytes(
        pool,
        encryption_key,
        source,
        path,
        reference,
        MAX_WORKFLOW_BYTES,
    )
    .await?;
    body.map(String::from_utf8).transpose().map_err(|_| {
        bad_gateway(
            "invalid_workflow_encoding",
            format!("{path} must be UTF-8 text"),
        )
    })
}

/// Read one repository file of at most `max_bytes` at `reference`. `Ok(None)`
/// when it does not exist.
pub(crate) async fn read_repository_bytes(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    path: &str,
    reference: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ApiFailure> {
    let body = match source.provider {
        ScmProvider::Github => {
            let response = github_get(pool, encryption_key, source, path, reference, true).await?;
            if response.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !response.status().is_success() {
                return Err(provider_error("GitHub", response.status()));
            }
            response_bytes(response, max_bytes).await?
        }
        ScmProvider::Gitlab => {
            let token = crate::integrations::gitlab::access_token(
                pool,
                encryption_key,
                &source.integration_id,
            )
            .await?;
            let mut url = gitlab_api_url(
                &source.host_url,
                &[
                    "projects",
                    &source.repository_external_id,
                    "repository",
                    "files",
                    path,
                    "raw",
                ],
            )?;
            url.query_pairs_mut().append_pair("ref", reference);
            let response = gitlab_request(source_client()?, source, &token, url).await?;
            if response.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !response.status().is_success() {
                return Err(provider_error("GitLab", response.status()));
            }
            response_bytes(response, max_bytes).await?
        }
        ScmProvider::LocalGit => {
            let repo_path = source.local_path.clone().unwrap_or_default();
            let object = format!("{reference}:{path}");
            let body = tokio::task::spawn_blocking(move || {
                let mut cat = Command::new("git");
                cat.args(["-C", repo_path.as_str(), "cat-file", "blob", &object]);
                read_limited_stdout(cat, max_bytes)
            })
            .await
            .map_err(log_internal_err(
                "git_error",
                "Failed to inspect the local repository",
            ))?
            .map_err(|_| {
                api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "workflow_too_large",
                    format!("{path} exceeds the {max_bytes} byte limit"),
                )
            })?;
            match body {
                Some(body) => body,
                None => return Ok(None),
            }
        }
    };
    Ok(Some(body))
}

/// The most a provider's list of a repository's files may weigh.
const MAX_TREE_BYTES: usize = 24 * 1024 * 1024;
/// GitLab lists 100 files a time, so a large repository is read in part: the
/// platform folders first, then this many pages of the rest.
const MAX_TREE_PAGES: usize = 20;

/// The files of a repository at commit `sha`. GitHub and GitLab cut the list
/// of a very large repository short.
pub(crate) async fn list_repository_files(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    sha: &str,
) -> Result<Vec<RepositoryFile>, ApiFailure> {
    match source.provider {
        ScmProvider::Github => {
            let response = github_tree_response(pool, encryption_key, source, sha).await?;
            if !response.status().is_success() {
                return Err(provider_error("GitHub", response.status()));
            }
            let body = response_bytes(response, MAX_TREE_BYTES).await?;
            let tree = serde_json::from_slice::<GithubTree>(&body).map_err(log_bad_gateway(
                "source_parse_error",
                "Failed to parse the GitHub repository tree",
            ))?;
            Ok(tree
                .tree
                .into_iter()
                .filter(|entry| entry.kind == "blob")
                .map(|entry| RepositoryFile {
                    path: entry.path,
                    blob: entry.sha,
                })
                .collect())
        }
        ScmProvider::Gitlab => {
            let token = crate::integrations::gitlab::access_token(
                pool,
                encryption_key,
                &source.integration_id,
            )
            .await?;
            let mut files = Vec::new();
            for folder in ["ios", "android", "macos", ""] {
                gitlab_folder_files(source, &token, sha, folder, &mut files).await?;
            }
            files.sort_by(|a, b| a.path.cmp(&b.path));
            files.dedup();
            Ok(files)
        }
        ScmProvider::LocalGit => {
            let repo_path = source.local_path.clone().unwrap_or_default();
            let sha = sha.to_string();
            let output = tokio::task::spawn_blocking(move || {
                let mut tree = Command::new("git");
                tree.args(["-C", repo_path.as_str(), "ls-tree", "-r", "-z", &sha]);
                read_limited_stdout(tree, MAX_TREE_BYTES)
            })
            .await
            .map_err(log_internal_err(
                "git_error",
                "Failed to inspect the local repository",
            ))?
            .map_err(log_internal_err(
                "git_error",
                "Failed to inspect the local repository",
            ))?
            .ok_or_else(|| internal_err("git_error", "Failed to inspect the local repository"))?;
            Ok(git_tree_files(&output))
        }
    }
}

/// Files in `git ls-tree -r -z` output: `mode type blob<TAB>path<NUL>`.
fn git_tree_files(output: &[u8]) -> Vec<RepositoryFile> {
    String::from_utf8_lossy(output)
        .split('\0')
        .filter_map(|line| {
            let (about, path) = line.split_once('\t')?;
            let mut about = about.split(' ').skip(1);
            (about.next()? == "blob").then_some(())?;
            Some(RepositoryFile {
                path: path.to_string(),
                blob: about.next()?.to_string(),
            })
        })
        .collect()
}

/// Adds the files below `folder`, up to [`MAX_TREE_PAGES`] pages of them. A
/// folder that is not there adds none.
async fn gitlab_folder_files(
    source: &ProjectSource,
    token: &str,
    sha: &str,
    folder: &str,
    files: &mut Vec<RepositoryFile>,
) -> Result<(), ApiFailure> {
    #[derive(Deserialize)]
    struct Entry {
        id: String,
        path: String,
        #[serde(rename = "type")]
        kind: String,
    }
    for page in 1..=MAX_TREE_PAGES {
        let mut url = gitlab_api_url(
            &source.host_url,
            &[
                "projects",
                &source.repository_external_id,
                "repository",
                "tree",
            ],
        )?;
        url.query_pairs_mut()
            .append_pair("path", folder)
            .append_pair("ref", sha)
            .append_pair("recursive", "true")
            .append_pair("per_page", "100")
            .append_pair("page", &page.to_string());
        let response = gitlab_request(source_client()?, source, token, url).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        if !response.status().is_success() {
            return Err(provider_error("GitLab", response.status()));
        }
        let more = response
            .headers()
            .get("x-next-page")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| !value.is_empty());
        let body = response_bytes(response, MAX_DIRECTORY_RESPONSE_BYTES).await?;
        let entries = serde_json::from_slice::<Vec<Entry>>(&body).map_err(log_bad_gateway(
            "source_parse_error",
            "Failed to parse the GitLab repository tree",
        ))?;
        files.extend(
            entries
                .into_iter()
                .filter(|entry| entry.kind == "blob")
                .map(|entry| RepositoryFile {
                    path: entry.path,
                    blob: entry.id,
                }),
        );
        if !more {
            break;
        }
    }
    Ok(())
}

/// The repository's own picture, or its owner's, as the provider gives it.
/// `Ok(None)` when it has none.
pub(crate) async fn read_repository_picture(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ApiFailure> {
    let address: Option<String> =
        sqlx::query_scalar("SELECT avatar_url FROM integration_repositories WHERE id = ?1")
            .bind(&source.repository_id)
            .fetch_optional(pool)
            .await
            .map_err(map_store_error("Failed to load the repository picture"))?
            .flatten();
    let Some(address) = address.filter(|address| !address.trim().is_empty()) else {
        return Ok(None);
    };
    match source.provider {
        ScmProvider::Github => {
            let Some(url) = github_picture_url(&address) else {
                return Ok(None);
            };
            let response = source_client()?
                .get(url)
                .header("User-Agent", "oore-ci")
                .send()
                .await
                .map_err(log_bad_gateway(
                    "source_api_error",
                    "Failed to communicate with GitHub",
                ))?;
            if response.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !response.status().is_success() {
                return Err(provider_error("GitHub", response.status()));
            }
            response_bytes(response, max_bytes).await.map(Some)
        }
        ScmProvider::Gitlab => crate::integrations::gitlab::fetch_repository_avatar(
            pool,
            encryption_key,
            &source.integration_id,
            &source.host_url,
            &source.auth_mode,
            &source.repository_external_id,
            &address,
        )
        .await
        .map(|(_, bytes)| Some(bytes)),
        ScmProvider::LocalGit => Ok(None),
    }
}

/// Only GitHub's own picture host is asked, whatever the stored address says.
fn github_picture_url(address: &str) -> Option<url::Url> {
    let mut url = url::Url::parse(address).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("avatars.githubusercontent.com") {
        return None;
    }
    url.query_pairs_mut().append_pair("s", "192");
    Some(url)
}

/// A pipeline's repository file as the runner would find it at `reference`.
pub(crate) enum PipelineFile {
    /// No file, so the pipeline's UI configuration applies.
    Missing,
    /// The file exists but does not parse; builds fail with `error`.
    Invalid { path: String, error: String },
    Parsed {
        path: String,
        config: Box<RepositoryConfig>,
    },
}

/// Read and parse a pipeline's repository file at `reference`, trying the
/// same paths as the runner. `reference` defaults to the project's default
/// branch; `Ok(None)` when there is none to read.
pub(crate) async fn load_pipeline_file(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    project_id: &str,
    config_path: &str,
    reference: Option<&str>,
) -> Result<Option<PipelineFile>, ApiFailure> {
    let source = load_project_source(pool, project_id).await?;
    let Some(reference) = reference.or(source.default_reference.as_deref()) else {
        return Ok(None);
    };
    let reference = validate_reference(reference)?;
    for path in config_path_candidates(config_path) {
        if validate_repository_config_path(&path).is_err() {
            continue;
        }
        let Some(raw) =
            read_repository_file(pool, encryption_key, &source, &path, &reference).await?
        else {
            continue;
        };
        return Ok(Some(match parse_repository_config(&raw) {
            Ok(config) => PipelineFile::Parsed {
                path,
                config: Box::new(config),
            },
            Err(error) => PipelineFile::Invalid { path, error },
        }));
    }
    Ok(Some(PipelineFile::Missing))
}

/// The ref [`load_pipeline_file`] reads when none is asked for.
pub(crate) async fn project_default_reference(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> Result<Option<String>, ApiFailure> {
    Ok(load_project_source(pool, project_id)
        .await?
        .default_reference)
}

/// `GET /v1/projects/{project_id}/repository-workflows` — discover repository-owned configs.
pub async fn discover_repository_workflows(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Query(query): Query<DiscoverRepositoryWorkflowsQuery>,
) -> ApiResult<DiscoverRepositoryWorkflowsResponse> {
    let pool = state.db.clone();
    crate::project_rbac::require_project_access(
        &pool,
        &auth.0,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;

    let source = load_project_source(&pool, &project_id).await?;
    let reference = match query.reference.as_deref() {
        Some(reference) => reference,
        None => source.default_reference.as_deref().ok_or_else(|| {
            conflict(
                "missing_default_branch",
                "Set a project default branch before discovering repository workflows",
            )
        })?,
    };
    let reference = validate_reference(reference)?;
    let explicit_path = query.path.as_deref().map(str::trim);
    if let Some(path) = explicit_path
        && let Err(error) = validate_repository_config_path(path)
    {
        return Err(bad_request("invalid_config_path", format!("path {error}")));
    }

    let (workflows, truncated) = discover_at(
        &pool,
        &state.encryption_key,
        &source,
        &reference,
        explicit_path,
    )
    .await?;

    // A missing ref and a valid repository with no workflow files both produce
    // provider 404s. Resolve only the empty result so the latter stays a normal
    // empty discovery response while invalid refs get an actionable error.
    if workflows.is_empty() {
        match source.provider {
            ScmProvider::Github => {
                crate::integrations::github::resolve_branch_commit(
                    &pool,
                    &state.encryption_key,
                    &source.integration_id,
                    &source.installation_external_id,
                    &source.full_name,
                    &reference,
                )
                .await?;
            }
            ScmProvider::Gitlab => {
                crate::integrations::gitlab::resolve_branch_commit(
                    &pool,
                    &state.encryption_key,
                    &source.integration_id,
                    &source.host_url,
                    &source.auth_mode,
                    &source.repository_external_id,
                    &reference,
                )
                .await?;
            }
            ScmProvider::LocalGit => {}
        }
    }

    Ok(Json(DiscoverRepositoryWorkflowsResponse {
        project_id,
        provider: source.provider,
        reference,
        workflows,
        truncated,
    }))
}

/// Files whose presence says a platform folder holds a buildable app.
const PLATFORM_MARKERS: [(BuildPlatform, &[&str]); 3] = [
    (
        BuildPlatform::Android,
        &["android/app/build.gradle", "android/app/build.gradle.kts"],
    ),
    (
        BuildPlatform::Ios,
        &["ios/Runner/Info.plist", "ios/Podfile"],
    ),
    (
        BuildPlatform::Macos,
        &["macos/Runner/Info.plist", "macos/Podfile"],
    ),
];

/// Whether a read failed on a file that is there: too large, or not text.
fn file_is_unreadable((status, error): &ApiFailure) -> bool {
    *status == StatusCode::PAYLOAD_TOO_LARGE
        || matches!(
            error.code.as_str(),
            "source_response_too_large" | "invalid_workflow_encoding"
        )
}

/// Detection goes on without a pubspec it cannot read.
fn unreadable_is_absent(error: ApiFailure) -> Result<Option<String>, ApiFailure> {
    if file_is_unreadable(&error) {
        Ok(None)
    } else {
        Err(error)
    }
}

/// Whether `path` exists at `reference`, also when it cannot be read as text.
async fn repository_file_exists(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    path: &str,
    reference: &str,
) -> Result<bool, ApiFailure> {
    match read_repository_file(pool, encryption_key, source, path, reference).await {
        Ok(found) => Ok(found.is_some()),
        Err(error) if file_is_unreadable(&error) => Ok(true),
        Err(error) => Err(error),
    }
}

/// The app name and whether `pubspec.yaml` depends on Flutter.
pub(crate) fn read_pubspec(raw: &str) -> (Option<String>, bool) {
    let name = raw.lines().find_map(|line| {
        let value = line.strip_prefix("name:")?.trim();
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        (!value.is_empty()).then(|| value.to_string())
    });
    let flutter = raw.lines().any(|line| {
        let line = line.trim_end();
        line == "flutter:" || line.trim_start().starts_with("sdk: flutter")
    });
    (name, flutter)
}

type FoundApp = (Option<String>, Vec<BuildPlatform>);
type Discovered = Result<(Vec<RepositoryWorkflowPreview>, bool), ApiFailure>;

/// The text of `pubspec.yaml` and the platforms with an app, looked up one
/// file at a time.
async fn find_app(
    pool: &sqlx::SqlitePool,
    key: &[u8],
    source: &ProjectSource,
    reference: &str,
) -> Result<FoundApp, ApiFailure> {
    let pubspec = read_repository_file(pool, key, source, "pubspec.yaml", reference)
        .await
        .or_else(unreadable_is_absent)?;
    let mut platforms = Vec::new();
    for (platform, markers) in PLATFORM_MARKERS {
        for marker in markers {
            if repository_file_exists(pool, key, source, marker, reference).await? {
                platforms.push(platform);
                break;
            }
        }
    }
    Ok((pubspec, platforms))
}

/// [`find_app`] and the config files, from one list of the repository's files
/// when GitHub gives a complete one.
async fn detect_github_app(
    pool: &sqlx::SqlitePool,
    key: &[u8],
    source: &ProjectSource,
    reference: &str,
) -> Result<(FoundApp, Discovered), ApiFailure> {
    let Some(tree) = complete_github_tree(pool, key, source, reference).await? else {
        let found = find_app(pool, key, source, reference).await?;
        let workflows = discover_github(pool, key, source, reference, None, None).await;
        return Ok((found, workflows));
    };
    let platforms = PLATFORM_MARKERS
        .into_iter()
        .filter(|(_, markers)| markers.iter().any(|marker| tree.has_file(marker)))
        .map(|(platform, _)| platform)
        .collect();
    let pubspec = async {
        if tree.has_file("pubspec.yaml") {
            read_repository_file(pool, key, source, "pubspec.yaml", reference)
                .await
                .or_else(unreadable_is_absent)
        } else {
            Ok(None)
        }
    };
    let (pubspec, workflows) = tokio::join!(
        pubspec,
        discover_github(pool, key, source, reference, None, Some(&tree)),
    );
    Ok(((pubspec?, platforms), workflows))
}

/// `GET /v1/projects/{project_id}/app-detection` — what app the repository
/// holds, to propose its first pipelines.
pub async fn detect_project_app(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ProjectAppDetection> {
    let pool = state.db.clone();
    crate::project_rbac::require_project_access(
        &pool,
        &auth.0,
        &project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;

    let source = load_project_source(&pool, &project_id).await?;
    let reference = source.default_reference.clone().ok_or_else(|| {
        conflict(
            "missing_default_branch",
            "Set a project default branch before Oore reads the repository",
        )
    })?;
    let reference = validate_reference(&reference)?;
    let key = &state.encryption_key;

    let detected = match source.provider {
        ScmProvider::Github => detect_github_app(&pool, key, &source, &reference).await?,
        ScmProvider::Gitlab | ScmProvider::LocalGit => {
            let found = find_app(&pool, key, &source, &reference).await?;
            let workflows = discover_at(&pool, key, &source, &reference, None).await;
            (found, workflows)
        }
    };
    let ((pubspec, platforms), workflows) = detected;
    let (app_name, flutter) = pubspec
        .as_deref()
        .map(read_pubspec)
        .unwrap_or((None, false));
    let (workflows, _) = workflows.unwrap_or_else(|(status, error)| {
        tracing::warn!(%project_id, %status, error = %error.error, "app detection could not read the config files");
        Default::default()
    });
    let config_files = workflows
        .into_iter()
        .filter(|workflow| workflow.valid)
        .map(|workflow| workflow.path)
        .collect();

    Ok(Json(ProjectAppDetection {
        reference,
        flutter,
        app_name,
        platforms,
        config_files,
    }))
}

#[cfg(test)]
mod file_tests {
    use std::process::Command;

    use super::{git_tree_files, github_picture_url, read_limited_stdout};

    #[test]
    fn output_over_the_limit_is_an_error_and_not_a_missing_file() {
        let shell = |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            command
        };
        // Killed for writing on after the reader stopped.
        assert!(read_limited_stdout(shell("yes"), 10).is_err());
        assert_eq!(read_limited_stdout(shell("exit 1"), 10).unwrap(), None);
        assert_eq!(
            read_limited_stdout(shell("printf ok"), 10).unwrap(),
            Some(b"ok".to_vec())
        );
    }

    #[test]
    fn a_git_tree_lists_files_and_not_submodules() {
        let files = git_tree_files(
            b"100644 blob aa11\tios/My App/icon.png\x00160000 commit bb22\tlib/sub\x00",
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "ios/My App/icon.png");
        assert_eq!(files[0].blob, "aa11");
    }

    #[test]
    fn pictures_come_from_github_only() {
        let url = github_picture_url("https://avatars.githubusercontent.com/u/9919?v=4").unwrap();
        assert_eq!(url.query(), Some("v=4&s=192"));
        assert!(github_picture_url("http://avatars.githubusercontent.com/u/1").is_none());
        assert!(github_picture_url("https://169.254.169.254/latest").is_none());
    }
}

#[cfg(test)]
mod detection_tests {
    use super::read_pubspec;

    #[test]
    fn a_flutter_pubspec_names_the_app() {
        let raw = "name: coin\ndescription: Coins\n\ndependencies:\n  flutter:\n    sdk: flutter\n\nflutter:\n  uses-material-design: true\n";
        assert_eq!(read_pubspec(raw), (Some("coin".to_string()), true));
    }

    #[test]
    fn a_dart_package_is_not_a_flutter_app() {
        let raw = "name: 'tool'\nenvironment:\n  sdk: ^3.5.0\n";
        assert_eq!(read_pubspec(raw), (Some("tool".to_string()), false));
    }
}

#[cfg(test)]
mod preview_tests {
    use super::{
        config_path_candidates, directory_config_paths, preview, root_config_paths,
        workflow_candidates,
    };

    #[test]
    fn oore_directory_files_are_found_one_level_deep() {
        assert_eq!(
            directory_config_paths([
                "release/nightly.yaml",
                "ci.yaml",
                "notes.md",
                "a/b/too-deep.yaml",
                "adhoc.yml",
            ]),
            [
                ".oore/adhoc.yml",
                ".oore/ci.yaml",
                ".oore/release/nightly.yaml"
            ]
        );
    }

    #[test]
    fn oore_yaml_reads_a_legacy_oore_yml() {
        assert_eq!(
            config_path_candidates(".oore.yaml"),
            [".oore.yaml", ".oore.yml"]
        );
        assert_eq!(config_path_candidates(".oore.yml"), [".oore.yml"]);
        assert_eq!(
            config_path_candidates(".oore/release.yaml"),
            [".oore/release.yaml"]
        );
    }

    #[test]
    fn root_config_files_are_offered_after_the_default_names() {
        let root = root_config_paths([
            "README.md",
            ".oore.yaml",
            ".oore.release.yaml",
            ".oore.adhoc.yml",
            ".oorerc",
            ".oore",
        ]);
        assert_eq!(
            root,
            [".oore.adhoc.yml", ".oore.release.yaml", ".oore.yaml"]
        );
        let (paths, truncated) =
            workflow_candidates(None, root.into_iter().chain([".oore/ci.yaml".into()])).unwrap();
        assert!(!truncated);
        assert_eq!(
            paths,
            [
                ".oore.yaml",
                ".oore.yml",
                ".oore.adhoc.yml",
                ".oore.release.yaml",
                ".oore/ci.yaml"
            ]
        );
    }

    #[test]
    fn v1_and_v2_files_preview_in_the_same_shape() {
        let v1 = preview(".oore.yaml".into(), "version: 1\nplatforms: [android]\n");
        assert!(v1.valid, "{:?}", v1.errors);
        assert_eq!(v1.execution.unwrap().artifact_patterns.len(), 2);

        let v2 = preview(
            ".oore.yaml".into(),
            "version: 2\ntargets:\n  android:\n    build: flutter build apk --release\nsteps:\n  - name: Get packages\n    run: flutter pub get\n  - build\nenv:\n  TOKEN: ${{ secrets.TOKEN }}\nworkflows:\n  adhoc: {}\n  release:\n    targets:\n      android:\n        build: flutter build appbundle --release\n",
        );
        assert!(v2.valid, "{:?}", v2.errors);
        assert_eq!(v2.workflows, ["adhoc", "release"]);
        assert!(v1.workflows.is_empty());
        let execution = v2.execution.unwrap();
        assert_eq!(execution.commands.pre_build, ["flutter pub get"]);
        assert_eq!(
            execution.platform_commands.android.as_deref(),
            Some("flutter build apk --release")
        );
        // Values never leave the daemon; only keys are shown.
        assert_eq!(execution.env_keys, ["TOKEN"]);

        let invalid = preview(
            ".oore.yaml".into(),
            "version: 2\ntargets:\n  android:\n    build: echo ${{ vars.NOPE }}\n",
        );
        assert!(!invalid.valid);
        assert_eq!(
            invalid.errors,
            ["targets.android.build refers to vars.NOPE, which is not defined"]
        );
    }
}

#[cfg(test)]
#[path = "repository_workflows_github_tests.rs"]
mod github_tests;
