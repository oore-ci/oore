use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode};
use oore_contract::{
    AuthenticatedUser, LocalLoginRequest, LocalLoginResponse, LogoutResponse, OidcCallbackResponse,
    OidcStartResponse, OwnerRecord, RemoteAuthMode, RuntimeMode, SetupState, SetupStateFile,
    local_subject_for_email, trusted_proxy_subject_for_email,
};
use openidconnect::core::CoreProviderMetadata;
use openidconnect::{
    AuthenticationFlow, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndUserEmail,
    IssuerUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
};
use serde::Deserialize;
use sqlx::Row;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::session::DEFAULT_SESSION_TTL;
use crate::store::write_audit_log;
use crate::util::{
    ApiFailure, ApiResult, api_err, bad_gateway, bad_request, conflict, extract_bearer, forbidden,
    internal_err, log_bad_gateway, log_internal_err, map_store_error, now_unix, unauthorized,
};

/// Maximum lifetime of a pending OIDC auth request before it expires (10 minutes).
const PENDING_AUTH_TTL_SECS: i64 = 600;
const MAX_PENDING_AUTH: usize = 1000;
const OIDC_START_RATE_WINDOW_SECS: i64 = 60;
const MAX_GLOBAL_OIDC_STARTS_PER_WINDOW: usize = 120;
const MAX_SOURCE_OIDC_STARTS_PER_WINDOW: usize = 20;
const AUTO_LOCAL_OWNER_EMAIL: &str = "owner@local";

fn require_verified_invitation_email(email_verified: Option<bool>) -> Result<(), ApiFailure> {
    if email_verified == Some(true) {
        Ok(())
    } else {
        Err(forbidden(
            "unverified_email",
            "Identity provider did not verify the invited email address",
        ))
    }
}

/// Pending OIDC authorization request stored in memory while the user is
/// redirected to the identity provider.
pub(crate) struct PendingAuth {
    pub(crate) pkce_verifier: PkceCodeVerifier,
    pub(crate) nonce: Nonce,
    pub(crate) redirect_uri: String,
    pub(crate) created_at: i64,
    pub(crate) setup: Option<SetupOidcAuthorization>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct SetupOidcAuthorization {
    pub(crate) generation: String,
    pub(crate) instance_id: String,
    pub(crate) session_hash: String,
    pub(crate) issuer_url: String,
    pub(crate) client_id: String,
    pub(crate) has_client_secret: bool,
    pub(crate) authorization_endpoint: String,
    pub(crate) token_endpoint: String,
    pub(crate) userinfo_endpoint: Option<String>,
    pub(crate) jwks_uri: String,
    pub(crate) configured_at: i64,
    pub(crate) encrypted_client_secret: Option<String>,
    pub(crate) secret_stored_at: Option<i64>,
    pub(crate) redirect_uri: String,
}

impl SetupOidcAuthorization {
    pub(crate) fn from_state(
        state_file: &SetupStateFile,
        generation: String,
        session_hash: String,
        redirect_uri: String,
    ) -> Option<Self> {
        let oidc = state_file.oidc_config.as_ref()?;
        let secret = state_file.oidc_secret.as_ref();

        Some(Self {
            generation,
            instance_id: state_file.instance_id.clone(),
            session_hash,
            issuer_url: oidc.issuer_url.clone(),
            client_id: oidc.client_id.clone(),
            has_client_secret: oidc.has_client_secret,
            authorization_endpoint: oidc.authorization_endpoint.clone(),
            token_endpoint: oidc.token_endpoint.clone(),
            userinfo_endpoint: oidc.userinfo_endpoint.clone(),
            jwks_uri: oidc.jwks_uri.clone(),
            configured_at: oidc.configured_at,
            encrypted_client_secret: secret.map(|secret| secret.encrypted_client_secret.clone()),
            secret_stored_at: secret.map(|secret| secret.stored_at),
            redirect_uri,
        })
    }

    pub(crate) fn matches(
        &self,
        state_file: &SetupStateFile,
        generation: &str,
        runtime_mode: RuntimeMode,
        remote_auth_mode: RemoteAuthMode,
        redirect_uri: &str,
    ) -> bool {
        runtime_mode == RuntimeMode::Remote
            && remote_auth_mode == RemoteAuthMode::Oidc
            && Self::from_state(
                state_file,
                generation.to_string(),
                self.session_hash.clone(),
                redirect_uri.to_string(),
            )
            .is_some_and(|current| current == *self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OidcAdmissionError {
    Capacity,
    GlobalRate,
    SourceRate,
    ReservationExpired,
}

pub struct PendingAuthStore {
    pending: HashMap<String, PendingAuth>,
    reservations: HashMap<String, i64>,
    global_starts: VecDeque<i64>,
    source_starts: HashMap<IpAddr, VecDeque<i64>>,
    /// In-process generation for setup access and provider configuration.
    /// Pending setup requests do not survive a daemon restart, so this value
    /// only needs to remain stable for the lifetime of this store.
    setup_generation: String,
}

impl Default for PendingAuthStore {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
            reservations: HashMap::new(),
            global_starts: VecDeque::new(),
            source_starts: HashMap::new(),
            setup_generation: Uuid::new_v4().to_string(),
        }
    }
}

impl PendingAuthStore {
    fn cleanup(&mut self, now: i64) {
        self.pending
            .retain(|_, pending| now - pending.created_at < PENDING_AUTH_TTL_SECS);
        self.reservations
            .retain(|_, created_at| now - *created_at < PENDING_AUTH_TTL_SECS);

        let cutoff = now - OIDC_START_RATE_WINDOW_SECS;
        while self.global_starts.front().is_some_and(|at| *at <= cutoff) {
            self.global_starts.pop_front();
        }
        self.source_starts.retain(|_, starts| {
            while starts.front().is_some_and(|at| *at <= cutoff) {
                starts.pop_front();
            }
            !starts.is_empty()
        });
    }

    pub(crate) fn reserve_public(
        &mut self,
        reservation_id: String,
        source: IpAddr,
        now: i64,
    ) -> Result<(), OidcAdmissionError> {
        self.cleanup(now);
        if self.pending.len() + self.reservations.len() >= MAX_PENDING_AUTH {
            return Err(OidcAdmissionError::Capacity);
        }
        if self.global_starts.len() >= MAX_GLOBAL_OIDC_STARTS_PER_WINDOW {
            return Err(OidcAdmissionError::GlobalRate);
        }
        if self
            .source_starts
            .get(&source)
            .is_some_and(|starts| starts.len() >= MAX_SOURCE_OIDC_STARTS_PER_WINDOW)
        {
            return Err(OidcAdmissionError::SourceRate);
        }

        self.global_starts.push_back(now);
        self.source_starts.entry(source).or_default().push_back(now);
        self.reservations.insert(reservation_id, now);
        Ok(())
    }

    pub(crate) fn commit_public(
        &mut self,
        reservation_id: &str,
        state: String,
        pending: PendingAuth,
    ) -> Result<(), OidcAdmissionError> {
        self.cleanup(pending.created_at);
        if self.reservations.remove(reservation_id).is_none() {
            return Err(OidcAdmissionError::ReservationExpired);
        }
        self.pending.insert(state, pending);
        Ok(())
    }

    pub(crate) fn cancel_public(&mut self, reservation_id: &str) {
        self.reservations.remove(reservation_id);
    }

    pub(crate) fn insert_setup(
        &mut self,
        state: String,
        pending: PendingAuth,
        now: i64,
    ) -> Result<(), OidcAdmissionError> {
        self.cleanup(now);
        if self.pending.len() + self.reservations.len() >= MAX_PENDING_AUTH {
            return Err(OidcAdmissionError::Capacity);
        }
        self.pending.insert(state, pending);
        Ok(())
    }

    pub(crate) fn remove(&mut self, state: &str) -> Option<PendingAuth> {
        self.pending.remove(state)
    }

    pub(crate) fn setup_generation(&self) -> &str {
        &self.setup_generation
    }

    pub(crate) fn invalidate_setup(&mut self) {
        self.setup_generation = Uuid::new_v4().to_string();
        self.pending.retain(|_, pending| pending.setup.is_none());
    }

    pub(crate) fn clear(&mut self) {
        self.pending.clear();
        self.reservations.clear();
        self.global_starts.clear();
        self.source_starts.clear();
    }
}

/// Query parameters returned by the IdP on the callback redirect.
#[derive(Debug, Deserialize)]
pub struct OidcCallbackParams {
    pub code: String,
    pub state: String,
}

/// Query parameters for the OIDC start endpoint.
#[derive(Debug, Deserialize)]
pub struct OidcStartParams {
    /// Optional override for the redirect URI. If not provided, the daemon
    /// constructs a default based on its own listen address.
    pub redirect_uri: Option<String>,
}

/// OIDC configuration extracted from the state file. Used to pass config
/// out of the Mutex lock scope.
pub struct OidcConfig {
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret: Option<String>,
}

fn oidc_admission_error(error: OidcAdmissionError) -> ApiFailure {
    match error {
        OidcAdmissionError::Capacity => api_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_pending",
            "Too many pending authentication requests",
        ),
        OidcAdmissionError::GlobalRate | OidcAdmissionError::SourceRate => api_err(
            StatusCode::TOO_MANY_REQUESTS,
            "oidc_start_rate_limited",
            "Too many authentication starts; retry later",
        ),
        OidcAdmissionError::ReservationExpired => api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "oidc_start_expired",
            "OIDC discovery took too long; retry authentication",
        ),
    }
}

async fn auto_complete_local_setup_if_needed(
    store: &crate::store::SetupStore,
    pool: &sqlx::SqlitePool,
    state_file: &mut oore_contract::SetupStateFile,
) -> Result<(), ApiFailure> {
    if state_file.setup_state == SetupState::Ready {
        return Ok(());
    }

    let owner_email = state_file
        .owner
        .as_ref()
        .map(|owner| owner.email.trim().to_lowercase())
        .filter(|email| !email.is_empty())
        .unwrap_or_else(|| AUTO_LOCAL_OWNER_EMAIL.to_string());
    let owner_subject = state_file
        .owner
        .as_ref()
        .and_then(|owner| owner.oidc_subject.clone())
        .filter(|subject| !subject.trim().is_empty())
        .unwrap_or_else(|| local_subject_for_email(&owner_email));

    let now = now_unix();
    let owner_created_at = state_file
        .owner
        .as_ref()
        .map(|owner| owner.created_at)
        .unwrap_or(now);

    state_file.owner = Some(OwnerRecord {
        email: owner_email.clone(),
        oidc_subject: Some(owner_subject.clone()),
        created_at: owner_created_at,
    });

    let owner_user_id = crate::store::upsert_owner(pool, &owner_email, &owner_subject, now)
        .await
        .map_err(map_store_error("Failed to create local owner"))?;

    crate::store::audit_event(
        pool,
        Some(&owner_user_id),
        "owner_created_auto_local",
        "user",
        Some(&owner_user_id),
        Some("auto-bootstrap on first local login"),
    )
    .await;

    state_file.setup_state = SetupState::Ready;
    state_file.setup_session = None;
    state_file.updated_at = now;

    store
        .save(state_file)
        .await
        .map_err(map_store_error("Failed to finalize local setup"))?;

    info!(
        email = %owner_email,
        "local setup auto-completed on first local login"
    );
    Ok(())
}

/// Build the HTTP client used for OIDC discovery and token exchange.
pub fn build_http_client() -> Result<reqwest::Client, ApiFailure> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(log_internal_err(
            "http_client_error",
            "Failed to create HTTP client",
        ))
}

/// Load the OIDC configuration, which signs people in once setup is complete.
pub(crate) async fn load_oidc_config(state: &AppState) -> Result<OidcConfig, ApiFailure> {
    let sf = crate::load_setup_state(&*state.store.lock().await).await?;
    if sf.setup_state != SetupState::Ready {
        return Err(conflict(
            "setup_incomplete",
            "Auth endpoints are only available after setup is complete",
        ));
    }
    oidc_config_from_state_file(&sf, &state.encryption_key)
}

/// Refuse the provider's sign-in once the instance uses another access method.
/// The OIDC configuration stays stored after a switch.
async fn require_oidc_access(pool: &sqlx::SqlitePool) -> Result<(), ApiFailure> {
    let runtime_mode = crate::instance_settings::load_runtime_mode(pool)
        .await
        .map_err(map_store_error("Failed to determine runtime mode"))?;
    let remote_auth_mode = crate::instance_settings::load_remote_auth_mode(pool)
        .await
        .map_err(map_store_error("Failed to determine remote auth mode"))?;
    if runtime_mode != RuntimeMode::Remote || remote_auth_mode != RemoteAuthMode::Oidc {
        return Err(forbidden(
            "mode_restricted",
            "Identity provider sign-in is not enabled for this instance",
        ));
    }
    Ok(())
}

pub(crate) fn oidc_config_from_state_file(
    state_file: &SetupStateFile,
    encryption_key: &[u8],
) -> Result<OidcConfig, ApiFailure> {
    // Missing config is a user/actionable setup issue, not a server fault.
    let oidc = state_file
        .oidc_config
        .as_ref()
        .ok_or_else(|| conflict("oidc_not_configured", "OIDC configuration is missing"))?;

    let secret = if let Some(s) = state_file.oidc_secret.as_ref() {
        let decrypted = crate::crypto::decrypt_api(
            &s.encrypted_client_secret,
            encryption_key,
            "Failed to decrypt OIDC client secret",
        )?;
        Some(decrypted)
    } else {
        None
    };

    Ok(OidcConfig {
        issuer_url: oidc.issuer_url.clone(),
        client_id: oidc.client_id.clone(),
        client_secret: secret,
    })
}

async fn discover_oidc_client(
    oidc_config: OidcConfig,
    redirect_uri: &str,
    redirect_err_status: StatusCode,
) -> Result<
    (
        reqwest::Client,
        openidconnect::core::CoreClient<
            openidconnect::EndpointSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointMaybeSet,
            openidconnect::EndpointMaybeSet,
        >,
    ),
    ApiFailure,
> {
    let issuer = IssuerUrl::new(oidc_config.issuer_url).map_err(log_internal_err(
        "oidc_config_error",
        "Invalid OIDC issuer URL in configuration",
    ))?;
    let http_client = build_http_client()?;
    let provider_metadata = CoreProviderMetadata::discover_async(issuer, &http_client)
        .await
        .map_err(log_bad_gateway(
            "oidc_discovery_error",
            "Failed to discover OIDC provider metadata",
        ))?;
    let redirect = RedirectUrl::new(redirect_uri.to_string()).map_err(crate::util::log_api_err(
        redirect_err_status,
        if redirect_err_status == StatusCode::BAD_REQUEST {
            "invalid_redirect_uri"
        } else {
            "oidc_config_error"
        },
        "Invalid redirect URI",
    ))?;
    let client = openidconnect::core::CoreClient::from_provider_metadata(
        provider_metadata,
        ClientId::new(oidc_config.client_id),
        oidc_config.client_secret.map(ClientSecret::new),
    )
    .set_redirect_uri(redirect);
    Ok((http_client, client))
}

pub(crate) async fn begin_oidc_authorization(
    oidc_config: OidcConfig,
    redirect_uri: String,
    redirect_err_status: StatusCode,
    setup: Option<SetupOidcAuthorization>,
) -> Result<(String, String, PendingAuth), ApiFailure> {
    let (_http_client, client) =
        discover_oidc_client(oidc_config, &redirect_uri, redirect_err_status).await?;
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
    let (auth_url, csrf_state, nonce) = client
        .authorize_url(
            AuthenticationFlow::<openidconnect::core::CoreResponseType>::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .add_scope(Scope::new("email".to_string()))
        .set_pkce_challenge(pkce_challenge)
        .url();
    let state_value = csrf_state.secret().clone();
    Ok((
        auth_url.to_string(),
        state_value,
        PendingAuth {
            pkce_verifier,
            nonce,
            redirect_uri,
            created_at: now_unix(),
            setup,
        },
    ))
}

pub(crate) async fn exchange_oidc_code(
    oidc_config: OidcConfig,
    redirect_uri: &str,
    code: String,
    pkce_verifier: PkceCodeVerifier,
    nonce: Nonce,
) -> Result<(String, String, Option<String>, Option<bool>), ApiFailure> {
    let (http_client, client) =
        discover_oidc_client(oidc_config, redirect_uri, StatusCode::INTERNAL_SERVER_ERROR).await?;
    let code_request =
        client
            .exchange_code(AuthorizationCode::new(code))
            .map_err(log_internal_err(
                "oidc_config_error",
                "Token endpoint not available in OIDC configuration",
            ))?;
    let token_response = code_request
        .set_pkce_verifier(pkce_verifier)
        .request_async(&http_client)
        .await
        .map_err(log_bad_gateway(
            "token_exchange_error",
            "Failed to exchange authorization code for tokens",
        ))?;
    let id_token = token_response.id_token().ok_or_else(|| {
        error!("no ID token in OIDC token response");
        bad_gateway(
            "missing_id_token",
            "Identity provider did not return an ID token",
        )
    })?;
    let id_token_verifier = client.id_token_verifier();
    let claims = id_token
        .claims(&id_token_verifier, &nonce)
        .map_err(log_bad_gateway(
            "id_token_verification_error",
            "Failed to verify identity provider's ID token",
        ))?;
    let subject = claims.subject().to_string();
    let email_verified = claims.email_verified();
    let email = claims
        .email()
        .map(|addr: &EndUserEmail| addr.to_string())
        .ok_or_else(|| {
            warn!(subject = %subject, "ID token missing email claim");
            bad_gateway(
                "missing_email",
                "Identity provider did not include an email claim in the ID token",
            )
        })?;
    // Extract a picture URL when the provider includes one. CoreIdTokenClaims
    // uses EmptyAdditionalClaims, so read the optional claim from the raw JWT.
    let picture_url = {
        let token_str = id_token.to_string();
        token_str.split('.').nth(1).and_then(|payload| {
            use base64::Engine;
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|val| {
                    val.get("picture")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                })
        })
    };
    Ok((email, subject, picture_url, email_verified))
}

/// `GET /v1/auth/oidc/start`
///
/// Initiates the OIDC authorization code flow with PKCE. Only works when
/// setup is complete (`setup_state == Ready`).
///
/// Returns the authorization URL for the frontend to redirect the user to.
pub async fn oidc_start(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<OidcStartParams>,
) -> ApiResult<OidcStartResponse> {
    let oidc_config = load_oidc_config(&state).await?;
    require_oidc_access(&state.db).await?;

    let redirect_uri = params
        .redirect_uri
        .unwrap_or_else(|| "http://127.0.0.1:8787/v1/auth/oidc/callback".to_string());

    // Validate redirect_uri to prevent open redirects.
    let allowed_origins = state.allowed_origins.read().await.clone();
    crate::validate_redirect_uri(&redirect_uri, &allowed_origins)?;

    // Reserve capacity and rate budget before issuer discovery or pending-state
    // creation. The reservation is committed atomically only after discovery.
    let reservation_id = Uuid::new_v4().to_string();
    let source = crate::effective_client_ip(peer_addr, &headers);
    let reserved_at = now_unix();
    {
        let mut pending = state.pending_auth.lock().await;
        pending
            .reserve_public(reservation_id.clone(), source, reserved_at)
            .map_err(oidc_admission_error)?;
    }

    let discovery_result = begin_oidc_authorization(
        oidc_config,
        redirect_uri,
        StatusCode::INTERNAL_SERVER_ERROR,
        None,
    )
    .await;

    match discovery_result {
        Ok((authorization_url, state_value, pending_auth)) => {
            let mut pending = state.pending_auth.lock().await;
            pending
                .commit_public(&reservation_id, state_value.clone(), pending_auth)
                .map_err(oidc_admission_error)?;
            Ok(Json(OidcStartResponse {
                authorization_url,
                state: state_value,
            }))
        }
        Err(error) => {
            state
                .pending_auth
                .lock()
                .await
                .cancel_public(&reservation_id);
            Err(error)
        }
    }
}

/// Give the account with this verified email its provider `subject`: an
/// invited person, or an active one who has only signed in on this machine
/// or through the trusted proxy so far. Someone already linked to another
/// provider identity is never matched. Returns the id, email and role.
async fn link_person_by_email(
    pool: &sqlx::SqlitePool,
    email: &str,
    subject: &str,
    picture_url: Option<&str>,
) -> Result<Option<(String, String, String)>, ApiFailure> {
    let row = sqlx::query(
        "SELECT id, email, role, status FROM users \
         WHERE lower(email) = lower(?1) AND kind = 'person' \
           AND (status = 'invited' OR (status = 'active' AND oidc_subject IN (?2, ?3))) \
         ORDER BY (email = ?1) DESC, created_at, id LIMIT 1",
    )
    .bind(email)
    .bind(local_subject_for_email(email))
    .bind(trusted_proxy_subject_for_email(email))
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to look up user"))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let user_id: String = row.get("id");
    sqlx::query(
        "UPDATE users SET oidc_subject = ?1, status = 'active', \
           avatar_url = COALESCE(?2, avatar_url), updated_at = ?3 WHERE id = ?4",
    )
    .bind(subject)
    .bind(picture_url)
    .bind(now_unix())
    .bind(&user_id)
    .execute(pool)
    .await
    .map_err(map_store_error("Failed to activate user"))?;
    let action = if row.get::<String, _>("status") == "invited" {
        "user_activated"
    } else {
        "user_identity_linked"
    };
    crate::store::audit_event(pool, Some(&user_id), action, "user", Some(&user_id), None).await;
    Ok(Some((user_id, row.get("email"), row.get("role"))))
}

/// `POST /v1/auth/oidc/callback`
///
/// Handles the OIDC callback from the identity provider. Exchanges the
/// authorization code for tokens, validates the ID token, and creates a
/// session. Uses POST to keep the authorization code out of URL query
/// params, server logs, and browser history.
pub async fn oidc_callback(
    State(state): State<Arc<AppState>>,
    Json(params): Json<OidcCallbackParams>,
) -> ApiResult<OidcCallbackResponse> {
    // Retrieve and remove the pending auth entry (validates CSRF state)
    let pending = {
        let mut pending_map = state.pending_auth.lock().await;
        pending_map.remove(&params.state).ok_or_else(|| {
            warn!(
                state_len = params.state.len(),
                "unknown or expired OIDC state parameter"
            );
            bad_request(
                "invalid_state",
                "Unknown or expired OIDC state parameter (possible CSRF attempt)",
            )
        })?
    };

    if now_unix() - pending.created_at >= PENDING_AUTH_TTL_SECS {
        return Err(bad_request(
            "auth_expired",
            "OIDC authorization request has expired",
        ));
    }

    if pending.setup.is_some() {
        return Err(bad_request(
            "invalid_state",
            "OIDC state belongs to a setup flow",
        ));
    }

    let oidc_config = load_oidc_config(&state).await?;
    require_oidc_access(&state.db).await?;
    let (email, subject, picture_url, email_verified) = exchange_oidc_code(
        oidc_config,
        &pending.redirect_uri,
        params.code,
        pending.pkce_verifier,
        pending.nonce,
    )
    .await?;

    let pool = &state.db;

    let user_row = sqlx::query(
        "SELECT id, email, role, avatar_url FROM users WHERE oidc_subject = ?1 AND status = 'active' AND kind = 'person'",
    )
    .bind(&subject)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to look up user"))?;

    // Not signed in with this provider before: match the verified email.
    let (user_id, user_email, user_role, user_avatar_url) = if let Some(row) = user_row {
        let uid: String = row.get("id");
        let uemail: String = row.get("email");
        let urole: String = row.get("role");
        let uavatar: Option<String> = row.get("avatar_url");

        // Update avatar_url if the OIDC provider gave a new one
        if picture_url.is_some() && picture_url != uavatar {
            let now = now_unix();
            let _ = sqlx::query("UPDATE users SET avatar_url = ?1, updated_at = ?2 WHERE id = ?3")
                .bind(&picture_url)
                .bind(now)
                .bind(&uid)
                .execute(pool)
                .await;
        }

        let final_avatar = picture_url.or(uavatar);
        (uid, uemail, urole, final_avatar)
    } else {
        if email_verified != Some(true) {
            warn!(subject = %subject, "OIDC invitation activation rejected: email is unverified");
        }
        require_verified_invitation_email(email_verified)?;

        match link_person_by_email(pool, &email, &subject, picture_url.as_deref()).await? {
            Some((uid, uemail, urole)) => (uid, uemail, urole, picture_url),
            None => {
                // No matching user — reject login
                warn!(email = %email, subject = %subject, "OIDC login rejected: no matching user");
                return Err(forbidden(
                    "user_not_found",
                    "No user account exists for this identity. Contact an administrator.",
                ));
            }
        }
    };
    let (session_token, expires_at) = issue_session(&state.sessions, &user_id).await?;

    Ok(Json(OidcCallbackResponse {
        session_token,
        expires_at,
        user: AuthenticatedUser {
            email: user_email,
            oidc_subject: subject,
            user_id: Some(user_id),
            role: Some(user_role),
            avatar_url: user_avatar_url,
        },
    }))
}

async fn issue_session(
    sessions: &crate::session::SessionStore,
    user_id: &str,
) -> Result<(String, i64), ApiFailure> {
    sessions
        .create_session(user_id, DEFAULT_SESSION_TTL)
        .await
        .map_err(log_internal_err(
            "session_error",
            "Failed to create session",
        ))
}

/// `POST /v1/auth/logout`
///
/// Revokes the caller's session. Requires a valid session token in the
/// Authorization header.
pub async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<LogoutResponse> {
    let token = extract_bearer(&headers)
        .ok_or_else(|| unauthorized("missing_auth", "Authorization header required"))?;

    // Validate the session exists before revoking
    let session = state
        .sessions
        .validate_session(token)
        .await
        .map_err(log_internal_err(
            "session_error",
            "Session validation failed",
        ))?;

    if session.is_none() {
        return Err(unauthorized(
            "invalid_session",
            "Invalid or expired session token",
        ));
    }

    state
        .sessions
        .revoke_session(token)
        .await
        .map_err(log_internal_err(
            "session_error",
            "Session revocation failed",
        ))?;

    Ok(Json(LogoutResponse { ok: true }))
}

/// `POST /v1/auth/local/login`
///
/// Creates a passwordless local session without OIDC.
/// - Local Only mode requires a loopback client and may auto-finalize setup.
/// - Ready External Access mode requires a single-use recovery capability.
pub async fn local_login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LocalLoginRequest>,
) -> ApiResult<LocalLoginResponse> {
    let effective_ip = crate::effective_client_ip(peer_addr, &headers);
    let requested_email = req
        .email
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty());
    let recovery_capability = req
        .recovery_capability
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    let store = state.store.lock().await;
    let mut sf = store
        .load()
        .await
        .map_err(map_store_error("Failed to load setup state"))?;
    let mode = crate::instance_settings::load_runtime_mode(&state.db)
        .await
        .map_err(map_store_error("Failed to determine runtime mode"))?;
    // Without an identity provider, a container asks for a link made in its own
    // terminal, where a Mac trusts whoever sits at it.
    let needs_link = mode == RuntimeMode::Remote || crate::util::in_container();
    if !needs_link && !effective_ip.is_loopback() {
        warn!(
            peer_ip = %peer_addr.ip(),
            source_ip = %effective_ip,
            "blocked local login attempt from non-loopback client"
        );
        return Err(forbidden(
            "local_login_loopback_required",
            "Local login is only available from loopback clients",
        ));
    }
    if !needs_link && !crate::mcp::origin_allowed(&state, &headers).await {
        return Err(forbidden(
            "local_login_loopback_required",
            "Local login is not available to pages from another site",
        ));
    }
    if sf.setup_state != SetupState::Ready {
        if needs_link {
            return Err(forbidden(
                "mode_restricted",
                "Finish setup first, with the link Oore printed when it started",
            ));
        }
        auto_complete_local_setup_if_needed(&store, &state.db, &mut sf).await?;
    }

    let pool = state.db.clone();
    drop(store);

    let mut recovery_id = None;
    let bound_user_id = if needs_link {
        let raw = match recovery_capability.as_deref() {
            Some(raw) => raw,
            None => {
                audit_recovery_failure(
                    &pool,
                    "capability_required",
                    peer_addr.ip().is_loopback(),
                    has_forwarding_metadata(&headers),
                )
                .await;
                return Err(forbidden(
                    "local_recovery_capability_required",
                    "This Oore signs in with a link. Run oore recovery where it is installed",
                ));
            }
        };
        let consumed = match state
            .recovery_capabilities
            .consume(raw, requested_email.as_deref())
            .await
        {
            Ok(consumed) => consumed,
            Err(reason) => {
                audit_recovery_failure(
                    &pool,
                    reason.reason(),
                    peer_addr.ip().is_loopback(),
                    has_forwarding_metadata(&headers),
                )
                .await;
                let (code, message) = match reason {
                    crate::local_recovery::ConsumeError::AccountMismatch => (
                        "local_recovery_account_mismatch",
                        "Recovery capability is not valid for the requested account",
                    ),
                    crate::local_recovery::ConsumeError::Malformed
                    | crate::local_recovery::ConsumeError::UnknownOrExpired => (
                        "local_recovery_capability_invalid",
                        "Recovery capability is invalid, expired, or already used",
                    ),
                };
                return Err(forbidden(code, message));
            }
        };
        recovery_id = Some(consumed.id);
        Some(consumed.user_id)
    } else {
        None
    };

    let row = if let Some(user_id) = bound_user_id {
        sqlx::query(
            "SELECT id, email, role, oidc_subject, avatar_url \
             FROM users WHERE id = ?1 AND status = 'active' AND kind = 'person' LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(&pool)
        .await
        .map_err(map_store_error("Failed to look up recovery user"))?
    } else if let Some(email) = requested_email {
        sqlx::query(
            "SELECT id, email, role, oidc_subject, avatar_url \
             FROM users WHERE lower(email) = ?1 AND status = 'active' AND kind = 'person' \
             ORDER BY (email = ?1) DESC, created_at, id LIMIT 1",
        )
        .bind(&email)
        .fetch_optional(&pool)
        .await
        .map_err(map_store_error("Failed to look up user"))?
    } else {
        let active_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM users WHERE status = 'active' AND kind = 'person'",
        )
        .fetch_one(&pool)
        .await
        .map_err(map_store_error("Failed to look up users"))?;

        if active_count != 1 {
            return Err(bad_request(
                "email_required",
                "Specify email when multiple active users exist",
            ));
        }

        sqlx::query(
            "SELECT id, email, role, oidc_subject, avatar_url \
             FROM users WHERE status = 'active' AND kind = 'person' LIMIT 1",
        )
        .fetch_optional(&pool)
        .await
        .map_err(map_store_error("Failed to look up user"))?
    };
    let row =
        row.ok_or_else(|| forbidden("user_not_found", "No active local user found for login"))?;

    let user_id: String = row.get("id");
    let user_email: String = row.get("email");
    let user_role: String = row.get("role");
    let oidc_subject: String = row.get("oidc_subject");
    let avatar_url: Option<String> = row.get("avatar_url");

    let (session_token, expires_at) = issue_session(&state.sessions, &user_id).await?;

    if let Some(capability_id) = recovery_id {
        let details = serde_json::json!({
            "capability_id": capability_id,
            "peer_loopback": peer_addr.ip().is_loopback(),
            "forwarding_metadata_present": has_forwarding_metadata(&headers),
        })
        .to_string();
        if let Err(audit_error) = write_audit_log(
            &pool,
            Some(&user_id),
            "local_recovery_login_succeeded",
            "local_recovery_capability",
            Some(&capability_id),
            Some(&details),
        )
        .await
        {
            error!(error = %audit_error, "failed to audit local recovery login");
            let _ = state.sessions.revoke_session(&session_token).await;
            return Err(internal_err(
                "audit_error",
                "Failed to complete audited local recovery",
            ));
        }
    }

    Ok(Json(LocalLoginResponse {
        session_token,
        expires_at,
        user: AuthenticatedUser {
            email: user_email,
            oidc_subject,
            user_id: Some(user_id),
            role: Some(user_role),
            avatar_url,
        },
    }))
}

fn has_forwarding_metadata(headers: &HeaderMap) -> bool {
    [
        "forwarded",
        "x-forwarded-for",
        "cf-connecting-ip",
        "x-real-ip",
    ]
    .iter()
    .any(|name| headers.contains_key(*name))
}

async fn audit_recovery_failure(
    pool: &sqlx::SqlitePool,
    reason: &str,
    peer_loopback: bool,
    forwarding_metadata_present: bool,
) {
    let details = serde_json::json!({
        "reason": reason,
        "peer_loopback": peer_loopback,
        "forwarding_metadata_present": forwarding_metadata_present,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        None,
        "local_recovery_login_failed",
        "local_recovery_capability",
        None,
        Some(&details),
    )
    .await;
}

/// `POST /v1/auth/trusted-proxy/login`
///
/// Creates a session for the identity asserted by a trusted upstream proxy
/// This endpoint is only available in Remote mode when remote auth mode is
/// configured to trusted_proxy.
pub async fn trusted_proxy_login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> ApiResult<LocalLoginResponse> {
    let setup_state = crate::load_setup_state(&*state.store.lock().await)
        .await?
        .setup_state;

    if setup_state != SetupState::Ready {
        return Err(conflict(
            "setup_incomplete",
            "Auth endpoints are only available after setup is complete",
        ));
    }

    let runtime_mode = crate::instance_settings::load_runtime_mode(&state.db)
        .await
        .map_err(map_store_error("Failed to determine runtime mode"))?;
    if runtime_mode != RuntimeMode::Remote {
        return Err(forbidden(
            "mode_restricted",
            "Trusted proxy login is only available in External Access mode",
        ));
    }

    let remote_auth_mode = crate::instance_settings::load_remote_auth_mode(&state.db)
        .await
        .map_err(map_store_error("Failed to determine remote auth mode"))?;
    if remote_auth_mode != RemoteAuthMode::TrustedProxy {
        return Err(forbidden(
            "mode_restricted",
            "Trusted proxy login is not enabled for this instance",
        ));
    }

    let pool = &state.db;

    let proxy_settings = crate::instance_settings::load_effective_trusted_proxy_settings(pool)
        .await
        .map_err(map_store_error("Failed to load trusted proxy settings"))?;

    if !crate::instance_settings::is_trusted_proxy_peer(peer_addr.ip(), &proxy_settings) {
        let details = serde_json::json!({
            "peer_ip": peer_addr.ip().to_string(),
        })
        .to_string();
        crate::store::audit_event(
            pool,
            None,
            "trusted_proxy_login_blocked_untrusted_peer",
            "auth",
            None,
            Some(&details),
        )
        .await;

        return Err(forbidden(
            "trusted_proxy_peer_not_allowed",
            "Trusted proxy login requests must come from an allowlisted proxy peer",
        ));
    }

    crate::instance_settings::verify_trusted_proxy_shared_secret(
        &headers,
        &proxy_settings,
        &state.encryption_key,
    )?;

    let email = crate::instance_settings::extract_trusted_proxy_email(&headers, &proxy_settings)?;
    let subject = trusted_proxy_subject_for_email(&email);

    let row = sqlx::query(
        "SELECT id, email, role, status, oidc_subject, avatar_url \
         FROM users WHERE lower(email) = lower(?1) AND kind = 'person' \
         ORDER BY (email = ?1) DESC, created_at, id LIMIT 1",
    )
    .bind(&email)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to look up user"))?
    .ok_or_else(|| {
        forbidden(
            "user_not_found",
            "No user account exists for this identity. Contact an administrator.",
        )
    })?;

    let user_id: String = row.get("id");
    let user_email: String = row.get("email");
    let user_role: String = row.get("role");
    let user_status: String = row.get("status");
    let current_subject: String = row.get("oidc_subject");
    let avatar_url: Option<String> = row.get("avatar_url");

    if user_status == "disabled" {
        return Err(forbidden("user_disabled", "This user account is disabled"));
    }

    let oidc_subject = if user_status == "invited" {
        let now = now_unix();
        sqlx::query(
            "UPDATE users SET oidc_subject = ?1, status = 'active', updated_at = ?2 WHERE id = ?3",
        )
        .bind(&subject)
        .bind(now)
        .bind(&user_id)
        .execute(pool)
        .await
        .map_err(map_store_error("Failed to activate user"))?;

        crate::store::audit_event(
            pool,
            Some(&user_id),
            "user_activated",
            "user",
            Some(&user_id),
            None,
        )
        .await;
        subject
    } else {
        current_subject
    };

    let (session_token, expires_at) = issue_session(&state.sessions, &user_id).await?;

    let details = serde_json::json!({
        "email": user_email,
        "peer_ip": peer_addr.ip().to_string(),
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&user_id),
        "trusted_proxy_login_succeeded",
        "auth",
        Some(&user_id),
        Some(&details),
    )
    .await;

    Ok(Json(LocalLoginResponse {
        session_token,
        expires_at,
        user: AuthenticatedUser {
            email: user_email,
            oidc_subject,
            user_id: Some(user_id),
            role: Some(user_role),
            avatar_url,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_verified_email_links_local_and_invited_accounts_only() {
        let pool = crate::store::test_db::pool().await;
        sqlx::query(
            "INSERT INTO users (id, email, oidc_subject, role, status, created_at, updated_at) \
             VALUES ('own', 'Owner@example.com', 'local::owner@example.com', 'owner', 'active', 0, 0), \
                    ('inv', 'new@example.com', 'invited:1', 'developer', 'invited', 0, 0), \
                    ('oth', 'other@example.com', 'provider-9', 'admin', 'active', 0, 0), \
                    ('off', 'off@example.com', 'local::off@example.com', 'admin', 'disabled', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let link = async |email: &str, subject: &str| {
            link_person_by_email(&pool, email, subject, None)
                .await
                .unwrap()
                .map(|(id, ..)| id)
        };

        // The owner set up in Local Only signs in with the provider.
        assert_eq!(
            link("owner@example.com", "sub-1").await.as_deref(),
            Some("own")
        );
        let subject: String = sqlx::query_scalar("SELECT oidc_subject FROM users WHERE id = 'own'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(subject, "sub-1");
        // Once linked, another identity with that email does not take it over.
        assert_eq!(link("owner@example.com", "sub-2").await, None);

        assert_eq!(
            link("new@example.com", "sub-3").await.as_deref(),
            Some("inv")
        );
        assert_eq!(link("other@example.com", "sub-4").await, None);
        assert_eq!(link("off@example.com", "sub-5").await, None);
    }

    #[tokio::test]
    async fn of_two_accounts_with_one_email_the_same_one_is_always_linked() {
        // Invitations used to allow a second spelling of an address.
        for (email, expected) in [
            // Spelled the same, though not the oldest.
            ("Dev@example.com", "same"),
            // Otherwise the oldest, then the first id.
            ("dev@example.com", "a-old"),
        ] {
            let pool = crate::store::test_db::pool_with_sql(&[
                "INSERT INTO users (id, email, oidc_subject, role, status, created_at, updated_at) \
                 VALUES ('young', 'DEV@example.com', 'pending-young', 'developer', 'invited', 9, 0), \
                        ('b-old', 'dEv@example.com', 'pending-b', 'developer', 'invited', 1, 0), \
                        ('a-old', 'deV@example.com', 'pending-a', 'developer', 'invited', 1, 0), \
                        ('same', 'Dev@example.com', 'pending-same', 'developer', 'invited', 5, 0)",
            ])
            .await;
            let linked = link_person_by_email(&pool, email, "sub-1", None)
                .await
                .unwrap();
            assert_eq!(linked.unwrap().0, expected, "{email}");
        }
    }

    #[tokio::test]
    async fn the_identity_provider_signs_people_in_only_while_it_is_the_access_method() {
        let pool = crate::store::test_db::pool().await;
        for (runtime_mode, remote_auth_mode, allowed) in [
            ("remote", "oidc", true),
            ("remote", "trusted_proxy", false),
            ("local", "oidc", false),
        ] {
            sqlx::query(
                "INSERT OR REPLACE INTO instance_preferences \
                 (id, runtime_mode, remote_auth_mode, created_at, updated_at) \
                 VALUES (1, ?1, ?2, 0, 0)",
            )
            .bind(runtime_mode)
            .bind(remote_auth_mode)
            .execute(&pool)
            .await
            .unwrap();
            assert_eq!(
                require_oidc_access(&pool).await.is_ok(),
                allowed,
                "{runtime_mode} {remote_auth_mode}"
            );
        }
    }

    const MINUTE: i64 = 60;

    fn source(last: u8) -> IpAddr {
        IpAddr::from([203, 0, 113, last])
    }

    fn pending(created_at: i64) -> PendingAuth {
        PendingAuth {
            pkce_verifier: PkceCodeVerifier::new("verifier".into()),
            nonce: Nonce::new("nonce".into()),
            redirect_uri: String::new(),
            created_at,
            setup: None,
        }
    }

    #[test]
    fn a_started_sign_in_is_kept_for_ten_minutes() {
        let mut store = PendingAuthStore::default();
        store.reserve_public("a".into(), source(1), 0).unwrap();
        store.commit_public("a", "kept".into(), pending(1)).unwrap();
        store.reserve_public("b".into(), source(1), 0).unwrap();
        store
            .commit_public("b", "ended".into(), pending(0))
            .unwrap();
        store.reserve_public("slow".into(), source(1), 0).unwrap();
        // Only a place that was reserved, and only once, becomes a sign-in.
        assert_eq!(
            store.commit_public("a", "again".into(), pending(1)),
            Err(OidcAdmissionError::ReservationExpired)
        );

        // The next start clears out what is ten minutes old.
        store
            .reserve_public("c".into(), source(1), 10 * MINUTE)
            .unwrap();
        assert!(store.remove("ended").is_none());
        assert!(store.remove("again").is_none());
        assert!(store.remove("kept").is_some());
        assert!(store.remove("kept").is_none());
        assert_eq!(
            store.commit_public("slow", "slow".into(), pending(10 * MINUTE)),
            Err(OidcAdmissionError::ReservationExpired)
        );
    }

    #[test]
    fn sign_ins_are_limited_per_minute_for_one_address_and_for_all() {
        let mut store = PendingAuthStore::default();
        let mut start = |address: u8, now: i64| {
            let id = Uuid::new_v4().to_string();
            store.reserve_public(id, source(address), now)
        };
        for address in 1..=6 {
            for _ in 0..20 {
                start(address, 0).unwrap();
            }
            if address == 1 {
                assert_eq!(start(1, 59), Err(OidcAdmissionError::SourceRate));
            }
        }
        assert_eq!(start(7, 59), Err(OidcAdmissionError::GlobalRate));
        assert_eq!(start(1, MINUTE), Ok(()));
        assert_eq!(start(7, MINUTE), Ok(()));
    }

    #[test]
    fn at_most_a_thousand_sign_ins_wait_at_once() {
        let mut store = PendingAuthStore::default();
        // A hundred a minute for ten minutes, half of them still starting.
        for i in 0..1000_i64 {
            let id = i.to_string();
            let now = i / 100 * MINUTE;
            store
                .reserve_public(id.clone(), source((i % 100) as u8), now)
                .unwrap();
            if i % 2 == 0 {
                store
                    .commit_public(&id, format!("state-{i}"), pending(now))
                    .unwrap();
            }
        }
        // Within the ten minutes of all of them, and past the last minute.
        let now = 10 * MINUTE - 1;
        assert_eq!(
            store.reserve_public("one more".into(), source(1), now),
            Err(OidcAdmissionError::Capacity)
        );
        assert_eq!(
            store.insert_setup("setup".into(), pending(now), now),
            Err(OidcAdmissionError::Capacity)
        );
        // One that fails to start gives its place back.
        store.cancel_public("999");
        assert_eq!(
            store.insert_setup("setup".into(), pending(now), now),
            Ok(())
        );
        assert_eq!(
            store.insert_setup("another".into(), pending(now), now),
            Err(OidcAdmissionError::Capacity)
        );
    }
}
