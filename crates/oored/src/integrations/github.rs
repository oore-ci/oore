use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Instant;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header::SET_COOKIE};
use axum::response::{Html, IntoResponse, Redirect, Response};
use oore_contract::{
    GitHubAppCompleteRequest, GitHubAppCompleteResponse, GitHubAppStartRequest,
    GitHubAppStartResponse, Integration, IntegrationInstallation,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tracing::{error, info, warn};
use uuid::Uuid;

use super::{
    callback_state_hash, current_integration_writer, error_page, open_token, render_redirect_page,
    require_remote_mode, seal_token, validate_redirect_origin,
};
use crate::AppState;
use crate::commit_checks::failed_report;
use crate::crypto;
use crate::extractors::AuthUser;
use crate::rbac::check_permission;
use crate::util::{
    ApiFailure, ApiResult, bad_gateway, bad_request, conflict, html_escape, log_bad_gateway,
    log_internal_err, map_store_error, now_unix,
};

/// Maximum age (seconds) for a GitHub OAuth state token.
const STATE_MAX_AGE_SECS: i64 = 600; // 10 minutes
/// Maximum age (seconds) for GitHub install-callback browser cookie.
const INSTALL_STATE_MAX_AGE_SECS: i64 = 1800; // 30 minutes
pub(crate) const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const GITHUB_PAGE_SIZE: usize = 100;
const INSTALL_COOKIE_NAME: &str = "oore_gh_install_state";

type PendingStates = tokio::sync::Mutex<HashMap<String, i64>>;

// ponytail: process-local state fails closed across daemon restarts; persist it if
// callback continuity across restarts becomes a product requirement.
static PENDING_OAUTH_STATES: LazyLock<PendingStates> = LazyLock::new(Default::default);
static PENDING_INSTALL_STATES: LazyLock<PendingStates> = LazyLock::new(Default::default);

async fn register_pending_state(store: &PendingStates, token: &str, max_age_secs: i64) {
    let now = now_unix();
    let mut pending = store.lock().await;
    pending.retain(|_, expires_at| *expires_at >= now);
    pending.insert(callback_state_hash(token), now + max_age_secs);
}

async fn consume_pending_state(store: &PendingStates, token: &str) -> bool {
    let now = now_unix();
    let mut pending = store.lock().await;
    pending.retain(|_, expires_at| *expires_at >= now);
    pending.remove(&callback_state_hash(token)).is_some()
}

async fn require_github_write(
    state: &AppState,
    auth: &AuthUser,
) -> Result<sqlx::SqlitePool, ApiFailure> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "write").await?;
    let pool = state.db.clone();
    require_remote_mode(&pool).await?;
    Ok(pool)
}

fn err_html(title: &str, message: &str) -> Response {
    Html(error_page(title, message)).into_response()
}

fn remote_mode_required_html() -> Response {
    err_html(
        "Remote mode required",
        "GitHub integration setup is available only when remote mode is enabled.",
    )
}

/// The REST API version every request names, as GitHub asks
/// (<https://docs.github.com/en/rest/about-the-rest-api/api-versions>).
const GITHUB_API_VERSION: &str = "2022-11-28";

fn github_request(builder: reqwest::RequestBuilder, auth: Option<&str>) -> reqwest::RequestBuilder {
    let req = builder
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .header("User-Agent", "oore-ci");
    match auth {
        Some(auth) => req.header("Authorization", auth),
        None => req,
    }
}

pub(crate) fn preferred_frontend_origin(
    allowed_origins: &[String],
    public_url: Option<&str>,
) -> String {
    let public_origin = public_url
        .and_then(|raw| url::Url::parse(raw).ok())
        .map(|parsed| parsed.origin().ascii_serialization());
    let is_non_default = |origin: &&String| {
        !crate::instance_settings::DEFAULT_ALLOWED_ORIGINS.contains(&origin.as_str())
    };

    // Prefer an origin that isn't one of the local defaults and (when present)
    // isn't the daemon's own public_url origin. This avoids redirecting users to
    // the daemon origin when multiple External Access origins are configured.
    allowed_origins
        .iter()
        .find(|o| is_non_default(o) && public_origin.as_deref() != Some(o.as_str()))
        .or_else(|| allowed_origins.iter().find(is_non_default))
        .or_else(|| allowed_origins.first())
        .cloned()
        .unwrap_or_else(|| "http://localhost:3000".to_string())
}

fn cookie_secure_enabled(default_secure: bool) -> bool {
    let Ok(raw) = std::env::var("OORE_COOKIE_SECURE") else {
        return default_secure;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => {
            warn!(
                value = raw.trim(),
                "invalid OORE_COOKIE_SECURE value; using default behavior"
            );
            default_secure
        }
    }
}

fn install_state_cookie(value: &str, max_age: i64, secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{INSTALL_COOKIE_NAME}={value}; Max-Age={max_age}; Path=/v1/integrations/github/installed; HttpOnly; SameSite=Lax{secure_attr}"
    )
}

/// Encrypted payload stored in the `state` query parameter.
#[derive(Debug, Serialize, Deserialize)]
struct GitHubOAuthState {
    user_id: String,
    webhook_url: String,
    redirect_url: String,
    created_at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct GitHubInstallState {
    integration_id: String,
    user_id: String,
    created_at: i64,
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get("cookie")?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|pair| {
            let (key, val) = pair.trim().split_once('=')?;
            let val = val.trim();
            (key.trim() == name && !val.is_empty()).then(|| val.to_string())
        })
}

fn set_cookie_headers(resp: &mut Response, cookie: &str) {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        resp.headers_mut().append(SET_COOKIE, value);
    }
}

/// Build the GitHub App manifest JSON.
fn build_manifest(webhook_url: &str, callback_url: &str, setup_url: &str) -> serde_json::Value {
    let mut manifest = serde_json::json!({
        "name": "oore-ci",
        "url": "https://oore.build",
        "redirect_url": callback_url,
        "setup_url": setup_url,
        "setup_on_update": true,
        "public": false,
        "default_permissions": {
            "contents": "read",
            "metadata": "read",
            "pull_requests": "write",
            "statuses": "write",
            "checks": "write"
        }
    });
    // GitHub refuses an app whose webhook goes to a computer it cannot reach.
    // Such an Oore reads code and reports checks, and builds when asked to.
    if !is_loopback_url(webhook_url) {
        manifest["hook_attributes"] = serde_json::json!({ "url": webhook_url, "active": true });
        manifest["default_events"] =
            serde_json::json!(["push", "pull_request", "check_run", "check_suite"]);
    }
    manifest
}

fn is_loopback_url(raw: &str) -> bool {
    match url::Url::parse(raw).ok().as_ref().and_then(url::Url::host) {
        Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Derive the backend base URL from the webhook URL.
/// e.g. `https://example.com/v1/webhooks/github` → `https://example.com`
fn base_url_from_webhook(webhook_url: &str) -> String {
    webhook_url
        .trim_end_matches("/v1/webhooks/github")
        .trim_end_matches('/')
        .to_string()
}

/// `POST /v1/integrations/github/start`
///
/// Creates an encrypted state token and returns a `create_url` that the
/// frontend should navigate the browser to.
pub async fn github_start(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<GitHubAppStartRequest>,
) -> ApiResult<GitHubAppStartResponse> {
    require_github_write(&state, &auth).await?;

    if req.webhook_url.is_empty() {
        return Err(bad_request("invalid_input", "webhook_url is required"));
    }
    if url::Url::parse(&req.webhook_url).is_err() {
        return Err(bad_request(
            "invalid_input",
            "webhook_url is not a valid URL",
        ));
    }
    if req.redirect_url.is_empty() {
        return Err(bad_request("invalid_input", "redirect_url is required"));
    }
    let allowed_origins = state.allowed_origins.read().await.clone();
    validate_redirect_origin(&req.redirect_url, &allowed_origins)?;

    let oauth_state = GitHubOAuthState {
        user_id: auth.0.user_id.clone(),
        webhook_url: req.webhook_url.clone(),
        redirect_url: req.redirect_url,
        created_at: now_unix(),
    };

    let token = seal_token(&oauth_state, &state.encryption_key).map_err(log_internal_err(
        "encryption_error",
        "Failed to create state token",
    ))?;
    register_pending_state(&PENDING_OAUTH_STATES, &token, STATE_MAX_AGE_SECS).await;

    let base_url = base_url_from_webhook(&req.webhook_url);
    Ok(Json(GitHubAppStartResponse {
        create_url: format!("{base_url}/v1/integrations/github/create?state={token}"),
    }))
}

#[derive(Deserialize)]
pub struct CreatePageQuery {
    state: String,
}

/// `GET /v1/integrations/github/create?state=...`
///
/// Serves an HTML page with a hidden form that auto-POSTs the manifest
/// to GitHub's "new app from manifest" page. No auth middleware — the
/// encrypted state token provides authentication.
pub async fn github_create_page(
    State(state): State<Arc<AppState>>,
    Query(params): Query<CreatePageQuery>,
) -> Response {
    if require_remote_mode(&state.db).await.is_err() {
        return remote_mode_required_html();
    }

    let oauth_state: GitHubOAuthState = match open_token(
        &params.state,
        &state.encryption_key,
        STATE_MAX_AGE_SECS,
        |s: &GitHubOAuthState| s.created_at,
        "state token expired",
    ) {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "invalid github create state token");
            return err_html("Invalid or expired link", "Please go back and try again.");
        }
    };

    let base_url = base_url_from_webhook(&oauth_state.webhook_url);
    let callback_url = format!("{base_url}/v1/integrations/github/callback");
    let setup_url = format!("{base_url}/v1/integrations/github/installed");
    let manifest_json =
        build_manifest(&oauth_state.webhook_url, &callback_url, &setup_url).to_string();

    let html = render_redirect_page(
        "Creating GitHub App...",
        "",
        "",
        &format!(
            r##"  <div class="container">
    <div class="spinner"></div>
    <p>Redirecting to GitHub...</p>
  </div>
  <form id="manifest-form" action="https://github.com/settings/apps/new?state={state}" method="post" style="display:none">
    <input type="hidden" name="manifest" value="{manifest_escaped}">
  </form>
  <script>document.getElementById('manifest-form').submit();</script>"##,
            state = urlencoding::encode(&params.state),
            manifest_escaped = html_escape(&manifest_json),
        ),
    );

    Html(html).into_response()
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

/// `GET /v1/integrations/github/callback?code=...&state=...`
///
/// GitHub redirects here after the user creates the app. Exchanges the
/// code for credentials, stores them, and redirects back to the frontend.
pub async fn github_callback(
    State(state): State<Arc<AppState>>,
    Query(params): Query<CallbackQuery>,
) -> Response {
    let pool = state.db.clone();
    if require_remote_mode(&pool).await.is_err() {
        return remote_mode_required_html();
    }

    let Some(code) = params.code.filter(|c| !c.is_empty()) else {
        return err_html(
            "Missing code",
            "GitHub did not provide a code. Please try again.",
        );
    };
    let Some(state_token) = params.state.filter(|s| !s.is_empty()) else {
        return err_html(
            "Missing state",
            "State parameter is missing. Please try again.",
        );
    };

    let oauth_state = match open_token(
        &state_token,
        &state.encryption_key,
        STATE_MAX_AGE_SECS,
        |s: &GitHubOAuthState| s.created_at,
        "state token expired",
    ) {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "invalid github callback state token");
            return err_html(
                "Invalid or expired link",
                "The setup link has expired. Please go back and start again.",
            );
        }
    };
    if !consume_pending_state(&PENDING_OAUTH_STATES, &state_token).await {
        warn!("replayed or unissued github callback state token");
        return err_html(
            "Invalid or expired link",
            "The setup link has expired. Please go back and start again.",
        );
    }
    let Some(current_user_email) =
        current_integration_writer(&state, &pool, &oauth_state.user_id).await
    else {
        warn!(user_id = %oauth_state.user_id, "github callback initiator is no longer authorized");
        return err_html(
            "Authorization expired",
            "The user who started this setup is no longer authorized. Please start again.",
        );
    };
    let allowed_origins = state.allowed_origins.read().await.clone();
    if validate_redirect_origin(&oauth_state.redirect_url, &allowed_origins).is_err() {
        warn!(
            redirect_url = %oauth_state.redirect_url,
            "github callback redirect_url does not match configured origins"
        );
        return err_html(
            "Invalid redirect",
            "The redirect URL does not match configured frontend origins.",
        );
    }
    let cookie_secure = cookie_secure_enabled(
        base_url_from_webhook(&oauth_state.webhook_url).starts_with("https://"),
    );

    match exchange_and_store(&state, &code, &oauth_state.user_id, &current_user_email).await {
        Ok(integration) => {
            info!(
                integration_id = %integration.id,
                display_name = ?integration.display_name,
                "GitHub App created via callback"
            );

            let install_state = GitHubInstallState {
                integration_id: integration.id.clone(),
                user_id: oauth_state.user_id.clone(),
                created_at: now_unix(),
            };
            let sealed_install_state = match seal_token(&install_state, &state.encryption_key) {
                Ok(token) => {
                    register_pending_state(
                        &PENDING_INSTALL_STATES,
                        &token,
                        INSTALL_STATE_MAX_AGE_SECS,
                    )
                    .await;
                    Some(token)
                }
                Err(error) => {
                    warn!(%error, "failed to seal github install state");
                    None
                }
            };

            // Redirect to GitHub install page when slug is present, else back to frontend.
            let target_url = if let Some(ref slug) = integration.app_slug {
                format!("https://github.com/apps/{slug}/installations/new")
            } else {
                let sep = if oauth_state.redirect_url.contains('?') {
                    "&"
                } else {
                    "?"
                };
                format!(
                    "{}{sep}github=success&integration_id={}",
                    oauth_state.redirect_url, integration.id
                )
            };
            let mut resp = Redirect::to(&target_url).into_response();
            if let Some(token) = sealed_install_state {
                set_cookie_headers(
                    &mut resp,
                    &install_state_cookie(&token, INSTALL_STATE_MAX_AGE_SECS, cookie_secure),
                );
            }
            resp
        }
        Err(msg) => {
            error!(error = %msg, "GitHub callback exchange failed");
            err_html(
                "Setup failed",
                &format!("Failed to complete GitHub App setup: {msg}. Please try again."),
            )
        }
    }
}

#[derive(Deserialize)]
pub struct InstalledQuery {
    installation_id: Option<i64>,
    setup_action: Option<String>,
}

/// `GET /v1/integrations/github/installed?installation_id=...&setup_action=...`
///
/// GitHub redirects here after a user installs the GitHub App on their org/account.
/// This endpoint is unauthenticated (browser redirect from GitHub). It serves a
/// simple HTML page that auto-redirects to the frontend integration detail page.
pub async fn github_installed(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<InstalledQuery>,
) -> Response {
    info!(
        installation_id = ?params.installation_id,
        setup_action = ?params.setup_action,
        "GitHub App installation callback"
    );

    let install_state = match cookie_value(&headers, INSTALL_COOKIE_NAME) {
        Some(token) => match open_token(
            &token,
            &state.encryption_key,
            INSTALL_STATE_MAX_AGE_SECS,
            |s: &GitHubInstallState| s.created_at,
            "install state token expired",
        ) {
            Ok(s) if consume_pending_state(&PENDING_INSTALL_STATES, &token).await => Some(s),
            _ => {
                warn!("invalid, expired, or replayed github install callback state");
                None
            }
        },
        None => None,
    };

    let pool = state.db.clone();
    let integration_id = match install_state {
        Some(install_state)
            if current_integration_writer(&state, &pool, &install_state.user_id)
                .await
                .is_some() =>
        {
            Some(install_state.integration_id)
        }
        Some(install_state) => {
            warn!(user_id = %install_state.user_id, "github install callback initiator is no longer authorized");
            None
        }
        None => None,
    };

    if require_remote_mode(&pool).await.is_err() {
        return remote_mode_required_html();
    }

    // Auto-sync installations and repos so the detail page shows fresh data
    if let Some(ref id) = integration_id {
        match perform_sync(&pool, &state.encryption_key, id).await {
            Ok(installations) => info!(
                integration_id = %id,
                count = installations.len(),
                "auto-synced on install callback"
            ),
            Err(e) => warn!(error = %e, "auto-sync failed on install callback"),
        }
    }

    let allowed_origins = state.allowed_origins.read().await.clone();
    let public_url = state.public_url.read().await.clone();
    let frontend_base = preferred_frontend_origin(&allowed_origins, public_url.as_deref());

    let redirect_target = match integration_id {
        Some(ref id) => format!("{frontend_base}/settings/integrations/{id}?installed=true"),
        None => format!("{frontend_base}/settings/integrations?github=success"),
    };

    let redirect_url = html_escape(&redirect_target);
    let html = render_redirect_page(
        "GitHub App Installed",
        &format!("  <meta http-equiv=\"refresh\" content=\"2;url={redirect_url}\">\n"),
        "    a { color: #fbbf24; }\n",
        &format!(
            r##"  <div class="container">
    <div class="spinner"></div>
    <p>GitHub App installed successfully!</p>
    <p style="color: #a1a1a1; font-size: 0.875rem;">Syncing and redirecting to Oore...</p>
    <p style="font-size: 0.75rem; margin-top: 16px;">
      <a href="{redirect_url}">Click here if not redirected</a>
    </p>
  </div>"##,
        ),
    );

    let mut resp = Html(html).into_response();
    let cookie_secure = cookie_secure_enabled(
        public_url
            .as_deref()
            .is_some_and(|value| value.starts_with("https://")),
    );
    // Clear install-state cookie after callback handling.
    set_cookie_headers(&mut resp, &install_state_cookie("", 0, cookie_secure));
    resp
}

/// Exchange the manifest code with GitHub and store credentials.
async fn exchange_and_store(
    state: &Arc<AppState>,
    code: &str,
    user_id: &str,
    user_email: &str,
) -> Result<Integration, String> {
    let client =
        super::scm_http_client().map_err(|e| format!("failed to build HTTP client: {e}"))?;
    let resp = github_request(
        client.post(format!(
            "{}/app-manifests/{code}/conversions",
            api_base_url()
        )),
        None,
    )
    .send()
    .await
    .map_err(|e| format!("GitHub API request failed: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        error!(status = %status, body = %body, "GitHub manifest conversion failed");
        return Err(format!("GitHub returned {status}"));
    }

    let conversion: GitHubManifestConversionResponse = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse GitHub response: {e}"))?;

    let now = now_unix();
    let integration_id = Uuid::new_v4().to_string();
    let display_name = conversion
        .owner
        .as_ref()
        .map(|o| format!("{} ({})", conversion.name, o.login))
        .unwrap_or_else(|| conversion.name.clone());

    let pool = state.db.clone();
    // The source and its credentials together, or neither.
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| format!("Failed to create integration: {e}"))?;
    sqlx::query(
        "INSERT INTO integrations (id, provider, host_url, auth_mode, status, display_name, app_id, app_slug, created_by, created_at, updated_at) \
         VALUES (?1, 'github', 'https://github.com', 'github_app', 'active', ?2, ?3, ?4, ?5, ?6, ?6)",
    )
    .bind(&integration_id)
    .bind(&display_name)
    .bind(conversion.id.to_string())
    .bind(&conversion.slug)
    .bind(user_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("Failed to create integration: {e}"))?;

    let mut credentials: Vec<(&str, &str)> = vec![
        ("app_private_key", &conversion.pem),
        ("client_secret", &conversion.client_secret),
        ("oauth_client_id", &conversion.client_id),
    ];
    if let Some(ref webhook_secret) = conversion.webhook_secret {
        credentials.push(("webhook_secret", webhook_secret));
    }

    for (cred_type, value) in credentials {
        let encrypted = crypto::encrypt(value, &state.encryption_key)
            .map_err(|e| format!("Failed to encrypt {cred_type}: {e}"))?;
        sqlx::query(
            "INSERT INTO integration_credentials (id, integration_id, credential_type, encrypted_value, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&integration_id)
        .bind(cred_type)
        .bind(&encrypted)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to store {cred_type}: {e}"))?;
    }
    tx.commit()
        .await
        .map_err(|e| format!("Failed to create integration: {e}"))?;

    let details = serde_json::json!({
        "provider": "github",
        "app_id": conversion.id,
        "display_name": display_name,
        "created_by": user_email,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(user_id),
        "integration_created",
        "integration",
        Some(&integration_id),
        Some(&details),
    )
    .await;

    Ok(Integration {
        id: integration_id,
        provider: "github".to_string(),
        host_url: "https://github.com".to_string(),
        auth_mode: "github_app".to_string(),
        status: "active".to_string(),
        status_reason: None,
        status_checked_at: None,
        display_name: Some(display_name),
        app_id: Some(conversion.id.to_string()),
        app_slug: conversion.slug.clone(),
        created_by: user_id.to_string(),
        created_at: now,
        updated_at: now,
    })
}

// ── JSON API fallback: POST /v1/integrations/github/complete ─────

/// Response from GitHub's POST /app-manifests/{code}/conversions endpoint.
#[derive(Debug, Deserialize)]
struct GitHubManifestConversionResponse {
    id: i64,
    slug: Option<String>,
    name: String,
    pem: String,
    webhook_secret: Option<String>,
    client_id: String,
    client_secret: String,
    owner: Option<GitHubOwner>,
}

#[derive(Debug, Deserialize)]
struct GitHubOwner {
    login: String,
}

/// `POST /v1/integrations/github/complete` — exchange manifest code for app credentials.
/// This is the JSON API fallback (e.g. for CLI use). The primary flow uses the callback.
pub async fn github_complete(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<GitHubAppCompleteRequest>,
) -> ApiResult<GitHubAppCompleteResponse> {
    require_github_write(&state, &auth).await?;

    if req.code.is_empty() {
        return Err(bad_request("invalid_input", "code is required"));
    }

    let integration = exchange_and_store(&state, &req.code, &auth.0.user_id, &auth.0.email)
        .await
        .map_err(|msg| bad_gateway("github_conversion_failed", msg))?;

    Ok(Json(GitHubAppCompleteResponse { integration }))
}

/// GitHub API response for listing installations.
#[derive(Debug, Deserialize)]
struct GitHubInstallation {
    id: i64,
    #[serde(default)]
    account: Option<GitHubInstallationAccount>,
    target_type: Option<String>,
    /// Set while the account keeps the app but blocks its access.
    #[serde(default)]
    suspended_at: Option<String>,
}

/// What an installation is on. GitHub sends a user or an organization, which
/// have a `login`, or an enterprise, which has a `slug` and a `name` instead.
#[derive(Debug, Deserialize)]
struct GitHubInstallationAccount {
    login: Option<String>,
    slug: Option<String>,
    name: Option<String>,
}

impl GitHubInstallation {
    /// The name Oore shows for the installation. GitHub may send no account
    /// at all, and the installation still has to sync.
    fn account_name(&self) -> String {
        self.account
            .as_ref()
            .and_then(|account| {
                [&account.login, &account.slug, &account.name]
                    .into_iter()
                    .flatten()
                    .find(|name| !name.trim().is_empty())
                    .cloned()
            })
            .unwrap_or_else(|| format!("installation {}", self.id))
    }
}

#[derive(Debug, Deserialize)]
struct GitHubRepositoriesResponse {
    repositories: Vec<GitHubRepository>,
}

#[derive(Debug, Deserialize)]
struct GitHubRepository {
    id: i64,
    full_name: String,
    default_branch: Option<String>,
    private: bool,
    html_url: Option<String>,
    owner: Option<GitHubRepositoryOwner>,
}

#[derive(Debug, Deserialize)]
struct GitHubRepositoryOwner {
    avatar_url: Option<String>,
}

fn generate_github_jwt(
    app_id: &str,
    private_key_pem: &str,
    now: i64,
) -> Result<String, ApiFailure> {
    use jsonwebtoken::{Algorithm, EncodingKey, Header};

    #[derive(Serialize)]
    struct Claims {
        iat: i64,
        exp: i64,
        iss: String,
    }

    let claims = Claims {
        iat: now - 60,
        // GitHub allows ten minutes; one is left for a clock that runs ahead.
        exp: now + (9 * 60),
        iss: app_id.to_string(),
    };
    let key = EncodingKey::from_rsa_pem(private_key_pem.as_bytes()).map_err(log_internal_err(
        "key_error",
        "Invalid GitHub App private key",
    ))?;
    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key).map_err(log_internal_err(
        "jwt_error",
        "Failed to generate authentication token",
    ))
}

/// GitHub's API address. Tests point it at their own server.
pub(crate) fn api_base_url() -> Cow<'static, str> {
    #[cfg(test)]
    if let Some(base) = tests::API_BASE_URL.with_borrow(Clone::clone) {
        return base.into();
    }
    oore_contract::service_urls::Service::GitHubApi
        .origin(GITHUB_API_BASE_URL)
        .into()
}

/// GitHub's tokens live one hour. One with less than this left is replaced,
/// so that a slow run of calls does not outlive its token.
const TOKEN_REFRESH_MARGIN_SECS: i64 = 10 * 60;

/// A clock that differs by less from GitHub's is close enough.
const CLOCK_SLACK_SECS: i64 = 30;

/// The error code when GitHub limits the requests for tokens.
const RATE_LIMITED_CODE: &str = "github_rate_limited";

/// The body tokens are requested with. Empty asks for every repository and
/// permission of the installation. It is part of the cache key, so a narrower
/// token would never be mixed up with these.
const WHOLE_INSTALLATION: &str = "";

/// Integration, installation, and what the token was requested for.
type TokenKey = (String, String, &'static str);

/// The last answer to a token request, for the credential it was made with.
struct TokenSlot {
    credential: String,
    answer: Result<MintedToken, (Instant, ApiFailure)>,
}

#[derive(Clone)]
struct MintedToken {
    secret: String,
    /// By this machine's clock.
    expires_at: i64,
}

type TokenSlots = HashMap<TokenKey, Arc<tokio::sync::Mutex<Option<TokenSlot>>>>;

/// Installation tokens, in memory only. They stay inside the daemon: runners
/// check out with their own credentials and never get one.
static INSTALLATION_TOKENS: LazyLock<Mutex<TokenSlots>> = LazyLock::new(Default::default);

fn token_slot(
    integration_id: &str,
    installation_id: &str,
) -> Arc<tokio::sync::Mutex<Option<TokenSlot>>> {
    INSTALLATION_TOKENS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry((
            integration_id.to_string(),
            installation_id.to_string(),
            WHOLE_INSTALLATION,
        ))
        .or_default()
        .clone()
}

/// Drops an integration's tokens, because it is gone or what its installations
/// may do has changed.
pub(crate) fn forget_installation_tokens(integration_id: &str) {
    INSTALLATION_TOKENS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|(integration, ..), _| integration != integration_id);
}

/// Drops `secret`, unless a newer token already took its place.
async fn forget_token(integration_id: &str, installation_id: &str, secret: &str) {
    let slot = token_slot(integration_id, installation_id);
    let mut slot = slot.lock().await;
    if let Some(TokenSlot {
        answer: Ok(token), ..
    }) = &*slot
        && token.secret == secret
    {
        *slot = None;
    }
}

async fn mint_installation_token(
    client: &reqwest::Client,
    app_id: &str,
    private_key: &str,
    installation_id: &str,
) -> Result<MintedToken, ApiFailure> {
    #[derive(Deserialize)]
    struct TokenResponse {
        token: String,
        expires_at: Option<String>,
    }

    let request = async |now: i64| {
        let jwt = generate_github_jwt(app_id, private_key, now)?;
        github_request(
            client.post(format!(
                "{}/app/installations/{installation_id}/access_tokens",
                api_base_url()
            )),
            Some(&format!("Bearer {jwt}")),
        )
        .body(WHOLE_INSTALLATION)
        .send()
        .await
        .map_err(log_bad_gateway(
            "github_api_error",
            "Failed to authenticate with GitHub",
        ))
    };
    let mut response = request(now_unix()).await?;
    // How far GitHub's clock is ahead of this machine's.
    let clock_offset = response
        .headers()
        .get("date")
        .and_then(|date| chrono::DateTime::parse_from_rfc2822(date.to_str().ok()?).ok())
        .map_or(0, |date| date.timestamp() - now_unix());
    // GitHub takes the request for a token only for a few minutes around the
    // time it was signed.
    if response.status() == StatusCode::UNAUTHORIZED && clock_offset.abs() >= CLOCK_SLACK_SECS {
        warn!(
            clock_offset,
            "this machine's clock differs from GitHub's; using GitHub's time"
        );
        response = request(now_unix() + clock_offset).await?;
    }
    if !response.status().is_success() {
        let (response, turned_down) = turned_token_down(response).await;
        let limited = match response.status() {
            StatusCode::TOO_MANY_REQUESTS => true,
            StatusCode::FORBIDDEN => !turned_down,
            _ => false,
        };
        return Err(bad_gateway(
            if limited {
                RATE_LIMITED_CODE
            } else {
                "github_api_error"
            },
            format!("GitHub returned {} for access token", response.status()),
        ));
    }

    let response = response
        .json::<TokenResponse>()
        .await
        .map_err(log_bad_gateway(
            "github_parse_error",
            "Failed to parse GitHub response",
        ))?;
    Ok(MintedToken {
        secret: response.token,
        // Without a readable expiry the token serves this call only.
        expires_at: response
            .expires_at
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .map_or(0, |at| at.timestamp() - clock_offset),
    })
}

/// A token for the installation, and whether it was made for an earlier call.
///
/// Callers that arrive while one is being made wait for it, and share its
/// failure rather than asking GitHub again one after the other.
async fn installation_token(
    client: &reqwest::Client,
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    installation_id: &str,
) -> Result<(String, bool), ApiFailure> {
    let asked_at = Instant::now();
    let row = sqlx::query(
        "SELECT i.app_id, c.encrypted_value FROM integrations i \
         JOIN integration_credentials c ON c.integration_id = i.id \
         WHERE i.id = ?1 AND c.credential_type = 'app_private_key'",
    )
    .bind(integration_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to load source credentials"))?
    .ok_or_else(|| {
        conflict(
            "missing_credentials",
            "GitHub credentials are missing; reconnect the source",
        )
    })?;
    let app_id = row.get::<Option<String>, _>("app_id").ok_or_else(|| {
        conflict(
            "missing_credentials",
            "GitHub App ID is missing; reconnect the source",
        )
    })?;
    let encrypted_key: String = row.get("encrypted_value");
    // Every stored key is encrypted with its own nonce, so a new key, even
    // the same one saved again, never matches an old token.
    let credential = format!("{app_id}:{encrypted_key}");

    let slot = token_slot(integration_id, installation_id);
    let mut slot = slot.lock().await;
    if let Some(last) = slot.as_ref().filter(|last| last.credential == credential) {
        match &last.answer {
            Ok(token) if token.expires_at - now_unix() > TOKEN_REFRESH_MARGIN_SECS => {
                return Ok((token.secret.clone(), true));
            }
            Err((failed_at, failure)) if *failed_at >= asked_at => return Err(failure.clone()),
            _ => {}
        }
    }

    let private_key = crypto::decrypt(&encrypted_key, encryption_key).map_err(log_internal_err(
        "encryption_error",
        "Failed to decrypt source credentials",
    ))?;
    let minted = mint_installation_token(client, &app_id, &private_key, installation_id).await;
    *slot = Some(TokenSlot {
        credential,
        answer: minted.clone().map_err(|failure| (Instant::now(), failure)),
    });
    minted.map(|token| (token.secret, false))
}

/// Whether GitHub turned the token itself down: it is no longer valid (401),
/// or lacks a permission (403) that the app may have been granted since. A
/// rate limit is also a 403, and asking again would only make it worse.
async fn turned_token_down(response: reqwest::Response) -> (reqwest::Response, bool) {
    if response.status() == StatusCode::UNAUTHORIZED {
        return (response, true);
    }
    let headers = response.headers();
    if response.status() != StatusCode::FORBIDDEN
        || headers.contains_key("retry-after")
        || headers
            .get("x-ratelimit-remaining")
            .is_some_and(|left| left == "0")
    {
        return (response, false);
    }
    let body = response.text().await;
    let turned_down = body
        .as_ref()
        .is_ok_and(|body| !body.to_ascii_lowercase().contains("rate limit"));
    let mut response = axum::http::Response::new(body.unwrap_or_default());
    *response.status_mut() = StatusCode::FORBIDDEN;
    (response.into(), turned_down)
}

/// Sends the request that `build` makes from a client and a token. When GitHub
/// turns down a token made for an earlier call, sends it once more with a new
/// one. The outer error is about getting a token, the inner about the request.
pub(crate) async fn send_as_installation(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    installation_id: &str,
    build: impl Fn(&reqwest::Client, &str) -> reqwest::RequestBuilder,
) -> Result<reqwest::Result<reqwest::Response>, ApiFailure> {
    let client = super::scm_http_client().map_err(log_internal_err(
        "http_client_error",
        "Failed to create GitHub client",
    ))?;
    let mut retried = false;
    loop {
        let (token, reused) = installation_token(
            client,
            pool,
            encryption_key,
            integration_id,
            installation_id,
        )
        .await?;
        let response = match build(client, &token).send().await {
            Ok(response) => response,
            Err(error) => return Ok(Err(error)),
        };
        let (response, turned_down) = turned_token_down(response).await;
        if turned_down {
            let retry = reused && !retried;
            // A new token without a permission is as good as the next one,
            // and other calls may do with it.
            if retry || response.status() == StatusCode::UNAUTHORIZED {
                forget_token(integration_id, installation_id, &token).await;
            }
            if retry {
                retried = true;
                continue;
            }
        }
        return Ok(Ok(response));
    }
}

/// The error of a call whose token GitHub turned down.
#[derive(Debug)]
struct TokenTurnedDown(anyhow::Error);

impl std::fmt::Display for TokenTurnedDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for TokenTurnedDown {}

fn refused_call(error: anyhow::Error, turned_down: bool) -> anyhow::Error {
    if turned_down {
        TokenTurnedDown(error).into()
    } else {
        error
    }
}

/// [`send_as_installation`] for `work` that makes several calls. It must be
/// safe to run twice.
pub(crate) async fn with_installation_token<T, F>(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    installation_id: &str,
    work: impl Fn(String) -> F,
) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    let client = super::scm_http_client().map_err(|error| anyhow::anyhow!(error))?;
    let mut retried = false;
    loop {
        let (token, reused) = installation_token(
            client,
            pool,
            encryption_key,
            integration_id,
            installation_id,
        )
        .await
        .map_err(|(_, Json(error))| {
            if error.code == RATE_LIMITED_CODE {
                crate::commit_checks::RateLimited { wait_secs: None }.into()
            } else {
                anyhow::anyhow!(error.error)
            }
        })?;
        let error = match work(token.clone()).await {
            Ok(done) => return Ok(done),
            Err(error) => error.downcast::<TokenTurnedDown>()?,
        };
        if !reused || retried {
            return Err(error.0);
        }
        forget_token(integration_id, installation_id, &token).await;
        retried = true;
    }
}

pub(crate) async fn resolve_branch_commit(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    installation_id: &str,
    full_name: &str,
    branch: &str,
    any_revision: bool,
) -> Result<super::BranchHead, ApiFailure> {
    #[derive(Deserialize)]
    struct CommitResponse {
        sha: String,
        commit: Option<CommitDetail>,
    }
    #[derive(Deserialize)]
    struct CommitDetail {
        message: String,
    }

    // A branch is asked for as one, not by its bare name.
    let revision = if any_revision {
        branch.to_string()
    } else {
        format!("heads/{branch}")
    };
    let url = format!(
        "{}/repos/{full_name}/commits/{}",
        api_base_url(),
        urlencoding::encode(&revision)
    );
    let response = send_as_installation(
        pool,
        encryption_key,
        integration_id,
        installation_id,
        |client, token| github_request(client.get(&url), Some(&format!("Bearer {token}"))),
    )
    .await?
    .map_err(log_bad_gateway(
        "github_api_error",
        "Failed to resolve the GitHub branch",
    ))?;
    // GitHub answers 422 when no commit goes by that name.
    if matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return Err(bad_request(
            "invalid_ref",
            format!("Branch '{branch}' was not found in the linked repository"),
        ));
    }
    if !response.status().is_success() {
        return Err(bad_gateway(
            "github_api_error",
            format!(
                "GitHub returned {} while resolving the branch",
                response.status()
            ),
        ));
    }

    response
        .json::<CommitResponse>()
        .await
        .map(|response| super::BranchHead {
            sha: response.sha,
            title: response
                .commit
                .and_then(|commit| commit.message.lines().next().map(str::to_string))
                .filter(|title| !title.trim().is_empty()),
        })
        .map_err(log_bad_gateway(
            "github_parse_error",
            "Failed to parse GitHub commit response",
        ))
}

/// Files changed between `base` and `head` (three-dot, so from their merge
/// base). `None` when GitHub truncates the list at 300 files.
pub(crate) async fn changed_files(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    installation_id: &str,
    full_name: &str,
    base: &str,
    head: &str,
) -> anyhow::Result<Option<Vec<String>>> {
    #[derive(Deserialize)]
    struct CompareResponse {
        #[serde(default)]
        files: Vec<CompareFile>,
    }
    #[derive(Deserialize)]
    struct CompareFile {
        filename: String,
        previous_filename: Option<String>,
    }
    const GITHUB_COMPARE_FILE_LIMIT: usize = 300;

    let url = format!(
        "{}/repos/{full_name}/compare/{}...{}",
        api_base_url(),
        urlencoding::encode(base),
        urlencoding::encode(head)
    );
    let response = send_as_installation(
        pool,
        encryption_key,
        integration_id,
        installation_id,
        |client, token| {
            github_request(
                client.get(&url).query(&[("per_page", "1")]),
                Some(&format!("Bearer {token}")),
            )
        },
    )
    .await
    .map_err(|(_, body)| anyhow::anyhow!(body.0.error))??
    .error_for_status()?
    .json::<CompareResponse>()
    .await?;
    if response.files.len() >= GITHUB_COMPARE_FILE_LIMIT {
        return Ok(None);
    }
    Ok(Some(
        response
            .files
            .into_iter()
            .flat_map(|file| std::iter::once(file.filename).chain(file.previous_filename))
            .collect(),
    ))
}

/// Commits GitHub lists per page of a comparison, at most.
const COMPARE_PAGE_SIZE: usize = 100;
/// Pages read of one comparison. Its readers show the first changes and count
/// the rest, so more pages would only make that count exact.
const COMPARE_MAX_PAGES: usize = 10;

/// The commits `head` has and `base` lacks, oldest first. GitHub lists 250 of
/// them unless asked page by page, so this asks page by page, for up to
/// `COMPARE_MAX_PAGES` pages.
pub(crate) async fn compare_commits(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    installation_id: &str,
    full_name: &str,
    base: &str,
    head: &str,
) -> Result<Vec<super::CommitSummary>, ApiFailure> {
    #[derive(Deserialize)]
    struct CompareResponse {
        #[serde(default)]
        total_commits: Option<usize>,
        #[serde(default)]
        commits: Vec<CompareCommit>,
    }
    #[derive(Deserialize)]
    struct CompareCommit {
        /// Null, or an object without a login, when the author's address
        /// belongs to no GitHub account.
        #[serde(default)]
        author: Option<CommitUser>,
        commit: GitCommit,
    }
    #[derive(Deserialize)]
    struct CommitUser {
        login: Option<String>,
    }
    #[derive(Deserialize)]
    struct GitCommit {
        #[serde(default)]
        author: Option<GitAuthor>,
        #[serde(default)]
        message: String,
    }
    #[derive(Deserialize)]
    struct GitAuthor {
        name: Option<String>,
    }

    let url = format!(
        "{}/repos/{full_name}/compare/{}...{}",
        api_base_url(),
        urlencoding::encode(base),
        urlencoding::encode(head)
    );
    let per_page = COMPARE_PAGE_SIZE.to_string();
    let mut commits = Vec::new();
    for page in 1..=COMPARE_MAX_PAGES {
        let page_number = page.to_string();
        let response = send_as_installation(
            pool,
            encryption_key,
            integration_id,
            installation_id,
            |client, token| {
                github_request(
                    client
                        .get(&url)
                        .query(&[("per_page", &per_page), ("page", &page_number)]),
                    Some(&format!("Bearer {token}")),
                )
            },
        )
        .await?
        .map_err(log_bad_gateway(
            "github_api_error",
            "Failed to compare repository revisions",
        ))?;
        if !response.status().is_success() {
            return Err(bad_gateway(
                "github_api_error",
                format!(
                    "GitHub returned {} while comparing revisions",
                    response.status()
                ),
            ));
        }
        let response = response
            .json::<CompareResponse>()
            .await
            .map_err(log_bad_gateway(
                "github_parse_error",
                "Failed to read repository comparison",
            ))?;
        let listed = response.commits.len();
        commits.extend(response.commits.into_iter().map(|commit| {
            super::CommitSummary {
                title: commit
                    .commit
                    .message
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
                author: commit
                    .author
                    .and_then(|author| author.login)
                    .or(commit.commit.author.and_then(|author| author.name))
                    .unwrap_or_else(|| "unknown".to_string()),
            }
        }));
        if listed < COMPARE_PAGE_SIZE
            || response
                .total_commits
                .is_some_and(|total| commits.len() >= total)
        {
            break;
        }
        if page == COMPARE_MAX_PAGES {
            warn!(
                full_name,
                listed = commits.len(),
                total = ?response.total_commits,
                "comparison has more commits than are read; the rest is left out"
            );
        }
    }
    Ok(commits)
}

/// Reads the answer to a call that reports a build: whether GitHub limits
/// requests, and whether it turned the token down.
async fn check_report_response(
    response: reqwest::Response,
) -> anyhow::Result<(reqwest::Response, bool)> {
    let header = |name: &str| -> Option<i64> {
        let value = response.headers().get(name)?;
        value.to_str().ok()?.trim().parse().ok()
    };
    let wait_secs = header("retry-after").or_else(|| {
        header("x-ratelimit-reset")
            .filter(|_| header("x-ratelimit-remaining") == Some(0))
            .map(|reset| reset - now_unix())
    });
    let (response, turned_down) = turned_token_down(response).await;
    let limited = match response.status() {
        StatusCode::TOO_MANY_REQUESTS => true,
        StatusCode::FORBIDDEN => !turned_down,
        _ => false,
    };
    if limited {
        return Err(crate::commit_checks::RateLimited { wait_secs }.into());
    }
    Ok((response, turned_down))
}

#[allow(clippy::too_many_arguments)]
async fn upsert_github_resource(
    client: &reqwest::Client,
    token: &str,
    patch: Option<(String, &serde_json::Value)>,
    post_url: String,
    post_body: &serde_json::Value,
    resource_noun: &'static str,
    retry_on_unprocessable: bool,
    refused_msg: &'static str,
) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct IdResponse {
        id: u64,
    }

    let send = |request: reqwest::RequestBuilder, body: &serde_json::Value| {
        github_request(request, Some(&format!("Bearer {token}")))
            .json(body)
            .send()
    };

    if let Some((patch_url, patch_body)) = patch {
        let response = send(client.patch(patch_url), patch_body).await?;
        if response.status().is_success() {
            return Ok(response.json::<IdResponse>().await?.id.to_string());
        }
        let (response, turned_down) = check_report_response(response).await?;
        let retryable = response.status() == reqwest::StatusCode::NOT_FOUND
            || (retry_on_unprocessable
                && response.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        if !retryable {
            let status = response.status();
            let error = failed_report(
                status,
                format!("GitHub returned {status} updating a {resource_noun}"),
            );
            return Err(refused_call(error, turned_down));
        }
        if retry_on_unprocessable {
            warn!(
                status = %response.status(),
                "GitHub check run could not be updated; creating a new one"
            );
        }
    }

    let response = send(client.post(post_url), post_body).await?;
    let (response, turned_down) = check_report_response(response).await?;
    if response.status() == reqwest::StatusCode::FORBIDDEN {
        let error = crate::commit_checks::Refused(refused_msg).into();
        return Err(refused_call(error, turned_down));
    }
    if !response.status().is_success() {
        let status = response.status();
        let error = failed_report(
            status,
            format!("GitHub returned {status} creating a {resource_noun}"),
        );
        return Err(refused_call(error, turned_down));
    }
    Ok(response.json::<IdResponse>().await?.id.to_string())
}

/// Create a check run, or update `existing_id` in place. Returns the run's id.
/// A run that GitHub no longer has, or refuses to update, is created again.
pub(crate) async fn upsert_check_run(
    client: &reqwest::Client,
    api_base_url: &str,
    token: &str,
    full_name: &str,
    existing_id: Option<&str>,
    run: &serde_json::Value,
) -> anyhow::Result<String> {
    let update = existing_id.map(|_| {
        let mut body = run.clone();
        if let Some(fields) = body.as_object_mut() {
            fields.remove("head_sha");
        }
        body
    });
    let patch = existing_id.zip(update.as_ref()).map(|(id, body)| {
        (
            format!("{api_base_url}/repos/{full_name}/check-runs/{id}"),
            body,
        )
    });
    upsert_github_resource(
        client,
        token,
        patch,
        format!("{api_base_url}/repos/{full_name}/check-runs"),
        run,
        "check run",
        true,
        "GitHub refused the check run; the app installation needs the checks permission",
    )
    .await
}

/// Create or update an issue comment on a pull request. Returns its id.
pub(crate) async fn upsert_pr_comment(
    client: &reqwest::Client,
    api_base_url: &str,
    token: &str,
    full_name: &str,
    pr_number: i64,
    existing_id: Option<&str>,
    body: &str,
) -> anyhow::Result<String> {
    let payload = serde_json::json!({ "body": body });
    let patch = existing_id.map(|id| {
        (
            format!("{api_base_url}/repos/{full_name}/issues/comments/{id}"),
            &payload,
        )
    });
    upsert_github_resource(
        client,
        token,
        patch,
        format!("{api_base_url}/repos/{full_name}/issues/{pr_number}/comments"),
        &payload,
        "comment",
        false,
        "GitHub refused the pull request comment; the app installation needs write access to pull requests",
    )
    .await
}

/// The items GitHub lists at `url`. None when it will not say, so that the
/// caller goes on as if there were none.
async fn list_reported<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    token: &str,
    url: String,
    query: &[(&str, &str)],
) -> anyhow::Result<Option<T>> {
    let response = github_request(client.get(url), Some(&format!("Bearer {token}")))
        .query(query)
        .send()
        .await?;
    let (response, turned_down) = check_report_response(response).await?;
    match response.status() {
        status if status.is_success() => Ok(Some(response.json().await?)),
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY => {
            Ok(None)
        }
        status => Err(refused_call(
            anyhow::anyhow!("GitHub returned {status} looking up an earlier report"),
            turned_down,
        )),
    }
}

/// Pages read when looking for an earlier check run or comment.
const REPORT_LOOKUP_MAX_PAGES: usize = 10;

/// The id of the commit's newest check run named `name` that was made for one
/// of `builds`.
pub(crate) async fn find_check_run(
    client: &reqwest::Client,
    api_base_url: &str,
    token: &str,
    full_name: &str,
    commit_sha: &str,
    name: &str,
    builds: &[Option<&str>],
) -> anyhow::Result<Option<String>> {
    #[derive(Deserialize)]
    struct CheckRuns {
        check_runs: Vec<CheckRun>,
    }
    #[derive(Deserialize)]
    struct CheckRun {
        id: u64,
        external_id: Option<String>,
    }

    let per_page = GITHUB_PAGE_SIZE.to_string();
    let mut newest: Option<u64> = None;
    for page in 1..=REPORT_LOOKUP_MAX_PAGES {
        let page = page.to_string();
        let found: Option<CheckRuns> = list_reported(
            client,
            token,
            format!("{api_base_url}/repos/{full_name}/commits/{commit_sha}/check-runs"),
            &[
                ("check_name", name),
                ("filter", "all"),
                ("per_page", &per_page),
                ("page", &page),
            ],
        )
        .await?;
        let runs = found.map_or_default(|found| found.check_runs);
        let listed = runs.len();
        newest = runs
            .into_iter()
            .filter(|run| run.external_id.is_some() && builds.contains(&run.external_id.as_deref()))
            .map(|run| run.id)
            .chain(newest)
            .max();
        if listed < GITHUB_PAGE_SIZE {
            break;
        }
    }
    Ok(newest.map(|id| id.to_string()))
}

/// The id of the pull request's comment that starts with `marker`, made after
/// about `asked_at`.
pub(crate) async fn find_pr_comment(
    client: &reqwest::Client,
    api_base_url: &str,
    token: &str,
    full_name: &str,
    pr_number: i64,
    marker: &str,
    asked_at: i64,
) -> anyhow::Result<Option<String>> {
    #[derive(Deserialize)]
    struct Comment {
        id: u64,
        body: Option<String>,
    }

    // An hour of slack for clocks that differ.
    let since = chrono::DateTime::from_timestamp(asked_at - 60 * 60, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let per_page = GITHUB_PAGE_SIZE.to_string();
    // GitHub lists the oldest comments first, so the one looked for is on the
    // last page of a busy pull request.
    for page in 1..=REPORT_LOOKUP_MAX_PAGES {
        let page = page.to_string();
        let found: Option<Vec<Comment>> = list_reported(
            client,
            token,
            format!("{api_base_url}/repos/{full_name}/issues/{pr_number}/comments"),
            &[("since", &since), ("per_page", &per_page), ("page", &page)],
        )
        .await?;
        let comments = found.unwrap_or_default();
        let listed = comments.len();
        let ours = comments.into_iter().find(|comment| {
            comment
                .body
                .as_ref()
                .is_some_and(|body| body.starts_with(marker))
        });
        if let Some(comment) = ours {
            return Ok(Some(comment.id.to_string()));
        }
        if listed < GITHUB_PAGE_SIZE {
            break;
        }
    }
    Ok(None)
}

/// Fetch every GitHub App installation page before using the result for cleanup.
async fn list_github_installations(
    client: &reqwest::Client,
    jwt: &str,
    api_base_url: &str,
) -> Result<Vec<GitHubInstallation>, String> {
    let mut installations = Vec::new();
    for page in 1.. {
        let resp = github_request(
            client.get(format!(
                "{api_base_url}/app/installations?per_page={GITHUB_PAGE_SIZE}&page={page}"
            )),
            Some(&format!("Bearer {jwt}")),
        )
        .send()
        .await
        .map_err(|e| format!("GitHub API request failed: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            error!(status = %status, body = %body, page, "GitHub installations list failed");
            return Err(format!("GitHub returned {status}"));
        }

        let mut page_items: Vec<GitHubInstallation> = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse GitHub response: {e}"))?;
        let done = page_items.len() < GITHUB_PAGE_SIZE;
        installations.append(&mut page_items);
        if done {
            break;
        }
    }
    Ok(installations)
}

async fn cleanup_stale_installations(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    synced_external_ids: &[String],
) -> Result<u64, String> {
    let synced_json = serde_json::json!(synced_external_ids).to_string();
    // Reads first and then writes: a plain transaction that another writer
    // overtakes is refused at once ("database is locked"), without waiting.
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| format!("Failed to begin stale installation cleanup: {e}"))?;

    let repository_ids = sqlx::query_scalar::<_, String>(
        "SELECT r.id FROM integration_repositories r \
         JOIN integration_installations i ON i.id = r.installation_id \
         WHERE i.integration_id = ?1 \
           AND i.external_id NOT IN (SELECT value FROM json_each(?2))",
    )
    .bind(integration_id)
    .bind(&synced_json)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| format!("Failed to load repositories from stale installations: {e}"))?;

    super::cleanup_removed_repositories(&mut tx, &repository_ids)
        .await
        .map_err(|e| format!("Failed to remove repositories from stale installations: {e}"))?;

    let deleted = sqlx::query(
        "DELETE FROM integration_installations \
         WHERE integration_id = ?1 \
           AND external_id NOT IN (SELECT value FROM json_each(?2)) \
           AND NOT EXISTS (\
             SELECT 1 FROM integration_repositories r \
             WHERE r.installation_id = integration_installations.id\
           )",
    )
    .bind(integration_id)
    .bind(&synced_json)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("Failed to clean up stale installations: {e}"))?;

    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit stale installation cleanup: {e}"))?;
    Ok(deleted.rows_affected())
}

/// Core sync logic — fetches installations and repos from GitHub, upserts them,
/// and removes stale records that are no longer present on GitHub.
///
/// Callable from the authenticated handler, the unauthenticated install
/// callback, and a webhook about the app's installations.
pub(crate) async fn perform_sync(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
) -> Result<Vec<IntegrationInstallation>, String> {
    let row = sqlx::query("SELECT provider, auth_mode, app_id FROM integrations WHERE id = ?1")
        .bind(integration_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to fetch integration: {e}"))?
        .ok_or_else(|| "Integration not found".to_string())?;

    let provider: String = row.get("provider");
    let auth_mode: String = row.get("auth_mode");
    let app_id: Option<String> = row.get("app_id");
    if provider != "github" || auth_mode != "github_app" {
        return Err("Not a GitHub App integration".to_string());
    }
    let app_id = app_id.ok_or("Integration missing app_id")?;

    let encrypted_key: String = sqlx::query_scalar(
        "SELECT encrypted_value FROM integration_credentials \
         WHERE integration_id = ?1 AND credential_type = 'app_private_key'",
    )
    .bind(integration_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("Failed to fetch credentials: {e}"))?
    .ok_or("Integration missing private key")?;

    let private_key = crypto::decrypt(&encrypted_key, encryption_key)
        .map_err(|e| format!("Failed to decrypt credentials: {e}"))?;
    let jwt = generate_github_jwt(&app_id, &private_key, now_unix())
        .map_err(|(_, e)| format!("JWT generation failed: {}", e.0.error))?;
    let client =
        super::scm_http_client().map_err(|e| format!("failed to build HTTP client: {e}"))?;
    // A sync follows a change to the app's installations or permissions.
    forget_installation_tokens(integration_id);
    let gh_installations = list_github_installations(client, &jwt, &api_base_url()).await?;

    let now = now_unix();
    let mut installations = Vec::with_capacity(gh_installations.len());
    let mut synced_external_ids = Vec::with_capacity(gh_installations.len());

    for gh_inst in &gh_installations {
        let external_id = gh_inst.id.to_string();
        synced_external_ids.push(external_id.clone());

        let (actual_id, created_at): (String, i64) = sqlx::query_as(
            "INSERT INTO integration_installations (id, integration_id, external_id, account_name, account_type, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) \
             ON CONFLICT(integration_id, external_id) DO UPDATE SET \
             account_name = excluded.account_name, account_type = excluded.account_type, updated_at = excluded.updated_at \
             RETURNING id, created_at",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(integration_id)
        .bind(&external_id)
        .bind(gh_inst.account_name())
        .bind(&gh_inst.target_type)
        .bind(now)
        .fetch_one(pool)
        .await
        .map_err(|e| format!("Failed to store installation: {e}"))?;

        installations.push(IntegrationInstallation {
            id: actual_id.clone(),
            integration_id: integration_id.to_string(),
            external_id,
            account_name: gh_inst.account_name(),
            account_type: gh_inst.target_type.clone(),
            created_at,
        });

        // GitHub refuses a suspended installation; its repositories stay as
        // they were, and the others still sync.
        if gh_inst.suspended_at.is_some() {
            warn!(
                integration_id = %integration_id,
                installation_id = gh_inst.id,
                "skipping a suspended GitHub installation"
            );
            continue;
        }

        let (token, _) = installation_token(
            client,
            pool,
            encryption_key,
            integration_id,
            &gh_inst.id.to_string(),
        )
        .await
        .map_err(|(_, error)| {
            format!(
                "Failed to sync repositories for installation {}: {}",
                gh_inst.id, error.error
            )
        })?;
        sync_installation_repos_with_token(
            client,
            pool,
            &api_base_url(),
            &token,
            gh_inst.id,
            &actual_id,
            now,
        )
        .await
        .map_err(|(_, error)| {
            format!(
                "Failed to sync repositories for installation {}: {}",
                gh_inst.id, error.error
            )
        })?;
    }

    let removed = cleanup_stale_installations(pool, integration_id, &synced_external_ids).await?;
    if removed > 0 {
        info!(integration_id = %integration_id, removed, "removed stale installations");
    }
    info!(
        integration_id = %integration_id,
        installation_count = installations.len(),
        "GitHub installations synced"
    );
    Ok(installations)
}

async fn sync_installation_repos_with_token(
    client: &reqwest::Client,
    pool: &sqlx::SqlitePool,
    api_base_url: &str,
    token: &str,
    installation_id_external: i64,
    installation_id_internal: &str,
    now: i64,
) -> Result<(), ApiFailure> {
    let mut repositories = Vec::new();
    for page in 1.. {
        let repos_resp = github_request(
            client.get(format!(
                "{api_base_url}/installation/repositories?per_page={GITHUB_PAGE_SIZE}&page={page}"
            )),
            Some(&format!("token {token}")),
        )
        .send()
        .await
        .map_err(|e| {
            error!(error = %e, page, "failed to list installation repos");
            bad_gateway("github_api_error", "Failed to list repositories")
        })?;

        if !repos_resp.status().is_success() {
            return Err(bad_gateway(
                "github_api_error",
                format!("GitHub returned {} for repos", repos_resp.status()),
            ));
        }

        let mut response: GitHubRepositoriesResponse = repos_resp.json().await.map_err(|e| {
            error!(error = %e, page, "failed to parse repos response");
            bad_gateway("github_parse_error", "Failed to parse repos response")
        })?;
        let done = response.repositories.len() < GITHUB_PAGE_SIZE;
        repositories.append(&mut response.repositories);
        if done {
            break;
        }
    }

    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(map_store_error("Failed to sync repositories"))?;

    let mut synced_repo_ids = Vec::with_capacity(repositories.len());
    for repo in &repositories {
        let external_id = repo.id.to_string();
        synced_repo_ids.push(external_id.clone());

        sqlx::query(
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, default_branch, is_private, html_url, avatar_url, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9) \
             ON CONFLICT(installation_id, external_id) DO UPDATE SET \
             full_name = excluded.full_name, default_branch = excluded.default_branch, \
             is_private = excluded.is_private, html_url = excluded.html_url, avatar_url = excluded.avatar_url, updated_at = excluded.updated_at",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(installation_id_internal)
        .bind(&external_id)
        .bind(&repo.full_name)
        .bind(&repo.default_branch)
        .bind(repo.private as i32)
        .bind(&repo.html_url)
        .bind(repo.owner.as_ref().and_then(|owner| owner.avatar_url.as_ref()))
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_store_error("Failed to store repository"))?;
    }

    let synced_json = serde_json::json!(synced_repo_ids).to_string();
    let repository_ids = sqlx::query_scalar::<_, String>(
        "SELECT id FROM integration_repositories \
         WHERE installation_id = ?1 \
           AND external_id NOT IN (SELECT value FROM json_each(?2))",
    )
    .bind(installation_id_internal)
    .bind(&synced_json)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_store_error("Failed to clean up stale repositories"))?;
    let removed = super::cleanup_removed_repositories(&mut tx, &repository_ids)
        .await
        .map_err(map_store_error("Failed to clean up stale repositories"))?;

    tx.commit()
        .await
        .map_err(map_store_error("Failed to sync repositories"))?;

    if removed > 0 {
        info!(
            installation_id = %installation_id_external,
            removed,
            "removed stale repos"
        );
    }
    info!(
        installation_id = %installation_id_external,
        repo_count = repositories.len(),
        "repos synced"
    );

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicI64, AtomicU16, AtomicUsize, Ordering};
    use std::time::Duration;

    use crate::store::test_db::TestSql as _;

    use super::*;

    thread_local! {
        /// Set by a test; its runtime runs on the test's own thread.
        pub(crate) static API_BASE_URL: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    #[test]
    fn every_request_names_the_api_version() {
        let client = reqwest::Client::new();
        for auth in [None, Some("Bearer token")] {
            let request = github_request(client.get("http://github.invalid/app"), auth)
                .build()
                .unwrap();
            assert_eq!(request.headers()["x-github-api-version"], "2022-11-28");
        }
    }

    #[test]
    fn a_computer_github_cannot_reach_asks_for_no_webhook() {
        let manifest = |base: &str| {
            build_manifest(
                &format!("{base}/v1/webhooks/github"),
                &format!("{base}/callback"),
                &format!("{base}/installed"),
            )
        };
        for base in [
            "http://localhost:4173",
            "http://127.0.0.1:4173",
            "http://[::1]:4173",
        ] {
            let local = manifest(base);
            assert!(local.get("hook_attributes").is_none(), "{base}");
            assert!(local.get("default_events").is_none(), "{base}");
            assert_eq!(local["redirect_url"], format!("{base}/callback"));
        }
        let hosted = manifest("https://ci.example.com");
        assert_eq!(
            hosted["hook_attributes"]["url"],
            "https://ci.example.com/v1/webhooks/github"
        );
        assert!(hosted["default_events"].is_array());
    }

    const KEY: [u8; 32] = [7; 32];
    /// Made for these tests; no GitHub App has it.
    const TEST_APP_KEY: &str = "-----BEGIN RSA PRIVATE KEY-----
MIIEpAIBAAKCAQEApfnw+HrSueFSv6t8qSQWj/lk4V+trvDLEHYW020MWIy5Cpa2
Z3Q8m+e7gUGDGAAhqUSldmnJVLNA6h+Q1YjwbEHD20nIrOKFLfLAgXSb6PKBztC/
agOW/MbX/td9ww/wBeArFXNePyjVt4DZWiVsPrtzCa0EYiVN3qzgbCYwqfC8VS4+
yG8zhO/HT2sA6gscN7HKRtCUoM/KEjVBFjA+x1Q05J9PDYKq3CKuOLGR94KMDE3A
SWrbC2uLwSb1/uQNkRDfl+JCNGuZ+QfsJFSGudRj1/YFh9188gi8wW6M80QIaqxH
jr/XNverRfaQOIQYOgP016+ZcwYsFfmwwnKncQIDAQABAoIBAAmxX4buiuwYQkaR
EFSP/kTsZrcZgqFsf+3KeUnINm52nv9raGQ0fK4KkFloYIYGl/CnlbwlFs3JMoZm
goUd6RO0mxugb8VwH+2PhC0ebyGuOLHbYGcjpe34+zgJEKSgHSXSshSftxM1yMld
j0cjviV2hmDVx4nalA7n7KrhAUcjTWZR/oGU7e/JaaIfdXUPjKqJFg+dRLH8egAR
U3Kj5ZFEEYljg9OhxH7mixnAjyhVz7LNRgz670weTdFnviUnBWtZSCsn8bGZpF61
+ock/97ahfbrsJkHqjbXwxdx+5VG19iXTkmzN7IhA7wD8yoi0ZPzePvh6GBWgMhc
gXgISbMCgYEA6NK+skNnCtNNsuhigK92Ppljhk4RlN20+gSAcdmvue4c7EPpHlfU
L0n+neCZM81qkmPYmK/RnRikKoGCStMDvKxklHL0iZmRzpCXw3tmH1HvF0c3k67x
tphaHDN1OPEHohxD4Oix+1aapXSQS0tF/M37E1SUN1fRbA0Yt5XURbsCgYEAtn+s
dkEZII8pmZLphQ6Me5vLPuo3UPy0Kt72mXKGPni4mQ5/fQMjXFmH8ou99G9kPsdy
2173NSRxaAzsvmAOxzhNiEVC5/w8tCQMd26ksUX1CxRIMUCc83/GwFbXCGh3MwH3
AeG0UrMbOIsx7JNR1NgMbikJSvXDexbK0WuW/sMCgYAi7br+M256CUlW1dYxSCGN
MqXjuEKa+sfz2kkKy4W5dyePqoCGtNZ4Ybl5JgDV7LNYUvJjtbzUvKWkWtmZMB8X
ZyWPv88/9XISc07RXOntOPWNoHmOBmjs495g7LdhW4exolvsmfxZoJyCxgH/ycMu
MhjAxaeWxe39L9nNcQTvkQKBgQCPrumLmSk9Vzm7bc1pMtEsKLbWa/TtUGhRMIYa
ve4vlUBRUPbS5/uZI+xC6/68Sk80ljc5vAUJ1A1tjG+AW4SHGS8B0PYiS5dHhPJD
vdrwr1GETY2hKWvo0nsax8Q5HHZstGlTE+6zBcyysfS2fC57UzZGLQzh9ajYalN4
miqhnQKBgQDE0wx66l/mKsL2Z8VvBuqZvxUQMCshLXTlkOvsYt0yWFU5ZDtutjId
Gw9LqWibsY27dF2TtDPN7io7xwQcIeWpWRkOQ3mqFYo4cLSX+iSUC3xOrartT/nF
Ca9NLm1llkTwYvKN5lGqSCKyAqDEZ029jVqLK/OKhcKFlj0f3lhSEg==
-----END RSA PRIVATE KEY-----";

    /// Status and body for a path (with its query) and a token.
    type Answer = fn(&str, &str) -> (u16, String);

    /// A GitHub that hands out `t1`, `t2` and so on, and answers other calls
    /// with `answer`.
    pub(crate) struct FakeGitHub {
        pub(crate) minted: AtomicUsize,
        mint_status: AtomicU16,
        token_lifetime_secs: AtomicI64,
        /// How far its clock is ahead.
        clock_offset: AtomicI64,
        calls: Mutex<Vec<String>>,
        answer: Answer,
    }

    /// GitHub's rule for the times in a request for a token.
    fn signed_in_time(jwt: &str, now: i64) -> bool {
        use base64::Engine;
        let claims = jwt.split('.').nth(1).unwrap();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(claims)
            .unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&claims).unwrap();
        let (iat, exp) = (
            claims["iat"].as_i64().unwrap(),
            claims["exp"].as_i64().unwrap(),
        );
        iat <= now && exp > now && exp <= now + 600
    }

    impl FakeGitHub {
        pub(crate) async fn start(answer: Answer) -> Arc<Self> {
            let github = Arc::new(Self {
                minted: AtomicUsize::new(0),
                mint_status: AtomicU16::new(201),
                token_lifetime_secs: AtomicI64::new(3600),
                clock_offset: AtomicI64::new(0),
                calls: Mutex::default(),
                answer,
            });
            let app = axum::Router::new()
                .fallback(Self::handle)
                .with_state(github.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            API_BASE_URL.set(Some(base));
            github
        }

        async fn handle(
            State(github): State<Arc<Self>>,
            headers: HeaderMap,
            uri: axum::http::Uri,
        ) -> Response {
            let path = uri.path_and_query().unwrap().as_str();
            let now = now_unix() + github.clock_offset.load(Ordering::SeqCst);
            let date = chrono::DateTime::from_timestamp(now, 0).unwrap();
            let date = date.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
            let (status, body) = if path.ends_with("/access_tokens") {
                // Long enough for callers to pile up behind this request.
                tokio::time::sleep(Duration::from_millis(30)).await;
                let minted = github.minted.fetch_add(1, Ordering::SeqCst) + 1;
                let lifetime = github.token_lifetime_secs.load(Ordering::SeqCst);
                let expires_at = chrono::DateTime::from_timestamp(now + lifetime, 0);
                let jwt = headers["authorization"].to_str().unwrap();
                let signed_in_time = signed_in_time(jwt.trim_start_matches("Bearer "), now);
                (
                    if signed_in_time {
                        github.mint_status.load(Ordering::SeqCst)
                    } else {
                        401
                    },
                    serde_json::json!({
                        "token": format!("t{minted}"),
                        "expires_at": expires_at.unwrap().to_rfc3339(),
                    })
                    .to_string(),
                )
            } else {
                github.calls.lock().unwrap().push(path.to_string());
                let token = headers["authorization"].to_str().unwrap();
                (github.answer)(path, token.rsplit(' ').next().unwrap())
            };
            (
                StatusCode::from_u16(status).unwrap(),
                [("date", date)],
                body,
            )
                .into_response()
        }

        pub(crate) fn minted(&self) -> usize {
            self.minted.load(Ordering::SeqCst)
        }

        /// Paths called since the last time, without token requests.
        pub(crate) fn take_calls(&self) -> Vec<String> {
            std::mem::take(&mut self.calls.lock().unwrap())
        }
    }

    /// A database with one GitHub App integration, whose id is returned. Ids
    /// are unique because the token cache is shared by all tests.
    pub(crate) async fn github_pool() -> (sqlx::SqlitePool, String) {
        let pool = crate::store::test_db::pool().await;
        let id = Uuid::new_v4().to_string();
        pool.exec(
            "INSERT INTO users (id, email, oidc_subject, created_at, updated_at) \
             VALUES ('u1', 'dev@example.com', 'sub', 0, 0)",
        )
        .await;
        sqlx::query(
            "INSERT INTO integrations (id, provider, host_url, auth_mode, app_id, created_by, created_at, updated_at) \
             VALUES (?1, 'github', 'https://github.com', 'github_app', '1', 'u1', 0, 0)",
        )
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO integration_credentials (id, integration_id, credential_type, encrypted_value, created_at, updated_at) \
             VALUES ('c1', ?1, 'app_private_key', ?2, 0, 0)",
        )
        .bind(&id)
        .bind(crypto::encrypt(TEST_APP_KEY, &KEY).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        (pool, id)
    }

    async fn token(
        pool: &sqlx::SqlitePool,
        integration: &str,
        installation: &str,
    ) -> Result<String, String> {
        let client = crate::integrations::scm_http_client().unwrap();
        installation_token(client, pool, &KEY, integration, installation)
            .await
            .map(|(token, _)| token)
            .map_err(|(_, body)| body.0.error)
    }

    async fn head(pool: &sqlx::SqlitePool, integration: &str) -> Result<String, String> {
        resolve_branch_commit(pool, &KEY, integration, "9", "acme/app", "main", false)
            .await
            .map(|head| head.sha)
            .map_err(|(_, body)| body.0.error)
    }

    const COMMIT: &str = r#"{"sha":"abc"}"#;

    #[tokio::test]
    async fn a_token_is_shared_within_its_installation_only() {
        let github = FakeGitHub::start(|_, _| (200, COMMIT.into())).await;
        let (pool, id) = github_pool().await;
        let same = tokio::join!(
            token(&pool, &id, "9"),
            token(&pool, &id, "9"),
            token(&pool, &id, "9"),
        );
        assert_eq!(same, (Ok("t1".into()), Ok("t1".into()), Ok("t1".into())));
        assert_eq!(token(&pool, &id, "10").await.unwrap(), "t2");
        assert_eq!(token(&pool, &id, "9").await.unwrap(), "t1");
        assert_eq!(github.minted(), 2);
    }

    #[tokio::test]
    async fn a_token_about_to_expire_is_replaced() {
        let github = FakeGitHub::start(|_, _| (200, COMMIT.into())).await;
        let (pool, id) = github_pool().await;
        github
            .token_lifetime_secs
            .store(TOKEN_REFRESH_MARGIN_SECS, Ordering::SeqCst);
        assert_eq!(token(&pool, &id, "9").await.unwrap(), "t1");
        assert_eq!(token(&pool, &id, "9").await.unwrap(), "t2");
    }

    #[tokio::test]
    async fn waiting_callers_share_a_failed_token_request_and_later_ones_try_again() {
        let github = FakeGitHub::start(|_, _| (200, COMMIT.into())).await;
        let (pool, id) = github_pool().await;
        github.mint_status.store(500, Ordering::SeqCst);
        let (a, b, c) = tokio::join!(
            token(&pool, &id, "9"),
            token(&pool, &id, "9"),
            token(&pool, &id, "9"),
        );
        for failed in [a, b, c] {
            assert!(failed.unwrap_err().contains("500"));
        }
        assert_eq!(github.minted(), 1);
        github.mint_status.store(201, Ordering::SeqCst);
        assert_eq!(token(&pool, &id, "9").await.unwrap(), "t2");
    }

    #[tokio::test]
    async fn a_new_key_a_sync_and_a_disconnect_end_a_token() {
        let github = FakeGitHub::start(|_, _| (200, "[]".into())).await;
        let (pool, id) = github_pool().await;
        assert_eq!(token(&pool, &id, "9").await.unwrap(), "t1");

        sqlx::query("UPDATE integration_credentials SET encrypted_value = ?1")
            .bind(crypto::encrypt(TEST_APP_KEY, &KEY).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(token(&pool, &id, "9").await.unwrap(), "t2");

        perform_sync(&pool, &KEY, &id).await.unwrap();
        assert_eq!(token(&pool, &id, "9").await.unwrap(), "t3");

        crate::integrations::delete_integration_records(&pool, &id)
            .await
            .unwrap();
        let gone = token(&pool, &id, "9").await.unwrap_err();
        assert!(gone.contains("reconnect the source"), "{gone}");
        assert_eq!(github.minted(), 3);
    }

    #[tokio::test]
    async fn a_token_github_turns_down_is_replaced_once() {
        let github = FakeGitHub::start(|_, token| match token {
            "t1" | "t3" => (200, COMMIT.into()),
            _ => (401, String::new()),
        })
        .await;
        let (pool, id) = github_pool().await;
        assert_eq!(head(&pool, &id).await.unwrap(), "abc");
        // Not made for an earlier call: the answer stands, the token goes.
        let slot = token_slot(&id, "9");
        slot.lock().await.take();
        assert!(head(&pool, &id).await.unwrap_err().contains("401"));
        assert_eq!(github.minted(), 2);
        assert_eq!(head(&pool, &id).await.unwrap(), "abc");
        assert_eq!(github.minted(), 3);

        // Now a token from an earlier call: replaced, and the call sent again.
        if let Some(TokenSlot {
            answer: Ok(token), ..
        }) = &mut *token_slot(&id, "9").lock().await
        {
            token.secret = "revoked".into();
        }
        github.take_calls();
        assert!(head(&pool, &id).await.unwrap_err().contains("401"));
        assert_eq!((github.take_calls().len(), github.minted()), (2, 4));
    }

    #[tokio::test]
    async fn a_missing_permission_is_tried_with_a_new_token_and_a_rate_limit_is_not() {
        let github = FakeGitHub::start(|path, token| match (path, token) {
            ("/limited", _) => (
                403,
                r#"{"message":"You have exceeded a secondary rate limit"}"#.into(),
            ),
            (_, "t1") => (
                403,
                r#"{"message":"Resource not accessible by integration"}"#.into(),
            ),
            _ => (200, COMMIT.into()),
        })
        .await;
        let (pool, id) = github_pool().await;
        let call = async |path: &str| {
            let url = format!("{}{path}", api_base_url());
            send_as_installation(&pool, &KEY, &id, "9", |client, token| {
                client
                    .get(&url)
                    .header("Authorization", format!("Bearer {token}"))
            })
            .await
            .unwrap()
            .unwrap()
            .status()
            .as_u16()
        };
        token(&pool, &id, "9").await.unwrap();
        assert_eq!(call("/limited").await, 403);
        assert_eq!((github.take_calls().len(), github.minted()), (1, 1));
        assert_eq!(call("/other").await, 200);
        assert_eq!((github.take_calls().len(), github.minted()), (2, 2));
    }

    #[tokio::test]
    async fn a_check_refused_for_an_old_token_is_posted_with_a_new_one() {
        let github = FakeGitHub::start(|_, token| match token {
            "t2" => (201, r#"{"id":5}"#.into()),
            _ => (403, "{}".into()),
        })
        .await;
        let (pool, id) = github_pool().await;
        let post = async || {
            let base = api_base_url();
            let base = &base;
            with_installation_token(&pool, &KEY, &id, "9", |token| async move {
                let client = crate::integrations::scm_http_client().unwrap();
                let run = serde_json::json!({});
                upsert_check_run(client, base, &token, "acme/app", None, &run).await
            })
            .await
        };
        token(&pool, &id, "9").await.unwrap();
        assert_eq!(post().await.unwrap(), "5");
        assert_eq!((github.take_calls().len(), github.minted()), (2, 2));

        // Refused with a token just made: refused for good, as before.
        forget_installation_tokens(&id);
        let error = post().await.unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::commit_checks::Refused>()
                .is_some()
        );
        assert_eq!((github.take_calls().len(), github.minted()), (1, 3));
    }

    #[tokio::test]
    async fn a_clock_that_is_off_neither_stops_tokens_nor_keeps_them_too_long() {
        let github = FakeGitHub::start(|_, _| (200, COMMIT.into())).await;
        for offset in [-7200, -300, 300, 7200] {
            let (pool, id) = github_pool().await;
            github.clock_offset.store(offset, Ordering::SeqCst);
            let first = token(&pool, &id, "9").await.unwrap();
            assert_eq!(token(&pool, &id, "9").await.unwrap(), first, "{offset}");
            let kept = match &*token_slot(&id, "9").lock().await {
                Some(TokenSlot {
                    answer: Ok(kept), ..
                }) => kept.expires_at - now_unix(),
                _ => panic!("no token kept"),
            };
            assert!((3590..=3610).contains(&kept), "{offset}: {kept}");
        }
    }

    #[tokio::test]
    async fn two_integrations_never_share_a_token() {
        let github = FakeGitHub::start(|_, _| (200, COMMIT.into())).await;
        let (a, b) = (github_pool().await, github_pool().await);
        assert_eq!(token(&a.0, &a.1, "9").await.unwrap(), "t1");
        assert_eq!(token(&b.0, &b.1, "9").await.unwrap(), "t2");
        forget_installation_tokens(&a.1);
        assert_eq!(token(&b.0, &b.1, "9").await.unwrap(), "t2");
        assert_eq!(token(&a.0, &a.1, "9").await.unwrap(), "t3");
        assert_eq!(github.minted(), 3);
    }

    #[tokio::test]
    async fn many_callers_with_a_dead_token_make_one_new_one() {
        // Revoked (401), and then without a permission (403).
        for status in [401, 403] {
            let github = FakeGitHub::start(match status {
                401 => |_, token| match token {
                    "t1" => (401, String::new()),
                    _ => (200, COMMIT.into()),
                },
                _ => |_, _| (403, "{}".into()),
            })
            .await;
            let (pool, id) = github_pool().await;
            token(&pool, &id, "9").await.unwrap();
            let heads = futures_util::future::join_all((0..40).map(|_| head(&pool, &id))).await;
            assert!(heads.iter().all(|head| head.is_ok() == (status == 401)));
            assert!(github.take_calls().len() <= 80);
            let minted = github.minted();
            assert!(minted == 2 || status == 403, "{minted}");
            // The new token stays for the calls it is good for.
            let kept = token(&pool, &id, "9").await.unwrap();
            assert_eq!(kept, format!("t{minted}"));
        }
    }

    #[tokio::test]
    async fn a_suspended_installation_works_again_once_it_is_back() {
        let github = FakeGitHub::start(|_, token| match token {
            "t1" => (
                403,
                r#"{"message":"This installation has been suspended"}"#.into(),
            ),
            _ => (200, COMMIT.into()),
        })
        .await;
        let (pool, id) = github_pool().await;
        token(&pool, &id, "9").await.unwrap();
        github.mint_status.store(403, Ordering::SeqCst);
        for _ in 0..2 {
            let error = head(&pool, &id).await.unwrap_err();
            assert!(error.contains("403"), "{error}");
        }
        // The dead token was tried once only.
        assert_eq!(github.take_calls().len(), 1);
        github.mint_status.store(201, Ordering::SeqCst);
        assert_eq!(head(&pool, &id).await.unwrap(), "abc");
    }

    #[tokio::test]
    async fn a_limit_on_token_requests_is_not_a_failed_report() {
        let github = FakeGitHub::start(|_, _| (200, COMMIT.into())).await;
        let (pool, id) = github_pool().await;
        for (status, limited) in [(429, true), (500, false), (401, false)] {
            github.mint_status.store(status, Ordering::SeqCst);
            let error = with_installation_token(&pool, &KEY, &id, "9", async |_| Ok(()))
                .await
                .unwrap_err();
            let is_limit = error.is::<crate::commit_checks::RateLimited>();
            assert_eq!(is_limit, limited, "{status}");
        }
    }
}
