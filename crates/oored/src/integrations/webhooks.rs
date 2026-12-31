use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use oore_contract::WebhookResponse;
use ring::hmac;
use sha2::{Digest, Sha256};
use sqlx::Row;
use tokio::sync::mpsc;
use tokio::task::{Id as TaskId, JoinSet};
use tracing::{error, info, warn};
use uuid::Uuid;

use super::require_remote_mode;
use crate::AppState;
use crate::crypto;
use crate::incidents::{self, IncidentInput};
use crate::util::{
    ApiFailure, ApiResult, api_err, constant_time_eq, log_bad_request, map_store_error, now_unix,
    unauthorized,
};

/// Maximum webhook body size (1 MB).
const MAX_WEBHOOK_BODY_SIZE: usize = 1_048_576;

/// Maximum age of a webhook event before rejection (5 minutes).
/// Webhook secret cache TTL (seconds).
const WEBHOOK_SECRET_CACHE_TTL_SECS: i64 = 60;
const WEBHOOK_WAKE_CAPACITY: usize = 1;
const WEBHOOK_RECOVERY_INTERVAL_SECS: u64 = 30;
/// Webhooks processed at once, at most one per repository.
const WEBHOOK_LANES: usize = 4;
const WEBHOOK_PROCESSING_LEASE_SECS: i64 = 5 * 60;
/// How long a failed webhook waits before each retry. A hiccup costs seconds,
/// and together they outlast a short outage.
const WEBHOOK_RETRY_DELAYS_SECS: [i64; 7] = [2, 5, 15, 30, 60, 60, 60];
const MAX_WEBHOOK_PROCESSING_ATTEMPTS: i64 = WEBHOOK_RETRY_DELAYS_SECS.len() as i64 + 1;
/// How long after its arrival a webhook that waits for a retry holds back newer
/// ones of its repository. Just over the sum of the retry delays.
pub(crate) const WEBHOOK_ORDER_HOLD_SECS: i64 = 4 * 60;

/// How often a webhook that needs a repository its provider cannot serve is
/// tried after that, and for how long after its arrival: an outage of GitHub
/// can last hours, and a build must not be lost to one.
const SOURCE_RETRY_SECS: i64 = 5 * 60;
const SOURCE_RETRY_WINDOW_SECS: i64 = 24 * 60 * 60;

/// How the stored error of a webhook that waits for its source starts.
const SOURCE_UNAVAILABLE: &str = "source unavailable: ";
/// How long a push that was given up stays in sight.
const GIVEN_UP_SHOWN_SECS: i64 = 7 * 24 * 60 * 60;

/// The provider could not serve what a webhook needs to decide on its builds.
#[derive(Debug)]
struct SourceUnavailable(String);

impl std::fmt::Display for SourceUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{SOURCE_UNAVAILABLE}{}", self.0)
    }
}

impl std::error::Error for SourceUnavailable {}

#[derive(Debug, Clone)]
struct CachedWebhookSecret {
    integration_id: String,
    repository_id: Option<String>,
    repository_external_id: Option<String>,
    secret: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
struct ProviderSecretCache {
    refreshed_at: i64,
    entries: Arc<Vec<CachedWebhookSecret>>,
}

#[derive(Debug, Default)]
struct WebhookSecretCache {
    github: ProviderSecretCache,
    gitlab: ProviderSecretCache,
}

impl WebhookSecretCache {
    fn provider(&self, provider: WebhookProvider) -> &ProviderSecretCache {
        match provider {
            WebhookProvider::Github => &self.github,
            WebhookProvider::Gitlab => &self.gitlab,
        }
    }

    fn provider_mut(&mut self, provider: WebhookProvider) -> &mut ProviderSecretCache {
        match provider {
            WebhookProvider::Github => &mut self.github,
            WebhookProvider::Gitlab => &mut self.gitlab,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WebhookProvider {
    Github,
    Gitlab,
}

impl WebhookProvider {
    fn as_str(self) -> &'static str {
        match self {
            WebhookProvider::Github => "github",
            WebhookProvider::Gitlab => "gitlab",
        }
    }
}

static WEBHOOK_SECRET_CACHE: OnceLock<tokio::sync::RwLock<WebhookSecretCache>> = OnceLock::new();

fn webhook_secret_cache() -> &'static tokio::sync::RwLock<WebhookSecretCache> {
    WEBHOOK_SECRET_CACHE.get_or_init(Default::default)
}

pub(crate) async fn invalidate_webhook_secret_cache(provider: WebhookProvider) {
    let mut cache = webhook_secret_cache().write().await;
    *cache.provider_mut(provider) = ProviderSecretCache::default();
}

async fn get_webhook_secrets(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    provider: WebhookProvider,
    force_refresh: bool,
) -> Result<Arc<Vec<CachedWebhookSecret>>, ApiFailure> {
    let now = now_unix();

    if !force_refresh {
        let cached = {
            let cache = webhook_secret_cache().read().await;
            let slot = cache.provider(provider);
            (now - slot.refreshed_at <= WEBHOOK_SECRET_CACHE_TTL_SECS).then(|| slot.entries.clone())
        };
        if let Some(entries) = cached {
            return Ok(entries);
        }
    }

    let query = match provider {
        WebhookProvider::Github => {
            "SELECT i.id AS integration_id, NULL AS repository_id, \
                    NULL AS repository_external_id, \
                    c.encrypted_value AS encrypted_secret \
             FROM integrations i \
             JOIN integration_credentials c ON c.integration_id = i.id \
             WHERE i.provider = 'github' AND i.status = 'active' \
             AND c.credential_type = 'webhook_secret'"
        }
        WebhookProvider::Gitlab => {
            "SELECT i.id AS integration_id, r.id AS repository_id, \
                    r.external_id AS repository_external_id, \
                    s.encrypted_secret \
             FROM integration_repository_webhook_secrets s \
             JOIN integration_repositories r ON r.id = s.repository_id \
             JOIN integration_installations inst ON inst.id = r.installation_id \
             JOIN integrations i ON i.id = inst.integration_id \
             WHERE i.provider = 'gitlab' AND i.status = 'active'"
        }
    };
    let rows = sqlx::query(query)
        .fetch_all(pool)
        .await
        .map_err(map_store_error("Internal error"))?;

    let mut decrypted = Vec::with_capacity(rows.len());
    for row in rows {
        let integration_id: String = row.get("integration_id");
        let encrypted_secret: String = row.get("encrypted_secret");
        let Ok(secret) = crypto::decrypt(&encrypted_secret, encryption_key) else {
            error!(
                integration_id = %integration_id,
                provider = provider.as_str(),
                "failed to decrypt webhook secret"
            );
            continue;
        };
        decrypted.push(CachedWebhookSecret {
            integration_id,
            repository_id: row.get("repository_id"),
            repository_external_id: row.get("repository_external_id"),
            secret: secret.into_bytes(),
        });
    }

    let entries = Arc::new(decrypted);
    let mut cache = webhook_secret_cache().write().await;
    let slot = cache.provider_mut(provider);
    slot.refreshed_at = now;
    slot.entries = entries.clone();
    Ok(entries)
}

async fn match_webhook_secret(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    provider: WebhookProvider,
    predicate: impl Fn(&CachedWebhookSecret) -> bool,
) -> Result<Option<CachedWebhookSecret>, ApiFailure> {
    let secrets = get_webhook_secrets(pool, encryption_key, provider, false).await?;
    if let Some(found) = secrets.iter().find(|c| predicate(c)) {
        // The list may be a minute old. A source that was turned off or
        // removed since then, or whose secret was, is not accepted from it.
        if secret_still_stands(pool, provider, found).await? {
            return Ok(Some(found.clone()));
        }
    }
    let refreshed = get_webhook_secrets(pool, encryption_key, provider, true).await?;
    Ok(refreshed.iter().find(|c| predicate(c)).cloned())
}

async fn secret_still_stands(
    pool: &sqlx::SqlitePool,
    provider: WebhookProvider,
    secret: &CachedWebhookSecret,
) -> Result<bool, ApiFailure> {
    let (query, id) = match provider {
        WebhookProvider::Github => (
            "SELECT EXISTS (SELECT 1 FROM integrations i \
             JOIN integration_credentials c ON c.integration_id = i.id \
             WHERE i.id = ?1 AND i.provider = 'github' AND i.status = 'active' \
             AND c.credential_type = 'webhook_secret')",
            Some(&secret.integration_id),
        ),
        WebhookProvider::Gitlab => (
            "SELECT EXISTS (SELECT 1 FROM integration_repository_webhook_secrets s \
             JOIN integration_repositories r ON r.id = s.repository_id \
             JOIN integration_installations inst ON inst.id = r.installation_id \
             JOIN integrations i ON i.id = inst.integration_id \
             WHERE r.id = ?1 AND i.provider = 'gitlab' AND i.status = 'active')",
            secret.repository_id.as_ref(),
        ),
    };
    sqlx::query_scalar(query)
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Internal error"))
}

/// Normalized webhook event for downstream processing.
#[derive(Debug, Clone)]
pub struct NormalizedWebhookEvent {
    pub provider: String,
    pub event_type: String,
    pub delivery_id: String,
    pub integration_id: String,
    pub repository_full_name: Option<String>,
    pub repository_external_id: Option<String>,
    pub source_repository_external_id: Option<String>,
    pub target_repository_external_id: Option<String>,
    pub action: Option<String>,
    pub change_number: Option<String>,
    pub branch: Option<String>,
    /// Tag name for tag pushes.
    pub tag: Option<String>,
    pub commit_sha: Option<String>,
    pub previous_commit_sha: Option<String>,
    /// Files changed by a push, when the payload lists all of its commits.
    pub changed_files: Option<Vec<String>>,
    /// Revision a pull request's changes are compared against.
    pub compare_base: Option<String>,
    /// Branch a pull or merge request targets.
    pub target_branch: Option<String>,
    pub actor: Option<String>,
    pub payload: serde_json::Value,
}

pub fn start_webhook_processor(
    pool: sqlx::SqlitePool,
    encryption_key: Vec<u8>,
) -> mpsc::Sender<()> {
    let (sender, mut receiver) = mpsc::channel::<()>(WEBHOOK_WAKE_CAPACITY);

    let worker_pool = pool.clone();
    tokio::spawn(async move {
        let mut lanes = JoinSet::new();
        // The repository of each webhook in `lanes`.
        let mut busy: HashMap<TaskId, String> = HashMap::new();
        loop {
            let next_due = loop {
                if lanes.len() >= WEBHOOK_LANES {
                    break None;
                }
                match claim_next_webhook(&worker_pool, &busy).await {
                    Ok(NextWebhook::Claimed { id, repository }) => {
                        let work = work_on_webhook(worker_pool.clone(), encryption_key.clone(), id);
                        busy.insert(lanes.spawn(work).id(), repository);
                    }
                    Ok(NextWebhook::NoneDue(next_due)) => break next_due,
                    Err(error) => {
                        error!(%error, "failed to claim webhook work");
                        break None;
                    }
                }
            };
            let wait =
                Duration::from_secs(next_due.map_or(0, |due| (due - now_unix()).max(0) as u64));
            tokio::select! {
                woken = receiver.recv() => {
                    if woken.is_none() {
                        return;
                    }
                }
                Some(done) = lanes.join_next_with_id() => {
                    let id = match done {
                        Ok((id, ())) => id,
                        Err(error) => {
                            error!(%error, "webhook processing stopped");
                            error.id()
                        }
                    };
                    busy.remove(&id);
                }
                () = tokio::time::sleep(wait), if next_due.is_some() => {}
            }
        }
    });

    let recovery_sender = sender.clone();
    tokio::spawn(async move {
        loop {
            match fail_exhausted_webhook_leases(&pool).await {
                Ok(0) => {}
                Ok(failed) => warn!(failed, "failed webhooks with expired processing leases"),
                Err(error) => error!(%error, "failed to expire webhook processing leases"),
            }
            if signal_webhook_processor(&recovery_sender).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(WEBHOOK_RECOVERY_INTERVAL_SECS)).await;
        }
    });

    sender
}

async fn work_on_webhook(pool: sqlx::SqlitePool, encryption_key: Vec<u8>, webhook_id: String) {
    if let Err(error) = process_claimed_webhook(&pool, &encryption_key, &webhook_id).await {
        error!(%error, %webhook_id, "webhook processing failed");
        if let Err(store_error) = record_webhook_processing_error(&pool, &webhook_id, &error).await
        {
            error!(%store_error, %webhook_id, "failed to record webhook processing error");
        }
    }
}

fn signal_webhook_processor(sender: &mpsc::Sender<()>) -> Result<(), ()> {
    match sender.try_send(()) {
        Ok(()) | Err(mpsc::error::TrySendError::Full(())) => Ok(()),
        Err(mpsc::error::TrySendError::Closed(())) => Err(()),
    }
}

fn wake_webhook_processor(state: &AppState) -> Result<(), ApiFailure> {
    signal_webhook_processor(&state.webhook_wake).map_err(|()| {
        api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "webhook_queue_unavailable",
            "Webhook processing is unavailable",
        )
    })
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn check_body_size(body: &Bytes) -> Result<(), ApiFailure> {
    if body.len() > MAX_WEBHOOK_BODY_SIZE {
        return Err(api_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Webhook payload exceeds size limit",
        ));
    }
    Ok(())
}

async fn parse_payload_and_check_remote(
    body: &Bytes,
    pool: &sqlx::SqlitePool,
) -> Result<serde_json::Value, ApiFailure> {
    let payload = serde_json::from_slice(body)
        .map_err(log_bad_request("invalid_payload", "Invalid JSON payload"))?;
    require_remote_mode(pool).await?;
    Ok(payload)
}

/// Whether this delivery is known. One that failed for good is taken up again:
/// someone pressed "Redeliver" on GitHub or "Resend request" on GitLab, which
/// send it with the same ID. It builds each pipeline at most once either way.
async fn is_duplicate_delivery(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    delivery_id: &str,
) -> Result<bool, ApiFailure> {
    let existing: Option<String> = sqlx::query_scalar(
        "UPDATE integration_webhooks \
         SET processing_attempts = CASE status WHEN 'failed' THEN 0 ELSE processing_attempts END, \
             processed_at = CASE status WHEN 'failed' THEN NULL ELSE processed_at END, \
             status = CASE status WHEN 'failed' THEN 'received' ELSE status END \
         WHERE integration_id = ?1 AND provider_delivery_id = ?2 RETURNING id",
    )
    .bind(integration_id)
    .bind(delivery_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to check webhook delivery"))?;
    Ok(existing.is_some())
}

async fn store_and_wake_webhook(
    state: &AppState,
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    delivery_id: &str,
    event_type: &str,
    payload: &serde_json::Value,
    now: i64,
) -> Result<(), ApiFailure> {
    sqlx::query(
        "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, status, received_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'received', ?6)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(integration_id)
    .bind(delivery_id)
    .bind(event_type)
    .bind(payload.to_string())
    .bind(now)
    .execute(pool)
    .await
    .map_err(map_store_error("Failed to store webhook"))?;
    wake_webhook_processor(state)
}

fn json_id(value: Option<&serde_json::Value>) -> Option<String> {
    let id = match value? {
        serde_json::Value::String(id) => id.clone(),
        serde_json::Value::Number(id) => id.to_string(),
        _ => return None,
    };
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

fn json_str(value: Option<&serde_json::Value>) -> Option<String> {
    value?.as_str().map(String::from)
}

fn json_non_empty_string(value: Option<&serde_json::Value>) -> Option<String> {
    value?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// `POST /v1/webhooks/github` — GitHub webhook receiver.
///
/// No auth middleware, no CORS — called directly by GitHub.
/// Verifies X-Hub-Signature-256 HMAC, checks idempotency, ACKs fast.
pub async fn github_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<WebhookResponse> {
    check_body_size(&body)?;

    let signature = header_str(&headers, "x-hub-signature-256").ok_or_else(|| {
        warn!("GitHub webhook missing X-Hub-Signature-256");
        unauthorized("missing_signature", "X-Hub-Signature-256 header required")
    })?;
    let delivery_id = header_str(&headers, "x-github-delivery").unwrap_or("");
    let event_type = header_str(&headers, "x-github-event").unwrap_or("unknown");

    let pool = state.db.clone();
    let payload = parse_payload_and_check_remote(&body, &pool).await?;

    let matched = match_webhook_secret(
        &pool,
        &state.encryption_key,
        WebhookProvider::Github,
        |candidate| verify_github_signature(signature, &body, &candidate.secret),
    )
    .await?;
    let integration_id = matched
        .map(|candidate| candidate.integration_id)
        .ok_or_else(|| {
            warn!("GitHub webhook signature verification failed for all integrations");
            unauthorized("invalid_signature", "Webhook signature verification failed")
        })?;
    // Its permissions, repositories or suspension changed.
    if event_type.starts_with("installation") {
        super::github::forget_installation_tokens(&integration_id);
    }

    if !delivery_id.is_empty() && is_duplicate_delivery(&pool, &integration_id, delivery_id).await?
    {
        wake_webhook_processor(&state)?;
        info!(delivery_id = %delivery_id, "duplicate GitHub webhook delivery, returning OK");
        return Ok(Json(WebhookResponse {
            ok: true,
            duplicate: Some(true),
        }));
    }

    store_and_wake_webhook(
        &state,
        &pool,
        &integration_id,
        delivery_id,
        event_type,
        &payload,
        now_unix(),
    )
    .await?;

    info!(
        delivery_id = %delivery_id,
        event_type = %event_type,
        integration_id = %integration_id,
        "GitHub webhook received"
    );

    Ok(Json(WebhookResponse {
        ok: true,
        duplicate: None,
    }))
}

fn verify_github_signature(signature_header: &str, body: &[u8], secret: &[u8]) -> bool {
    let Some(expected) = signature_header.strip_prefix("sha256=") else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let computed = hex::encode(hmac::sign(&key, body).as_ref());
    constant_time_eq(computed.as_bytes(), expected.as_bytes())
}

/// The most changed files GitHub lists for one commit
/// (<https://docs.github.com/en/rest/commits/commits#get-a-commit>).
const MAX_GITHUB_COMMIT_FILES: usize = 3000;

/// Files added, modified or removed across a push's commits. `None` when the
/// payload does not list every commit (`total_commits` above the list) or
/// every file of one, or lists no commits, as for a new branch pushed without
/// new commits.
fn push_changed_files(
    payload: &serde_json::Value,
    total_commits: Option<u64>,
) -> Option<Vec<String>> {
    let commits = payload.get("commits")?.as_array()?;
    // GitHub lists at most 2048 commits and gives no total.
    if commits.is_empty()
        || commits.len() >= 2048
        || total_commits.is_some_and(|total| total > commits.len() as u64)
    {
        return None;
    }
    let mut files = std::collections::BTreeSet::new();
    for commit in commits {
        let mut listed = 0;
        for key in ["added", "modified", "removed"] {
            for file in commit.get(key)?.as_array()? {
                files.insert(file.as_str()?.to_string());
                listed += 1;
            }
        }
        // The rest of a larger commit is left out without a word.
        if listed >= MAX_GITHUB_COMMIT_FILES {
            return None;
        }
    }
    Some(files.into_iter().collect())
}

fn normalize_github_event(
    event_type: &str,
    delivery_id: &str,
    integration_id: &str,
    payload: &serde_json::Value,
) -> NormalizedWebhookEvent {
    let git_ref = payload.get("ref").and_then(|v| v.as_str()).unwrap_or("");
    let is_pr = event_type == "pull_request";
    let (branch, commit_sha) = match event_type {
        "push" => (
            git_ref.strip_prefix("refs/heads/").map(String::from),
            json_str(payload.get("after")),
        ),
        "pull_request" => (
            json_str(payload.pointer("/pull_request/head/ref")),
            json_non_empty_string(payload.pointer("/pull_request/head/sha")),
        ),
        _ => (None, None),
    };

    NormalizedWebhookEvent {
        provider: "github".to_string(),
        event_type: event_type.to_string(),
        delivery_id: delivery_id.to_string(),
        integration_id: integration_id.to_string(),
        repository_full_name: json_str(payload.pointer("/repository/full_name")),
        repository_external_id: json_id(payload.pointer("/repository/id")),
        source_repository_external_id: is_pr
            .then(|| json_id(payload.pointer("/pull_request/head/repo/id")))
            .flatten(),
        target_repository_external_id: is_pr
            .then(|| json_id(payload.pointer("/pull_request/base/repo/id")))
            .flatten(),
        action: is_pr
            .then(|| json_non_empty_string(payload.get("action")))
            .flatten(),
        change_number: is_pr.then(|| json_id(payload.get("number"))).flatten(),
        branch,
        tag: (event_type == "push")
            .then(|| git_ref.strip_prefix("refs/tags/").map(String::from))
            .flatten(),
        commit_sha,
        previous_commit_sha: None,
        changed_files: (event_type == "push")
            .then(|| push_changed_files(payload, None))
            .flatten(),
        compare_base: is_pr
            .then(|| json_non_empty_string(payload.pointer("/pull_request/base/sha")))
            .flatten(),
        target_branch: is_pr
            .then(|| json_non_empty_string(payload.pointer("/pull_request/base/ref")))
            .flatten(),
        actor: json_str(payload.pointer("/sender/login")),
        payload: payload.clone(),
    }
}

/// `POST /v1/webhooks/gitlab` — GitLab webhook receiver.
///
/// No auth middleware, no CORS — called directly by GitLab.
/// Verifies X-Gitlab-Token, checks idempotency, ACKs fast.
pub async fn gitlab_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<WebhookResponse> {
    check_body_size(&body)?;

    let gitlab_token = header_str(&headers, "x-gitlab-token").ok_or_else(|| {
        warn!("GitLab webhook missing X-Gitlab-Token");
        unauthorized("missing_token", "X-Gitlab-Token header required")
    })?;
    // `webhook-id` (GitLab 19.0) and `Idempotency-Key` (17.4) stay the same
    // when GitLab sends a delivery again. `X-Gitlab-Event-UUID` is shared by
    // every event a recursive webhook sets off, so it only serves older
    // versions.
    let mut event_uuid = ["webhook-id", "idempotency-key", "x-gitlab-event-uuid"]
        .into_iter()
        .filter_map(|name| header_str(&headers, name))
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or("")
        .to_string();
    let event_type = header_str(&headers, "x-gitlab-event").unwrap_or("unknown");

    let pool = state.db.clone();
    let payload = parse_payload_and_check_remote(&body, &pool).await?;

    let invalid_token = || unauthorized("invalid_token", "Webhook token verification failed");
    let payload_repository_id = json_id(payload.pointer("/project/id")).ok_or_else(|| {
        warn!("GitLab webhook payload is missing project.id");
        invalid_token()
    })?;

    let matched = match_webhook_secret(
        &pool,
        &state.encryption_key,
        WebhookProvider::Gitlab,
        |candidate| {
            candidate.repository_external_id.as_deref() == Some(payload_repository_id.as_str())
                && constant_time_eq(gitlab_token.as_bytes(), &candidate.secret)
        },
    )
    .await?
    .ok_or_else(|| {
        warn!("GitLab webhook token verification failed for all integrations");
        invalid_token()
    })?;
    let integration_id = matched.integration_id;
    let repository_id = matched.repository_id.ok_or_else(invalid_token)?;

    if event_uuid.is_empty() {
        let mut hasher = Sha256::new();
        hasher.update(integration_id.as_bytes());
        hasher.update([0]);
        hasher.update(event_type.as_bytes());
        hasher.update([0]);
        hasher.update(&body);
        event_uuid = format!("sha256:{}", hex::encode(hasher.finalize()));
    }

    if is_duplicate_delivery(&pool, &integration_id, &event_uuid).await? {
        wake_webhook_processor(&state)?;
        info!(event_uuid = %event_uuid, "duplicate GitLab webhook delivery, returning OK");
        return Ok(Json(WebhookResponse {
            ok: true,
            duplicate: Some(true),
        }));
    }

    let now = now_unix();

    store_and_wake_webhook(
        &state,
        &pool,
        &integration_id,
        &event_uuid,
        event_type,
        &payload,
        now,
    )
    .await?;

    info!(
        event_uuid = %event_uuid,
        event_type = %event_type,
        integration_id = %integration_id,
        repository_id = %repository_id,
        "GitLab webhook received"
    );

    Ok(Json(WebhookResponse {
        ok: true,
        duplicate: None,
    }))
}

fn normalize_gitlab_event(
    event_type: &str,
    delivery_id: &str,
    integration_id: &str,
    repository_full_name: &str,
    payload: &serde_json::Value,
) -> NormalizedWebhookEvent {
    let git_ref = payload.get("ref").and_then(|v| v.as_str()).unwrap_or("");
    let is_mr = event_type == "Merge Request Hook";
    let (branch, commit_sha) = match event_type {
        "Push Hook" | "Tag Push Hook" => (
            git_ref.strip_prefix("refs/heads/").map(String::from),
            json_str(payload.get("checkout_sha")),
        ),
        "Merge Request Hook" => (
            json_str(payload.pointer("/object_attributes/source_branch")),
            json_non_empty_string(payload.pointer("/object_attributes/last_commit/id")),
        ),
        _ => (None, None),
    };
    let target_branch = is_mr
        .then(|| json_non_empty_string(payload.pointer("/object_attributes/target_branch")))
        .flatten();

    NormalizedWebhookEvent {
        provider: "gitlab".to_string(),
        event_type: event_type.to_string(),
        delivery_id: delivery_id.to_string(),
        integration_id: integration_id.to_string(),
        repository_full_name: Some(repository_full_name.to_string()),
        repository_external_id: json_id(payload.pointer("/project/id")),
        source_repository_external_id: is_mr
            .then(|| json_id(payload.pointer("/object_attributes/source_project_id")))
            .flatten(),
        target_repository_external_id: is_mr
            .then(|| json_id(payload.pointer("/object_attributes/target_project_id")))
            .flatten(),
        action: is_mr
            .then(|| json_non_empty_string(payload.pointer("/object_attributes/action")))
            .flatten(),
        change_number: is_mr
            .then(|| json_id(payload.pointer("/object_attributes/iid")))
            .flatten(),
        branch,
        tag: (event_type == "Tag Push Hook")
            .then(|| git_ref.strip_prefix("refs/tags/").map(String::from))
            .flatten(),
        commit_sha,
        previous_commit_sha: is_mr
            .then(|| json_non_empty_string(payload.pointer("/object_attributes/oldrev")))
            .flatten(),
        changed_files: (event_type == "Push Hook")
            .then(|| {
                push_changed_files(
                    payload,
                    payload
                        .get("total_commits_count")
                        .and_then(serde_json::Value::as_u64),
                )
            })
            .flatten(),
        // Comparing from the target branch name diffs against the merge base.
        compare_base: target_branch.clone(),
        target_branch,
        actor: json_str(payload.pointer("/user/username"))
            .or_else(|| json_str(payload.get("user_username"))),
        payload: payload.clone(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebhookTriggerDecision {
    Trigger,
    Ignore(&'static str),
    NotActionable,
}

async fn registered_target_repository_matches(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    repository_external_id: &str,
    repository_full_name: &str,
) -> anyhow::Result<bool> {
    let matches: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 \
         FROM integration_repositories r \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         WHERE inst.integration_id = ?1 AND r.external_id = ?2 AND r.full_name = ?3",
    )
    .bind(integration_id)
    .bind(repository_external_id)
    .bind(repository_full_name)
    .fetch_one(pool)
    .await?;
    Ok(matches)
}

async fn verify_change_request_target(
    pool: &sqlx::SqlitePool,
    event: &NormalizedWebhookEvent,
) -> anyhow::Result<WebhookTriggerDecision> {
    if event.change_number.is_none() || event.commit_sha.as_deref().is_none_or(str::is_empty) {
        return Ok(WebhookTriggerDecision::Ignore(
            "pull or merge request revision identity is incomplete",
        ));
    }
    let (Some(repository_id), Some(source_id), Some(target_id)) = (
        event.repository_external_id.as_deref(),
        event.source_repository_external_id.as_deref(),
        event.target_repository_external_id.as_deref(),
    ) else {
        return Ok(WebhookTriggerDecision::Ignore(
            "pull or merge request repository identity is incomplete",
        ));
    };
    if repository_id != target_id {
        return Ok(WebhookTriggerDecision::Ignore(
            "pull or merge request target repository is ambiguous",
        ));
    }
    if source_id != target_id {
        return Ok(WebhookTriggerDecision::Ignore(
            "external-fork pull or merge request revisions are blocked by policy",
        ));
    }
    let Some(repository_full_name) = event.repository_full_name.as_deref() else {
        return Ok(WebhookTriggerDecision::Ignore(
            "pull or merge request target repository name is missing",
        ));
    };
    if !registered_target_repository_matches(
        pool,
        &event.integration_id,
        target_id,
        repository_full_name,
    )
    .await?
    {
        return Ok(WebhookTriggerDecision::Ignore(
            "target repository does not match the integration",
        ));
    }
    Ok(WebhookTriggerDecision::Trigger)
}

/// GitHub marks a deleted branch or tag with `deleted`. GitLab sends an
/// all-zero `after` and no `checkout_sha`.
fn is_ref_deletion(payload: &serde_json::Value) -> bool {
    payload.get("deleted").and_then(serde_json::Value::as_bool) == Some(true)
        || payload
            .get("after")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|after| !after.is_empty() && after.bytes().all(|byte| byte == b'0'))
}

async fn webhook_trigger_decision(
    pool: &sqlx::SqlitePool,
    event: &NormalizedWebhookEvent,
) -> anyhow::Result<WebhookTriggerDecision> {
    match event.event_type.as_str() {
        "push" | "Push Hook" | "Tag Push Hook" => {
            if is_ref_deletion(&event.payload) {
                return Ok(WebhookTriggerDecision::Ignore(
                    "ref deletion does not introduce a revision",
                ));
            }
            if event.commit_sha.as_deref().is_none_or(str::is_empty) {
                return Ok(WebhookTriggerDecision::Ignore(
                    "push has no revision to build",
                ));
            }
            // Preserve existing push behavior when an immutable provider ID is absent,
            // while rejecting any provider ID that explicitly mismatches this integration.
            if let Some(repository_external_id) = event.repository_external_id.as_deref()
                && let Some(repository_full_name) = event.repository_full_name.as_deref()
                && !registered_target_repository_matches(
                    pool,
                    &event.integration_id,
                    repository_external_id,
                    repository_full_name,
                )
                .await?
            {
                return Ok(WebhookTriggerDecision::Ignore(
                    "target repository does not match the integration",
                ));
            }
            Ok(WebhookTriggerDecision::Trigger)
        }
        "pull_request" => {
            if !matches!(
                event.action.as_deref(),
                Some("opened" | "reopened" | "synchronize")
            ) {
                return Ok(WebhookTriggerDecision::Ignore(
                    "pull request action does not introduce a revision",
                ));
            }
            verify_change_request_target(pool, event).await
        }
        "Merge Request Hook" => {
            let revision_action = match event.action.as_deref() {
                Some("open" | "reopen") => true,
                Some("update") => matches!(
                    (
                        event.previous_commit_sha.as_deref(),
                        event.commit_sha.as_deref()
                    ),
                    (Some(previous), Some(current))
                        if !previous.is_empty() && !current.is_empty() && previous != current
                ),
                _ => false,
            };
            if !revision_action {
                return Ok(WebhookTriggerDecision::Ignore(
                    "merge request action does not prove a new revision",
                ));
            }
            verify_change_request_target(pool, event).await
        }
        _ => Ok(WebhookTriggerDecision::NotActionable),
    }
}

/// A webhook that is not finished yet, in the order of arrival.
#[derive(sqlx::FromRow)]
struct PendingWebhook {
    id: String,
    repository: String,
    received_at: i64,
    processing_attempts: i64,
    processing_started_at: Option<i64>,
    next_attempt_at: Option<i64>,
}

/// The first webhook to process now, or when to look again. `busy` repositories
/// have one in the works, which wakes the caller when it ends. One that waits
/// for a retry holds back newer ones of its repository, so that an older commit
/// never builds after a newer one and cancels it.
fn next_webhook<'a>(
    pending: &'a [PendingWebhook],
    busy: &HashMap<TaskId, String>,
    now: i64,
) -> Result<&'a PendingWebhook, Option<i64>> {
    let mut held: HashMap<&str, i64> = HashMap::new();
    let mut next_due: Option<i64> = None;
    for webhook in pending {
        if webhook.processing_attempts >= MAX_WEBHOOK_PROCESSING_ATTEMPTS
            || busy.values().any(|name| *name == webhook.repository)
        {
            continue;
        }
        let lease_ends = webhook
            .processing_started_at
            .map(|started| started + WEBHOOK_PROCESSING_LEASE_SECS + 1);
        let held_until = held.get(webhook.repository.as_str()).copied();
        let due = [webhook.next_attempt_at, lease_ends, held_until]
            .into_iter()
            .flatten()
            .max();
        let Some(due) = due.filter(|due| *due > now) else {
            return Ok(webhook);
        };
        next_due = Some(next_due.map_or(due, |other| other.min(due)));
        // Not after the clock was set back, which would make it a long wait.
        if webhook.processing_started_at.is_none() && webhook.received_at <= now {
            let until = webhook.received_at + WEBHOOK_ORDER_HOLD_SECS;
            let held = held.entry(&webhook.repository).or_insert(until);
            *held = until.max(*held);
        }
    }
    Err(next_due)
}

#[derive(Debug, PartialEq)]
enum NextWebhook {
    Claimed {
        id: String,
        repository: String,
    },
    /// Nothing to do before this time, unless a new webhook arrives.
    NoneDue(Option<i64>),
}

async fn claim_next_webhook(
    pool: &sqlx::SqlitePool,
    busy: &HashMap<TaskId, String>,
) -> Result<NextWebhook, sqlx::Error> {
    let now = now_unix();
    let pending: Vec<PendingWebhook> = sqlx::query_as(
        "SELECT id, received_at, processing_attempts, processing_started_at, next_attempt_at, \
                integration_id || '/' || CASE WHEN json_valid(payload) THEN COALESCE( \
                    json_extract(payload, '$.repository.id'), \
                    json_extract(payload, '$.project.id'), '') ELSE '' END AS repository \
         FROM integration_webhooks WHERE status = 'received' \
         ORDER BY received_at, rowid",
    )
    .fetch_all(pool)
    .await?;
    let webhook = match next_webhook(&pending, busy, now) {
        Ok(webhook) => webhook,
        Err(next_due) => return Ok(NextWebhook::NoneDue(next_due)),
    };
    sqlx::query(
        "UPDATE integration_webhooks \
         SET processing_started_at = ?1, processing_attempts = processing_attempts + 1 \
         WHERE id = ?2 AND status = 'received'",
    )
    .bind(now)
    .bind(&webhook.id)
    .execute(pool)
    .await?;
    Ok(NextWebhook::Claimed {
        id: webhook.id.clone(),
        repository: webhook.repository.clone(),
    })
}

/// Ends the webhooks whose last attempt never ended: the daemon was stopped in
/// the middle of it. One that waits for its source goes on waiting, as its
/// earlier attempts did end.
async fn fail_exhausted_webhook_leases(pool: &sqlx::SqlitePool) -> Result<u64, sqlx::Error> {
    let now = now_unix();
    let settled: Vec<(String, String)> = sqlx::query_as(
        "UPDATE integration_webhooks SET \
             (status, processing_attempts, next_attempt_at, processed_at) = ( \
                 SELECT CASE waits WHEN 1 THEN 'received' ELSE 'failed' END, \
                        CASE waits WHEN 1 THEN ?2 - 1 ELSE processing_attempts END, \
                        CASE waits WHEN 1 THEN ?1 + ?6 END, \
                        CASE waits WHEN 1 THEN NULL ELSE ?1 END \
                 FROM (SELECT processing_error IS NOT NULL AND received_at > ?5 \
                              AND substr(processing_error, 1, length(?4)) = ?4 AS waits)), \
             processing_error = COALESCE(processing_error, 'processing lease expired'), \
             processing_started_at = NULL \
         WHERE status = 'received' \
           AND processing_attempts >= ?2 \
           AND processing_started_at < ?3 \
         RETURNING id, status",
    )
    .bind(now)
    .bind(MAX_WEBHOOK_PROCESSING_ATTEMPTS)
    .bind(now - WEBHOOK_PROCESSING_LEASE_SECS)
    .bind(SOURCE_UNAVAILABLE)
    .bind(now - SOURCE_RETRY_WINDOW_SECS)
    .bind(SOURCE_RETRY_SECS)
    .fetch_all(pool)
    .await?;
    let mut failed = 0;
    for (webhook_id, status) in settled {
        failed += u64::from(status == "failed");
        refresh_waiting_push_incident(pool, &webhook_id).await;
    }
    Ok(failed)
}

async fn process_claimed_webhook(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    webhook_id: &str,
) -> anyhow::Result<()> {
    let Some(row) = sqlx::query(
        "SELECT w.integration_id, w.provider_delivery_id, w.event_type, w.payload, i.provider \
         FROM integration_webhooks w \
         JOIN integrations i ON i.id = w.integration_id \
         WHERE w.id = ?1 AND w.status = 'received' AND w.processing_started_at IS NOT NULL",
    )
    .bind(webhook_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(());
    };

    let integration_id: String = row.get("integration_id");
    let delivery_id: String = row.get("provider_delivery_id");
    let event_type: String = row.get("event_type");
    let provider: String = row.get("provider");
    let payload: serde_json::Value = serde_json::from_str(&row.get::<String, _>("payload"))?;

    // GitHub says the app was installed, removed or suspended, or was given
    // other repositories. What is true now is read from GitHub, as "Sync"
    // does: the payload decides nothing. A failed read is tried again with
    // the webhook.
    if provider == "github" && event_type.starts_with("installation") {
        super::github::perform_sync(pool, encryption_key, &integration_id)
            .await
            .map_err(|error| {
                anyhow::anyhow!("failed to sync after a GitHub {event_type} event: {error}")
            })?;
    }

    if provider == "github" && event_type == "check_run" && payload["action"] == "rerequested" {
        return rerun_from_github_check(
            pool,
            encryption_key,
            webhook_id,
            &integration_id,
            &payload,
        )
        .await;
    }

    let event = match provider.as_str() {
        "github" => normalize_github_event(&event_type, &delivery_id, &integration_id, &payload),
        "gitlab" => {
            let repository_external_id = json_id(payload.pointer("/project/id"))
                .ok_or_else(|| anyhow::anyhow!("GitLab webhook has no project ID"))?;
            let repository_full_name: String = sqlx::query_scalar(
                "SELECT r.full_name FROM integration_repositories r \
                 JOIN integration_installations i ON i.id = r.installation_id \
                 WHERE i.integration_id = ?1 AND r.external_id = ?2",
            )
            .bind(&integration_id)
            .bind(&repository_external_id)
            .fetch_one(pool)
            .await?;
            normalize_gitlab_event(
                &event_type,
                &delivery_id,
                &integration_id,
                &repository_full_name,
                &payload,
            )
        }
        _ => return Err(anyhow::anyhow!("unsupported webhook provider: {provider}")),
    };

    process_webhook_event(pool, encryption_key, webhook_id, &event).await
}

/// Someone pressed "Re-run" on one of Oore's checks on GitHub. The build
/// that owns the check runs again, publishing nothing.
/// <https://docs.github.com/en/webhooks/webhook-events-and-payloads#check_run>
async fn rerun_from_github_check(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    webhook_id: &str,
    integration_id: &str,
    payload: &serde_json::Value,
) -> anyhow::Result<()> {
    let check_run_id = json_id(payload.pointer("/check_run/id"));
    let repository_id = json_id(payload.pointer("/repository/id"));
    // Only a check Oore made, on a repository of this GitHub app.
    let build_id: Option<String> = sqlx::query_scalar(
        "SELECT c.build_id FROM scm_check_runs c \
         JOIN pipelines p ON p.id = c.pipeline_id \
         JOIN projects pr ON pr.id = p.project_id \
         JOIN integration_repositories r ON r.id = pr.repository_id \
         JOIN integration_installations i ON i.id = r.installation_id \
         WHERE i.integration_id = ?1 AND r.external_id = ?2 AND c.external_id = ?3 \
           AND c.build_id IS NOT NULL",
    )
    .bind(integration_id)
    .bind(repository_id)
    .bind(check_run_id)
    .fetch_optional(pool)
    .await?;
    let Some(build_id) = build_id else {
        finish_webhook(
            pool,
            webhook_id,
            "ignored",
            Some("not a check of a build here"),
        )
        .await?;
        return Ok(());
    };
    // "Re-run all" asks once per check, and a build has one check for each
    // platform: the commit is built again once.
    let running: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM builds WHERE source_build_id = ?1 \
         AND status NOT IN ('succeeded', 'failed', 'canceled', 'timed_out', 'expired') LIMIT 1",
    )
    .bind(&build_id)
    .fetch_optional(pool)
    .await?;
    if running.is_some() {
        finish_webhook(pool, webhook_id, "ignored", Some("already running again")).await?;
        return Ok(());
    }

    let actor = json_str(payload.pointer("/sender/login"));
    match crate::builds::queue_rerun_by(
        pool,
        encryption_key,
        crate::builds::RerunBy::CommitCheck {
            actor: actor.as_deref(),
            webhook_id,
        },
        build_id,
        None,
        None,
    )
    .await
    {
        Ok(build) => {
            info!(webhook_id = %webhook_id, build_id = %build.id, "check re-run started a build");
            finish_webhook(pool, webhook_id, "processed", None).await?;
        }
        // Usually contention. Trying again is safe: a delivery starts a
        // build at most once.
        Err((status, body)) if status.is_server_error() => {
            anyhow::bail!("failed to re-run from a check: {}", body.0.error);
        }
        // The build still runs, or its source is no longer the app's.
        Err((_, body)) => {
            finish_webhook(pool, webhook_id, "ignored", Some(&body.0.error)).await?;
        }
    }
    Ok(())
}

async fn record_webhook_processing_error(
    pool: &sqlx::SqlitePool,
    webhook_id: &str,
    error: &anyhow::Error,
) -> Result<(), sqlx::Error> {
    let now = now_unix();
    let previous: Option<String> =
        sqlx::query_scalar("SELECT processing_error FROM integration_webhooks WHERE id = ?1")
            .bind(webhook_id)
            .fetch_optional(pool)
            .await?
            .flatten();
    // One that waited for its source is not lost to a hiccup of Oore's own
    // when the source is back.
    let waits = error.downcast_ref::<SourceUnavailable>().is_some()
        || previous.is_some_and(|previous| previous.starts_with(SOURCE_UNAVAILABLE));
    let mut message = format!("{error:#}");
    if waits && !message.starts_with(SOURCE_UNAVAILABLE) {
        message.insert_str(0, SOURCE_UNAVAILABLE);
    }
    // Out of quick retries, it gets one more, later, as long as it is not too
    // old.
    sqlx::query(
        "UPDATE integration_webhooks \
         SET status = CASE WHEN processing_attempts < ?1 OR (?6 AND received_at > ?7) \
                           THEN 'received' ELSE 'failed' END, \
             processing_error = ?2, \
             processing_started_at = NULL, \
             next_attempt_at = CASE WHEN processing_attempts < ?1 \
                 THEN ?4 + json_extract(?3, '$[' || (processing_attempts - 1) || ']') \
                 WHEN ?6 AND received_at > ?7 THEN ?4 + ?8 END, \
             processed_at = CASE WHEN processing_attempts < ?1 OR (?6 AND received_at > ?7) \
                                 THEN NULL ELSE ?4 END, \
             processing_attempts = CASE WHEN processing_attempts >= ?1 AND ?6 AND received_at > ?7 \
                                        THEN ?1 - 1 ELSE processing_attempts END \
         WHERE id = ?5 AND status = 'received'",
    )
    .bind(MAX_WEBHOOK_PROCESSING_ATTEMPTS)
    .bind(message)
    .bind(serde_json::json!(WEBHOOK_RETRY_DELAYS_SECS).to_string())
    .bind(now)
    .bind(webhook_id)
    .bind(waits)
    .bind(now - SOURCE_RETRY_WINDOW_SECS)
    .bind(SOURCE_RETRY_SECS)
    .execute(pool)
    .await?;
    refresh_waiting_push_incident(pool, webhook_id).await;
    Ok(())
}

/// Shows or clears that pushes to the repository of `webhook_id` did not
/// build because their pipeline file could not be read. A webhook ends the
/// same whether or not this can be stored.
async fn refresh_waiting_push_incident(pool: &sqlx::SqlitePool, webhook_id: &str) {
    if let Err(error) = try_refresh_waiting_push_incident(pool, webhook_id).await {
        error!(%error, webhook_id, "failed to show whether pushes wait for their source");
    }
}

#[derive(sqlx::FromRow)]
struct WaitingPushes {
    integration_id: String,
    provider: String,
    repository_id: String,
    repository: String,
    /// Tried again every few minutes.
    waiting: bool,
    /// Not tried again, or for a few last minutes after a redelivery. One stays
    /// in sight until it or a newer push to the same ref is done. After some
    /// days, the repository's next webhook clears it.
    given_up: bool,
}

async fn try_refresh_waiting_push_incident(
    pool: &sqlx::SqlitePool,
    webhook_id: &str,
) -> anyhow::Result<()> {
    // Nearly every webhook: it did not wait, and nothing is shown.
    let concerns_one: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM integration_webhooks w WHERE w.id = ?1 \
             AND (substr(w.processing_error, 1, length(?2)) = ?2 \
                  OR EXISTS (SELECT 1 FROM operator_incidents \
                             WHERE reason = 'push_not_built' AND status = 'open' \
                               AND resource_id = w.integration_id)))",
    )
    .bind(webhook_id)
    .bind(SOURCE_UNAVAILABLE)
    .fetch_one(pool)
    .await?;
    if !concerns_one {
        return Ok(());
    }
    let pushes: Option<WaitingPushes> = sqlx::query_as(
        "WITH hooks AS ( \
             SELECT w.id, w.integration_id, w.status, w.processing_attempts, w.received_at, w.payload, \
                    COALESCE(substr(w.processing_error, 1, length(?2)) = ?2, 0) AS waits, \
                    CAST(COALESCE(json_extract(w.payload, '$.repository.id'), \
                                  json_extract(w.payload, '$.project.id'), '') AS TEXT) AS repository_id \
             FROM integration_webhooks w \
             WHERE json_valid(w.payload) AND (w.id = ?1 OR (w.status IN ('received', 'failed') \
                AND substr(w.processing_error, 1, length(?2)) = ?2 AND w.received_at > ?3))), \
         ours AS ( \
             SELECT hooks.* FROM hooks JOIN hooks mine ON mine.id = ?1 \
                AND mine.integration_id = hooks.integration_id \
                AND mine.repository_id = hooks.repository_id) \
         SELECT mine.integration_id, i.provider, mine.repository_id, \
                COALESCE(json_extract(mine.payload, '$.repository.full_name'), \
                         json_extract(mine.payload, '$.project.path_with_namespace'), '') AS repository, \
                EXISTS (SELECT 1 FROM ours WHERE waits AND status = 'received' \
                        AND received_at > ?5 AND processing_attempts >= ?4) AS waiting, \
                EXISTS (SELECT 1 FROM ours lost WHERE lost.waits \
                        AND (lost.status = 'failed' OR lost.received_at <= ?5) \
                        AND lost.received_at > ?3 AND NOT EXISTS ( \
                            SELECT 1 FROM integration_webhooks newer \
                            WHERE newer.integration_id = lost.integration_id \
                               AND newer.status = 'processed' \
                               AND newer.received_at >= lost.received_at \
                               AND json_extract(newer.payload, '$.ref') = json_extract(lost.payload, '$.ref') \
                               AND CAST(COALESCE(json_extract(newer.payload, '$.repository.id'), \
                                                 json_extract(newer.payload, '$.project.id'), '') AS TEXT) \
                                   = lost.repository_id \
                        )) AS given_up \
         FROM ours mine JOIN integrations i ON i.id = mine.integration_id WHERE mine.id = ?1",
    )
    .bind(webhook_id)
    .bind(SOURCE_UNAVAILABLE)
    .bind(now_unix() - GIVEN_UP_SHOWN_SECS)
    .bind(MAX_WEBHOOK_PROCESSING_ATTEMPTS - 1)
    .bind(now_unix() - SOURCE_RETRY_WINDOW_SECS)
    .fetch_optional(pool)
    .await?;
    let Some(pushes) = pushes else {
        return Ok(());
    };
    let integration_id = &pushes.integration_id;
    let key = format!("waiting-push:{integration_id}:{}", pushes.repository_id);
    let repair = if pushes.waiting {
        "Oore cannot read the pipeline file. It tries again every 5 minutes for a day, and builds once it can. To build now, start the build by hand"
    } else if !pushes.given_up {
        return incidents::resolve_incident(pool, &key).await;
    } else if pushes.provider == "gitlab" {
        "Oore could not read the pipeline file for a day and stopped trying. Start the build by hand, or resend the webhook on GitLab"
    } else {
        "Oore could not read the pipeline file for a day and stopped trying. Start the build by hand, or redeliver the webhook on GitHub"
    };
    incidents::open_incident(
        pool,
        IncidentInput {
            deduplication_key: &key,
            severity: "warning",
            reason: "push_not_built",
            resource_kind: "source",
            resource_id: integration_id,
            resource_name: &format!("Push to {}", pushes.repository),
            repair_action: repair,
            repair_url: &format!("/settings/integrations/{integration_id}?tab=connection"),
            audience_resource: "integrations",
            audience_action: "write",
        },
    )
    .await?;
    Ok(())
}

async fn finish_webhook(
    pool: &sqlx::SqlitePool,
    webhook_id: &str,
    status: &str,
    processing_error: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE integration_webhooks \
         SET status = ?1, processing_error = COALESCE(?2, processing_error), \
             processing_started_at = NULL, next_attempt_at = NULL, processed_at = ?3 \
         WHERE id = ?4 AND status = 'received'",
    )
    .bind(status)
    .bind(processing_error)
    .bind(now_unix())
    .bind(webhook_id)
    .execute(pool)
    .await?;
    refresh_waiting_push_incident(pool, webhook_id).await;
    Ok(())
}

/// A branch push that may change the repository's config files or an app's
/// icon has them read again in the background. It never delays or fails the
/// delivery.
fn spawn_source_refresh(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    event: &NormalizedWebhookEvent,
) {
    use crate::repository_config_files::{push_touches_config_files, spawn_push_refresh};
    let (Some(repo), Some(branch), Some(sha), None) = (
        event.repository_full_name.as_deref(),
        event.branch.as_deref(),
        event.commit_sha.as_deref(),
        event.tag.as_deref(),
    ) else {
        return;
    };
    if oore_contract::TriggerConfig::normalize_event(&event.event_type) != "push" {
        return;
    }
    let changed_files = event.changed_files.as_deref();
    if crate::project_logos::push_touches_icons(changed_files) {
        crate::project_logos::spawn_push_refresh(
            pool.clone(),
            encryption_key.to_vec(),
            event.integration_id.clone(),
            repo.to_string(),
            branch.to_string(),
            sha.to_string(),
        );
    }
    if !push_touches_config_files(changed_files) {
        return;
    }
    spawn_push_refresh(
        pool.clone(),
        encryption_key.to_vec(),
        event.integration_id.clone(),
        repo.to_string(),
        branch.to_string(),
        sha.to_string(),
    );
}

async fn process_webhook_event(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    webhook_id: &str,
    event: &NormalizedWebhookEvent,
) -> anyhow::Result<()> {
    use crate::builds::{ChangeSet, WebhookBuildTrigger, trigger_build_from_webhook};

    let decision = webhook_trigger_decision(pool, event).await?;

    if let WebhookTriggerDecision::Ignore(reason) = decision {
        finish_webhook(pool, webhook_id, "ignored", Some(reason)).await?;
        info!(
            webhook_id = %webhook_id,
            provider = %event.provider,
            event_type = %event.event_type,
            reason,
            "webhook event ignored by revision trust policy"
        );
        return Ok(());
    }

    spawn_source_refresh(pool, encryption_key, event);

    if decision == WebhookTriggerDecision::Trigger
        && let Some(repo) = event.repository_full_name.as_deref()
        && let Some(commit_sha) = event.commit_sha.as_deref()
    {
        let changes = match (&event.changed_files, event.compare_base.as_deref()) {
            (Some(files), _) => ChangeSet::Files(files),
            (None, Some(base)) => ChangeSet::Compare {
                base,
                head: commit_sha,
            },
            (None, None) => ChangeSet::Unknown,
        };
        match trigger_build_from_webhook(
            pool,
            encryption_key,
            &WebhookBuildTrigger {
                webhook_id,
                integration_id: &event.integration_id,
                repo_full_name: repo,
                event_type: &event.event_type,
                branch: event.branch.as_deref(),
                tag: event.tag.as_deref(),
                target_branch: event.target_branch.as_deref(),
                commit_sha,
                actor: event.actor.as_deref(),
                changes,
            },
        )
        .await
        {
            Ok(builds) => {
                info!(
                    webhook_id = %webhook_id,
                    builds_created = builds.len(),
                    "webhook triggered builds"
                );
            }
            // Store errors are usually contention. Retrying is safe because
            // each pipeline builds a delivery at most once.
            Err((status, body)) if status.is_server_error() => {
                if body.0.code == "source_unavailable" {
                    return Err(SourceUnavailable(body.0.error).into());
                }
                anyhow::bail!("failed to trigger builds: {}", body.0.error);
            }
            Err(e) => {
                error!(error = ?e, webhook_id = %webhook_id, "failed to trigger builds from webhook");
                let _ = finish_webhook(pool, webhook_id, "failed", Some(&format!("{e:?}"))).await;
                return Ok(());
            }
        }
    }

    finish_webhook(pool, webhook_id, "processed", None).await?;
    info!(
        webhook_id = %webhook_id,
        provider = %event.provider,
        event_type = %event.event_type,
        repo = ?event.repository_full_name,
        branch = ?event.branch,
        "webhook event processed"
    );
    Ok(())
}

#[cfg(test)]
mod intake_tests;
#[cfg(test)]
mod tests {
    use super::*;

    fn github_push_payload() -> serde_json::Value {
        serde_json::json!({
            "ref": "refs/heads/main",
            "after": "abc123",
            "repository": { "full_name": "acme/app", "id": 7 },
            "commits": [],
        })
    }

    #[test]
    fn github_tag_push_carries_the_tag_and_no_branch() {
        let payload = serde_json::json!({
            "ref": "refs/tags/v1.4.0",
            "after": "abc123",
            "repository": { "full_name": "acme/app", "id": 7 },
            "commits": [],
        });
        let event = normalize_github_event("push", "d1", "i1", &payload);
        assert_eq!(event.tag.as_deref(), Some("v1.4.0"));
        assert_eq!(event.branch, None);
        assert_eq!(event.commit_sha.as_deref(), Some("abc123"));
        assert_eq!(event.changed_files, None);
    }

    #[test]
    fn github_pull_request_carries_its_target_branch() {
        let payload = serde_json::json!({
            "action": "opened",
            "number": 3,
            "repository": { "full_name": "acme/app", "id": 7 },
            "pull_request": {
                "head": { "ref": "feature/login", "sha": "abc123", "repo": { "id": 7 } },
                "base": { "ref": "main", "sha": "def456", "repo": { "id": 7 } },
            },
        });
        let event = normalize_github_event("pull_request", "d1", "i1", &payload);
        assert_eq!(event.branch.as_deref(), Some("feature/login"));
        assert_eq!(event.target_branch.as_deref(), Some("main"));
        let push = normalize_github_event(
            "push",
            "d2",
            "i1",
            &serde_json::json!({ "ref": "refs/heads/main", "after": "abc123" }),
        );
        assert_eq!(push.target_branch, None);
    }

    #[test]
    fn push_changed_files_needs_the_full_commit_list() {
        let payload = serde_json::json!({
            "commits": [
                { "added": ["lib/a.dart"], "modified": ["pubspec.yaml"], "removed": [] },
                { "added": [], "modified": ["lib/a.dart"], "removed": ["old.txt"] },
            ],
        });
        assert_eq!(
            push_changed_files(&payload, None),
            Some(vec![
                "lib/a.dart".to_string(),
                "old.txt".to_string(),
                "pubspec.yaml".to_string(),
            ])
        );
        // GitLab lists 20 commits and reports the total.
        assert_eq!(push_changed_files(&payload, Some(21)), None);
        // GitHub stops at 3000 files, so the one a path filter waits for may
        // be missing.
        let with_files = |count: usize| {
            let files: Vec<String> = (0..count).map(|n| format!("assets/{n}.png")).collect();
            serde_json::json!({ "commits": [{ "added": files, "modified": [], "removed": [] }] })
        };
        assert!(push_changed_files(&with_files(2999), None).is_some());
        assert_eq!(push_changed_files(&with_files(3000), None), None);
        assert_eq!(
            push_changed_files(&serde_json::json!({ "commits": [] }), None),
            None
        );
    }

    #[test]
    fn gitlab_tag_push_and_merge_request_base() {
        let tag = normalize_gitlab_event(
            "Tag Push Hook",
            "d1",
            "i1",
            "acme/app",
            &serde_json::json!({ "ref": "refs/tags/v2", "checkout_sha": "def456", "project": { "id": 7 } }),
        );
        assert_eq!(tag.tag.as_deref(), Some("v2"));
        assert_eq!(tag.commit_sha.as_deref(), Some("def456"));

        let merge_request = normalize_gitlab_event(
            "Merge Request Hook",
            "d2",
            "i1",
            "acme/app",
            &serde_json::json!({
                "project": { "id": 7 },
                "object_attributes": {
                    "source_branch": "feature",
                    "target_branch": "main",
                    "last_commit": { "id": "fff" },
                },
            }),
        );
        assert_eq!(merge_request.compare_base.as_deref(), Some("main"));
        assert_eq!(merge_request.target_branch.as_deref(), Some("main"));
        assert_eq!(merge_request.tag, None);
    }

    async fn pool(provider: &str) -> sqlx::SqlitePool {
        let pool = crate::store::test_db::pool().await;
        for sql in [
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)".to_string(),
            format!("INSERT INTO integrations (id, provider, auth_mode, created_by, created_at, updated_at) VALUES ('i1', '{provider}', 'github_app', 'u1', 0, 0)"),
            "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) VALUES ('inst1', 'i1', '42', 'acme', 0, 0)".to_string(),
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) VALUES ('r1', 'inst1', '7', 'acme/app', 0, 0)".to_string(),
            "INSERT INTO projects (id, name, repository_id, created_by, created_at, updated_at) VALUES ('p1', 'App', 'r1', 'u1', 0, 0)".to_string(),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await.unwrap();
        }
        // No file can have this path, so there is none to read and the trigger
        // settings apply.
        for pipeline in ["pl1", "pl2"] {
            sqlx::query(
                "INSERT INTO pipelines (id, project_id, name, config_path, trigger_config, created_at, updated_at) \
                 VALUES (?1, 'p1', ?1, '../none.yaml', '{\"events\":[\"push\",\"tag_push\"],\"branches\":[\"*\"],\"tags\":[\"*\"]}', 0, 0)",
            )
            .bind(pipeline)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    async fn receive(pool: &sqlx::SqlitePool, webhook_id: &str) {
        sqlx::query(
            "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, status, received_at, processing_started_at, processing_attempts) \
             VALUES (?1, 'i1', ?1, 'push', '{}', 'received', 0, 0, 1)",
        )
        .bind(webhook_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn webhook_status(pool: &sqlx::SqlitePool, webhook_id: &str) -> String {
        sqlx::query_scalar("SELECT status FROM integration_webhooks WHERE id = ?1")
            .bind(webhook_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn builds_per_pipeline(pool: &sqlx::SqlitePool) -> Vec<(String, i64)> {
        sqlx::query_as(
            "SELECT pipeline_id, COUNT(*) FROM builds GROUP BY pipeline_id ORDER BY pipeline_id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_source_turned_off_or_removed_is_refused_at_once() {
        const KEY: [u8; 32] = [7; 32];
        let (pool, integration) = crate::integrations::github::tests::github_pool().await;
        let secret = format!("secret-{integration}");
        sqlx::query(
            "INSERT INTO integration_credentials (id, integration_id, credential_type, encrypted_value, created_at, updated_at) \
             VALUES ('c2', ?1, 'webhook_secret', ?2, 0, 0)",
        )
        .bind(&integration)
        .bind(crypto::encrypt(&secret, &KEY).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        let accepted = || async {
            match_webhook_secret(&pool, &KEY, WebhookProvider::Github, |candidate| {
                candidate.secret == secret.as_bytes()
            })
            .await
            .ok()
            .unwrap()
            .is_some()
        };
        assert!(accepted().await);

        sqlx::query("UPDATE integrations SET status = 'error' WHERE id = ?1")
            .bind(&integration)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!accepted().await, "turned off");

        sqlx::query("UPDATE integrations SET status = 'active' WHERE id = ?1")
            .bind(&integration)
            .execute(&pool)
            .await
            .unwrap();
        assert!(accepted().await);
        sqlx::query("DELETE FROM integration_credentials WHERE id = 'c2'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!accepted().await, "secret removed");
    }

    #[tokio::test]
    async fn gitlab_branch_and_tag_deletions_start_no_builds() {
        let pool = pool("gitlab").await;
        let zeros = "0000000000000000000000000000000000000000";
        for (webhook_id, event_type, git_ref) in [
            ("branch", "Push Hook", "refs/heads/feature"),
            ("tag", "Tag Push Hook", "refs/tags/v1.0.0"),
        ] {
            receive(&pool, webhook_id).await;
            let payload = serde_json::json!({
                "ref": git_ref,
                "before": "abc123",
                "after": zeros,
                "checkout_sha": null,
                "project": { "id": 7 },
                "commits": [],
                "total_commits_count": 0,
            });
            let event = normalize_gitlab_event(event_type, webhook_id, "i1", "acme/app", &payload);
            process_webhook_event(&pool, &[0; 32], webhook_id, &event)
                .await
                .unwrap();
            assert_eq!(webhook_status(&pool, webhook_id).await, "ignored");
        }
        assert_eq!(builds_per_pipeline(&pool).await, []);
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_retries_the_delivery_and_builds_nothing_by_guess() {
        // No GitHub credentials, so reading the pipeline file fails.
        let pool = pool("github").await;
        let payload = github_push_payload();
        // The file's `on` may leave this push out, so its pipeline is skipped
        // and the delivery fails for a retry, with a workflow or without. The
        // pipeline after it, which has no file, still builds on this attempt.
        for (webhook_id, workflow, built) in [("wh1", None, 0), ("wh2", Some("release"), 1)] {
            sqlx::query(
                "UPDATE pipelines SET config_path = '.oore.yaml', workflow = ?1 WHERE id = 'pl1'",
            )
            .bind(workflow)
            .execute(&pool)
            .await
            .unwrap();
            receive(&pool, webhook_id).await;
            let event = normalize_github_event("push", webhook_id, "i1", &payload);
            let error = process_webhook_event(&pool, &[0; 32], webhook_id, &event)
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Could not read the pipeline file"),
                "{error:#}"
            );
            record_webhook_processing_error(&pool, webhook_id, &error)
                .await
                .unwrap();
            assert_eq!(webhook_status(&pool, webhook_id).await, "received");
            let expected: &[_] = &[("pl1".to_string(), built), ("pl2".to_string(), built + 1)];
            let expected = if built == 0 { &expected[1..] } else { expected };
            assert_eq!(builds_per_pipeline(&pool).await, expected);

            // Once the file no longer stands in the way, the retry builds the
            // pipeline without building the other one twice.
            sqlx::query("UPDATE pipelines SET config_path = '../none.yaml', workflow = NULL")
                .execute(&pool)
                .await
                .unwrap();
            process_webhook_event(&pool, &[0; 32], webhook_id, &event)
                .await
                .unwrap();
            assert_eq!(webhook_status(&pool, webhook_id).await, "processed");
            assert_eq!(
                builds_per_pipeline(&pool).await,
                [
                    ("pl1".to_string(), built + 1),
                    ("pl2".to_string(), built + 1)
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_failed_build_insert_is_retried_without_duplicating_builds() {
        let pool = pool("github").await;
        receive(&pool, "wh1").await;
        let event = normalize_github_event("push", "wh1", "i1", &github_push_payload());
        sqlx::query(
            "CREATE TRIGGER fail_pl2 BEFORE INSERT ON builds WHEN NEW.pipeline_id = 'pl2' \
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let error = process_webhook_event(&pool, &[0; 32], "wh1", &event)
            .await
            .unwrap_err();
        record_webhook_processing_error(&pool, "wh1", &error)
            .await
            .unwrap();
        assert_eq!(webhook_status(&pool, "wh1").await, "received");
        assert_eq!(builds_per_pipeline(&pool).await, [("pl1".to_string(), 1)]);

        sqlx::query("DROP TRIGGER fail_pl2")
            .execute(&pool)
            .await
            .unwrap();
        process_webhook_event(&pool, &[0; 32], "wh1", &event)
            .await
            .unwrap();
        assert_eq!(webhook_status(&pool, "wh1").await, "processed");
        assert_eq!(
            builds_per_pipeline(&pool).await,
            [("pl1".to_string(), 1), ("pl2".to_string(), 1)]
        );
    }

    /// A webhook of `repository` received at `received_at` and not tried yet.
    fn pending(id: &str, repository: &str, received_at: i64) -> PendingWebhook {
        PendingWebhook {
            id: id.into(),
            repository: repository.into(),
            received_at,
            processing_attempts: 0,
            processing_started_at: None,
            next_attempt_at: None,
        }
    }

    fn waiting(webhook: PendingWebhook, attempts: i64, next: i64) -> PendingWebhook {
        PendingWebhook {
            processing_attempts: attempts,
            next_attempt_at: Some(next),
            ..webhook
        }
    }

    fn next(pending: &[PendingWebhook], now: i64) -> Result<&str, Option<i64>> {
        next_webhook(pending, &HashMap::new(), now).map(|webhook| webhook.id.as_str())
    }

    async fn claim(pool: &sqlx::SqlitePool) -> Result<String, Option<i64>> {
        match claim_next_webhook(pool, &HashMap::new()).await.unwrap() {
            NextWebhook::Claimed { id, .. } => Ok(id),
            NextWebhook::NoneDue(next_due) => Err(next_due),
        }
    }

    #[test]
    fn a_retry_goes_before_newer_webhooks_of_its_repository() {
        let list = [
            waiting(pending("old", "a", 100), 1, 104),
            pending("new", "a", 101),
        ];
        assert_eq!(next(&list, 102), Err(Some(104)));
        assert_eq!(next(&list, 104), Ok("old"));
        // Another repository does not wait.
        let list = [
            waiting(pending("old", "a", 100), 1, 104),
            pending("new", "a", 101),
            pending("other", "b", 101),
        ];
        assert_eq!(next(&list, 102), Ok("other"));
        // Nor does the repository, once the old one fails for too long.
        let list = [
            waiting(pending("old", "a", 100), 6, 400),
            pending("new", "a", 101),
        ];
        assert_eq!(next(&list, 339), Err(Some(340)));
        assert_eq!(next(&list, 340), Ok("new"));
    }

    #[test]
    fn a_lost_or_misdated_webhook_does_not_hold_back_others() {
        // Its daemon was killed: it waits for the lease, the next one does not.
        let mut lost = waiting(pending("lost", "a", 100), 2, 90);
        lost.processing_started_at = Some(110);
        let list = [lost, pending("new", "a", 101)];
        assert_eq!(next(&list, 120), Ok("new"));
        assert_eq!(next(&list[..1], 410), Err(Some(411)));
        assert_eq!(next(&list[..1], 411), Ok("lost"));

        // Out of attempts, until the recovery loop marks it as failed.
        let mut spent = pending("spent", "a", 0);
        spent.processing_attempts = MAX_WEBHOOK_PROCESSING_ATTEMPTS;
        spent.processing_started_at = Some(0);
        assert_eq!(next(&[spent], 9999), Err(None));

        // The clock was set back.
        let list = [
            waiting(pending("ahead", "a", 5000), 1, 5002),
            pending("new", "a", 101),
        ];
        assert_eq!(next(&list, 120), Ok("new"));
    }

    #[tokio::test]
    async fn retries_start_after_seconds_and_last_for_minutes() {
        let pool = pool("github").await;
        // Payloads that cannot be read do not stop the others.
        sqlx::query(
            "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES ('wh1', 'i1', 'd1', 'push', 'not json', 5)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut waits = Vec::new();
        for _ in 1..MAX_WEBHOOK_PROCESSING_ATTEMPTS {
            assert_eq!(claim(&pool).await, Ok("wh1".into()));
            let before = now_unix();
            record_webhook_processing_error(&pool, "wh1", &anyhow::anyhow!("blip"))
                .await
                .unwrap();
            let Err(Some(due)) = claim(&pool).await else {
                panic!("retried at once");
            };
            let wait = WEBHOOK_RETRY_DELAYS_SECS[waits.len()];
            assert!((before + wait..=now_unix() + wait).contains(&due));
            waits.push(wait);
            sqlx::query("UPDATE integration_webhooks SET next_attempt_at = 0")
                .execute(&pool)
                .await
                .unwrap();
        }
        // No shorter than the five attempts 30 to 60 seconds apart it replaced.
        assert!((120..=240).contains(&waits.iter().sum::<i64>()));

        assert_eq!(claim(&pool).await, Ok("wh1".into()));
        record_webhook_processing_error(&pool, "wh1", &anyhow::anyhow!("still down"))
            .await
            .unwrap();
        assert_eq!(webhook_status(&pool, "wh1").await, "failed");
        assert_eq!(claim(&pool).await, Err(None));
    }

    async fn waiting_push(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT repair_action FROM operator_incidents \
             WHERE status = 'open' AND reason = 'push_not_built'",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// Takes a push up and has it fail as in an outage of its provider, until
    /// its quick retries are used up.
    async fn outlast_quick_retries(pool: &sqlx::SqlitePool, webhook_id: &str) {
        for _ in 0..MAX_WEBHOOK_PROCESSING_ATTEMPTS {
            sqlx::query("UPDATE integration_webhooks SET next_attempt_at = NULL")
                .execute(pool)
                .await
                .unwrap();
            assert_eq!(claim(pool).await, Ok(webhook_id.to_string()));
            let error = SourceUnavailable("GitHub returned 502".into()).into();
            record_webhook_processing_error(pool, webhook_id, &error)
                .await
                .unwrap();
        }
    }

    async fn arrive(pool: &sqlx::SqlitePool, webhook_id: &str, received_at: i64) {
        let mut payload = github_push_payload();
        payload["repository"]["id"] = 7.into();
        sqlx::query(
            "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES (?1, 'i1', ?1, 'push', ?2, ?3)",
        )
        .bind(webhook_id)
        .bind(payload.to_string())
        .bind(received_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_push_waits_out_a_long_outage_in_sight_and_builds_after_it() {
        let pool = pool("github").await;
        arrive(&pool, "wh1", now_unix() - 600).await;
        outlast_quick_retries(&pool, "wh1").await;

        // Not failed: tried again every few minutes, and someone is told.
        assert_eq!(webhook_status(&pool, "wh1").await, "received");
        let Err(Some(due)) = claim(&pool).await else {
            panic!("no later attempt");
        };
        assert!((now_unix() + SOURCE_RETRY_SECS - due).abs() <= 5, "{due}");
        let told = waiting_push(&pool).await;
        assert!(told[0].contains("tries again every 5 minutes"), "{told:?}");

        // Each later attempt that fails leaves it at that.
        for _ in 0..3 {
            sqlx::query("UPDATE integration_webhooks SET next_attempt_at = 0")
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(claim(&pool).await, Ok("wh1".into()));
            let error = SourceUnavailable("GitHub returned 502".into()).into();
            record_webhook_processing_error(&pool, "wh1", &error)
                .await
                .unwrap();
            assert_eq!(webhook_status(&pool, "wh1").await, "received");
        }

        // GitHub is back.
        sqlx::query("UPDATE integration_webhooks SET next_attempt_at = 0")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(claim(&pool).await, Ok("wh1".into()));
        process_claimed_webhook(&pool, &[0; 32], "wh1")
            .await
            .unwrap();
        assert_eq!(webhook_status(&pool, "wh1").await, "processed");
        assert_eq!(builds_per_pipeline(&pool).await.len(), 2);
        assert_eq!(waiting_push(&pool).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_push_given_up_after_a_day_builds_when_it_is_redelivered() {
        let pool = pool("github").await;
        arrive(&pool, "wh1", now_unix() - SOURCE_RETRY_WINDOW_SECS - 1).await;
        outlast_quick_retries(&pool, "wh1").await;
        assert_eq!(webhook_status(&pool, "wh1").await, "failed");
        let told = waiting_push(&pool).await;
        assert!(told[0].contains("stopped trying"), "{told:?}");

        // Redelivered too early: what is shown stays true.
        assert!(is_duplicate_delivery(&pool, "i1", "wh1").await.unwrap());
        for _ in 0..MAX_WEBHOOK_PROCESSING_ATTEMPTS {
            sqlx::query("UPDATE integration_webhooks SET next_attempt_at = 0")
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(claim(&pool).await, Ok("wh1".into()));
            let error = SourceUnavailable("GitHub returned 502".into()).into();
            record_webhook_processing_error(&pool, "wh1", &error)
                .await
                .unwrap();
            assert_eq!(waiting_push(&pool).await, told);
        }

        assert!(is_duplicate_delivery(&pool, "i1", "wh1").await.unwrap());
        assert_eq!(claim(&pool).await, Ok("wh1".into()));
        process_claimed_webhook(&pool, &[0; 32], "wh1")
            .await
            .unwrap();
        assert_eq!(builds_per_pipeline(&pool).await.len(), 2);
        assert_eq!(waiting_push(&pool).await, Vec::<String>::new());

        // A delivery that did its work is not taken up again.
        assert!(is_duplicate_delivery(&pool, "i1", "wh1").await.unwrap());
        assert_eq!(webhook_status(&pool, "wh1").await, "processed");
        assert!(!is_duplicate_delivery(&pool, "i1", "wh2").await.unwrap());
    }

    #[tokio::test]
    async fn a_waiting_push_survives_a_restart_and_a_busy_database() {
        let pool = pool("github").await;
        arrive(&pool, "wh1", now_unix() - 600).await;
        outlast_quick_retries(&pool, "wh1").await;
        let again = async || {
            sqlx::query("UPDATE integration_webhooks SET next_attempt_at = 0")
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(claim(&pool).await, Ok("wh1".into()));
        };

        // The daemon stops in the middle of an attempt.
        for _ in 0..3 {
            again().await;
            sqlx::query("UPDATE integration_webhooks SET processing_started_at = 1")
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(fail_exhausted_webhook_leases(&pool).await.unwrap(), 0);
        }
        // The database is busy once the source is back.
        again().await;
        record_webhook_processing_error(&pool, "wh1", &anyhow::anyhow!("database is locked"))
            .await
            .unwrap();
        assert_eq!(webhook_status(&pool, "wh1").await, "received");
        assert_eq!(waiting_push(&pool).await.len(), 1);

        // Its repository left the source.
        again().await;
        finish_webhook(&pool, "wh1", "ignored", None).await.unwrap();
        assert_eq!(waiting_push(&pool).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_push_given_up_stays_in_sight_until_its_ref_builds() {
        let pool = pool("github").await;
        arrive(&pool, "wh1", now_unix() - SOURCE_RETRY_WINDOW_SECS - 1).await;
        outlast_quick_retries(&pool, "wh1").await;
        for (webhook_id, git_ref, open) in [
            ("wh2", "refs/heads/other", 1),
            ("wh3", "refs/heads/main", 0),
        ] {
            arrive(&pool, webhook_id, now_unix()).await;
            sqlx::query("UPDATE integration_webhooks SET payload = json_set(payload, '$.ref', ?1) WHERE id = ?2")
                .bind(git_ref)
                .bind(webhook_id)
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(claim(&pool).await, Ok(webhook_id.into()));
            process_claimed_webhook(&pool, &[0; 32], webhook_id)
                .await
                .unwrap();
            assert_eq!(waiting_push(&pool).await.len(), open, "{git_ref}");
        }
    }

    #[tokio::test]
    async fn a_late_push_builds_only_what_its_branch_did_not_build_since() {
        let pool = pool("github").await;
        let now = now_unix();
        arrive(&pool, "old", now - 3600).await;
        arrive(&pool, "new", now - 1800).await;
        sqlx::query("UPDATE pipelines SET enabled = 0 WHERE id = 'pl2'")
            .execute(&pool)
            .await
            .unwrap();
        let process = async |webhook_id: &str| {
            sqlx::query("UPDATE integration_webhooks SET processing_started_at = 1 WHERE id = ?1")
                .bind(webhook_id)
                .execute(&pool)
                .await
                .unwrap();
            process_claimed_webhook(&pool, &[0; 32], webhook_id)
                .await
                .unwrap();
        };
        process("new").await;
        sqlx::query("UPDATE pipelines SET enabled = 1")
            .execute(&pool)
            .await
            .unwrap();
        process("old").await;
        // pl1 built the newer push; pl2 has nothing newer.
        assert_eq!(
            builds_per_pipeline(&pool).await,
            [("pl1".to_string(), 1), ("pl2".to_string(), 1)]
        );
    }

    #[tokio::test]
    async fn webhooks_are_claimed_by_repository_in_order() {
        let pool = pool("github").await;
        for (id, payload) in [
            ("a1", r#"{"repository":{"id":7}}"#),
            ("a2", r#"{"repository":{"id":7},"project":{"id":8}}"#),
            ("b1", r#"{"project":{"id":8}}"#),
        ] {
            sqlx::query(
                "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
                 VALUES (?1, 'i1', ?1, 'push', ?2, 5)",
            )
            .bind(id)
            .bind(payload)
            .execute(&pool)
            .await
            .unwrap();
        }
        // A webhook holds back others only while it is new.
        sqlx::query("UPDATE integration_webhooks SET received_at = ?1")
            .bind(now_unix())
            .execute(&pool)
            .await
            .unwrap();
        let claimed = |id: &str| Ok(id.to_string());
        assert_eq!(claim(&pool).await, claimed("a1"));
        record_webhook_processing_error(&pool, "a1", &anyhow::anyhow!("blip"))
            .await
            .unwrap();
        assert_eq!(claim(&pool).await, claimed("b1"));
        assert!(matches!(claim(&pool).await, Err(Some(_))));
        sqlx::query("UPDATE integration_webhooks SET next_attempt_at = 0 WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(claim(&pool).await, claimed("a1"));
        finish_webhook(&pool, "a1", "processed", None)
            .await
            .unwrap();
        assert_eq!(claim(&pool).await, claimed("a2"));
    }

    #[tokio::test]
    async fn repositories_take_turns_apart_from_each_other() {
        let mut lanes = JoinSet::new();
        let busy = HashMap::from([(lanes.spawn(async {}).id(), "a".to_string())]);
        let list = [
            pending("a2", "a", 100),
            pending("a3", "a", 101),
            pending("b1", "b", 102),
        ];
        assert_eq!(next_webhook(&list, &busy, 200).ok().unwrap().id, "b1");
        // Its end wakes the worker, so there is no time to wait for.
        assert_eq!(next_webhook(&list[..2], &busy, 200).err(), Some(None));
    }

    #[tokio::test]
    async fn the_processor_drains_every_repository_in_order() {
        let pool = pool("github").await;
        // Twelve pushes to the linked repository, among others that end early.
        for number in 0..60 {
            let repository = if number % 5 == 0 { 7 } else { 100 + number % 5 };
            let payload = serde_json::json!({
                "ref": "refs/heads/main",
                "after": format!("c{number:03}"),
                "repository": { "full_name": "acme/app", "id": repository },
                "commits": [],
            });
            sqlx::query(
                "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
                 VALUES (?1, 'i1', ?1, 'push', ?2, 5)",
            )
            .bind(format!("wh{number}"))
            .bind(payload.to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
        let _wake = start_webhook_processor(pool.clone(), vec![0; 32]);
        for _ in 0..1000 {
            let left: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM integration_webhooks WHERE status = 'received'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let commits: Vec<String> = sqlx::query_scalar(
            "SELECT commit_sha FROM builds WHERE pipeline_id = 'pl1' ORDER BY build_number",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let pushed: Vec<String> = (0..60).step_by(5).map(|n| format!("c{n:03}")).collect();
        assert_eq!(commits, pushed);
    }
}
