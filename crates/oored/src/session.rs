use std::future::Future;
use std::sync::Arc;

use sqlx::{Row, SqlitePool};

pub use oore_contract::TokenAbility as Ability;

use crate::token::{generate_token, hash_token};
use crate::util::now_unix;

/// Default session time-to-live: 24 hours in seconds.
pub const DEFAULT_SESSION_TTL: i64 = 86400;

/// How the current request was authenticated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSource {
    Session,
    ApiToken,
}

/// What an API token was limited to when it was made.
///
/// A token may do the least of: its creator's own rights, its role, its
/// abilities and its app list. The role and the creator's rights are applied
/// through `SessionInfo::role` and project membership as before; this grant
/// carries the other two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenGrant {
    pub id: String,
    pub name: String,
    /// Abilities the token holds. Tokens made before abilities existed get
    /// the abilities their role implies.
    pub abilities: Vec<Ability>,
    /// Apps the token may reach. Empty means every app its creator reaches.
    pub project_ids: Vec<String>,
    /// Abilities whose calls wait for a person to approve them (T7).
    pub approval_abilities: Vec<Ability>,
    /// Whether `abilities` were chosen when the token was made, rather than
    /// implied by the role of a token made before abilities existed.
    pub abilities_chosen: bool,
    /// Issued to an MCP client through OAuth sign-in: it works only on
    /// `/mcp` (and the API calls its tools make), never on the API directly.
    pub mcp_only: bool,
}

impl TokenGrant {
    pub fn has_ability(&self, ability: Ability) -> bool {
        self.abilities.contains(&ability)
    }

    pub fn allows_project(&self, project_id: &str) -> bool {
        self.project_ids.is_empty() || self.project_ids.iter().any(|id| id == project_id)
    }
}

/// Information about a validated session, including the user's identity and role.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub user_id: String,
    pub email: String,
    pub oidc_subject: String,
    pub role: String,
    pub expires_at: i64,
    pub auth_source: AuthSource,
    /// Set when the request was signed in with an API token.
    pub token: Option<Arc<TokenGrant>>,
}

impl SessionInfo {
    /// Whether this session holds `ability`. A sign-in session holds every
    /// ability; its role still limits it through the usual permission checks.
    pub fn has_ability(&self, ability: Ability) -> bool {
        self.token
            .as_ref()
            .is_none_or(|grant| grant.has_ability(ability))
    }

    /// Whether this session may reach `project_id` at all, before roles.
    pub fn allows_project(&self, project_id: &str) -> bool {
        self.token
            .as_ref()
            .is_none_or(|grant| grant.allows_project(project_id))
    }

    pub fn token_id(&self) -> Option<&str> {
        self.token.as_deref().map(|grant| grant.id.as_str())
    }

    pub fn token_name(&self) -> Option<&str> {
        self.token.as_deref().map(|grant| grant.name.as_str())
    }

    /// What stream and rate limits count against: the API token when the
    /// caller used one, so a person's agents cannot crowd out their own
    /// browser, and the person otherwise. A per-person total still applies.
    pub fn limit_key(&self) -> String {
        match self.token_id() {
            Some(token_id) => format!("token:{token_id}"),
            None => format!("user:{}", self.user_id),
        }
    }
}

// ── Per-request token grant ─────────────────────────────────────
//
// The permission helpers (`rbac::check_permission`, `project_rbac`) and the
// audit writer take a role or a pool, not the session, and have well over a
// hundred callers. Rather than thread the token through each one, a router
// layer (`extractors::scope_request_auth`) runs every request inside a
// task-local holding the caller's token grant, and those helpers read it.
// Code outside a request (background jobs) has no grant and is unaffected.

#[derive(Debug, Clone)]
struct RequestGrant {
    grant: Option<Arc<TokenGrant>>,
    gate: Arc<RequestGate>,
}

tokio::task_local! {
    static REQUEST_GRANT: RequestGrant;
}

// ── "Ask a person first" (T7) ───────────────────────────────────
//
// A token may mark abilities as needing a person's approval. The permission
// helpers ask `current_ability_check`; for a gated ability on a mutating
// request it answers `Gated`, the helper records what a person would need
// to approve the call (`GateCheck`) and refuses. The approval layer
// (`approval_requests::hold_gated_calls`) then keeps the request and answers
// 202 instead of the refusal.

/// What a person needs to hold to approve a gated call: the check the
/// token was stopped at, made again with the person's own role.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GateCheck {
    /// A permission on one app. `project_id` is the app the request
    /// resolved last; without one only the owner or an admin may approve.
    Project {
        project_id: Option<String>,
        permission: String,
    },
    /// An instance-level permission (`rbac`).
    Instance { resource: String, action: String },
    /// One of these instance roles (`AuthUser::require_role`).
    Role { roles: Vec<String> },
}

/// A permission check that stopped at a gated ability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatedCall {
    pub ability: Ability,
    pub check: GateCheck,
}

/// The person behind an approved replay. The call acts as its token, but
/// every permission check must also hold for them.
#[derive(Debug, Clone)]
pub struct Approver {
    pub user_id: String,
    pub role: String,
    /// The token's own role, before it was lowered to the approver's.
    pub token_role: String,
}

/// Per-request state for approval gates.
#[derive(Debug, Default)]
pub struct RequestGate {
    /// Whether gated abilities stop the request: a mutating request signed
    /// in with a token that has gates, and not an approved replay.
    enforce: bool,
    /// Who approved this call, when it is an approved replay.
    approver: Option<Approver>,
    gated: std::sync::Mutex<Option<GatedCall>>,
    /// The ability the last permission check missed, when the role alone
    /// would have passed it.
    missing: std::sync::Mutex<Option<Ability>>,
    last_project: std::sync::Mutex<Option<String>>,
}

impl RequestGate {
    pub fn new(enforce: bool) -> Self {
        Self {
            enforce,
            ..Self::default()
        }
    }

    /// The gate of an approved replay: open, but bound to who approved it.
    pub fn approved_by(approver: Approver) -> Self {
        Self {
            approver: Some(approver),
            ..Self::default()
        }
    }

    pub fn approver(&self) -> Option<&Approver> {
        self.approver.as_ref()
    }

    pub fn enforced(&self) -> bool {
        self.enforce
    }

    /// The first gated check this request stopped at, if any.
    pub fn gated(&self) -> Option<GatedCall> {
        self.gated.lock().ok().and_then(|g| g.clone())
    }

    /// The ability that would have let the last refused check pass.
    pub fn missing(&self) -> Option<Ability> {
        self.missing.lock().ok().and_then(|missing| *missing)
    }

    fn record(&self, ability: Ability, check: GateCheck) {
        if let Ok(mut gated) = self.gated.lock()
            && gated.is_none()
        {
            *gated = Some(GatedCall { ability, check });
        }
    }
}

/// The answer of an ability check inside a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbilityCheck {
    Allowed,
    Denied,
    /// The token holds the ability but must ask a person first.
    Gated,
}

/// Run `fut` as a request with `grant` and its approval gate state.
pub async fn scope_request<F: Future>(
    grant: Option<Arc<TokenGrant>>,
    gate: Arc<RequestGate>,
    fut: F,
) -> F::Output {
    REQUEST_GRANT.scope(RequestGrant { grant, gate }, fut).await
}

/// `fut` with the current request's grant and gate, for a part of the request
/// that runs in a task of its own. Task-locals do not follow `tokio::spawn`,
/// and without them a token would lose its limits.
pub fn keep_request_scope<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    let scope = REQUEST_GRANT.try_with(Clone::clone).ok();
    async move {
        match scope {
            Some(scope) => REQUEST_GRANT.scope(scope, fut).await,
            None => fut.await,
        }
    }
}

/// Whether the caller runs inside a request scope set by the auth layer.
pub fn in_request_scope() -> bool {
    REQUEST_GRANT.try_with(|_| ()).is_ok()
}

/// The token grant of the request being served, if it used an API token.
pub fn current_grant() -> Option<Arc<TokenGrant>> {
    REQUEST_GRANT.try_with(|g| g.grant.clone()).ok().flatten()
}

/// The approval gate state of the request being served.
pub fn current_gate() -> Option<Arc<RequestGate>> {
    REQUEST_GRANT.try_with(|g| g.gate.clone()).ok()
}

/// Check `ability` for `grant` against the current request's gates.
pub fn ability_check(grant: Option<&TokenGrant>, ability: Ability) -> AbilityCheck {
    let Some(grant) = grant else {
        return AbilityCheck::Allowed;
    };
    if !grant.has_ability(ability) {
        return AbilityCheck::Denied;
    }
    if grant.approval_abilities.contains(&ability) && current_gate().is_some_and(|g| g.enforce) {
        return AbilityCheck::Gated;
    }
    AbilityCheck::Allowed
}

/// Check `ability` for the current request's token.
pub fn current_ability_check(ability: Ability) -> AbilityCheck {
    ability_check(current_grant().as_deref(), ability)
}

/// Record that the current request stopped at a gated `ability`.
pub fn record_gated(ability: Ability, check: GateCheck) {
    if let Some(gate) = current_gate() {
        gate.record(ability, check);
    }
}

/// Record why the last permission check refused: the token lacks `ability`,
/// or, with `None`, the role does not allow it whatever the token holds.
pub fn record_refusal(ability: Option<Ability>) {
    if let Some(gate) = current_gate()
        && let Ok(mut missing) = gate.missing.lock()
    {
        *missing = ability;
    }
}

/// Remember the app the current request resolved a role on, so a gated
/// project permission knows which app a person must be able to act on.
pub fn note_project(project_id: &str) {
    if let Some(gate) = current_gate()
        && gate.enforce
        && let Ok(mut last) = gate.last_project.lock()
    {
        *last = Some(project_id.to_string());
    }
}

/// The app the current request resolved a role on last.
pub fn last_project() -> Option<String> {
    current_gate().and_then(|g| g.last_project.lock().ok().and_then(|p| p.clone()))
}

/// Whether the current request may use `ability`. True outside API tokens.
/// A gated ability counts as held; permission helpers use
/// [`current_ability_check`] so gates apply.
pub fn current_has_ability(ability: Ability) -> bool {
    current_grant().is_none_or(|grant| grant.has_ability(ability))
}

/// Whether the current request may reach `project_id`. True outside API
/// tokens and for tokens without an app list.
pub fn current_allows_project(project_id: &str) -> bool {
    current_grant().is_none_or(|grant| grant.allows_project(project_id))
}

/// A SQL condition that keeps only the apps the current request's token may
/// reach, such as `p.id IN ('a','b')`, or `None` when there is no app list.
/// Use it in list and search queries next to the role-based filter.
pub fn current_project_limit_sql(column: &str) -> Option<String> {
    current_project_limit().map(|ids| {
        let quoted = ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{column} IN ({quoted})")
    })
}

/// The app list of the current request's token, when it has one.
pub fn current_project_limit() -> Option<Vec<String>> {
    current_grant()
        .filter(|grant| !grant.project_ids.is_empty())
        .map(|grant| grant.project_ids.clone())
}

/// SQLite-backed session store.
///
/// Session tokens are hashed (SHA-256) before storage. The plaintext token is
/// returned to the caller on creation and never stored.
pub struct SessionStore {
    pool: SqlitePool,
}

impl SessionStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Create a new session for the given user.
    ///
    /// Generates a random token, hashes it, stores the session keyed by hash,
    /// and returns the plaintext token for the caller to send to the client.
    pub async fn create_session(
        &self,
        user_id: &str,
        ttl_secs: i64,
    ) -> Result<(String, i64), sqlx::Error> {
        let token = generate_token();
        let hashed = hash_token(&token);
        let now = now_unix();
        let expires_at = now + ttl_secs;

        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(&hashed)
        .bind(user_id)
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;

        Ok((token, expires_at))
    }

    /// Validate a session token and return the associated session info if it
    /// exists and has not expired. Joins with the `users` table to include
    /// user identity and role.
    pub async fn validate_session(&self, token: &str) -> Result<Option<SessionInfo>, sqlx::Error> {
        let hashed = hash_token(token);
        let now = now_unix();

        let row = sqlx::query(
            "SELECT u.id, u.email, u.oidc_subject, u.role, s.expires_at \
             FROM sessions s \
             JOIN users u ON u.id = s.user_id \
             WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.status = 'active' AND u.kind = 'person'",
        )
        .bind(&hashed)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| SessionInfo {
            user_id: r.get("id"),
            email: r.get("email"),
            oidc_subject: r.get("oidc_subject"),
            role: r.get("role"),
            expires_at: r.get("expires_at"),
            auth_source: AuthSource::Session,
            token: None,
        }))
    }

    /// Revoke (remove) a session by its plaintext token.
    ///
    /// Returns `true` if the session existed and was removed.
    pub async fn revoke_session(&self, token: &str) -> Result<bool, sqlx::Error> {
        let hashed = hash_token(token);
        let result = sqlx::query("DELETE FROM sessions WHERE token_hash = ?1")
            .bind(&hashed)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

/// Remove the sessions that ended by themselves.
pub(crate) async fn delete_expired_sessions(
    executor: impl sqlx::SqliteExecutor<'_>,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM sessions WHERE expires_at <= ?1")
        .bind(now_unix())
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// End every session in the instance.
pub(crate) async fn revoke_all_sessions(
    executor: impl sqlx::SqliteExecutor<'_>,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM sessions")
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    async fn daemon() -> crate::store::test_db::TestDaemon {
        crate::store::test_db::TestDaemon::start_with_setup(
            &[
                "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
                 VALUES ('own', 'own@example.com', 'own', 'owner', 0, 0), \
                        ('dev', 'dev@example.com', 'dev', 'developer', 0, 0)",
            ],
            Some(None),
        )
        .await
    }

    #[tokio::test]
    async fn signing_out_ends_that_session_and_no_other() {
        let d = daemon().await;
        let laptop = d.session("dev").await;
        let phone = d.session("dev").await;
        let owner = d.session("own").await;
        let (status, token) = d
            .request(
                "POST",
                Some(&laptop),
                "/v1/api-tokens",
                Some(json!({"name": "ci"})),
            )
            .await;
        assert_eq!(status, 200, "{token}");
        let token = token["token"].as_str().unwrap();
        let logout = async |credential: Option<&str>| {
            d.request("POST", credential, "/v1/auth/logout", None)
                .await
                .0
        };

        assert_eq!(logout(None).await, 401);
        // An API token is no session: it is revoked, not signed out.
        assert_eq!(logout(Some(token)).await, 401);
        assert_eq!(logout(Some(&laptop)).await, 200);

        assert_eq!(d.get(&laptop, "/v1/users/me").await.0, 401);
        assert_eq!(logout(Some(&laptop)).await, 401);
        for still_in in [phone.as_str(), &owner, token] {
            assert_eq!(d.get(still_in, "/v1/users/me").await.0, 200);
        }
    }

    #[tokio::test]
    async fn turning_external_access_off_signs_everyone_out() {
        let d = daemon().await;
        sqlx::query(
            "INSERT INTO instance_preferences (id, key_storage_mode, runtime_mode, created_at, updated_at) \
             VALUES (1, 'file', 'remote', 0, 0) \
             ON CONFLICT(id) DO UPDATE SET runtime_mode = 'remote'",
        )
        .execute(&d.pool)
        .await
        .unwrap();
        let owner = d.session("own").await;
        let member = d.session("dev").await;
        let save = async |body: Value| {
            d.request("PUT", Some(&owner), "/v1/settings/preferences", Some(body))
                .await
        };

        // Another setting, or the same mode again, signs nobody out.
        let (status, saved) = save(json!({
            "key_storage_mode": "file", "runtime_mode": "remote", "direct_macos_runner_paused": true
        }))
        .await;
        assert_eq!(status, 200, "{saved}");
        for session in [&owner, &member] {
            assert_eq!(d.get(session, "/v1/users/me").await.0, 200);
        }

        let (status, saved) =
            save(json!({"key_storage_mode": "file", "runtime_mode": "local"})).await;
        assert_eq!(status, 200, "{saved}");
        for session in [&owner, &member] {
            assert_eq!(d.get(session, "/v1/users/me").await.0, 401);
        }
    }
}
