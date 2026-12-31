use std::sync::Arc;

use axum::extract::{FromRequestParts, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::AppState;
use crate::session::SessionInfo;
use crate::token::hash_token;
use crate::util::{ApiFailure, extract_bearer, forbidden, log_internal_err, unauthorized};

/// Axum extractor that validates the bearer token and returns session info.
pub struct AuthUser(pub SessionInfo);

impl AuthUser {
    /// Require the user to have one of the specified roles.
    ///
    /// These checks guard instance administration, so an API token also
    /// needs the `manage` ability.
    pub fn require_role(&self, allowed: &[&str]) -> Result<(), ApiFailure> {
        use crate::session::{
            Ability, AbilityCheck, GateCheck, ability_check, record_gated, record_refusal,
        };
        let refused = || {
            Err(forbidden(
                "insufficient_role",
                "You do not have permission to perform this action",
            ))
        };
        if !allowed.contains(&self.0.role.as_str()) {
            record_refusal(None);
            return refused();
        }
        let admin_only = !allowed.contains(&"developer") && !allowed.contains(&"qa_viewer");
        if !admin_only {
            return Ok(());
        }
        // What only owners and admins may do belongs to the whole instance.
        if self
            .0
            .token
            .as_deref()
            .is_some_and(|grant| !grant.project_ids.is_empty())
        {
            return Err(crate::rbac::limited_to_apps());
        }
        match ability_check(self.0.token.as_deref(), Ability::Manage) {
            AbilityCheck::Allowed => Ok(()),
            AbilityCheck::Denied => {
                record_refusal(Some(Ability::Manage));
                refused()
            }
            AbilityCheck::Gated => {
                record_gated(
                    Ability::Manage,
                    GateCheck::Role {
                        roles: allowed.iter().map(|r| (*r).to_string()).collect(),
                    },
                );
                refused()
            }
        }
    }

    /// Require a token to hold `manage`: for changes to the caller's own
    /// things, such as notification settings, which no role guards. A
    /// read-only token changes nothing.
    pub fn require_manage(&self) -> Result<(), ApiFailure> {
        use crate::session::{Ability, AbilityCheck, ability_check};
        match ability_check(self.0.token.as_deref(), Ability::Manage) {
            AbilityCheck::Allowed => Ok(()),
            AbilityCheck::Denied | AbilityCheck::Gated => Err(forbidden(
                "insufficient_role",
                "This token cannot change anything",
            )),
        }
    }

    /// Require the user to be the owner.
    pub fn require_owner(&self) -> Result<(), ApiFailure> {
        self.require_role(&["owner"])
    }

    /// Require the user to be owner or admin.
    pub fn require_admin_or_above(&self) -> Result<(), ApiFailure> {
        self.require_role(&["owner", "admin"])
    }
}

/// What about the caller's API token may be why the request was refused, put
/// on the response for `error_catalog::enrich_api_errors` to explain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenLimit {
    /// It lacks this ability, and its role would have been enough.
    Ability(crate::session::Ability),
    /// It is limited to chosen apps.
    Apps,
}

/// The signed-in caller, resolved once per request by `scope_request_auth`.
#[derive(Clone)]
struct ResolvedAuth(SessionInfo);

/// Resolve a bearer credential to a session: a sign-in session first, then
/// an API token. `Ok(None)` means the credential is not valid.
pub async fn authenticate_bearer(
    state: &AppState,
    token: &str,
) -> Result<Option<SessionInfo>, ApiFailure> {
    let session_result = state
        .sessions
        .validate_session(token)
        .await
        .map_err(log_internal_err(
            "session_error",
            "Session validation failed",
        ))?;
    if let Some(session) = session_result {
        return Ok(Some(session));
    }

    let pool = state.db.clone();
    let hash = hash_token(token);
    let api_token_result = crate::api_tokens::validate_api_token_hash(&pool, &hash)
        .await
        .map_err(log_internal_err("token_error", "Token validation failed"))?;
    if api_token_result.is_some() {
        // Fire-and-forget last_used update
        tokio::spawn(async move {
            crate::api_tokens::update_last_used(&pool, &hash).await;
        });
    }
    Ok(api_token_result)
}

/// Router layer: sign the caller in once, and run the rest of the request
/// with their API token's grant in scope, so the permission helpers and the
/// audit log see which token acted and what it may do.
pub async fn scope_request_auth(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut grant = None;
    let mut approver = None;
    // An approved call replayed by `approval_requests`, acting as its token.
    // Extensions never come from the wire, so only the daemon can set this.
    if let Some(crate::approval_requests::ApprovedReplay {
        session,
        approver: approved_by,
    }) = request
        .extensions_mut()
        .remove::<crate::approval_requests::ApprovedReplay>()
    {
        approver = Some(approved_by);
        grant = session.token.clone();
        request.extensions_mut().insert(ResolvedAuth(*session));
    } else if let Some(token) = extract_bearer(request.headers()).map(str::to_owned)
        && let Ok(Some(session)) = authenticate_bearer(&state, &token).await
    {
        // A token issued to an MCP client works only through its tools.
        if session.token.as_ref().is_some_and(|grant| grant.mcp_only)
            && request
                .extensions()
                .get::<crate::mcp::McpInternalCall>()
                .is_none()
        {
            return forbidden(
                "token_mcp_only",
                "This token was issued to an MCP client and works only on /mcp",
            )
            .into_response();
        }
        grant = session.token.clone();
        request.extensions_mut().insert(ResolvedAuth(session));
    }
    let gate = match approver {
        Some(approver) => crate::session::RequestGate::approved_by(approver),
        // Gates hold calls that change something; reads always run.
        None => crate::session::RequestGate::new(
            crate::approval_requests::is_mutating(request.method())
                && grant
                    .as_ref()
                    .is_some_and(|grant| !grant.approval_abilities.is_empty()),
        ),
    };
    let gate = Arc::new(gate);
    let is_limited_to_apps = grant
        .as_ref()
        .is_some_and(|grant| !grant.project_ids.is_empty());
    let mut response =
        crate::session::scope_request(grant, Arc::clone(&gate), next.run(request)).await;
    let limit = match response.status() {
        StatusCode::FORBIDDEN => gate.missing().map(TokenLimit::Ability),
        // Said of every 404, so it does not tell which apps exist.
        StatusCode::NOT_FOUND if is_limited_to_apps => Some(TokenLimit::Apps),
        _ => None,
    };
    if let Some(limit) = limit {
        response.extensions_mut().insert(limit);
    }
    response
}

impl FromRequestParts<Arc<AppState>> for AuthUser {
    type Rejection = ApiFailure;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        if let Some(ResolvedAuth(session)) = parts.extensions.get::<ResolvedAuth>().cloned() {
            return Ok(AuthUser(session));
        }

        let token = extract_bearer(&parts.headers)
            .ok_or_else(|| unauthorized("missing_auth", "Authorization header required"))?;

        match authenticate_bearer(state, token).await? {
            // A token's limits are enforced through the request scope
            // that `scope_request_auth` sets. Refuse a token on a route
            // outside that layer rather than let it act unlimited.
            Some(info) if info.token.is_some() && !crate::session::in_request_scope() => {
                Err(forbidden(
                    "api_token_not_supported",
                    "API tokens cannot be used on this route",
                ))
            }
            Some(info) => Ok(AuthUser(info)),
            None => Err(unauthorized("invalid_session", "Invalid or expired token")),
        }
    }
}
